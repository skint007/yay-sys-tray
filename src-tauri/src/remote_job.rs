//! A remote job: one update on a remote host that survives losing the
//! connection that started it.
//!
//! The update runs in tmux on the host, which records its state on disk. Two
//! parties follow it from here. The *watcher* is a second copy of this
//! executable inside the user's terminal: it starts or reattaches to the job
//! and may be closed at any time. The *wait* belongs to the tray process and
//! only observes, so the app learns when the job really ends.
//!
//! The scripts in `scripts/` are the far side of this protocol. The exit codes
//! and the marker they share with this file are defined here and handed over
//! with every command.

use crate::ssh::{Purpose, SshTarget};
use base64::Engine;
use std::future::Future;
use std::time::{Duration, Instant};

const CONTROLLER: &str = include_str!("scripts/remote_job_controller.sh");
const RUNNER: &str = include_str!("scripts/remote_job_runner.sh");

/// Another update already runs on the host.
const BUSY: i32 = 73;
/// The user stopped watching; the job goes on.
const DETACHED: i32 = 74;
/// The job is alive but this attachment to it ended.
const RETRY: i32 = 75;
/// Observed before the watcher got to start the job.
const NOT_STARTED: i32 = 76;
const NO_TMUX: i32 = 127;
/// ssh's own failures.
const CONNECTION_LOST: i32 = 255;
/// Printed once a status call has found the job.
const OBSERVED: &str = "yay-sys-tray-job-observed";

/// How often to look for a job that nobody has seen, once the terminal that was
/// to start it is gone.
const POST_TERMINAL_PROBES: u8 = 12;
/// How long a host may stay unreachable before the job is given up on. Long
/// enough for a slow reboot with a firmware update in it.
const UNREACHABLE_LIMIT: Duration = Duration::from_secs(30 * 60);
const MAX_RETRY_DELAY: u64 = 15;

const WATCH_FLAG: &str = "--remote-update-watch";

#[derive(Clone, Copy)]
enum Mode {
    /// Start the job if needed, then attach to it.
    Attach,
    /// Observe only. Must never start a job, which could then wait for input
    /// with no terminal attached.
    Status,
}

#[derive(Debug, Clone)]
pub struct RemoteJob {
    /// Makes starting idempotent: if SSH dies after the job was created,
    /// repeating the same command attaches to it instead of updating twice.
    id: String,
    ssh: SshTarget,
    update_command: String,
    restart: bool,
    restart_delay: u32,
}

impl RemoteJob {
    pub fn new(ssh: SshTarget, update_command: String, restart: bool, restart_delay: u32) -> Self {
        Self {
            id: new_id(),
            ssh,
            update_command,
            restart,
            restart_delay,
        }
    }

    /// The command that runs this job's watcher, for a terminal to execute.
    pub fn watcher_command(&self) -> Vec<String> {
        let executable = std::env::current_exe()
            .unwrap_or_else(|_| std::path::PathBuf::from("yay-sys-tray"))
            .to_string_lossy()
            .into_owned();
        let mut argv = vec![executable, WATCH_FLAG.to_string()];
        argv.extend(self.to_args());
        argv
    }

    fn to_args(&self) -> [String; 6] {
        [
            self.ssh.address.clone(),
            self.id.clone(),
            self.update_command.clone(),
            u8::from(self.restart).to_string(),
            self.restart_delay.to_string(),
            self.ssh.connect_timeout.to_string(),
        ]
    }

    fn from_args(args: &[String]) -> Result<Self, String> {
        let [address, id, update_command, restart, restart_delay, connect_timeout] = args else {
            return Err(format!("expected 6 arguments, got {}", args.len()));
        };
        let number = |what: &str, value: &str| {
            value.parse().map_err(|_| format!("bad {what}: {value}"))
        };
        Ok(Self {
            id: id.clone(),
            ssh: SshTarget::from_address(
                address.clone(),
                number("connect timeout", connect_timeout)?,
            ),
            update_command: update_command.clone(),
            restart: match restart.as_str() {
                "0" => false,
                "1" => true,
                other => return Err(format!("bad restart choice: {other}")),
            },
            restart_delay: number("restart delay", restart_delay)?,
        })
    }

