//! The host check: what is pending on a machine, whichever machine it is.

use crate::aur::{interpret_qm_output, AurLookup, QmOutcome};
use crate::ssh::{run_bounded, SshTarget};
use base64::Engine;
use serde::Serialize;
use std::collections::HashMap;
use std::time::Duration;
use tokio::process::Command;

/// Well-known kernel packages, used only as a conservative fallback when the
/// running kernel's owning package can't be determined (see
/// [`Facts::running_kernel_package`]). The real restart decision is an exact match
/// against the running kernel package, so non-standard kernels (linux-cachyos,
/// AUR kernels) are handled without needing to appear here.
static KERNEL_PACKAGES: &[&str] = &["linux", "linux-lts", "linux-zen", "linux-hardened"];

/// Packages that always require a system restart when updated. Includes the
/// nvidia driver variants (nvidia-open is the current Arch default) since a
/// driver update swaps the loaded kernel module.
static ALWAYS_RESTART_PACKAGES: &[&str] = &[
    "systemd",
    "glibc",
    "nvidia",
    "nvidia-lts",
    "nvidia-open",
    "nvidia-open-dkms",
    "nvidia-dkms",
];

/// Map a `uname -r` release string to its kernel package name. Only a fallback
/// for when the exact package can't be read from the modules `pkgbase` file.
fn kernel_package_for(release: &str) -> &'static str {
    if release.contains("-zen") {
        "linux-zen"
    } else if release.contains("-hardened") {
        "linux-hardened"
    } else if release.contains("-lts") {
        "linux-lts"
    } else {
        "linux"
    }
}

/// Whether updating `package` requires a restart. Updating the exact package
/// that owns the running kernel does; a different kernel flavor does not. When
/// the running kernel is unknown, any recognized kernel package is treated
/// conservatively as needing a restart.
fn package_requires_restart(package: &str, running_kernel_pkg: Option<&str>) -> bool {
    match running_kernel_pkg {
        Some(running) if package == running => return true,
        None if KERNEL_PACKAGES.contains(&package) => return true,
        _ => {}
    }
    ALWAYS_RESTART_PACKAGES.contains(&package)
}


/// The key of the machine this app runs on. Every other host's key is its
/// tailnet hostname.
pub const LOCAL_KEY: &str = "local";

/// How long checkupdates may take before it is stopped. It syncs databases from
/// a mirror, and a mirror that stops answering would otherwise hold the check
/// for minutes.
const CHECKUPDATES_LIMIT_SECS: u32 = 90;

/// Allowance for everything in the gather script besides checkupdates.
const GATHER_ALLOWANCE_SECS: u32 = 30;

const GATHER_SCRIPT: &str = include_str!("scripts/gather.sh");

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct UpdateInfo {
    pub package: String,
    pub old_version: String,
    pub new_version: String,
    pub description: String,
    pub repository: String,
    pub url: String,
    /// Applying this update calls for a reboot of its host.
    pub requires_restart: bool,
    /// Pending, but nothing here can apply it: an AUR package on a remote host
    /// without an AUR helper. Listed so the window can explain it, never
    /// counted as work.
    pub blocked: bool,
}

impl UpdateInfo {
    pub fn new(package: &str, old_version: &str, new_version: &str) -> Self {
        Self {
            package: package.to_string(),
            old_version: old_version.to_string(),
            new_version: new_version.to_string(),
            ..Default::default()
        }
    }

    /// Whether this update comes from the AUR rather than a sync repository.
    /// Plain pacman can neither install nor upgrade these, so every caller that
    /// builds a pacman-only command line has to ask.
    pub fn is_aur(&self) -> bool {
        self.repository == crate::aur::AUR_REPO
    }
}

/// What the last check learned about one host, this machine included.
#[derive(Debug, Clone, Default, Serialize)]
pub struct HostReport {
    /// [`LOCAL_KEY`] or the tailnet hostname.
    pub key: String,
    pub name: String,
    pub updates: Vec<UpdateInfo>,
    /// The running kernel's modules are gone, so a reboot is already due.
    pub reboot_needed: bool,
    /// Why the host could not be checked at all.
    pub error: Option<String>,
    /// Why the AUR half of the check failed, if it did. Repo updates are still
    /// reported alongside, so an AUR problem never reads as "up to date".
    pub aur_error: Option<String>,
}

