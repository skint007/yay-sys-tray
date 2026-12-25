//! Running checks: when, over which hosts, and one at a time. What they find
//! goes into the [`Fleet`]; every change to it is announced to the window and
//! drawn on the tray.

use crate::aur::AurLookup;
use crate::checker::{self, Host, LOCAL_KEY};
use crate::config::AppConfig;
use crate::fleet::{Fleet, ScanOutcome};
use crate::ssh::SshTarget;
use crate::window::{self, View};
use crate::{system, tailscale, tray, AppState};

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use tauri::{AppHandle, Emitter, Manager};

/// Tells the window to ask for the fleet again. Carries nothing, so the window
/// can never act on a stale copy.
const CHANGED: &str = "fleet-changed";

#[derive(Default)]
pub struct Scanner {
    fleet: Mutex<Fleet>,
    /// Serializes every check. Several update terminals closing at once would
    /// otherwise run overlapping re-checks.
    running: tokio::sync::Mutex<()>,
    /// Rejects duplicate full scans before they can queue on `running` and
    /// repeat an expensive fleet scan right after the first one finishes.
    full_scan: AtomicBool,
}

impl Scanner {
    /// The fleet, for as long as the guard lives. Never hold it across an await.
    pub fn fleet(&self) -> MutexGuard<'_, Fleet> {
        self.fleet.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Change the fleet and announce it.
fn update<T>(app: &AppHandle, change: impl FnOnce(&mut Fleet) -> T) -> T {
    let result = change(&mut app.state::<Scanner>().fleet());
    let _ = app.emit(CHANGED, ());
    result
}

/// Wall-clock watchdog: fires interval and scheduled checks. Polling on a 60s
/// tick (rather than a long sleep) means sleep/resume won't drop a due check.
pub fn start_periodic(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        // Initial check after 2 seconds
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        run_full(app.clone()).await;

        let mut scheduled_target: Option<chrono::DateTime<chrono::Local>> = None;

        loop {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            let now = chrono::Local::now();
            let config = app.state::<AppState>().config.read().await.clone();

            // Counted from the last attempt, not the last success, so a failing
            // check is not retried every minute.
            let mut fire = config.check_interval_enabled
                && app
                    .state::<Scanner>()
                    .fleet()
                    .is_due(now, config.check_interval_minutes);

            if config.scheduled_check_enabled {
                let next = || {
                    next_scheduled(config.scheduled_check_day, &config.scheduled_check_time, now)
                };
                let target = *scheduled_target.get_or_insert_with(next);
                if now >= target {
                    fire = true;
                    scheduled_target = Some(next());
                }
            } else {
                scheduled_target = None;
            }

            if fire {
                run_full(app.clone()).await;
            }
        }
    });
}

/// Compute the next occurrence of a weekly scheduled check (day: 0=Mon..6=Sun).
fn next_scheduled(day: u32, time: &str, now: chrono::DateTime<chrono::Local>) -> chrono::DateTime<chrono::Local> {
    use chrono::{Datelike, Duration, Local, TimeZone};
    let mut parts = time.split(':');
    let h: u32 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(2);
    let m: u32 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);

    let now_wd = now.weekday().num_days_from_monday() as i64;
    let days_ahead = (day as i64 - now_wd).rem_euclid(7);
    let date = now.date_naive() + Duration::days(days_ahead);
    let naive = date.and_hms_opt(h, m, 0).unwrap_or_else(|| now.naive_local());
    let mut target = Local
        .from_local_datetime(&naive)
        .single()
        .unwrap_or(now);
    if target <= now {
        target += Duration::days(7);
    }
    target
}

/// Check the whole fleet.
pub async fn run_full(app: AppHandle) {
    full_scan(app, None).await;
}

/// A tray click: show the last results if they are recent, or check again.
pub async fn show_or_check(app: AppHandle) {
    let interval = app
        .state::<AppState>()
        .config
        .read()
        .await
        .check_interval_minutes;
    full_scan(app, Some(interval)).await;
}

struct FullScanGuard<'a>(&'a AtomicBool);