    fn command(&self, mode: Mode) -> String {
        let controller = encode(&format!(
            "JOB_BUSY={BUSY} JOB_DETACHED={DETACHED} JOB_RETRY={RETRY}\n\
             JOB_NOT_STARTED={NOT_STARTED} JOB_NO_TMUX={NO_TMUX} JOB_OBSERVED={OBSERVED}\n\
             {CONTROLLER}"
        ));
        let runner = encode(RUNNER);
        let update = encode(&self.update_command);
        let (id, restart, delay) = (&self.id, u8::from(self.restart), self.restart_delay);
        let mode = match mode {
            Mode::Attach => "attach",
            Mode::Status => "status",
        };

        // Every interpolated value is base64, numeric, or generated locally from
        // digits. Single quotes therefore protect the remote login shell without
        // a second escaping scheme for the update command itself.
        format!(
            "bash -c \"$(printf %s '{controller}' | base64 -d)\" yay-sys-tray \
             '{id}' '{update}' '{runner}' '{restart}' '{delay}' '{mode}'"
        )
    }

    /// Start or reattach to the job from the user's terminal, reconnecting until
    /// it ends or they stop watching.
    fn watch(&self) -> i32 {
        let args = self.ssh.args(Purpose::AttachedJob, &self.command(Mode::Attach));
        let mut retry_delay = 1;

        loop {
            let status = std::process::Command::new(&self.ssh.program).args(&args).status();
            match status.ok().and_then(|s| s.code()).unwrap_or(CONNECTION_LOST) {
                0 => return 0,
                DETACHED => {
                    eprintln!("Stopped watching. The remote update is still running.");
                    return 0;
                }
                RETRY => {
                    retry_delay = 1;
                    eprintln!("Remote update still running. Reattaching in 1s...");
                    std::thread::sleep(Duration::from_secs(1));
                }
                CONNECTION_LOST => {
                    eprintln!(
                        "SSH connection lost. Reconnecting to the same update in {retry_delay}s..."
                    );
                    std::thread::sleep(Duration::from_secs(retry_delay));
                    retry_delay = (retry_delay * 2).min(MAX_RETRY_DELAY);
                }
                code => return code,
            }
        }
    }

    /// Wait until the job has ended, or can no longer be followed.
    ///
    /// Belongs to the tray process, so closing the visible terminal does not
    /// report the update as finished before the transaction ends. `terminal`
    /// completes when that terminal is gone.
    pub async fn wait(&self, terminal: impl Future<Output = ()> + Send + 'static) {
        let terminal = tauri::async_runtime::spawn(terminal);
        let args = self.ssh.args(Purpose::Background, &self.command(Mode::Status));
        let mut patience = Patience::default();
        let mut retry_delay = 1;

        loop {
            // No wall-clock limit: a status call stays connected for as long as
            // the job runs, and the keepalive ends it if the host goes away.
            let output = tokio::process::Command::new(&self.ssh.program)
                .args(&args)
                .kill_on_drop(true)
                .output()
                .await;
            let (code, observed) = output.map_or((CONNECTION_LOST, false), |output| {
                (
                    output.status.code().unwrap_or(CONNECTION_LOST),
                    String::from_utf8_lossy(&output.stdout).contains(OBSERVED),
                )
            });
            patience.observed |= observed || code == RETRY;

            let terminal_open = !terminal.inner().is_finished();
            let delay = match code {
                RETRY => {
                    retry_delay = 1;
                    patience.reached();
                    1
                }
                NOT_STARTED => {
                    patience.reached();
                    if !patience.worth_another_probe(terminal_open) {
                        return;
                    }
                    1
                }
                CONNECTION_LOST => {
                    if observed {
                        // This call did reach the host before it was cut off.
                        patience.reached();
                    }
                    if !patience.worth_reconnecting(terminal_open, Instant::now()) {
                        log::warn!("Gave up following the update on {}", self.ssh.address);
                        return;
                    }
                    let delay = retry_delay;
                    retry_delay = (retry_delay * 2).min(MAX_RETRY_DELAY);
                    delay
                }
                // Finished either way, refused as BUSY, or impossible here.
                _ => return,
            };
            tokio::time::sleep(Duration::from_secs(delay)).await;
        }
    }
}

