//! The tray icon, its tooltip and menu. Draws what the fleet says and turns
//! clicks into requests; it keeps no knowledge of its own about updates.

use crate::fleet::Fleet;
use crate::icons;
use crate::launch::{self, Action, Request};
use crate::scan::{self, Scanner};
use crate::window::{self, View};

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use tauri::image::Image;
#[cfg(not(target_os = "linux"))]
use tauri::{
    menu::{MenuBuilder, MenuItemBuilder},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
};
use tauri::Manager;

#[derive(Default)]
pub struct TrayState {
    #[cfg(not(target_os = "linux"))]
    show_updates_item: Mutex<Option<tauri::menu::MenuItem<tauri::Wry>>>,
    #[cfg(target_os = "linux")]
    linux_tray: Mutex<Option<ksni::Handle<LinuxTray>>>,
    /// Monotonic token identifying the one animation allowed to drive the tray
    /// icon. Starting an animation bumps it; any older animation loop whose
    /// captured token no longer matches must stop. This guarantees at most one
    /// animation task touches the tray, even across overlapping re-checks.
    anim_generation: AtomicU64,
    /// Guards every write to the tray so two threads (e.g. a stale animation
    /// loop that hasn't yet observed a generation bump and the task that
    /// superseded it) can never call into it concurrently.
    icon_lock: Mutex<()>,
}

impl TrayState {
    /// Bump and return a fresh animation generation, superseding any running
    /// animation (spin or bounce).
    fn next_anim_generation(&self) -> u64 {
        self.anim_generation.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// The generation of the animation currently allowed to run.
    fn current_anim_generation(&self) -> u64 {
        self.anim_generation.load(Ordering::SeqCst)
    }

    /// Stop any running animation without starting a new one (used before
    /// setting a static icon).
    fn stop_animation(&self) {
        self.anim_generation.fetch_add(1, Ordering::SeqCst);
    }
}

/// Set the tray icon under `icon_lock`, optionally only if `expected_gen` still
/// matches the current animation generation. Doing the check and the write while
/// holding the lock makes them atomic: a superseded animation can never write
/// after the task that replaced it, and no two threads drive GTK at once.
///
/// Returns `true` if this caller is still current (an animation may continue),
/// `false` if it was superseded (an animation must stop). Unconditional writes
/// (`expected_gen: None`) always return `true`.
fn set_tray_icon_checked(
    app_handle: &tauri::AppHandle,
    icon: Image<'static>,
    expected_gen: Option<u64>,
) -> bool {
    let tray_state = app_handle.state::<TrayState>();
    let _guard = tray_state
        .icon_lock
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(expected) = expected_gen {
        if tray_state.current_anim_generation() != expected {
            return false;
        }
    }
    #[cfg(target_os = "linux")]
    {
        let handle = tray_state
            .linux_tray
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(handle) = handle {
            handle.update(|tray| tray.icon = image_to_ksni_icon(&icon));
        }
    }
    #[cfg(not(target_os = "linux"))]
    if let Some(tray) = get_default_tray(app_handle) {
        let _ = tray.set_icon(Some(icon));
    }
    true
}

/// Unconditionally set the tray icon under `icon_lock` (non-animation callers).
fn set_tray_icon(app_handle: &tauri::AppHandle, icon: Image<'static>) {
    set_tray_icon_checked(app_handle, icon, None);
}

#[cfg(not(target_os = "linux"))]
pub fn setup(app: &tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    let check_now = MenuItemBuilder::with_id("check_now", "Check Now").build(app)?;
    let show_updates = MenuItemBuilder::with_id("show_updates", "Show Updates")
        .enabled(false)
        .build(app)?;
    let update_system = MenuItemBuilder::with_id("update_system", "Update System").build(app)?;
    let settings = MenuItemBuilder::with_id("settings", "Settings").build(app)?;
    let about = MenuItemBuilder::with_id("about", "About").build(app)?;
    let quit = MenuItemBuilder::with_id("quit", "Quit").build(app)?;

    let menu = MenuBuilder::new(app)
        .item(&check_now)
        .item(&show_updates)
        .item(&update_system)
        .separator()
        .item(&settings)
        .item(&about)
        .separator()
        .item(&quit)
        .build()?;

    let icon = icons::create_ok_icon();

    let _tray = TrayIconBuilder::with_id("main")
        .icon(icon)
        .tooltip("Yay Update Checker\nNo updates checked yet")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(move |app_handle, event| match event.id().as_ref() {
            "check_now" => {
                let handle = app_handle.clone();
                tauri::async_runtime::spawn(scan::run_full(handle));
            }
            "show_updates" => window::open(app_handle, View::Updates),
            "update_system" => {
                update_system(app_handle);
            }
            "settings" => window::open(app_handle, View::Settings),
            "about" => window::open(app_handle, View::About),
            "quit" => {
                app_handle.exit(0);
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                dispatch_left_click(tray.app_handle().clone());
            }
        })
        .build(app)?;

    // Store the show_updates menu item for later enable/disable
    {
        let tray_state = app.state::<TrayState>();
        *tray_state
            .show_updates_item
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(show_updates);
    }

    Ok(())
}

#[cfg(target_os = "linux")]
struct LinuxTray {
    app_handle: tauri::AppHandle,
    icon: ksni::Icon,
    tooltip: String,
    pending: usize,
    /// Whether the window has anything to show, which is not the same as
    /// pending work: updates that can't be applied and hosts that couldn't be
    /// reached are explained there and nowhere else.
    can_show: bool,
}

#[cfg(target_os = "linux")]
impl ksni::Tray for LinuxTray {
    fn id(&self) -> String {
        "yay-sys-tray".to_string()
    }