impl HostReport {
    pub fn is_local(&self) -> bool {
        self.key == LOCAL_KEY
    }

    pub fn failed(host: &Host, error: String) -> Self {
        Self {
            key: host.key().to_string(),
            name: host.name().to_string(),
            error: Some(error),
            ..Default::default()
        }
    }

    pub fn blocked_count(&self) -> usize {
        self.updates.iter().filter(|u| u.blocked).count()
    }

    /// Updates that can actually be applied on this host. This is the number the
    /// tray badge and every count-of-work label use: an ARM box whose only
    /// pending updates need an AUR helper it can't install is not work anyone
    /// can act on, and counting it would keep the badge lit forever.
    pub fn actionable_count(&self) -> usize {
        self.updates.len() - self.blocked_count()
    }

    pub fn restart_packages(&self) -> Vec<&str> {
        self.updates
            .iter()
            .filter(|u| u.requires_restart)
            .map(|u| u.package.as_str())
            .collect()
    }

    pub fn needs_restart(&self) -> bool {
        self.updates.iter().any(|u| u.requires_restart)
    }
}

/// A host to check, and how to run something on it.
#[derive(Debug, Clone)]
pub enum Host {
    Local,
    Remote { hostname: String, ssh: SshTarget },
    /// Answers with a recorded report instead of running anything.
    #[cfg(test)]
    Recorded { key: &'static str, stdout: String, code: i32 },
}

impl Host {
    pub fn key(&self) -> &str {
        match self {
            Host::Local => LOCAL_KEY,
            Host::Remote { hostname, .. } => hostname,
            #[cfg(test)]
            Host::Recorded { key, .. } => key,
        }
    }

    pub fn name(&self) -> &str {
        match self.key() {
            LOCAL_KEY => "Local",
            key => key,
        }
    }