impl Drop for FullScanGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Run a full scan, or open the window instead when the last one is still
/// inside the given freshness window.
async fn full_scan(app: AppHandle, fresh_for_minutes: Option<u32>) {
    let scanner = app.state::<Scanner>();
    if scanner.full_scan.swap(true, Ordering::AcqRel) {
        log::info!("Skipping duplicate update check already in progress");
        if fresh_for_minutes.is_some() {
            window::open(&app, View::Updates);
        }
        return;
    }
    let _full_scan = FullScanGuard(&scanner.full_scan);
    let _running = scanner.running.lock().await;

    // Read freshness only now that this request owns both guards. A click that
    // was queued behind another check must see the timestamp that check wrote.
    if let Some(interval) = fresh_for_minutes {
        let fresh = scanner.fleet().is_fresh(chrono::Local::now(), interval);
        if fresh {
            window::open(&app, View::Updates);
            return;
        }
    }

    log::info!("Starting update check");
    let config = {
        let state = app.state::<AppState>();
        let config = state.config.read().await;
        // Under the same lock as the settings this scan runs under: saving
        // settings retires results while holding the write lock.
        update(&app, |fleet| fleet.scan_started(chrono::Local::now()));
        config.clone()
    };
    tray::show_checking(&app, config.animations);

    let (remotes, discovery_error) = discover(&config).await;
    let mut hosts = Vec::new();
    // Off Arch there is no local system to check and the fleet is the remote
    // hosts alone. With nothing configured to watch either, the local check runs
    // anyway: its failure is the only thing left to say.
    if system::is_arch_linux() || (remotes.is_empty() && discovery_error.is_none()) {
        hosts.push(Host::Local);
    }
    hosts.extend(remotes);
    update(&app, |fleet| fleet.scan_covers(&hosts, discovery_error));

    // Every host at once, this machine included, so none waits for another.
    let aur = Arc::new(AurLookup::new());
    let mut checks = tokio::task::JoinSet::new();
    for host in hosts {
        let (app, aur) = (app.clone(), aur.clone());
        checks.spawn(async move {
            update(&app, |fleet| fleet.host_started(host.key()));
            let report = checker::check(&host, &aur).await;
            log::info!(
                "  {}: {} updates, error={:?}, aur_error={:?}",
                report.key,
                report.updates.len(),
                report.error,
                report.aur_error
            );
            update(&app, |fleet| fleet.host_finished(report));
        });
    }
    while let Some(result) = checks.join_next().await {
        if let Err(e) = result {
            // The fleet reports the host as unfinished.
            log::error!("A host check died: {e}");
        }
    }

    let outcome = update(&app, |fleet| fleet.scan_finished(chrono::Local::now()));
    log::info!("Update check finished: {} pending", outcome.pending);
    tray::render(&app, config.animations);
    if should_notify(&config.notify, &outcome) {
        tray::notify(&app, &format!("{} update(s) available", outcome.pending));
    }
}

fn should_notify(mode: &str, outcome: &ScanOutcome) -> bool {
    outcome.conclusive
        && match mode {
            "always" => outcome.pending > 0,
            "new_only" => outcome.pending > outcome.previously_pending,
            _ => false,
        }
}

/// The remote hosts to check, and why there are none if the tailnet couldn't
/// say.
async fn discover(config: &AppConfig) -> (Vec<Host>, Option<String>) {
    let tags: Vec<String> = config
        .tailscale_tags
        .split(',')
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .collect();
    if !config.tailscale_enabled || tags.is_empty() {
        log::info!("Tailscale disabled or no tags configured");
        return (Vec::new(), None);
    }

    log::info!("Discovering Tailscale peers with tags: {tags:?}");
    match tailscale::discover_peers(&tags).await {
        Ok(names) => (names.iter().map(|name| remote_host(name, config)).collect(), None),
        Err(reason) => {
            log::warn!("Tailscale peer discovery failed: {reason}");
            (Vec::new(), Some(reason))
        }
    }
}

fn remote_host(hostname: &str, config: &AppConfig) -> Host {
    Host::Remote {
        hostname: hostname.to_string(),
        ssh: SshTarget::new(hostname, &config.tailscale_ssh_user, config.tailscale_timeout),
    }
}

