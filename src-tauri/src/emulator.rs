//! Terminal emulators: how to open one on a command, with every emulator's
//! quirks kept here.

/// The full argv that opens `terminal` running `cmd`. With `hold` the window
/// stays open after the command exits, where the emulator supports it.
pub fn command_line(terminal: &str, title: &str, hold: bool, cmd: Vec<String>) -> Vec<String> {
    let mut argv = terminal_prefix(terminal, Some(title), hold);
    argv.extend(wrap_command(terminal, cmd));
    argv
}

/// How to invoke a given terminal emulator. One row per known terminal instead
/// of the same knowledge scattered across three parallel match arms, so adding
/// a terminal is a single table entry and the flags for one terminal can't drift
/// apart.
struct TermSpec {
    /// Leading argv — the program plus any subcommand (e.g. `["wezterm",
    /// "start"]`) or flag that is passed on every launch.
    argv0: &'static [&'static str],
    /// Flag/separator placed just before the command to run (`-e`, `--`, `-x`),
    /// or `None` when the command is positional (kitty/foot).
    exec_flag: Option<&'static str>,
    /// Flag that keeps the window open after the command exits, if supported. A
    /// flag ending in `=` is passed on every launch with `true`/`false` joined
    /// onto it, for terminals that would otherwise read holding out of the
    /// user's own config and ignore this app's setting (Ghostty).
    hold_flag: Option<&'static str>,
    /// Flag that makes the launcher stay alive until the command exits, for
    /// client/server terminals whose CLI otherwise returns as soon as the
    /// server owns the window. Without it the update looks finished the moment
    /// it starts.
    wait_flag: Option<&'static str>,
    /// Flag that sets the window title, if supported. A flag ending in `=`
    /// takes its value joined onto the same argv entry, for terminals that
    /// reject a space-separated value (Ghostty).
    title_flag: Option<&'static str>,
    /// Whether the terminal refuses to close its window when a command exits
    /// non-zero very quickly, treating it as a failed spawn worth showing. The
    /// window then outlives the command, so the launcher never returns and the
    /// update never looks finished. Commands for these terminals go through
    /// [`wrap_command`].
    holds_on_fast_failure: bool,
}

/// Look up a terminal's invocation spec. Unknown terminals fall back to a
/// minimal `<term> -e <cmd>` with no hold/title flags: `-e` is the most widely
/// supported exec flag, and blindly adding `--hold`/title flags a terminal
/// doesn't accept makes it reject the whole command line and never launch.
fn term_spec(terminal: &str) -> TermSpec {
    match terminal {
        "kitty" => TermSpec { argv0: &["kitty"], exec_flag: None, wait_flag: None, hold_flag: Some("--hold"), holds_on_fast_failure: false, title_flag: Some("--title") },
        "konsole" => TermSpec { argv0: &["konsole"], exec_flag: Some("-e"), wait_flag: None, hold_flag: Some("--hold"), holds_on_fast_failure: false, title_flag: None },
        "alacritty" => TermSpec { argv0: &["alacritty"], exec_flag: Some("-e"), wait_flag: None, hold_flag: Some("--hold"), holds_on_fast_failure: false, title_flag: Some("--title") },
        "foot" => TermSpec { argv0: &["foot"], exec_flag: None, wait_flag: None, hold_flag: Some("--hold"), holds_on_fast_failure: false, title_flag: Some("--title") },
        "xterm" => TermSpec { argv0: &["xterm"], exec_flag: Some("-e"), wait_flag: None, hold_flag: Some("-hold"), holds_on_fast_failure: false, title_flag: Some("-T") },
        "xfce4-terminal" => TermSpec { argv0: &["xfce4-terminal"], exec_flag: Some("-x"), wait_flag: None, hold_flag: Some("--hold"), holds_on_fast_failure: false, title_flag: Some("--title") },
        // gnome-terminal/ptyxis/wezterm take the command after `--`; none has a
        // usable hold flag, so leave it off rather than break the launch.
        "gnome-terminal" => TermSpec { argv0: &["gnome-terminal"], exec_flag: Some("--"), wait_flag: Some("--wait"), hold_flag: None, holds_on_fast_failure: false, title_flag: None },
        // Ptyxis needs no wait flag and offers none. A `--` command implies
        // single-instance mode, so this process *is* the terminal rather than a
        // client of a running one, and it stays alive until the command exits
        // and closes the window (#38). `--wait` would be rejected as an unknown
        // option and nothing would launch. `--title` is accepted on that same
        // standalone path and becomes the tab's title prefix.
        "ptyxis" => TermSpec { argv0: &["ptyxis"], exec_flag: Some("--"), wait_flag: None, hold_flag: None, holds_on_fast_failure: true, title_flag: Some("--title") },
        "wezterm" => TermSpec { argv0: &["wezterm", "start"], exec_flag: Some("--"), wait_flag: None, hold_flag: None, holds_on_fast_failure: false, title_flag: None },
        // Ghostty takes every argument after `-e` as the command, and that flag
        // already implies `gtk-single-instance=false` plus
        // `quit-after-last-window-closed=true`, so this process owns the window
        // and lives exactly as long as the command — no wait flag needed (nor
        // offered). Its flags are config keys, and its CLI parser rejects a
        // value passed as a separate argument, hence the trailing `=`. Every
        // key also has a value in the user's ghostty config, so the ones this
        // app has an opinion about are always passed rather than only when on.
        // `abnormal-command-exit-runtime=0` is that same defence for Ghostty's
        // habit of holding the window open on a command that exits non-zero
        // within 250ms (the Ptyxis trap from #43, which the user could widen to
        // seconds); [`wrap_command`] still covers a command that manages to
        // exit within the same millisecond.
        "ghostty" => TermSpec { argv0: &["ghostty", "--abnormal-command-exit-runtime=0"], exec_flag: Some("-e"), wait_flag: None, hold_flag: Some("--wait-after-command="), holds_on_fast_failure: true, title_flag: Some("--title=") },
        _ => TermSpec { argv0: &[], exec_flag: Some("-e"), wait_flag: None, hold_flag: None, holds_on_fast_failure: false, title_flag: None },
    }
}