    async fn gather(&self) -> std::io::Result<std::process::Output> {
        match self {
            Host::Local => {
                let mut bash = Command::new("bash");
                bash.args(["-s", &CHECKUPDATES_LIMIT_SECS.to_string()]);
                run_bounded(bash, Some(GATHER_SCRIPT), gather_limit(0)).await
            }
            Host::Remote { ssh, .. } => {
                ssh.run(
                    &format!("bash -s {CHECKUPDATES_LIMIT_SECS}"),
                    Some(GATHER_SCRIPT),
                    gather_limit(ssh.connect_timeout),
                )
                .await
            }
            #[cfg(test)]
            Host::Recorded { stdout, code, .. } => {
                use std::os::unix::process::ExitStatusExt;
                Ok(std::process::Output {
                    status: std::process::ExitStatus::from_raw(code << 8),
                    stdout: stdout.clone().into_bytes(),
                    stderr: Vec::new(),
                })
            }
        }
    }
}

fn gather_limit(connect_timeout: u32) -> Duration {
    Duration::from_secs((connect_timeout + CHECKUPDATES_LIMIT_SECS + GATHER_ALLOWANCE_SECS).into())
}

/// Check one host for pending updates. The same procedure for this machine and
/// for remote ones: gather everything in one trip, then work it out here.
///
/// Never fails as such. A host that couldn't be checked reports why.
pub async fn check(host: &Host, aur: &AurLookup) -> HostReport {
    match try_check(host, aur).await {
        Ok(report) => report,
        Err(error) => HostReport::failed(host, error),
    }
}

async fn try_check(host: &Host, aur: &AurLookup) -> Result<HostReport, String> {
    let output = host.gather().await.map_err(|e| match e.kind() {
        std::io::ErrorKind::TimedOut => "Connection timed out".to_string(),
        _ => format!("Could not run the check: {e}"),
    })?;
    let facts = Facts::read(&output)?;

    let mut updates = facts.repo_updates()?;
    // The AUR half runs even when checkupdates found nothing: a host with no
    // repo updates would otherwise report "up to date" while sitting on AUR
    // updates. Its failure is recorded, not returned, so the repo updates above
    // still reach the user.
    let found = match facts.foreign_packages() {
        Ok(installed) => aur.updates_for(installed).await,
        Err(reason) => Err(reason),
    };
    let aur_error = match found {
        Ok(aur_updates) => {
            updates.extend(aur_updates);
            None
        }
        Err(reason) => {
            log::warn!("AUR check failed for {}: {reason}", host.key());
            Some(reason)
        }
    };

    facts.describe(&mut updates);

    // This machine runs its updates through yay, so nothing local is ever
    // blocked for want of a helper.
    let helper_missing = host.key() != LOCAL_KEY && facts.helper_missing();
    let running_kernel = facts.running_kernel_package();
    for update in &mut updates {
        update.blocked = helper_missing && update.is_aur();
        // An update that can't be applied can't be a reason to reboot.
        update.requires_restart = !update.blocked
            && package_requires_restart(&update.package, running_kernel.as_deref());
    }

    Ok(HostReport {
        key: host.key().to_string(),
        name: host.name().to_string(),
        updates,
        reboot_needed: facts.running_modules_missing(),
        error: None,
        aur_error,
    })
}

/// One command the gather script ran.
struct Fact {
    code: i32,
    stdout: String,
    stderr: String,
}

/// The gather script's report. See `scripts/gather.sh` for the format.
struct Facts(HashMap<String, Fact>);

impl Facts {
    fn read(output: &std::process::Output) -> Result<Self, String> {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut facts: HashMap<String, Fact> =
            stdout.lines().filter_map(Self::read_line).collect();
        if facts.remove("end").is_some() {
            return Ok(Self(facts));
        }

        // Cut short. ssh reports its own failures as 255, so a dropped
        // connection can be told from a host that couldn't run the script.
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        Err(match (output.status.code(), detail) {
            (Some(255), "") => "SSH connection failed".to_string(),
            (Some(255), detail) => format!("SSH connection failed: {detail}"),
            (_, "") => "The check stopped before it finished".to_string(),
            (_, detail) => format!("The check stopped before it finished: {detail}"),
        })
    }

    fn read_line(line: &str) -> Option<(String, Fact)> {
        let decode = |field: &str, prefix: &str| {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(field.strip_prefix(prefix)?)
                .ok()?;
            Some(String::from_utf8_lossy(&bytes).into_owned())
        };
        let mut fields = line.strip_prefix("@@yst ")?.split(' ');
        let name = fields.next()?.to_string();
        let fact = Fact {
            code: fields.next()?.parse().ok()?,
            stdout: decode(fields.next()?, "o:")?,
            stderr: decode(fields.next()?, "e:")?,
        };
        Some((name, fact))
    }

    fn succeeded(&self, name: &str) -> bool {
        self.0.get(name).is_some_and(|f| f.code == 0)
    }

    fn stdout(&self, name: &str) -> &str {
        self.0.get(name).map_or("", |f| f.stdout.as_str())
    }

    fn repo_updates(&self) -> Result<Vec<UpdateInfo>, String> {
        let fact = self.0.get("updates").ok_or("checkupdates did not run")?;
        match fact.code {
            0 => Ok(parse_update_output(&fact.stdout)),
            // checkupdates' "nothing to update".
            2 => Ok(Vec::new()),
            // `timeout` stopping it, politely or not.
            124 | 137 => Err(format!(
                "checkupdates gave no answer within {CHECKUPDATES_LIMIT_SECS} seconds"
            )),
            127 => Err("checkupdates is not installed (pacman-contrib)".to_string()),
            _ => Err(match fact.stderr.trim() {
                "" => "checkupdates failed".to_string(),
                detail => format!("checkupdates error: {detail}"),
            }),
        }
    }