/// When to stop following a job that has gone quiet.
#[derive(Default)]
struct Patience {
    observed: bool,
    probes: u8,
    unreachable_since: Option<Instant>,
}

impl Patience {
    fn reached(&mut self) {
        self.unreachable_since = None;
    }

    /// A job nobody has seen gets a bounded number of looks once the terminal
    /// that was to start it is gone.
    fn worth_another_probe(&mut self, terminal_open: bool) -> bool {
        if self.observed || terminal_open {
            self.probes = 0;
            return true;
        }
        self.probes += 1;
        self.probes <= POST_TERMINAL_PROBES
    }

    /// A job that was seen is worth waiting out a reboot for, but a host that
    /// never comes back would otherwise be retried until the app exits. While
    /// the terminal is open its watcher is still trying, so this keeps up.
    fn worth_reconnecting(&mut self, terminal_open: bool, now: Instant) -> bool {
        let since = *self.unreachable_since.get_or_insert(now);
        self.worth_another_probe(terminal_open)
            && (terminal_open || now - since < UNREACHABLE_LIMIT)
    }
}

/// Entry point for the copy of this executable running inside the user's
/// terminal. `None` when this process isn't one.
pub fn run_watcher_from_args() -> Option<i32> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (flag, rest) = args.split_first()?;
    if flag != WATCH_FLAG {
        return None;
    }
    Some(match RemoteJob::from_args(rest) {
        Ok(job) => job.watch(),
        Err(reason) => {
            eprintln!("Cannot watch the remote update: {reason}.");
            2
        }
    })
}

fn new_id() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("{}-{now}", std::process::id())
}