/// Build a terminal command prefix, optionally holding the window open and
/// setting its title. Order: `program [wait] [hold] [title T] [exec_flag]` then
/// the command the caller appends.
fn terminal_prefix(terminal: &str, title: Option<&str>, hold: bool) -> Vec<String> {
    let spec = term_spec(terminal);
    let mut out: Vec<String> = Vec::new();

    if spec.argv0.is_empty() {
        // Unknown terminal: the configured name is the program.
        out.push(terminal.to_string());
    } else {
        out.extend(spec.argv0.iter().map(|s| s.to_string()));
    }

    if let Some(flag) = spec.wait_flag {
        out.push(flag.to_string());
    }
    match spec.hold_flag {
        // A flag carrying its own value can also say *not* to hold, which is
        // the only way to override a terminal that reads its default from the
        // user's config.
        Some(flag) if flag.ends_with('=') => out.push(format!("{flag}{hold}")),
        Some(flag) if hold => out.push(flag.to_string()),
        _ => {}
    }
    if let (Some(title), Some(flag)) = (title, spec.title_flag) {
        if flag.ends_with('=') {
            out.push(format!("{flag}{title}"));
        } else {
            out.push(flag.to_string());
            out.push(title.to_string());
        }
    }
    if let Some(flag) = spec.exec_flag {
        out.push(flag.to_string());
    }

    out
}

/// Shell run by [`wrap_command`]. `"$@"` runs the real command straight from
/// argv, so nothing has to be re-quoted, and the sleep only costs anything on a
/// command that already failed. One second clears the widest "too fast to be
/// real" window these terminals apply (Ptyxis 0.5s; Ghostty is pinned to 0 at
/// launch). The original exit status is preserved, and a command killed by a
/// signal (which Ptyxis never closes the window for, at any speed) becomes a
/// normal `exit 128+n` of this shell instead.
const SLOW_FAILURE_SCRIPT: &str = r#""$@"; rc=$?; [ "$rc" -eq 0 ] || sleep 1; exit "$rc""#;