    fn foreign_packages(&self) -> Result<Vec<(String, String)>, String> {
        let with_detail = |reason: String, stderr: &str| match stderr.trim() {
            "" => reason,
            detail => format!("{reason}: {detail}"),
        };
        let fact = self.0.get("foreign").ok_or("pacman -Qm did not run")?;
        match interpret_qm_output(Some(fact.code), &fact.stdout) {
            QmOutcome::Packages(packages) => Ok(packages),
            QmOutcome::Failed(reason) => Err(with_detail(reason, &fact.stderr)),
            // Pacman uses this status both for "no foreign packages" and for a
            // database it couldn't read, so confirm before believing it.
            QmOutcome::NoMatches if self.succeeded("database") => Ok(Vec::new()),
            QmOutcome::NoMatches => Err(with_detail(
                "pacman could not read the package database".to_string(),
                self.0.get("database").map_or("", |f| f.stderr.as_str()),
            )),
        }
    }

    /// Fill in what checkupdates leaves out.
    fn describe(&self, updates: &mut [UpdateInfo]) {
        let descriptions = parse_package_descriptions(self.stdout("descriptions"));
        let repositories = parse_si_repositories(self.stdout("repositories"));
        for update in updates {
            if let Some(description) = descriptions.get(&update.package) {
                update.description = description.clone();
            }
            // AUR rows carry their own repository and URL already, and are
            // absent from this map.
            if let Some((repo, arch)) = repositories.get(&update.package) {
                update.repository = repo.clone();
                update.url = package_url(repo, arch, &update.package);
            }
        }
    }

    /// The package that owns the running kernel. Arch writes its name into the
    /// kernel's modules directory, which is exact even for non-standard kernels
    /// (linux-cachyos, AUR kernels). Falls back to sniffing the release string
    /// when that file is gone, and to `None` when even that is unknown.
    fn running_kernel_package(&self) -> Option<String> {
        let exact = self.stdout("kernel").trim();
        if !exact.is_empty() {
            return Some(exact.to_string());
        }
        match self.stdout("release").trim() {
            "" => None,
            release => Some(kernel_package_for(release).to_string()),
        }
    }

    fn running_modules_missing(&self) -> bool {
        self.0.get("modules").is_some_and(|f| f.code != 0)
    }

    /// Whether the host answered that it has no yay. Asked the same way the
    /// update commands branch on it, so the window shows the answer the
    /// terminal will reach.
    fn helper_missing(&self) -> bool {
        self.0.get("helper").is_some_and(|f| f.code != 0)
    }
}

/// Pacman versions always carry a numeric component and a `-pkgrel` suffix;
/// requiring both keeps stray status/warning lines from parsing as updates
/// (fake package names would otherwise flow into shell commands downstream).
fn looks_like_version(s: &str) -> bool {
    s.contains('-') && s.chars().any(|c| c.is_ascii_digit())
}

/// Valid pacman/AUR package names use only `[A-Za-z0-9@._+-]` (per libalpm), so
/// any token with other characters isn't a real package. Rejecting it here is
/// what keeps shell metacharacters out of the `yay -S`/`pacman -S` command
/// strings built downstream (some of which run through `bash -c`/ssh shells).
/// Names never start with a hyphen either, so none can pass for an option.
pub fn looks_like_package_name(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('-')
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '@' | '.' | '_' | '+' | '-'))
}

/// Parse "package old_version -> new_version" lines into UpdateInfo list.
/// AUR packages go through the `aur` module instead. The arrow is located by search rather than by fixed
/// position so trailing annotations, such as pacman's "[ignored]", don't drop
/// the line.
fn parse_update_output(output: &str) -> Vec<UpdateInfo> {
    output
        .lines()
        .filter_map(|line| {
            let parts: Vec<&str> = line.split_whitespace().collect();
            let arrow = parts.iter().position(|&p| p == "->")?;
            if arrow < 2 || arrow + 1 >= parts.len() {
                return None;
            }
            let old_version = parts[arrow - 1];
            let new_version = parts[arrow + 1];
            if !looks_like_version(old_version) || !looks_like_version(new_version) {
                return None;
            }
            if !looks_like_package_name(parts[0]) {
                return None;
            }
            Some(UpdateInfo::new(parts[0], old_version, new_version))
        })
        .collect()
}