fn encode(value: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(update_command: &str) -> RemoteJob {
        RemoteJob::new(SshTarget::new("test-host", "", 1), update_command.to_string(), false, 0)
    }

    #[test]
    fn a_watcher_receives_the_job_it_was_given() {
        let sent = RemoteJob {
            ssh: SshTarget::new("box", "me", 7),
            restart: true,
            restart_delay: 30,
            ..job("echo 'a b'; exit 3")
        };
        let command = sent.watcher_command();
        assert_eq!(command[1], WATCH_FLAG);
        let received = RemoteJob::from_args(&command[2..]).unwrap();
        assert_eq!(received.to_args(), sent.to_args());
        assert_eq!(received.ssh.address, "me@box");
    }

    #[test]
    fn a_garbled_watcher_command_is_refused_rather_than_guessed_at() {
        let good = job("true").to_args().to_vec();
        assert!(RemoteJob::from_args(&good[..5]).is_err());
        for (index, bad) in [(3, "yes"), (4, "soon"), (5, "")] {
            let mut args = good.clone();
            args[index] = bad.to_string();
            assert!(RemoteJob::from_args(&args).is_err());
        }
    }

    #[test]
    fn an_unseen_job_gets_a_bounded_number_of_probes() {
        let mut patience = Patience::default();
        for _ in 0..POST_TERMINAL_PROBES {
            assert!(patience.worth_another_probe(false));
        }
        assert!(!patience.worth_another_probe(false));

        // An open terminal, or having seen the job, resets the count.
        assert!(patience.worth_another_probe(true));
        assert_eq!(patience.probes, 0);
        patience.observed = true;
        assert!(patience.worth_another_probe(false));
    }

    #[test]
    fn a_host_that_never_returns_is_given_up_on() {
        let start = Instant::now();
        let mut patience = Patience { observed: true, ..Default::default() };
        assert!(patience.worth_reconnecting(false, start));
        assert!(patience.worth_reconnecting(false, start + UNREACHABLE_LIMIT / 2));
        assert!(!patience.worth_reconnecting(false, start + UNREACHABLE_LIMIT));
        // Not while the user still has its terminal open.
        assert!(patience.worth_reconnecting(true, start + UNREACHABLE_LIMIT * 2));

        // Coming back in between starts the clock again.
        patience.reached();
        assert!(patience.worth_reconnecting(false, start + UNREACHABLE_LIMIT * 3));
    }

    #[cfg(unix)]
    #[test]
    fn waiting_ends_with_the_job_despite_a_dropped_connection() {
        let fixture = RemoteJobFixture::new();
        assert!(fixture.controller("100-70", "exit 0").status.success());
        let job = RemoteJob {
            id: "100-70".to_string(),
            ssh: fixture.fake_ssh(1),
            ..job("exit 0")
        };

        // The terminal stays open throughout: it is the job's end that counts.
        let finished = tauri::async_runtime::block_on(async {
            tokio::time::timeout(
                Duration::from_secs(20),
                job.wait(std::future::pending()),
            )
            .await
        });

        assert!(finished.is_ok());
        assert_eq!(
            std::fs::read_to_string(fixture.root.join("ssh-attempt")).unwrap(),
            "2\n"
        );
    }

    #[cfg(unix)]
    struct RemoteJobFixture {
        root: std::path::PathBuf,
        fake_bin: std::path::PathBuf,
    }

    #[cfg(unix)]
    impl RemoteJobFixture {
        fn new() -> Self {
            use std::os::unix::fs::PermissionsExt;

            let root = std::env::temp_dir().join(format!(
                "yay-sys-tray-remote-job-{}-{}",
                std::process::id(),
                new_id()
            ));
            let fake_bin = root.join("bin");
            std::fs::create_dir_all(&fake_bin).unwrap();

            let tmux = fake_bin.join("tmux");
            std::fs::write(
                &tmux,
                r#"#!/usr/bin/env bash
session="$XDG_STATE_HOME/fake-tmux-session"
printf '%s\n' "$*" >> "$XDG_STATE_HOME/tmux-calls"
case "$1" in
    has-session) test -f "$session" ;;
    new-session)
        touch "$session"
        TMUX_PANE=%0 "$5"
        rm -f "$session"
        exit 0
        ;;
    attach-session) exit 0 ;;
    set-window-option) exit 0 ;;
    *) exit 2 ;;
