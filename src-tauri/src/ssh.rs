//! How this app talks SSH. Every connection it opens gets its options here, so
//! the check, the visible update terminal and the background watcher can't
//! drift apart on timeouts or keepalives.

use std::ffi::OsString;
use std::process::Output;
use std::time::Duration;
use tokio::process::Command;

/// What a connection is for, which decides its pty and prompting rules.
#[derive(Clone, Copy, PartialEq)]
pub enum Purpose {
    /// Output is parsed and nobody is there to answer a prompt. No pty: it
    /// would echo and line-wrap the output.
    Background,
    /// Runs in the user's terminal. `-t` forces a pty on the far side; without
    /// one `sudo` has nowhere to prompt and dies with "a terminal is required
    /// to read the password".
    Terminal,
    /// The visible half of a remote job, which attaches to tmux and retries by
    /// itself, so ssh must not add retries of its own.
    AttachedJob,
}

#[derive(Debug, Clone)]
pub struct SshTarget {
    /// `user@host` or `host`.
    pub address: String,
    pub connect_timeout: u32,
    /// The ssh executable. Only tests point it anywhere else.
    pub program: OsString,
}

impl SshTarget {
    pub fn new(hostname: &str, user: &str, connect_timeout: u32) -> Self {
        Self::from_address(
            if user.is_empty() {
                hostname.to_string()
            } else {
                format!("{user}@{hostname}")
            },
            connect_timeout,
        )
    }

    pub fn from_address(address: String, connect_timeout: u32) -> Self {
        Self {
            address,
            connect_timeout,
            program: "ssh".into(),
        }
    }

    /// Arguments that run `command` on this host, without the program name.
    pub fn args(&self, purpose: Purpose, command: &str) -> Vec<String> {
        let mut options = vec![
            "ServerAliveInterval=5".to_string(),
            "ServerAliveCountMax=3".to_string(),
            format!("ConnectTimeout={}", self.connect_timeout.max(1)),
        ];
        let pty = match purpose {
            Purpose::Background => {
                options.push("BatchMode=yes".to_string());
                options.push("StrictHostKeyChecking=no".to_string());
                options.push("ConnectionAttempts=1".to_string());
                "-T"
            }
            Purpose::Terminal => "-t",
            Purpose::AttachedJob => {
                options.push("ConnectionAttempts=1".to_string());
                "-tt"
            }
        };

        let mut args = vec![pty.to_string()];
        for option in options {
            args.push("-o".to_string());
            args.push(option);
        }
        args.push(self.address.clone());
        args.push(command.to_string());
        args
    }

    /// Run a command whose output will be parsed. `limit` is a hard wall-clock
    /// bound on top of ssh's own connect timeout.
    pub async fn run(
        &self,
        command: &str,
        stdin: Option<&str>,
        limit: Duration,
    ) -> std::io::Result<Output> {
        let mut ssh = Command::new(&self.program);
        ssh.args(self.args(Purpose::Background, command));
        run_bounded(ssh, stdin, limit).await
    }
}

/// Run a command to completion, feeding it `stdin`, and kill it if it outlives
/// `limit`.
pub async fn run_bounded(
    mut command: Command,
    stdin: Option<&str>,
    limit: Duration,
) -> std::io::Result<Output> {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;

    let mut child = command
        .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let pipe = child.stdin.take();

    let work = async {
        let feed = async {
            if let (Some(mut pipe), Some(text)) = (pipe, stdin) {
                // A host that hangs up early closes this pipe; its exit status
                // says so better than the write error would.
                let _ = pipe.write_all(text.as_bytes()).await;
                let _ = pipe.shutdown().await;
            }
        };
        // Together, so a command that starts printing before it has read all of
        // its input can't deadlock against a full pipe.
        let ((), output) = tokio::join!(feed, child.wait_with_output());
        output
    };
    tokio::time::timeout(limit, work).await.unwrap_or_else(|_| {
        Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "Connection timed out",
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_user_is_only_added_when_configured() {
        assert_eq!(SshTarget::new("box", "", 5).address, "box");
        assert_eq!(SshTarget::new("box", "me", 5).address, "me@box");
    }

    #[test]
    fn only_background_connections_refuse_to_prompt() {
        let target = SshTarget::new("box", "", 5);
        let has = |purpose, option: &str| {
            target.args(purpose, "true").contains(&option.to_string())
        };
        assert!(has(Purpose::Background, "BatchMode=yes"));
        assert!(!has(Purpose::Terminal, "BatchMode=yes"));
        assert!(!has(Purpose::AttachedJob, "BatchMode=yes"));
        // Parsed output must never pass through a pty; sudo needs one.
        assert!(has(Purpose::Background, "-T"));
        assert!(has(Purpose::Terminal, "-t"));
    }

    #[test]
    fn every_connection_gets_a_timeout_and_keepalive() {
        let target = SshTarget::new("box", "", 0);
        for purpose in [Purpose::Background, Purpose::Terminal, Purpose::AttachedJob] {
            let args = target.args(purpose, "true");
            assert!(args.contains(&"ConnectTimeout=1".to_string()));
            assert!(args.contains(&"ServerAliveInterval=5".to_string()));
            assert_eq!(args[args.len() - 2..], ["box".to_string(), "true".to_string()]);
        }
    }

    #[test]
    fn a_command_that_outlives_its_limit_is_stopped() {
        tauri::async_runtime::block_on(async {
            let mut sleep = Command::new("sleep");
            sleep.arg("30");
            let started = std::time::Instant::now();
            let result = run_bounded(sleep, None, Duration::from_millis(100)).await;
            assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::TimedOut);
            assert!(started.elapsed() < Duration::from_secs(5));
        });
    }
}