    fn title(&self) -> String {
        "Yay Update Checker".to_string()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        vec![self.icon.clone()]
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            icon_pixmap: vec![self.icon.clone()],
            title: "Yay Update Checker".to_string(),
            description: self.tooltip.clone(),
            ..Default::default()
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        dispatch_left_click(self.app_handle.clone());
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::StandardItem;

        vec![
            StandardItem {
                label: "Check Now".to_string(),
                activate: Box::new(|tray: &mut Self| {
                    let handle = tray.app_handle.clone();
                    tauri::async_runtime::spawn(scan::run_full(handle));
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: if self.pending > 0 {
                    format!("Show Updates ({})", self.pending)
                } else {
                    "Show Updates".to_string()
                },
                enabled: self.can_show,
                activate: Box::new(|tray: &mut Self| window::open(&tray.app_handle, View::Updates)),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Update System".to_string(),
                activate: Box::new(|tray: &mut Self| update_system(&tray.app_handle)),
                ..Default::default()
            }
            .into(),
            ksni::MenuItem::Separator,
            StandardItem {
                label: "Settings".to_string(),
                activate: Box::new(|tray: &mut Self| window::open(&tray.app_handle, View::Settings)),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "About".to_string(),
                activate: Box::new(|tray: &mut Self| window::open(&tray.app_handle, View::About)),
                ..Default::default()
            }
            .into(),
            ksni::MenuItem::Separator,
            StandardItem {
                label: "Quit".to_string(),
                activate: Box::new(|tray: &mut Self| tray.app_handle.exit(0)),
                ..Default::default()
            }
            .into(),
        ]
    }
}

#[cfg(target_os = "linux")]
pub fn setup(app: &tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    let initial_icon = icons::create_ok_icon();
    let service = ksni::TrayService::new(LinuxTray {
        app_handle: app.handle().clone(),
        icon: image_to_ksni_icon(&initial_icon),
        tooltip: "No updates checked yet".to_string(),
        pending: 0,
        can_show: false,
    });
    let handle = service.handle();

    let tray_state = app.state::<TrayState>();
    *tray_state
        .linux_tray
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(handle);

    let fallback_app = app.handle().clone();
    std::thread::spawn(move || {
        if let Err(err) = service.run() {
            log::error!("Linux tray service stopped: {err}");
            let tray_state = fallback_app.state::<TrayState>();
            *tray_state
                .linux_tray
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
            // The app starts hidden, so expose the main window if D-Bus tray
            // registration fails or the service later stops unexpectedly.
            window::open(&fallback_app, View::Updates);
        }
    });

    Ok(())
}

#[cfg(target_os = "linux")]
fn image_to_ksni_icon(image: &Image<'_>) -> ksni::Icon {
    let mut argb = Vec::with_capacity(image.rgba().len());
    for rgba in image.rgba().as_chunks::<4>().0 {
        argb.extend_from_slice(&[rgba[3], rgba[0], rgba[1], rgba[2]]);
    }
    ksni::Icon {
        width: image.width() as i32,
        height: image.height() as i32,
        data: argb,
    }
}

fn dispatch_left_click(app_handle: tauri::AppHandle) {
    tauri::async_runtime::spawn(scan::show_or_check(app_handle));
}

fn update_system(app_handle: &tauri::AppHandle) {
    let app_handle = app_handle.clone();
    tauri::async_runtime::spawn(async move {
        let request = Request {
            host: crate::checker::LOCAL_KEY.to_string(),
            action: Action::UpdateAll,
            restart: false,
        };
        if let Err(reason) = launch::launch(app_handle.clone(), request).await {
            // There may be no window to say it in.
            notify(&app_handle, &reason);
        }
    });
}

/// What the tray shows, worked out from the fleet.
#[derive(Debug, PartialEq)]
struct Face {
    look: Look,
    tooltip: String,
    pending: usize,
    can_show: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Look {
    Ok,
    Error,
    Reboot,
    Restart(u32),
    Updates(u32),
}

fn face(fleet: &Fleet) -> Face {
    Face {
        look: look(fleet),
        tooltip: tooltip(fleet),
        pending: fleet.pending(),
        can_show: fleet.has_something_to_show(),
    }
}

fn look(fleet: &Fleet) -> Look {
    let local = fleet.local();
    if local.is_some_and(|r| r.error.is_some()) {
        return Look::Error;
    }
    let pending = fleet.pending() as u32;
    if pending > 0 {
        return if fleet.reports().iter().any(|r| r.needs_restart()) {
            Look::Restart(pending)
        } else {
            Look::Updates(pending)
        };
    }
    if local.is_some_and(|r| r.reboot_needed) {
        return Look::Reboot;
    }
    // The all-clear icon would be a claim the check can't back when the local
    // AUR half failed. Scoped to this machine on purpose: one flaky remote host
    // would otherwise hold the tray red until it came back, and a box that will
    // never have an AUR helper would hold it forever, which costs the icon its
    // meaning. Remote trouble lives in the tooltip and the window.
    if local.is_some_and(|r| r.aur_error.is_some()) {
        Look::Error
    } else {
        Look::Ok
    }
}

fn tooltip(fleet: &Fleet) -> String {
    let mut lines = Vec::new();
    let remotes = || fleet.reports().iter().filter(|r| !r.is_local());
    let alone = remotes().next().is_none();

    if let Some(local) = fleet.local() {
        let count = local.updates.len();
        let aur_failed = local.aur_error.is_some();
        if local.error.is_some() {
            lines.push(if alone { "Check failed" } else { "Local: check failed" }.to_string());
        } else if !alone {
            let mut line = format!("Local: {count} update(s)");
            if local.needs_restart() {
                line.push_str(" (restart)");
            }
            if aur_failed {
                line.push_str(" (AUR check failed)");
            }
            lines.push(line);
        } else {
            if count > 0 {
                lines.push(format!("{count} update(s) available"));
                if local.needs_restart() {
                    lines.push(format!("Restart: {}", local.restart_packages().join(", ")));
                }
            } else if local.reboot_needed {
                lines.push("Reboot required".to_string());
            } else if aur_failed {
                lines.push("Repos up to date".to_string());
            } else {
                lines.push("System up to date".to_string());
            }
            if aur_failed {
                lines.push("AUR check failed".to_string());
            }
        }
    }

    for host in remotes() {
        // Qualified per host: one host's AUR failure says nothing about the
        // others, and a bare "up to date" would claim more than was checked.
        let aur_failed = host.aur_error.is_some();
        let blocked = host.blocked_count();
        let mut line = match (&host.error, host.actionable_count()) {
            (Some(error), _) => format!("{}: {error}", host.name),
            (None, 0) if aur_failed => format!("{}: repos up to date", host.name),
            (None, 0) if blocked > 0 => {
                format!("{}: {blocked} AUR update(s) need an AUR helper", host.name)
            }
            (None, 0) => format!("{}: up to date", host.name),
            (None, count) => {
                let mut line = format!("{}: {count} update(s)", host.name);
                if host.needs_restart() {
                    line.push_str(" (restart)");
                }
                if blocked > 0 {
                    line.push_str(&format!(" (+{blocked} need an AUR helper)"));
                }
                line
            }
        };
        // Only where the wording doesn't already carry it.
        if aur_failed && !line.ends_with("repos up to date") {
            line.push_str(" (AUR check failed)");
        }
        lines.push(line);
    }

    if let Some(error) = fleet.discovery_error() {
        lines.push(format!("Remote hosts unknown: {error}"));
    }
    if let Some(time) = fleet.last_attempt() {
        lines.push(format!("Last check: {}", time.format("%H:%M")));
    }
    lines.join("\n")
}

/// Show that a check is running.
pub fn show_checking(app_handle: &tauri::AppHandle, animations: bool) {
    start_spin_animation(app_handle.clone(), animations);
}

/// Draw the fleet as it is now. Ends any animation that was running.
pub fn render(app_handle: &tauri::AppHandle, animations: bool) {
    if !tray_is_available(app_handle) {
        return;
    }
    let face = face(&app_handle.state::<Scanner>().fleet());
    set_details(app_handle, &face);

    // Icon, and how it bounces to be noticed.
    let (icon, bounce) = match face.look {
        Look::Ok => (icons::create_ok_icon(), None),
        Look::Error => (icons::create_error_icon(), None),
        Look::Reboot => (icons::create_reboot_icon(), Some((1000, 16))),
        Look::Restart(count) => (icons::create_restart_icon(count), Some((500, 10))),
        Look::Updates(count) => (icons::create_updates_icon(count), Some((500, 10))),
    };
    match bounce {
        Some((interval_ms, ticks)) if animations => {
            start_bounce_animation(app_handle.clone(), icon, interval_ms, ticks);
        }
        _ => {
            // Stopped first, so an animation can't clobber the static icon.
            app_handle.state::<TrayState>().stop_animation();
            set_tray_icon(app_handle, icon);
        }
    }
}

/// Set the tooltip and the "Show Updates" menu item.
fn set_details(app_handle: &tauri::AppHandle, face: &Face) {
    let tray_state = app_handle.state::<TrayState>();
    let _guard = tray_state
        .icon_lock
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    #[cfg(target_os = "linux")]
    {
        let handle = tray_state
            .linux_tray
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(handle) = handle {
            handle.update(|tray| {
                tray.tooltip = face.tooltip.clone();
                tray.pending = face.pending;
                tray.can_show = face.can_show;
            });
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        if let Some(tray) = get_default_tray(app_handle) {
            let _ = tray.set_tooltip(Some(&face.tooltip));
        }
        let item = tray_state
            .show_updates_item
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(item) = item {
            let _ = item.set_enabled(face.can_show);
            let _ = item.set_text(if face.pending > 0 {
                format!("Show Updates ({})", face.pending)
            } else {
                "Show Updates".to_string()
            });
        }
    }
}

pub fn notify(app_handle: &tauri::AppHandle, message: &str) {
    use tauri_plugin_notification::NotificationExt;
    let _ = app_handle
        .notification()
        .builder()
        .title("Yay Update Checker")
        .body(message)
        .show();
}

#[cfg(target_os = "linux")]
fn tray_is_available(app_handle: &tauri::AppHandle) -> bool {
    app_handle
        .state::<TrayState>()
        .linux_tray
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_some()
}

#[cfg(not(target_os = "linux"))]
fn tray_is_available(app_handle: &tauri::AppHandle) -> bool {
    get_default_tray(app_handle).is_some()
}

#[cfg(not(target_os = "linux"))]
fn get_default_tray(app_handle: &tauri::AppHandle) -> Option<tauri::tray::TrayIcon> {
    app_handle.tray_by_id("main")
}

/// Start the spin animation on the tray icon. Bumping the generation supersedes
/// any earlier animation (spin or bounce), so only this loop drives the icon.
fn start_spin_animation(app_handle: tauri::AppHandle, enabled: bool) {
    let frames = icons::create_checking_frames(12);
    let my_gen = app_handle.state::<TrayState>().next_anim_generation();

    if !enabled {
        // Just set static checking icon
        set_tray_icon(&app_handle, frames.into_iter().next().unwrap());
        return;
    }

    tauri::async_runtime::spawn(async move {
        let mut idx = 0;
        loop {
            // The generation check and the write are atomic under icon_lock, so a
            // superseded spin can never overwrite a newer static/bounce icon.
            if !set_tray_icon_checked(&app_handle, frames[idx].clone(), Some(my_gen)) {
                break;
            }
            idx = (idx + 1) % frames.len();
            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        }
    });
}

/// Start a bounce animation on the tray icon. Bumping the generation supersedes
/// any earlier animation, so only this loop drives the icon.
fn start_bounce_animation(
    app_handle: tauri::AppHandle,
    base_icon: Image<'static>,
    interval_ms: u64,
    max_ticks: usize,
) {
    let my_gen = app_handle.state::<TrayState>().next_anim_generation();
    let small = icons::create_scaled_icon(&base_icon, 0.65);

    tauri::async_runtime::spawn(async move {
        let mut tick = 0;
        let mut show_small = false;

        // Initial full-size frame. Checked under icon_lock so a bounce whose task
        // was delayed past a newer refresh can't clobber that newer icon.
        if !set_tray_icon_checked(&app_handle, base_icon.clone(), Some(my_gen)) {
            return;
        }

        loop {
            if max_ticks > 0 && tick >= max_ticks {
                // End on full-size (checked, so we don't overwrite a newer state).
                set_tray_icon_checked(&app_handle, base_icon.clone(), Some(my_gen));
                break;
            }

            tokio::time::sleep(std::time::Duration::from_millis(interval_ms)).await;

            show_small = !show_small;
            let icon = if show_small { small.clone() } else { base_icon.clone() };
            // Check-and-write is atomic under icon_lock; a superseded bounce stops
            // here without clobbering the icon set by whatever replaced it.
            if !set_tray_icon_checked(&app_handle, icon, Some(my_gen)) {
                break;
            }
            tick += 1;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checker::{Host, HostReport, UpdateInfo, LOCAL_KEY};
    use crate::ssh::SshTarget;
    use chrono::{Local, TimeZone};

    fn report(key: &str, packages: &[&str]) -> HostReport {
        HostReport {
            key: key.to_string(),
            name: key.to_string(),
            updates: packages
                .iter()
                .map(|p| UpdateInfo {
                    requires_restart: *p == "linux",
                    blocked: *p == "blocked-bin",
                    ..UpdateInfo::new(p, "1.0-1", "1.1-1")
                })
                .collect(),
            ..Default::default()
        }
    }

    /// The tray's face after a scan with these results.
    fn after(reports: Vec<HostReport>) -> Face {
        let now = Local.with_ymd_and_hms(2026, 7, 22, 12, 5, 0).unwrap();
        let hosts: Vec<Host> = reports
            .iter()
            .map(|r| match r.is_local() {
                true => Host::Local,
                false => Host::Remote {
                    hostname: r.key.clone(),
                    ssh: SshTarget::new(&r.key, "", 5),
                },
            })
            .collect();
        let mut fleet = Fleet::default();
        fleet.scan_started(now);
        fleet.scan_covers(&hosts, None);
        reports.into_iter().for_each(|r| fleet.host_finished(r));
        fleet.scan_finished(now);
        face(&fleet)
    }

    #[test]
    fn an_up_to_date_machine_says_so() {
        let face = after(vec![report(LOCAL_KEY, &[])]);
        assert_eq!(face.look, Look::Ok);
        assert_eq!(face.tooltip, "System up to date\nLast check: 12:05");
        assert!(!face.can_show);
    }

    #[test]
    fn restart_updates_are_named_and_change_the_icon() {
        let face = after(vec![report(LOCAL_KEY, &["linux", "jq"])]);
        assert_eq!(face.look, Look::Restart(2));
        assert_eq!(
            face.tooltip,
            "2 update(s) available\nRestart: linux\nLast check: 12:05"
        );
        assert_eq!(after(vec![report(LOCAL_KEY, &["jq"])]).look, Look::Updates(1));
    }

    #[test]
    fn every_host_gets_an_honest_line() {
        let unreachable =
            HostReport { error: Some("SSH connection failed".into()), ..report("c", &[]) };
        let half = HostReport { aur_error: Some("HTTP 503".into()), ..report("d", &[]) };
        let face = after(vec![
            report(LOCAL_KEY, &["jq"]),
            report("a", &["linux", "blocked-bin"]),
            report("b", &["blocked-bin"]),
            unreachable,
            half,
            report("e", &[]),
        ]);
        assert_eq!(
            face.tooltip,
            "Local: 1 update(s)\n\
             a: 1 update(s) (restart) (+1 need an AUR helper)\n\
             b: 1 AUR update(s) need an AUR helper\n\
             c: SSH connection failed\n\
             d: repos up to date\n\
             e: up to date\n\
             Last check: 12:05"
        );
        assert_eq!((face.look, face.pending), (Look::Restart(2), 2));
    }

    #[test]
    fn a_failed_local_check_is_an_error_even_with_old_updates() {
        let failed = HostReport { error: Some("mirror down".into()), ..report(LOCAL_KEY, &["jq"]) };
        let face = after(vec![failed]);
        assert_eq!(face.look, Look::Error);
        assert!(face.tooltip.starts_with("Check failed"));
        // The window is the only place that says why.
        assert!(face.can_show);
    }

    #[test]
    fn remote_trouble_leaves_the_icon_alone_but_stays_reachable() {
        let unreachable = HostReport { error: Some("down".into()), ..report("web", &[]) };
        let face = after(vec![report(LOCAL_KEY, &[]), unreachable]);
        assert_eq!(face.look, Look::Ok);
        assert!(face.can_show);
    }

    #[test]
    fn the_all_clear_needs_the_local_aur_check() {
        let half = HostReport { aur_error: Some("HTTP 503".into()), ..report(LOCAL_KEY, &[]) };
        let face = after(vec![half]);
        assert_eq!(face.look, Look::Error);
        assert!(face.tooltip.starts_with("Repos up to date\nAUR check failed"));
    }

    #[test]
    fn a_due_reboot_shows_once_nothing_is_pending() {
        let due = |packages: &[&str]| HostReport {
            reboot_needed: true,
            ..report(LOCAL_KEY, packages)
        };
        assert_eq!(after(vec![due(&[])]).look, Look::Reboot);
        assert_eq!(after(vec![due(&["jq"])]).look, Look::Updates(1));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn converts_rgba_icon_to_status_notifier_argb() {
        let image = Image::new_owned(vec![1, 2, 3, 4, 5, 6, 7, 8], 2, 1);
        let icon = image_to_ksni_icon(&image);

        assert_eq!((icon.width, icon.height), (2, 1));
        assert_eq!(icon.data, vec![4, 1, 2, 3, 8, 5, 6, 7]);
    }
}