esac
"#,
            )
            .unwrap();
            std::fs::set_permissions(&tmux, std::fs::Permissions::from_mode(0o700)).unwrap();

            Self { root, fake_bin }
        }

        fn controller(&self, job_id: &str, update_command: &str) -> std::process::Output {
            self.controller_mode(job_id, update_command, Mode::Attach)
        }

        fn controller_mode(
            &self,
            job_id: &str,
            update_command: &str,
            mode: Mode,
        ) -> std::process::Output {
            let path = format!(
                "{}:{}",
                self.fake_bin.display(),
                std::env::var("PATH").unwrap_or_default()
            );
            std::process::Command::new("bash")
                .arg("-c")
                .arg(
                    RemoteJob {
                        id: job_id.to_string(),
                        ..job(update_command)
                    }
                    .command(mode),
                )
                .env("XDG_STATE_HOME", &self.root)
                .env("PATH", path)
                .output()
                .unwrap()
        }

        /// An ssh that runs its command here, dropping the connection after
        /// each of the first `drops` calls.
        fn fake_ssh(&self, drops: u32) -> SshTarget {
            use std::os::unix::fs::PermissionsExt;

            let ssh = self.fake_bin.join("ssh");
            let script = r#"#!/usr/bin/env bash
export XDG_STATE_HOME='__STATE_HOME__'
export PATH='__FAKE_BIN__':"$PATH"
attempt="$XDG_STATE_HOME/ssh-attempt"
count=0
test -f "$attempt" && read -r count < "$attempt"
count=$((count + 1))
printf '%s\n' "$count" > "$attempt"
remote_command=${!#}
bash -c "$remote_command"
rc=$?
test "$count" -gt __DROPS__ || exit 255
exit "$rc"
"#
            .replace("__STATE_HOME__", &self.root.to_string_lossy())
            .replace("__FAKE_BIN__", &self.fake_bin.to_string_lossy())
            .replace("__DROPS__", &drops.to_string());
            std::fs::write(&ssh, script).unwrap();
            std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o700)).unwrap();

            let mut target = SshTarget::new("test-host", "", 1);
            target.program = ssh.into();
            target
        }

        fn state_dir(&self) -> std::path::PathBuf {
            self.root.join("yay-sys-tray/remote-update")
        }
    }

    #[cfg(unix)]
    impl Drop for RemoteJobFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[cfg(unix)]
    #[test]
    fn reconnecting_to_a_completed_request_does_not_run_it_twice() {
        let fixture = RemoteJobFixture::new();
        let count = fixture.root.join("count");
        let update = format!("printf x >> '{}'", count.display());

        assert!(fixture.controller("100-10", &update).status.success());
        assert!(fixture.controller("100-10", &update).status.success());

        assert_eq!(std::fs::read_to_string(count).unwrap(), "x");
        assert_eq!(
            std::fs::read_to_string(fixture.state_dir().join("state")).unwrap(),
            "done 0\n"
        );
        assert!(
            std::fs::read_to_string(fixture.root.join("tmux-calls"))
                .unwrap()
                .contains("set-window-option -t %0 remain-on-exit off")
        );
    }

    #[cfg(unix)]
    #[test]
    fn remote_job_files_are_private() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = RemoteJobFixture::new();
        assert!(fixture.controller("100-15", "exit 0").status.success());

        let state_dir = fixture.state_dir();
        assert_eq!(
            std::fs::metadata(&state_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(state_dir.join("command.b64"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    #[cfg(unix)]
    #[test]
    fn failed_remote_job_keeps_its_result_for_reconnects() {
        let fixture = RemoteJobFixture::new();

        let first = fixture.controller("100-20", "exit 7");
        let second = fixture.controller("100-20", "exit 0");

        assert_eq!(first.status.code(), Some(1));
        assert_eq!(second.status.code(), Some(1));
        assert_eq!(
            std::fs::read_to_string(fixture.state_dir().join("state")).unwrap(),
            "done 7\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn reconnect_reattaches_while_reboot_is_waiting_for_input() {
        let fixture = RemoteJobFixture::new();
        let state_dir = fixture.state_dir();
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::write(state_dir.join("current"), "100-30\n").unwrap();
        let boot_id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
        std::fs::write(
            state_dir.join("state"),
            format!("rebooting {}\n", boot_id.trim()),
        )
        .unwrap();
        std::fs::write(fixture.root.join("fake-tmux-session"), "").unwrap();

        let result = fixture.controller("100-30", "exit 0");

        assert_eq!(result.status.code(), Some(DETACHED));
        assert!(String::from_utf8_lossy(&result.stdout).contains("Attached to the remote update"));
    }

    #[cfg(unix)]
    #[test]
    fn status_poll_does_not_start_a_missing_job() {
        let fixture = RemoteJobFixture::new();

        let result = fixture.controller_mode("100-40", "exit 0", Mode::Status);

        assert_eq!(result.status.code(), Some(NOT_STARTED));
        assert!(!fixture.root.join("tmux-calls").exists());
    }

    #[cfg(unix)]
    #[test]
    fn status_poll_waits_for_a_pending_activation() {
        let fixture = RemoteJobFixture::new();
        let state_dir = fixture.state_dir();
        std::fs::create_dir_all(state_dir.join("results")).unwrap();
        std::fs::write(state_dir.join("current"), "100-1\n").unwrap();
        std::fs::write(state_dir.join("state"), "starting\n").unwrap();
        std::fs::write(state_dir.join("pending"), "100-42\n").unwrap();
        std::fs::write(state_dir.join("results/100-42"), "starting\n").unwrap();

        let result = fixture.controller_mode("100-42", "exit 0", Mode::Status);

        assert_eq!(result.status.code(), Some(NOT_STARTED));
        assert_eq!(
            std::fs::read_to_string(state_dir.join("current")).unwrap(),
            "100-1\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn reconnect_completes_an_interrupted_request_activation() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = RemoteJobFixture::new();
        let state_dir = fixture.state_dir();
        let count = fixture.root.join("activation-count");
        let update = format!("printf x >> '{}'", count.display());

        std::fs::create_dir_all(state_dir.join("results")).unwrap();
        std::fs::write(state_dir.join("current"), "100-1\n").unwrap();
        std::fs::write(state_dir.join("state"), "starting\n").unwrap();
        std::fs::write(state_dir.join("pending"), "100-45\n").unwrap();
        std::fs::write(state_dir.join("results/100-45"), "starting\n").unwrap();
        std::fs::write(state_dir.join("command.b64"), encode(&update)).unwrap();
        std::fs::write(state_dir.join("runner.sh"), RUNNER).unwrap();
        std::fs::write(state_dir.join("restart"), "0\n").unwrap();
        std::fs::write(state_dir.join("restart-delay"), "0\n").unwrap();
        std::fs::write(state_dir.join("output-100-45.log"), "").unwrap();
        std::fs::set_permissions(
            state_dir.join("runner.sh"),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();

        let result = fixture.controller("100-45", "exit 99");

        assert!(result.status.success());
        assert_eq!(std::fs::read_to_string(count).unwrap(), "x");
        assert!(!state_dir.join("pending").exists());
    }

    #[cfg(unix)]
    #[test]
    fn an_old_request_cannot_run_again_after_a_newer_job() {
        let fixture = RemoteJobFixture::new();
        let count = fixture.root.join("count");

        assert!(fixture
            .controller("100-1", &format!("printf a >> '{}'", count.display()))
            .status
            .success());
        assert!(fixture
            .controller("100-2", &format!("printf b >> '{}'", count.display()))
            .status
            .success());
        assert!(fixture
            .controller("100-1", &format!("printf c >> '{}'", count.display()))
            .status
            .success());

        assert_eq!(std::fs::read_to_string(count).unwrap(), "ab");
    }

    #[cfg(unix)]
    #[test]
    fn reconnect_finishes_after_the_boot_id_changes() {
        let fixture = RemoteJobFixture::new();
        let state_dir = fixture.state_dir();
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::write(state_dir.join("current"), "100-50\n").unwrap();
        std::fs::write(state_dir.join("state"), "rebooting previous-boot\n").unwrap();

        let result = fixture.controller("100-50", "exit 0");

        assert!(result.status.success());
        assert_eq!(
            std::fs::read_to_string(state_dir.join("state")).unwrap(),
            "done 0\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn ssh_retry_reattaches_with_the_same_job_id() {
        let fixture = RemoteJobFixture::new();
        let ssh = fixture.fake_ssh(1);

        let count = fixture.root.join("update-count");
        let update = format!("printf x >> '{}'", count.display());

        let job = RemoteJob { id: "100-60".to_string(), ssh, ..job(&update) };
        let result = job.watch();

        assert_eq!(result, 0);
        assert_eq!(std::fs::read_to_string(count).unwrap(), "x");
        assert_eq!(
            std::fs::read_to_string(fixture.root.join("ssh-attempt")).unwrap(),
            "2\n"
        );
    }
}
