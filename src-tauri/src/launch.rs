//! Launching a run: an update or a removal on one host, in a terminal the user
//! can see. Callers say what to run and where; this module decides whether it
//! is allowed, what the command is, and how to follow it to its end.

use crate::checker::{looks_like_package_name, HostReport, LOCAL_KEY};
use crate::config::AppConfig;
use crate::emulator;
use crate::remote_job::RemoteJob;
use crate::ssh::{Purpose, SshTarget};
use crate::{scan, AppState};
use serde::Deserialize;
use tauri::Manager;
use tokio::process::Command;

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Action {
    /// Everything pending, as a full system upgrade.
    UpdateAll,
    Update { packages: Vec<String> },
    Remove { package: String, flags: String },
}

impl Action {
    /// Removals re-check the host the same way but are not an update run, so
    /// they never satisfy "close the window after updating".
    pub fn is_update(&self) -> bool {
        !matches!(self, Action::Remove { .. })
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Request {
    /// The host's key: "local" or a tailnet hostname.
    pub host: String,
    pub action: Action,
    /// Reboot afterwards if anything applied calls for it.
    pub restart: bool,
}

/// A run worked out down to its command.
#[derive(Debug, PartialEq)]
struct Plan {
    title: String,
    run: Run,
}

#[derive(Debug, PartialEq)]
enum Run {
    /// A command on this machine.
    Local(Vec<String>),
    /// A command over a plain SSH connection.
    Ssh(String),
    /// A command that has to outlive the connection that started it.
    Job { command: String, restart: bool },
}

/// Work out a request against what the last check found on its host.
///
/// Every package name that reaches a command line is vetted here. Updates are
/// taken from the report rather than from the request, so nothing that isn't
/// pending on that host can get through.
fn plan(request: &Request, report: Option<&HostReport>, config: &AppConfig) -> Result<Plan, String> {
    let local = request.host == LOCAL_KEY;
    let noconfirm = config.noconfirm;
    let place = if local { "local" } else { request.host.as_str() };

    if !local && report.is_none() {
        return Err(format!("No check results for {place}"));
    }

    let (selected, applied): (Option<Selection>, Vec<_>) = match &request.action {
        Action::Remove { package, flags } => return plan_removal(request, package, flags, noconfirm),
        Action::UpdateAll => (None, report.map_or(Vec::new(), |r| r.updates.iter().collect())),
        Action::Update { packages } => {
            let report = report.ok_or_else(|| format!("No check results for {place}"))?;
            let applied: Vec<_> = report
                .updates
                .iter()
                .filter(|u| packages.contains(&u.package))
                .collect();
            if applied.is_empty() {
                return Err(format!("None of the selected packages are pending on {place}"));
            }
            let names = |repo_only: bool| {
                applied
                    .iter()
                    .filter(|u| !repo_only || !u.is_aur())
                    .map(|u| u.package.clone())
                    .collect()
            };
            (Some(Selection { all: names(false), repo_only: names(true) }), applied)
        }
    };
    let restart = request.restart && applied.iter().any(|u| u.requires_restart);

    let title = match (local, &selected) {
        (true, None) => "Updating: local".to_string(),
        (true, Some(_)) => "Updating: selected".to_string(),
        (false, None) => format!("Updating: {place}"),
        (false, Some(_)) => format!("Updating: {place} (selected)"),
    };
    let run = if local {
        let mut argv = vec!["yay".to_string()];
        match selected {
            None => argv.push("-Syu".to_string()),
            Some(selection) => {
                argv.push("-S".to_string());
                argv.extend(selection.all);
            }
        }
        if noconfirm {
            argv.push("--noconfirm".to_string());
        }
        Run::Local(if restart {
            // Chaining the reboot takes a shell. Every word is a flag from here
            // or a vetted package name, so joining them is safe.
            let reboot = delayed_reboot(config.passwordless_updates, config.restart_delay_seconds);
            vec!["bash".to_string(), "-c".to_string(), format!("{} && {reboot}", argv.join(" "))]
        } else {
            argv
        })
    } else {
        let command = match selected {
            None => {
                // Named from the stored results rather than probed, so the
                // warning matches what the window is showing.
                let aur_pending = applied.iter().filter(|u| u.is_aur()).count();
                remote_full_update_cmd(noconfirm, aur_pending)
            }
            Some(selection) => remote_install_cmd(&selection.all, &selection.repo_only, noconfirm),
        };
        Run::Job { command, restart }
    };
    Ok(Plan { title, run })
}

struct Selection {
    all: Vec<String>,
    /// The subset from a sync repository. The pacman fallback aborts its whole
    /// transaction on an AUR name.
    repo_only: Vec<String>,
}

fn plan_removal(
    request: &Request,
    package: &str,
    flags: &str,
    noconfirm: bool,
) -> Result<Plan, String> {
    if !looks_like_package_name(package) {
        return Err(format!("Not a package name: {package}"));
    }
    if !["R", "Rs", "Rns", "Rdd"].contains(&flags) {
        return Err(format!("Not a removal option: {flags}"));
    }
    let confirm = if noconfirm { " --noconfirm" } else { "" };
    Ok(if request.host == LOCAL_KEY {
        let mut argv = vec!["yay".to_string(), format!("-{flags}"), package.to_string()];
        if noconfirm {
            argv.push("--noconfirm".to_string());
        }
        Plan { title: format!("Removing: {package}"), run: Run::Local(argv) }
    } else {
        Plan {
            title: format!("Removing: {package} ({})", request.host),
            run: Run::Ssh(format!("sudo pacman -{flags} {package}{confirm}")),
        }
    })
}

/// Reboot, after the configured delay (Ctrl+C in the terminal cancels).
/// Passwordless installs can reboot without sudo.
fn delayed_reboot(passwordless: bool, delay: u32) -> String {
    let reboot = if passwordless { "systemctl reboot" } else { "sudo reboot" };
    if delay == 0 {
        reboot.to_string()
    } else {
        format!("echo 'Rebooting in {delay}s (Ctrl+C to cancel)...' && sleep {delay} && {reboot}")
    }
}

/// Full-system update for a remote host.
///
/// yay covers repo and AUR packages in one pass, so it is preferred wherever
/// the host has it. Plain `pacman -Syu` skips foreign packages entirely, so on
/// a host without yay the AUR updates this app reports cannot be applied at
/// all. `aur_pending` is how many of them the last check found: when the
/// fallback runs with any of those outstanding it says so first, because
/// pacman's own "there is nothing to do" reads as "already up to date" (#29).
/// The yay check runs on the host, so no extra probe round-trip is needed.
fn remote_full_update_cmd(noconfirm: bool, aur_pending: usize) -> String {
    let flag = if noconfirm { " --noconfirm" } else { "" };
    let pacman = format!("sudo pacman -Syu{flag}");
    let without_yay = if aur_pending > 0 {
        // Repo packages still update — the warning qualifies the run rather
        // than replacing it, matching how remote_install_cmd handles a mixed
        // selection.
        format!(
            "echo 'yay is not installed on this host, so its {aur_pending} AUR update(s) \
             cannot be applied from here; updating repo packages only' >&2; {pacman}"
        )
    } else {
        pacman
    };
    format!("if command -v yay >/dev/null 2>&1; then yay -Syu{flag}; else {without_yay}; fi")
}

/// Install a chosen set of packages on a remote host.
///
/// `yay -S` accepts repo and AUR names together, so the preferred branch just
/// passes everything. The pacman fallback is given repo names only on purpose:
/// `pacman -S` aborts the whole transaction on a name missing from the sync
/// databases, so including an AUR name there would stop the repo packages from
/// installing too. When that costs the user something, the command says so
/// rather than quietly installing a subset.
fn remote_install_cmd(selected: &[String], repo_only: &[String], noconfirm: bool) -> String {
    let flag = if noconfirm { " --noconfirm" } else { "" };
    let with_yay = format!("yay -S {}{flag}", selected.join(" "));

    let without_yay = if repo_only.is_empty() {
        "echo 'yay is not installed on this host, and every selected package is from the AUR' >&2; exit 1"
            .to_string()
    } else if repo_only.len() == selected.len() {
        format!("sudo pacman -S {}{flag}", repo_only.join(" "))
    } else {
        format!(
            "echo 'yay is not installed on this host, skipping the selected AUR packages' >&2; \
             sudo pacman -S {}{flag}",
            repo_only.join(" ")
        )
    };

    format!("if command -v yay >/dev/null 2>&1; then {with_yay}; else {without_yay}; fi")
}

/// Open a terminal on the requested run. Returns once the terminal has started;
/// the host is checked again when the run ends.
///
/// An error means nothing was launched, and says why.
pub async fn launch(app: tauri::AppHandle, request: Request) -> Result<(), String> {
    let result = try_launch(app, request).await;
    if let Err(reason) = &result {
        log::error!("Nothing launched: {reason}");
    }
    result
}

async fn try_launch(app: tauri::AppHandle, request: Request) -> Result<(), String> {
    let config = app.state::<AppState>().config.read().await.clone();
    if config.terminal.is_empty() {
        return Err("No terminal emulator found. Choose one in Settings.".to_string());
    }
    let plan = {
        let fleet = app.state::<scan::Scanner>();
        let fleet = fleet.fleet();
        plan(&request, fleet.report(&request.host), &config)?
    };
    let ssh = SshTarget::new(&request.host, &config.tailscale_ssh_user, config.tailscale_timeout);

    let (cmd, job) = match plan.run {
        Run::Local(argv) => (argv, None),
        Run::Ssh(command) => {
            let mut argv = vec!["ssh".to_string()];
            argv.extend(ssh.args(Purpose::Terminal, &command));
            (argv, None)
        }
        Run::Job { command, restart } => {
            let job = RemoteJob::new(ssh, command, restart, config.restart_delay_seconds);
            (job.watcher_command(), Some(job))
        }
    };
    let argv = emulator::command_line(&config.terminal, &plan.title, config.hold_terminal, cmd);
    let mut terminal = Command::new(&argv[0])
        .args(&argv[1..])
        .spawn()
        .map_err(|e| format!("Could not open {}: {e}", config.terminal))?;

    tauri::async_runtime::spawn(async move {
        match job {
            // The job's end is what counts: closing its terminal only stops
            // watching it.
            Some(job) => job.wait(async move { drop(terminal.wait().await) }).await,
            None => drop(terminal.wait().await),
        }
        scan::run_finished(app, request.host, request.action.is_update()).await;
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checker::UpdateInfo;

    fn upd(package: &str, repository: &str) -> UpdateInfo {
        UpdateInfo {
            repository: repository.to_string(),
            requires_restart: package == "linux",
            ..UpdateInfo::new(package, "1.0-1", "1.1-1")
        }
    }

    fn pending() -> HostReport {
        HostReport {
            updates: vec![upd("linux", "core"), upd("yay-bin", "aur"), upd("jq", "extra")],
            ..Default::default()
        }
    }

    fn config() -> AppConfig {
        AppConfig { terminal: "kitty".to_string(), ..Default::default() }
    }

    fn request(host: &str, action: Action, restart: bool) -> Request {
        Request { host: host.to_string(), action, restart }
    }

    fn update(packages: &[&str]) -> Action {
        Action::Update { packages: packages.iter().map(|p| p.to_string()).collect() }
    }

    fn remove(package: &str, flags: &str) -> Action {
        Action::Remove { package: package.to_string(), flags: flags.to_string() }
    }

    fn run(host: &str, action: Action, restart: bool) -> Result<Run, String> {
        plan(&request(host, action, restart), Some(&pending()), &config()).map(|p| p.run)
    }

    fn argv(words: &[&str]) -> Run {
        Run::Local(words.iter().map(|w| w.to_string()).collect())
    }

    #[test]
    fn local_updates_run_yay_directly() {
        assert_eq!(run(LOCAL_KEY, Action::UpdateAll, false), Ok(argv(&["yay", "-Syu"])));
        assert_eq!(run(LOCAL_KEY, update(&["jq"]), false), Ok(argv(&["yay", "-S", "jq"])));
    }

    #[test]
    fn a_full_update_works_before_anything_was_checked() {
        // The tray's "Update System" is available from the start.
        let request = request(LOCAL_KEY, Action::UpdateAll, false);
        assert_eq!(plan(&request, None, &config()).unwrap().run, argv(&["yay", "-Syu"]));
    }

    #[test]
    fn a_restart_follows_the_packages_being_applied() {
        // Updating jq alone is no reason to reboot, even while a kernel update
        // is pending on the same host.
        assert_eq!(run(LOCAL_KEY, update(&["jq"]), true), Ok(argv(&["yay", "-S", "jq"])));
        assert_eq!(
            run(LOCAL_KEY, update(&["linux"]), true),
            Ok(argv(&["bash", "-c", "yay -S linux && sudo reboot"]))
        );
        let restarts = |action| match run("web", action, true) {
            Ok(Run::Job { restart, .. }) => restart,
            other => panic!("not a job: {other:?}"),
        };
        assert!(!restarts(update(&["jq"])));
        assert!(restarts(update(&["linux"])));
        assert!(restarts(Action::UpdateAll));
    }

    #[test]
    fn the_configured_reboot_delay_and_confirmation_apply() {
        let config = AppConfig {
            noconfirm: true,
            passwordless_updates: true,
            restart_delay_seconds: 30,
            ..config()
        };
        let plan = plan(&request(LOCAL_KEY, Action::UpdateAll, true), Some(&pending()), &config);
        let Run::Local(argv) = plan.unwrap().run else { panic!("not local") };
        assert!(argv[2].starts_with("yay -Syu --noconfirm && echo 'Rebooting in 30s"));
        assert!(argv[2].ends_with("sleep 30 && systemctl reboot"));
    }

    #[test]
    fn names_that_are_not_pending_never_reach_a_command() {
        for host in [LOCAL_KEY, "web"] {
            let run = run(host, update(&["jq", "$(reboot)", "ghost"]), false);
            let text = format!("{:?}", run.unwrap());
            assert!(text.contains("jq"));
            assert!(!text.contains("reboot") && !text.contains("ghost"), "{text}");
        }
    }

    #[test]
    fn a_selection_with_nothing_pending_is_refused_everywhere() {
        // It used to become a full upgrade on this machine.
        for host in [LOCAL_KEY, "web"] {
            assert!(run(host, update(&[]), false).is_err());
            assert!(run(host, update(&["ghost"]), false).is_err());
            assert!(plan(&request(host, update(&["jq"]), false), None, &config()).is_err());
        }
    }

    #[test]
    fn a_remote_selection_keeps_aur_names_out_of_the_fallback() {
        let Ok(Run::Job { command, .. }) = run("web", update(&["yay-bin", "jq"]), false) else {
            panic!("not a job")
        };
        let (with_yay, fallback) = command.split_once("else").unwrap();
        assert!(with_yay.contains("yay -S yay-bin jq"));
        assert!(fallback.contains("pacman -S jq") && !fallback.contains("yay-bin"));
    }

    #[test]
    fn removals_accept_only_package_names_and_known_options() {
        assert_eq!(run(LOCAL_KEY, remove("jq", "Rns"), false), Ok(argv(&["yay", "-Rns", "jq"])));
        assert_eq!(
            run("web", remove("jq", "R"), false),
            Ok(Run::Ssh("sudo pacman -R jq".to_string()))
        );
        for host in [LOCAL_KEY, "web"] {
            assert!(run(host, remove("jq; reboot", "R"), false).is_err());
            assert!(run(host, remove("--root=/mnt", "R"), false).is_err());
            assert!(run(host, remove("jq", "Rns --nodeps"), false).is_err());
        }
    }

    #[test]
    fn requests_arrive_from_the_window_as_json() {
        let request: Request = serde_json::from_str(
            r#"{"host":"web","action":{"kind":"update","packages":["jq"]},"restart":true}"#,
        )
        .unwrap();
        assert!(matches!(request.action, Action::Update { packages } if packages == ["jq"]));
    }

    #[test]
    fn full_update_prefers_yay_and_falls_back_to_pacman() {
        let cmd = remote_full_update_cmd(false, 0);
        assert!(cmd.contains("command -v yay"));
        assert!(cmd.contains("yay -Syu"));
        // pacman -Syu alone would never update the AUR packages this app now
        // reports for remote hosts, so yay must be the preferred branch.
        assert!(cmd.contains("sudo pacman -Syu"));
        assert!(!cmd.contains("--noconfirm"));
        assert_eq!(remote_full_update_cmd(true, 0).matches("--noconfirm").count(), 2);
    }

    #[test]
    fn full_update_without_aur_updates_stays_quiet() {
        // Nothing is being skipped, so a warning would be noise on every host
        // that simply has no AUR packages installed.
        let cmd = remote_full_update_cmd(false, 0);
        assert!(!cmd.contains("echo"));
    }

    #[test]
    fn helperless_full_update_names_the_aur_updates_it_cannot_apply() {
        // Without this, pacman prints "there is nothing to do" and the host
        // reads as up to date while its AUR updates sit there (#29).
        let cmd = remote_full_update_cmd(false, 3);
        let (with_yay, fallback) = cmd.split_once("else").expect("fallback branch");
        assert!(!with_yay.contains("echo"));
        assert!(fallback.contains("3 AUR update(s)"));
        assert!(fallback.contains(">&2"));
        // The repo half is still applied — the warning qualifies the run.
        assert!(fallback.contains("sudo pacman -Syu"));
    }

    #[test]
    fn helperless_warning_still_carries_noconfirm_once_per_branch() {
        let cmd = remote_full_update_cmd(true, 1);
        assert_eq!(cmd.matches("--noconfirm").count(), 2);
    }

    #[test]
    fn install_passes_everything_to_yay() {
        let selected = vec!["repo-pkg".to_string(), "aur-pkg".to_string()];
        let repo_only = vec!["repo-pkg".to_string()];
        let cmd = remote_install_cmd(&selected, &repo_only, false);
        assert!(cmd.contains("yay -S repo-pkg aur-pkg"));
    }

    #[test]
    fn pacman_fallback_never_receives_an_aur_name() {
        // `pacman -S` aborts the whole transaction on a name it can't resolve,
        // so an AUR name in the fallback would block the repo updates too.
        let selected = vec!["repo-pkg".to_string(), "aur-pkg".to_string()];
        let repo_only = vec!["repo-pkg".to_string()];
        let cmd = remote_install_cmd(&selected, &repo_only, false);
        let fallback = cmd.split("else").nth(1).expect("fallback branch");
        assert!(fallback.contains("sudo pacman -S repo-pkg"));
        assert!(!fallback.contains("aur-pkg"));
        assert!(fallback.contains("skipping the selected AUR packages"));
    }

    #[test]
    fn all_aur_selection_without_yay_fails_loudly() {
        // Nothing pacman can do here, and silently succeeding would leave the
        // user thinking the update ran.
        let selected = vec!["aur-pkg".to_string()];
        let cmd = remote_install_cmd(&selected, &[], false);
        let fallback = cmd.split("else").nth(1).expect("fallback branch");
        assert!(fallback.contains("exit 1"));
        assert!(!fallback.contains("pacman -S "));
    }

    #[test]
    fn repo_only_selection_has_no_warning_noise() {
        let selected = vec!["a".to_string(), "b".to_string()];
        let cmd = remote_install_cmd(&selected, &selected, true);
        assert!(cmd.contains("sudo pacman -S a b --noconfirm"));
        assert!(!cmd.contains("skipping"));
    }
}