/// Parse `pacman -Qi`/`pacman -Si` output into a package -> description map.
fn parse_package_descriptions(stdout: &str) -> HashMap<String, String> {
    let mut descriptions = HashMap::new();
    let mut name = String::new();

    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix("Name") {
            if let Some(val) = rest.split_once(':') {
                name = val.1.trim().to_string();
            }
        } else if let Some(rest) = line.strip_prefix("Description") {
            if !name.is_empty() {
                if let Some(val) = rest.split_once(':') {
                    descriptions.insert(name.clone(), val.1.trim().to_string());
                }
            }
        }
    }
    descriptions
}

/// Parse `pacman -Si` output into a map of package -> (repository, architecture).
fn parse_si_repositories(stdout: &str) -> HashMap<String, (String, String)> {
    let mut repos = HashMap::new();
    let mut current_repo = String::new();
    let mut current_name = String::new();

    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix("Repository") {
            if let Some(val) = rest.split_once(':') {
                current_repo = val.1.trim().to_string();
            }
        } else if let Some(rest) = line.strip_prefix("Name") {
            if let Some(val) = rest.split_once(':') {
                current_name = val.1.trim().to_string();
            }
        } else if let Some(rest) = line.strip_prefix("Architecture") {
            if !current_name.is_empty() {
                if let Some(val) = rest.split_once(':') {
                    let arch = val.1.trim().to_string();
                    repos.insert(current_name.clone(), (current_repo.clone(), arch));
                    current_name.clear();
                }
            }
        }
    }
    repos
}

/// Repos hosted on archlinux.org — only these get a package page URL. Packages
/// from custom/self-hosted repos (e.g. a personal pacman repo) have no
/// archlinux.org page, so linking there would 404. Must stay in sync with
/// OFFICIAL_REPOS in src/lib/repo.ts, which orders the repo groups in the UI.
static OFFICIAL_REPOS: &[&str] = &[
    "core",
    "extra",
    "multilib",
    "core-testing",
    "extra-testing",
    "multilib-testing",
    "core-staging",
    "extra-staging",
    "multilib-staging",
    "kde-unstable",
    "gnome-unstable",
];