/// A run launched from here has ended. Only its host is checked again, rather
/// than the whole fleet.
pub async fn run_finished(app: AppHandle, key: String, was_update: bool) {
    let self_update_pending = |app: &AppHandle| {
        app.state::<Scanner>()
            .fleet()
            .local()
            .is_some_and(|r| r.updates.iter().any(|u| is_this_app(&u.package)))
    };
    let was_pending = key == LOCAL_KEY && self_update_pending(&app);

    let reached = recheck(&app, &key).await;

    // A new version of this app only runs after a restart. If the re-check
    // failed there is no telling, and restarting is the safe answer.
    if was_update && was_pending && !(reached && self_update_pending(&app)) {
        log::info!("Self-update detected, restarting service");
        if let Err(e) = system::restart_service().await {
            log::error!("Could not restart the service: {e}");
        }
        return;
    }
    if reached && was_update {
        close_window_if_clean(&app).await;
    }
}

fn is_this_app(package: &str) -> bool {
    matches!(package, "yay-sys-tray-git" | "yay-sys-tray-bin" | "yay-sys-tray")
}

/// Check one host again. Returns whether it could be checked.
async fn recheck(app: &AppHandle, key: &str) -> bool {
    log::info!("Re-checking {key} after a run");
    let scanner = app.state::<Scanner>();
    let _running = scanner.running.lock().await;
    let config = app.state::<AppState>().config.read().await.clone();
    let host = if key == LOCAL_KEY {
        Host::Local
    } else {
        remote_host(key, &config)
    };

    update(app, |fleet| fleet.recheck_started(key));
    let report = checker::check(&host, &AurLookup::new()).await;
    let reached = report.error.is_none();
    if let Some(error) = &report.error {
        log::error!("Re-check of {key} failed: {error}");
    }
    update(app, |fleet| fleet.recheck_finished(report));
    tray::render(app, config.animations);
    reached
}

/// Close the window once an update run has left the fleet clean, if configured.
///
/// Only reachable from a finished update, so simply opening the app on an
/// up-to-date system never dismisses it.
///
/// Runs after the re-check released `running`, so it takes the lock again
/// before reading: a re-check queued behind that one must get to write its
/// results first, or a host it is about to report as pending would read as
/// clean here.
async fn close_window_if_clean(app: &AppHandle) {
    let enabled = app.state::<AppState>().config.read().await.close_after_update;
    if !enabled {
        return;
    }
    let scanner = app.state::<Scanner>();
    let _running = scanner.running.lock().await;
    // A full scan raises this before it queues on the lock, so one that hasn't
    // started yet is covered too: its results are the ones that matter. The
    // close is dropped rather than deferred until it lands. A scan is usually a
    // Check Now, and dismissing the window would end what the user asked for.
    if scanner.full_scan.load(Ordering::Acquire) {
        return;
    }
    let clean = scanner.fleet().is_clean();
    if clean {
        window::close_after_update(app);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outcome(previously_pending: usize, pending: usize) -> ScanOutcome {
        ScanOutcome { pending, previously_pending, conclusive: true }
    }

    #[test]
    fn notifies_as_configured() {
        assert!(should_notify("always", &outcome(3, 3)));
        assert!(!should_notify("always", &outcome(3, 0)));
        assert!(should_notify("new_only", &outcome(3, 4)));
        assert!(!should_notify("new_only", &outcome(3, 3)));
        assert!(!should_notify("never", &outcome(0, 9)));
        // Stale numbers from a failed local check are not news.
        assert!(!should_notify("always", &ScanOutcome { conclusive: false, ..outcome(0, 3) }));
    }

    #[test]
    fn a_weekly_check_lands_on_its_day_and_time() {
        use chrono::{Local, TimeZone};
        // 22 July 2026 is a Wednesday (day 2).
        let now = Local.with_ymd_and_hms(2026, 7, 22, 12, 0, 0).unwrap();
        let at = |d, h| Local.with_ymd_and_hms(2026, 7, d, h, 0, 0).unwrap();
        assert_eq!(next_scheduled(2, "18:00", now), at(22, 18));
        assert_eq!(next_scheduled(2, "12:00", now), at(29, 12));
        assert_eq!(next_scheduled(0, "02:00", now), at(27, 2));
    }
}