/// Wrap a command for terminals that keep their window open when a command
/// fails immediately, so it can't exit fast *and* non-zero. Without this a
/// failed update leaves the window (and so the terminal process) alive until
/// the user closes it by hand, and the run never counts as finished (#43). Every
/// other terminal gets its command unchanged.
fn wrap_command(terminal: &str, cmd: Vec<String>) -> Vec<String> {
    if cmd.is_empty() || !term_spec(terminal).holds_on_fast_failure {
        return cmd;
    }

    let mut out = vec![
        "bash".to_string(),
        "-c".to_string(),
        SLOW_FAILURE_SCRIPT.to_string(),
        // $0 for the wrapper shell, so any error it prints is attributable.
        "yay-sys-tray".to_string(),
    ];
    out.extend(cmd);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_line_is_the_terminal_followed_by_its_command() {
        let cmd = vec!["yay".to_string(), "-Syu".to_string()];
        assert_eq!(
            command_line("kitty", "Updating: local", true, cmd),
            vec!["kitty", "--hold", "--title", "Updating: local", "yay", "-Syu"]
        );
    }

    #[test]
    fn gnome_terminal_waits_for_the_command() {
        // Its CLI hands the window to the terminal server and returns straight
        // away otherwise, which would report the update as finished the moment
        // it started.
        let prefix = terminal_prefix("gnome-terminal", Some("Updating: local"), true);
        assert_eq!(prefix, vec!["gnome-terminal", "--wait", "--"]);
    }

    #[test]
    fn ptyxis_launches_without_a_wait_flag() {
        // Ptyxis looks like gnome-terminal but does not behave like it: a `--`
        // command implies single-instance mode, so the process already blocks
        // until the command exits (#38). It has no `--wait` option, and adding
        // one would be rejected as unknown and stop the terminal launching.
        let prefix = terminal_prefix("ptyxis", Some("Updating: local"), true);
        assert_eq!(prefix, vec!["ptyxis", "--title", "Updating: local", "--"]);
        assert!(!prefix.contains(&"--wait".to_string()));
    }

    #[test]
    fn ptyxis_commands_cannot_fail_fast_enough_to_wedge_the_window() {
        // Ptyxis holds the window open with a "Process Exited" banner when a
        // command exits non-zero within half a second, which keeps the terminal
        // process alive, so the run never counts as finished (#43).
        let cmd = wrap_command("ptyxis", vec!["yay".into(), "-Syu".into()]);
        assert_eq!(
            cmd,
            vec!["bash", "-c", SLOW_FAILURE_SCRIPT, "yay-sys-tray", "yay", "-Syu"]
        );
    }

    #[test]
    fn ghostty_takes_its_title_joined_to_the_flag() {
        // Ghostty's flags are config keys, and its CLI parser refuses a value
        // given as a separate argument, so `--title Updating: local` would be
        // reported as a missing value and the window would open untitled.
        let prefix = terminal_prefix("ghostty", Some("Updating: local"), true);
        assert_eq!(
            prefix,
            vec![
                "ghostty",
                "--abnormal-command-exit-runtime=0",
                "--wait-after-command=true",
                "--title=Updating: local",
                "-e",
            ]
        );
    }

    #[test]
    fn ghostty_is_told_not_to_hold_rather_than_left_to_its_config() {
        // Every Ghostty flag is a config key the user may already have set, so
        // omitting `wait-after-command` doesn't mean "don't hold" — it means
        // "whatever their ghostty config says", which would leave the window
        // (and the re-check after it) waiting on a keypress. `-e` stays last:
        // everything after it is the command.
        assert_eq!(
            terminal_prefix("ghostty", None, false),
            vec!["ghostty", "--abnormal-command-exit-runtime=0", "--wait-after-command=false", "-e"]
        );
    }

    #[test]
    fn only_ghostty_states_the_hold_it_does_not_want() {
        // Elsewhere the hold flag is a CLI-only switch with no configured
        // default, so a "false" form either doesn't exist or would be rejected.
        assert_eq!(terminal_prefix("xterm", None, false), vec!["xterm", "-e"]);
        assert_eq!(terminal_prefix("konsole", None, false), vec!["konsole", "-e"]);
    }

    #[test]
    fn ghostty_commands_cannot_fail_fast_enough_to_wedge_the_window() {
        // Ghostty treats a non-zero exit within abnormal-command-exit-runtime
        // as a failed spawn and holds the window open with an error message,
        // which keeps the run from finishing — the same trap Ptyxis sets
        // (#43). The launch pins that threshold to 0, and the wrapper covers
        // the one exit fast enough to still meet it.
        let cmd = wrap_command("ghostty", vec!["yay".into(), "-Syu".into()]);
        assert_eq!(
            cmd,
            vec!["bash", "-c", SLOW_FAILURE_SCRIPT, "yay-sys-tray", "yay", "-Syu"]
        );
    }

    #[test]
    fn other_terminals_run_the_command_unwrapped() {
        // The wrapper is a workaround for one terminal's heuristic, not a tax
        // every terminal pays.
        let cmd = vec!["yay".to_string(), "-Syu".to_string()];
        assert_eq!(wrap_command("kitty", cmd.clone()), cmd);
        assert_eq!(wrap_command("gnome-terminal", cmd.clone()), cmd);
    }

    #[test]
    fn the_wrapper_keeps_the_command_exit_status() {
        // The delay must not swallow the failure it is delaying, and arguments
        // must reach the command as-is rather than through another round of
        // shell quoting.
        let run = |args: &[&str]| {
            std::process::Command::new("bash")
                .arg("-c")
                .arg(SLOW_FAILURE_SCRIPT)
                .arg("yay-sys-tray")
                .args(args)
                .output()
                .expect("bash is available")
        };

        let ok = run(&["printf", "%s", "a b; c"]);
        assert_eq!(ok.status.code(), Some(0));
        assert_eq!(String::from_utf8_lossy(&ok.stdout), "a b; c");

        assert_eq!(run(&["sh", "-c", "exit 7"]).status.code(), Some(7));
    }

    #[test]
    fn terminals_that_block_get_no_wait_flag() {
        // A flag the terminal doesn't accept makes it reject the whole command
        // line and never launch, so it goes only where it's known to exist.
        let prefix = terminal_prefix("kitty", None, false);
        assert_eq!(prefix, vec!["kitty"]);
        assert!(!terminal_prefix("konsole", None, true).contains(&"--wait".to_string()));
    }
}
