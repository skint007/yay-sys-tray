use crate::ssh::{run_bounded, SshTarget};
use std::path::Path;
use std::time::Duration;
use tokio::process::Command;

const PACTREE_LIMIT: Duration = Duration::from_secs(30);

pub fn is_arch_linux() -> bool {
    Path::new("/etc/arch-release").exists()
}

pub async fn manage_autostart(enable: bool) -> Result<(), String> {
    let action = if enable { "enable" } else { "disable" };
    let output = Command::new("systemctl")
        .args(["--user", action, "yay-sys-tray.service"])
        .output()
        .await
        .map_err(|e| e.to_string())?;

    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).to_string())
    }
}

pub async fn manage_passwordless_updates(enable: bool) -> Result<bool, String> {
    let username = std::env::var("USER").unwrap_or_default();
    if username.is_empty() {
        return Err("Could not determine username".into());
    }

    let sudoers_file = "/etc/sudoers.d/yay-sys-tray";

    if enable {
        let rule = format!("{username} ALL=(ALL) NOPASSWD: /usr/bin/pacman\n");
        let mut child = Command::new("pkexec")
            .args(["tee", sudoers_file])
            .kill_on_drop(true)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .map_err(|e| e.to_string())?;

        if let Some(ref mut stdin) = child.stdin {
            use tokio::io::AsyncWriteExt;
            let _ = stdin.write_all(rule.as_bytes()).await;
            let _ = stdin.shutdown().await;
        }

        let status = child.wait().await.map_err(|e| e.to_string())?;

        Ok(status.success())
    } else {
        let status = Command::new("pkexec")
            .args(["rm", "-f", sudoers_file])
            .status()
            .await
            .map_err(|e| e.to_string())?;

        Ok(status.success())
    }
}

pub async fn restart_service() -> Result<(), String> {
    Command::new("systemctl")
        .args(["--user", "restart", "yay-sys-tray"])
        .spawn()
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// A package's dependency tree, on this machine or over SSH.
pub async fn get_pactree(
    package: &str,
    reverse: bool,
    host: Option<&SshTarget>,
) -> Result<String, String> {
    if !crate::checker::looks_like_package_name(package) {
        return Err(format!("Not a package name: {package}"));
    }
    let mut argv = vec!["pactree"];
    if reverse {
        argv.push("-r");
    }
    argv.push(package);

    // Bounded, or the spinner would hang forever on a host that never answers.
    let output = match host {
        None => {
            let mut command = Command::new(argv[0]);
            command.args(&argv[1..]);
            run_bounded(command, None, PACTREE_LIMIT).await
        }
        Some(ssh) => {
            let limit = PACTREE_LIMIT + Duration::from_secs(ssh.connect_timeout.into());
            ssh.run(&argv.join(" "), None, limit).await
        }
    }
    .map_err(|e| e.to_string())?;

    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).to_string())
    }
}