/// Build the archlinux.org package page URL for an official repo package, or
/// an empty string for custom-repo packages (the UI hides the link).
fn package_url(repo: &str, arch: &str, package: &str) -> String {
    if !OFFICIAL_REPOS.contains(&repo) {
        return String::new();
    }
    format!("https://archlinux.org/packages/{repo}/{arch}/{package}/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_checkupdates_output() {
        let out = "linux 6.9.1-1 -> 6.9.2-1\nsystemd 255.6-1 -> 255.7-1\n";
        let updates = parse_update_output(out);
        assert_eq!(updates.len(), 2);
        assert_eq!(updates[0].package, "linux");
        assert_eq!(updates[0].old_version, "6.9.1-1");
        assert_eq!(updates[0].new_version, "6.9.2-1");
    }

    #[test]
    fn parses_lines_with_trailing_annotations() {
        let out = "oh-my-posh-bin 29.17.0-1 -> 29.20.0-1 [20h11m]\n\
                   visual-studio-code-bin 1.125.0-1 -> 1.127.0-1 [2d5h]\n";
        let updates = parse_update_output(out);
        assert_eq!(updates.len(), 2);
        assert_eq!(updates[0].package, "oh-my-posh-bin");
        assert_eq!(updates[0].old_version, "29.17.0-1");
        assert_eq!(updates[0].new_version, "29.20.0-1");
        assert_eq!(updates[1].new_version, "1.127.0-1");
    }

    #[test]
    fn parses_package_descriptions() {
        let out = "Name            : linux\n\
                   Version         : 7.0.13.arch1-1\n\
                   Description     : The Linux kernel and modules\n\
                   Architecture    : x86_64\n\n\
                   Name            : systemd\n\
                   Version         : 261-1\n\
                   Description     : System and service manager\n";
        let descriptions = parse_package_descriptions(out);
        assert_eq!(descriptions.len(), 2);
        assert_eq!(descriptions["linux"], "The Linux kernel and modules");
        assert_eq!(descriptions["systemd"], "System and service manager");
    }

    #[test]
    fn ignores_malformed_lines() {
        let out = "\nsome random noise\npkg 1.0-1 ->\n:: querying AUR...\n";
        assert!(parse_update_output(out).is_empty());
    }

    #[test]
    fn tolerates_multiple_trailing_annotations() {
        let out = "pkg 1.0-1 -> 1.1-1 [ignored] [20h11m]\n";
        let updates = parse_update_output(out);
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].old_version, "1.0-1");
        assert_eq!(updates[0].new_version, "1.1-1");
    }

    #[test]
    fn rejects_noise_lines_without_version_shapes() {
        // ≥5-token noise shaped "word word -> word junk" must not become an
        // update — fake package names would reach shell commands downstream.
        let out = "warning: database -> outdated (run pacman -Sy)\nfoo bar -> baz qux\n";
        assert!(parse_update_output(out).is_empty());
    }

    #[test]
    fn rejects_package_names_with_shell_metacharacters() {
        // A name carrying shell metacharacters must never become an update —
        // it would otherwise flow unquoted into `yay -S`/`pacman -S` shells.
        let out = "openssl;reboot 1.0-1 -> 1.1-1\n$(id) 1.0-1 -> 1.1-1\na`b` 1.0-1 -> 1.1-1\n";
        assert!(parse_update_output(out).is_empty());
    }

    #[test]
    fn restart_matches_running_kernel_exactly() {
        // The exact running-kernel package (even a non-standard one) needs a
        // restart; a different flavor that isn't running does not.
        assert!(package_requires_restart("linux-cachyos", Some("linux-cachyos")));
        assert!(!package_requires_restart("linux", Some("linux-cachyos")));
        assert!(!package_requires_restart("linux-lts", Some("linux")));
        assert!(package_requires_restart("linux", Some("linux")));
    }

    #[test]
    fn restart_flags_always_and_unknown_kernel() {
        // nvidia-open (current Arch default) and other always-restart packages.
        assert!(package_requires_restart("nvidia-open", Some("linux")));
        assert!(package_requires_restart("systemd", Some("linux")));
        // Running kernel unknown → any recognized kernel package is conservative.
        assert!(package_requires_restart("linux-zen", None));
        assert!(!package_requires_restart("firefox", None));
    }

    #[test]
    fn package_url_only_for_official_repos() {
        assert_eq!(
            package_url("extra", "x86_64", "firefox"),
            "https://archlinux.org/packages/extra/x86_64/firefox/"
        );
        // Staging/testing/unstable variants are hosted on archlinux.org too.
        assert!(!package_url("core-staging", "x86_64", "glibc").is_empty());
        assert!(!package_url("kde-unstable", "x86_64", "plasma-desktop").is_empty());
        // Custom repos (e.g. a personal pacman repo) have no archlinux.org
        // page — the URL must stay empty so the UI hides the link.
        assert_eq!(package_url("paw", "x86_64", "some-tool"), "");
    }

    #[test]
    fn official_repos_matches_frontend_list() {
        // OFFICIAL_REPOS is duplicated across the Rust/TS boundary (URL gating
        // here, UI group ordering in src/lib/repo.ts). Parse the TS source and
        // compare so the two copies can't silently drift.
        let ts_path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../src/lib/repo.ts");
        let ts = std::fs::read_to_string(&ts_path).expect("read src/lib/repo.ts");
        let block = ts
            .split("OFFICIAL_REPOS = [")
            .nth(1)
            .and_then(|rest| rest.split(']').next())
            .expect("OFFICIAL_REPOS array literal in repo.ts");
        // String literals are every odd-indexed piece when splitting on quotes.
        let ts_repos: Vec<&str> = block.split('"').skip(1).step_by(2).collect();
        assert_eq!(ts_repos, OFFICIAL_REPOS);
    }

    /// A gather report, with the facts of a healthy idle host unless overridden.
    fn recorded(key: &'static str, overrides: &[(&str, i32, &str, &str)]) -> Host {
        let mut facts = vec![
            ("updates", 2, "", ""),
            ("foreign", 1, "", ""),
            ("database", 0, "", ""),
            ("release", 0, "7.0.13-arch1-1\n", ""),
            ("kernel", 0, "linux\n", ""),
            ("modules", 0, "", ""),
            ("helper", 0, "/usr/bin/yay\n", ""),
            ("end", 0, "", ""),
        ];
        for o in overrides {
            facts.retain(|f| f.0 != o.0);
            facts.push(*o);
        }
        let encode = |s: &str| base64::engine::general_purpose::STANDARD.encode(s);
        let stdout = facts
            .iter()
            .map(|(name, code, out, err)| {
                format!("@@yst {name} {code} o:{} e:{}\n", encode(out), encode(err))
            })
            .collect();
        Host::Recorded { key, stdout, code: 0 }
    }

    fn run(host: &Host, aur: &AurLookup) -> HostReport {
        tauri::async_runtime::block_on(check(host, aur))
    }

    fn no_aur() -> AurLookup {
        AurLookup::answering(&[], None)
    }

    #[test]
    fn an_idle_host_is_up_to_date() {
        let report = run(&recorded("box", &[]), &no_aur());
        assert!(report.updates.is_empty());
        assert!(report.error.is_none() && report.aur_error.is_none());
        assert!(!report.reboot_needed);
    }

    #[test]
    fn repo_and_aur_updates_arrive_described_in_one_report() {
        let host = recorded(
            "box",
            &[
                ("updates", 0, "jq 1.0-1 -> 1.1-1\n", ""),
                ("foreign", 0, "yay-bin 12.0-1\n", ""),
                ("descriptions", 0, "Name : jq\nDescription : JSON tool\nName : yay-bin\nDescription : AUR helper\n", ""),
                ("repositories", 0, "Repository : extra\nName : jq\nArchitecture : x86_64\n", ""),
            ],
        );
        let aur = AurLookup::answering(&[("yay-bin", Some("13.0-1"))], None);
        let report = run(&host, &aur);
        assert_eq!(report.updates.len(), 2);
        assert_eq!(report.updates[0].repository, "extra");
        assert_eq!(report.updates[0].description, "JSON tool");
        assert_eq!(report.updates[1].repository, "aur");
        assert_eq!(report.updates[1].description, "AUR helper");
        assert_eq!(report.actionable_count(), 2);
    }

    #[test]
    fn a_stalled_checkupdates_is_an_error_not_an_empty_list() {
        let report = run(&recorded(LOCAL_KEY, &[("updates", 124, "", "")]), &no_aur());
        assert!(report.error.unwrap().contains("no answer within"));
    }

    #[test]
    fn checkupdates_failures_carry_their_reason() {
        let host = recorded("box", &[("updates", 1, "", "==> ERROR: Cannot fetch updates\n")]);
        let error = run(&host, &no_aur()).error.unwrap();
        assert_eq!(error, "checkupdates error: ==> ERROR: Cannot fetch updates");
        let host = recorded("box", &[("updates", 127, "", "")]);
        assert!(run(&host, &no_aur()).error.unwrap().contains("not installed"));
    }

    #[test]
    fn a_report_cut_short_is_a_failed_check() {
        // Whatever did arrive must not pass for the whole answer.
        let Host::Recorded { stdout, .. } = recorded("box", &[]) else { unreachable!() };
        let cut = stdout.lines().filter(|l| !l.contains("@@yst end")).collect::<Vec<_>>().join("\n");
        let host = Host::Recorded { key: "box", stdout: cut, code: 255 };
        assert_eq!(run(&host, &no_aur()).error.unwrap(), "SSH connection failed");
    }

    #[test]
    fn shell_profile_noise_is_ignored() {
        let Host::Recorded { stdout, .. } = recorded("box", &[]) else { unreachable!() };
        let host = Host::Recorded { key: "box", stdout: format!("Welcome!\n{stdout}"), code: 0 };
        assert!(run(&host, &no_aur()).error.is_none());
    }

    #[test]
    fn an_aur_failure_keeps_the_repo_updates() {
        let host = recorded(
            "box",
            &[("updates", 0, "jq 1.0-1 -> 1.1-1\n", ""), ("foreign", 0, "yay-bin 12.0-1\n", "")],
        );
        let report = run(&host, &AurLookup::answering(&[], Some("AUR returned HTTP 503")));
        assert_eq!(report.updates.len(), 1);
        assert!(report.error.is_none());
        assert_eq!(report.aur_error.unwrap(), "AUR returned HTTP 503");
    }

    #[test]
    fn an_unreadable_database_is_not_an_empty_package_list() {
        let host = recorded("box", &[("database", 1, "", "error: failed to open\n")]);
        let error = run(&host, &no_aur()).aur_error.unwrap();
        assert!(error.contains("could not read the package database: error: failed to open"));
    }

    #[test]
    fn aur_updates_are_blocked_on_a_remote_host_without_a_helper() {
        let facts: &[(&str, i32, &str, &str)] = &[
            ("updates", 0, "jq 1.0-1 -> 1.1-1\n", ""),
            ("foreign", 0, "linux-custom 1.0-1\n", ""),
            ("kernel", 0, "linux-custom\n", ""),
            ("helper", 1, "", ""),
        ];
        let aur = AurLookup::answering(&[("linux-custom", Some("2.0-1"))], None);

        let report = run(&recorded("alarm-box", facts), &aur);
        // Still listed, so the window can explain it, but not counted as work,
        // and an upgrade that can't run is no reason to reboot the box.
        assert_eq!(report.updates.len(), 2);
        assert_eq!((report.actionable_count(), report.blocked_count()), (1, 1));
        assert!(!report.needs_restart());

        // This machine updates through yay, whatever the probe says.
        let report = run(&recorded(LOCAL_KEY, facts), &aur);
        assert_eq!(report.blocked_count(), 0);
        assert_eq!(report.restart_packages(), vec!["linux-custom"]);
    }

    #[test]
    fn missing_kernel_modules_mean_a_reboot_is_due() {
        let host = recorded(LOCAL_KEY, &[("modules", 1, "", ""), ("kernel", 1, "", "")]);
        assert!(run(&host, &no_aur()).reboot_needed);
    }

    /// Runs the real script against fake pacman tools, over a fake ssh.
    #[cfg(unix)]
    #[test]
    fn the_gather_script_reports_a_host_in_one_connection() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("yst-gather-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let tool = |name: &str, body: &str| {
            let path = root.join(name);
            std::fs::write(&path, format!("#!/usr/bin/env bash\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
            path
        };
        tool("checkupdates", "echo 'jq 1.0-1 -> 1.1-1'; echo '$(reboot) 1.0-1 -> 1.1-1'");
        // Reading stdin here would swallow the rest of the script.
        tool(
            "pacman",
            r#"cat > /dev/null
case "$1" in
    -Qm) echo 'yay-bin 12.0-1' ;;
    -Qq) echo jq ;;
    -Qi) for p in "${@:3}"; do printf 'Name            : %s\nDescription     : about %s\n' "$p" "$p"; done ;;
    -Si) for p in "${@:3}"; do printf 'Repository      : extra\nName            : %s\nArchitecture    : x86_64\n' "$p"; done ;;
esac"#,
        );
        let ssh = tool(
            "ssh",
            &format!(
                "echo x >> '{0}/connections'\nexport PATH='{0}':\"$PATH\"\nbash -c \"${{!#}}\"",
                root.display()
            ),
        );

        let mut target = SshTarget::new("box", "", 5);
        target.program = ssh.into();
        let host = Host::Remote { hostname: "box".to_string(), ssh: target };
        let aur = AurLookup::answering(&[("yay-bin", Some("13.0-1"))], None);
        let report = run(&host, &aur);
        let connections = std::fs::read_to_string(root.join("connections")).unwrap();
        let _ = std::fs::remove_dir_all(&root);

        assert_eq!(report.error, None);
        assert_eq!(report.aur_error, None);
        let found: Vec<_> = report
            .updates
            .iter()
            .map(|u| (u.package.as_str(), u.repository.as_str(), u.description.as_str()))
            .collect();
        assert_eq!(
            found,
            vec![("jq", "extra", "about jq"), ("yay-bin", "aur", "about yay-bin")]
        );
        assert_eq!(connections.lines().count(), 1);
    }
}
