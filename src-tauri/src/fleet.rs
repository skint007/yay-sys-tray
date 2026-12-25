//! The fleet: every host this app watches, what the last check learned about
//! each, and what a scan in progress is doing.
//!
//! Pure state. Nothing here runs a check or draws anything: `scan.rs` reports
//! what happened, and the tray and the window both render [`Snapshot`]s and
//! questions answered here. Anything unknown is represented as unknown, so no
//! consumer can mistake "we couldn't look" for "nothing to update".

use crate::checker::{Host, HostReport};
use serde::Serialize;

type Time = chrono::DateTime<chrono::Local>;

#[derive(Default)]
pub struct Fleet {
    /// Local first, then by name.
    reports: Vec<HostReport>,
    /// Why the tailnet couldn't be queried in the last full scan. Its hosts are
    /// missing from `reports`, which must not read as having none.
    discovery_error: Option<String>,
    scan: Option<Scan>,
    /// Hosts whose own update just ended and are being checked again.
    rechecking: Vec<String>,
    /// When a full scan last finished with every host reached.
    last_full_check: Option<Time>,
    last_attempt: Option<Time>,
    /// Pending work after the last check, for "notify only when there is more".
    previous_count: usize,
    /// Bumped whenever the remote configuration changes, retiring the results
    /// of every scan that started before it.
    remote_config: u64,
    /// The configuration the stored results were scanned under. `None` until a
    /// full scan has finished. Recorded rather than compared on landing, so a
    /// scan can never mark itself valid against settings that changed while it
    /// was running.
    scanned_config: Option<u64>,
}

struct Scan {
    began: Time,
    remote_config: u64,
    discovery_error: Option<String>,
    hosts: Vec<ScanHost>,
}

struct ScanHost {
    key: String,
    name: String,
    started: bool,
    report: Option<HostReport>,
}

/// What a finished full scan changed.
#[derive(Debug, PartialEq)]
pub struct ScanOutcome {
    pub pending: usize,
    pub previously_pending: usize,
    /// False when this machine's own check failed, which leaves its old results
    /// in place: the counts then say nothing new.
    pub conclusive: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Progress {
    Queued,
    Checking,
    Done,
    Error,
}

/// Everything the window needs to draw itself, whenever it asks.
#[derive(Serialize)]
pub struct Snapshot<'a> {
    /// Whether any check has finished yet. Until then an empty host list means
    /// nothing at all.
    checked: bool,
    hosts: &'a [HostReport],
    discovery_error: Option<&'a str>,
    scan: Option<ScanSnapshot<'a>>,
    rechecking: &'a [String],
}

#[derive(Serialize)]
struct ScanSnapshot<'a> {
    elapsed_seconds: i64,
    hosts: Vec<ScanHostSnapshot<'a>>,
}

#[derive(Serialize)]
struct ScanHostSnapshot<'a> {
    key: &'a str,
    name: &'a str,
    progress: Progress,
    /// The actionable number, so the live readout adds up to the total the tray
    /// badge lands on when the scan finishes.
    pending: usize,
}

impl Fleet {
    pub fn reports(&self) -> &[HostReport] {
        &self.reports
    }

    pub fn report(&self, key: &str) -> Option<&HostReport> {
        self.reports.iter().find(|r| r.key == key)
    }

    pub fn local(&self) -> Option<&HostReport> {
        self.reports.iter().find(|r| r.is_local())
    }

    pub fn discovery_error(&self) -> Option<&str> {
        self.discovery_error.as_deref()
    }

    pub fn last_attempt(&self) -> Option<Time> {
        self.last_attempt
    }

    /// Updates somebody can act on from here.
    pub fn pending(&self) -> usize {
        self.reports.iter().map(|r| r.actionable_count()).sum()
    }

    /// Whether the window has anything to show: updates, including those that
    /// can't be applied, or a failure only the window can explain.
    pub fn has_something_to_show(&self) -> bool {
        self.discovery_error.is_some()
            || self
                .reports
                .iter()
                .any(|r| !r.updates.is_empty() || r.error.is_some() || r.aur_error.is_some())
    }

    /// Whether the last full scan is recent enough to show instead of running
    /// another. A failed AUR half still counts: retrying on every tray click
    /// would leave no way to reach the window that explains the failure.
    pub fn is_fresh(&self, now: Time, interval_minutes: u32) -> bool {
        self.last_full_check
            .is_some_and(|last| now - last < chrono::Duration::minutes(interval_minutes.into()))
    }

    /// Whether the interval since the last attempt has run out.
    pub fn is_due(&self, now: Time, interval_minutes: u32) -> bool {
        self.last_attempt
            .is_none_or(|last| now - last >= chrono::Duration::minutes(interval_minutes.into()))
    }

    /// Whether the last results leave nothing to act on, with every host
    /// accounted for. Anything unknown counts as not clean: an empty update
    /// list that only means "we couldn't look" is not an up-to-date system.
    pub fn is_clean(&self) -> bool {
        self.scanned_config == Some(self.remote_config)
            && self.discovery_error.is_none()
            && self
                .reports
                .iter()
                .all(|r| r.updates.is_empty() && r.error.is_none() && r.aur_error.is_none())
    }

    /// Retire the stored results: they describe the fleet as it used to be
    /// configured. This also covers a scan already in flight.
    pub fn remote_config_changed(&mut self) {
        self.remote_config += 1;
    }

    /// A full scan started. Call while holding the lock on the settings it will
    /// run under, so the two can't come from opposite sides of a change.
    pub fn scan_started(&mut self, now: Time) {
        self.last_attempt = Some(now);
        self.scan = Some(Scan {
            began: now,
            remote_config: self.remote_config,
            discovery_error: None,
            hosts: Vec::new(),
        });
    }

    /// The scan knows which hosts it will check.
    pub fn scan_covers(&mut self, hosts: &[Host], discovery_error: Option<String>) {
        if let Some(scan) = &mut self.scan {
            scan.discovery_error = discovery_error;
            scan.hosts = hosts
                .iter()
                .map(|host| ScanHost {
                    key: host.key().to_string(),
                    name: host.name().to_string(),
                    started: false,
                    report: None,
                })
                .collect();
        }
    }

    pub fn host_started(&mut self, key: &str) {
        if let Some(host) = self.scanning(key) {
            host.started = true;
        }
    }

    pub fn host_finished(&mut self, report: HostReport) {
        if let Some(host) = self.scanning(&report.key) {
            host.report = Some(report);
        }
    }

    fn scanning(&mut self, key: &str) -> Option<&mut ScanHost> {
        self.scan.as_mut()?.hosts.iter_mut().find(|h| h.key == key)
    }

    /// The scan is over: its results replace the stored ones.
    pub fn scan_finished(&mut self, now: Time) -> ScanOutcome {
        let previously_pending = self.previous_count;
        let Some(scan) = self.scan.take() else {
            return ScanOutcome {
                pending: previously_pending,
                previously_pending,
                conclusive: false,
            };
        };

        let old = std::mem::take(&mut self.reports);
        self.reports = scan
            .hosts
            .into_iter()
            .map(|host| {
                // A check that died without reporting leaves its host unknown,
                // not clean and not gone.
                host.report.unwrap_or_else(|| HostReport {
                    key: host.key,
                    name: host.name,
                    error: Some("The check did not finish".to_string()),
                    ..Default::default()
                })
            })
            .map(|report| keep_local_updates(report, &old))
            .collect();
        self.sort();
        self.discovery_error = scan.discovery_error;
        self.scanned_config = Some(scan.remote_config);

        let all_reached =
            self.discovery_error.is_none() && self.reports.iter().all(|r| r.error.is_none());
        self.last_full_check = all_reached.then_some(now);

        let conclusive = self.local().is_none_or(|r| r.error.is_none());
        if conclusive {
            self.previous_count = self.pending();
        }
        ScanOutcome {
            pending: self.pending(),
            previously_pending,
            conclusive,
        }
    }

    pub fn recheck_started(&mut self, key: &str) {
        self.rechecking.push(key.to_string());
    }

    /// One host was checked again after its own update; the others keep the
    /// results they had.
    pub fn recheck_finished(&mut self, report: HostReport) {
        if let Some(at) = self.rechecking.iter().position(|k| *k == report.key) {
            self.rechecking.remove(at);
        }
        if report.error.is_some() {
            self.last_full_check = None;
        }
        let report = keep_local_updates(report, &self.reports);
        self.reports.retain(|r| r.key != report.key);
        self.reports.push(report);
        self.sort();
        self.previous_count = self.pending();
    }

    fn sort(&mut self) {
        self.reports
            .sort_by(|a, b| b.is_local().cmp(&a.is_local()).then(a.key.cmp(&b.key)));
    }

    pub fn snapshot(&self, now: Time) -> Snapshot<'_> {
        Snapshot {
            checked: self.scanned_config.is_some() || !self.reports.is_empty(),
            hosts: &self.reports,
            discovery_error: self.discovery_error(),
            rechecking: &self.rechecking,
            scan: self.scan.as_ref().map(|scan| ScanSnapshot {
                elapsed_seconds: (now - scan.began).num_seconds().max(0),
                hosts: scan
                    .hosts
                    .iter()
                    .map(|host| ScanHostSnapshot {
                        key: &host.key,
                        name: &host.name,
                        progress: match &host.report {
                            Some(report) if report.error.is_some() => Progress::Error,
                            Some(_) => Progress::Done,
                            None if host.started => Progress::Checking,
                            None => Progress::Queued,
                        },
                        pending: host.report.as_ref().map_or(0, |r| r.actionable_count()),
                    })
                    .collect(),
            }),
        }
    }
}

/// A failed check of this machine keeps the updates it last had, so the window
/// still has something to show next to the error.
fn keep_local_updates(mut report: HostReport, old: &[HostReport]) -> HostReport {
    if report.is_local() && report.error.is_some() {
        if let Some(old) = old.iter().find(|r| r.is_local()) {
            report.updates = old.updates.clone();
            report.reboot_needed = old.reboot_needed;
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checker::{UpdateInfo, LOCAL_KEY};
    use crate::ssh::SshTarget;
    use chrono::{Duration, Local, TimeZone};

    fn now() -> Time {
        Local.with_ymd_and_hms(2026, 7, 22, 12, 0, 0).unwrap()
    }

    fn remote(name: &str) -> Host {
        Host::Remote {
            hostname: name.to_string(),
            ssh: SshTarget::new(name, "", 5),
        }
    }

    fn report(key: &str, packages: &[&str]) -> HostReport {
        HostReport {
            key: key.to_string(),
            name: key.to_string(),
            updates: packages.iter().map(|p| UpdateInfo::new(p, "1.0-1", "1.1-1")).collect(),
            ..Default::default()
        }
    }

    fn failed(key: &str) -> HostReport {
        HostReport { error: Some("unreachable".to_string()), ..report(key, &[]) }
    }

    /// Run a whole scan over this machine and one remote host.
    fn scan(fleet: &mut Fleet, local: HostReport, web: HostReport) -> ScanOutcome {
        fleet.scan_started(now());
        fleet.scan_covers(&[Host::Local, remote("web")], None);
        for report in [local, web] {
            fleet.host_started(&report.key.clone());
            fleet.host_finished(report);
        }
        fleet.scan_finished(now())
    }

    fn json(fleet: &Fleet) -> serde_json::Value {
        serde_json::to_value(fleet.snapshot(now())).unwrap()
    }

    #[test]
    fn a_window_opened_before_any_result_sees_the_scan_in_progress() {
        let mut fleet = Fleet::default();
        assert_eq!(json(&fleet)["checked"], false);

        fleet.scan_started(now() - Duration::seconds(7));
        fleet.scan_covers(&[Host::Local, remote("web"), remote("db")], None);
        fleet.host_started("web");
        fleet.host_started("db");
        fleet.host_finished(report("db", &["jq"]));

        let snapshot = json(&fleet);
        assert_eq!(snapshot["checked"], false);
        assert_eq!(snapshot["scan"]["elapsed_seconds"], 7);
        let progress: Vec<_> = (0..3)
            .map(|i| snapshot["scan"]["hosts"][i]["progress"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(progress, ["queued", "checking", "done"]);
        assert_eq!(snapshot["scan"]["hosts"][2]["pending"], 1);
    }

    #[test]
    fn results_only_change_when_the_scan_finishes() {
        let mut fleet = Fleet::default();
        scan(&mut fleet, report(LOCAL_KEY, &["jq"]), report("web", &[]));
        fleet.scan_started(now());
        fleet.scan_covers(&[Host::Local], None);
        fleet.host_finished(report(LOCAL_KEY, &[]));
        assert_eq!(fleet.pending(), 1);
        fleet.scan_finished(now());
        assert_eq!(fleet.pending(), 0);
        // "web" was not part of this scan, so it is no longer in the fleet.
        assert!(fleet.report("web").is_none());
        assert!(fleet.snapshot(now()).scan.is_none());
    }

    #[test]
    fn a_failed_first_check_reaches_the_window_as_an_error() {
        let mut fleet = Fleet::default();
        let outcome = scan(&mut fleet, failed(LOCAL_KEY), report("web", &[]));
        assert!(!outcome.conclusive);
        assert_eq!(json(&fleet)["hosts"][0]["error"], "unreachable");
        assert!(fleet.has_something_to_show());
        assert!(!fleet.is_clean());
    }

    #[test]
    fn a_failed_local_check_keeps_the_updates_it_had() {
        let mut fleet = Fleet::default();
        scan(&mut fleet, report(LOCAL_KEY, &["jq"]), report("web", &[]));
        let outcome = scan(&mut fleet, failed(LOCAL_KEY), report("web", &["vim", "git"]));
        let local = fleet.local().unwrap();
        assert_eq!(local.updates.len(), 1);
        assert!(local.error.is_some());
        // Nothing to notify about, and the baseline for next time is untouched.
        assert_eq!((outcome.conclusive, outcome.previously_pending), (false, 1));
        assert_eq!(fleet.previous_count, 1);
    }

    #[test]
    fn a_host_whose_check_died_is_unknown_not_clean() {
        let mut fleet = Fleet::default();
        fleet.scan_started(now());
        fleet.scan_covers(&[Host::Local, remote("web")], None);
        fleet.host_finished(report(LOCAL_KEY, &[]));
        fleet.scan_finished(now());
        assert!(fleet.report("web").unwrap().error.is_some());
        assert!(!fleet.is_clean());
        assert!(!fleet.is_fresh(now(), 60));
    }

    #[test]
    fn an_unqueryable_tailnet_is_neither_clean_nor_fresh() {
        let mut fleet = Fleet::default();
        fleet.scan_started(now());
        fleet.scan_covers(&[Host::Local], Some("Tailscale is not running".to_string()));
        fleet.host_finished(report(LOCAL_KEY, &[]));
        fleet.scan_finished(now());
        assert!(!fleet.is_clean());
        assert!(!fleet.is_fresh(now(), 60));
        assert_eq!(json(&fleet)["discovery_error"], "Tailscale is not running");
    }

    #[test]
    fn only_a_scan_that_reached_everyone_is_fresh() {
        let mut fleet = Fleet::default();
        assert!(!fleet.is_fresh(now(), 60));
        scan(&mut fleet, report(LOCAL_KEY, &[]), report("web", &["jq"]));
        assert!(fleet.is_fresh(now() + Duration::minutes(59), 60));
        assert!(!fleet.is_fresh(now() + Duration::minutes(60), 60));
        scan(&mut fleet, report(LOCAL_KEY, &[]), failed("web"));
        assert!(!fleet.is_fresh(now(), 60));
    }

    #[test]
    fn failed_attempts_still_space_out_the_periodic_checks() {
        let mut fleet = Fleet::default();
        assert!(fleet.is_due(now(), 60));
        scan(&mut fleet, failed(LOCAL_KEY), failed("web"));
        assert!(!fleet.is_due(now() + Duration::minutes(59), 60));
        assert!(fleet.is_due(now() + Duration::minutes(60), 60));
    }

    #[test]
    fn nothing_pending_anywhere_is_clean() {
        let mut fleet = Fleet::default();
        assert!(!fleet.is_clean(), "never checked");
        scan(&mut fleet, report(LOCAL_KEY, &[]), report("web", &[]));
        assert!(fleet.is_clean());
        scan(&mut fleet, report(LOCAL_KEY, &[]), report("web", &["jq"]));
        assert!(!fleet.is_clean());
    }

    #[test]
    fn an_aur_outage_or_a_blocked_update_is_not_clean() {
        // The window has something to say about both, so it must not be
        // dismissed out from under the user.
        let mut fleet = Fleet::default();
        let aur_down = HostReport { aur_error: Some("HTTP 503".into()), ..report("web", &[]) };
        scan(&mut fleet, report(LOCAL_KEY, &[]), aur_down);
        assert!(!fleet.is_clean());
        // It still counts as fresh, so a tray click opens that window.
        assert!(fleet.is_fresh(now(), 60));

        let mut blocked = report("web", &["yay-bin"]);
        blocked.updates[0].blocked = true;
        scan(&mut fleet, report(LOCAL_KEY, &[]), blocked);
        assert_eq!(fleet.pending(), 0);
        assert!(!fleet.is_clean());
        assert!(fleet.has_something_to_show());
    }

    #[test]
    fn a_settings_change_retires_results_and_the_scan_in_flight() {
        let mut fleet = Fleet::default();
        fleet.scan_started(now());
        fleet.scan_covers(&[Host::Local], None);
        fleet.host_finished(report(LOCAL_KEY, &[]));
        fleet.remote_config_changed();
        fleet.scan_finished(now());
        assert!(!fleet.is_clean());
        scan(&mut fleet, report(LOCAL_KEY, &[]), report("web", &[]));
        assert!(fleet.is_clean());
    }

    #[test]
    fn a_recheck_replaces_one_host_and_leaves_the_rest() {
        let mut fleet = Fleet::default();
        scan(&mut fleet, report(LOCAL_KEY, &["jq"]), report("web", &["vim"]));
        fleet.recheck_started("web");
        assert_eq!(json(&fleet)["rechecking"][0], "web");
        fleet.recheck_finished(report("web", &[]));
        assert!(fleet.rechecking.is_empty());
        assert_eq!(fleet.pending(), 1);
        assert_eq!(fleet.reports()[0].key, LOCAL_KEY);
        assert!(fleet.is_fresh(now(), 60));

        fleet.recheck_finished(failed("web"));
        assert!(!fleet.is_fresh(now(), 60));
    }

    #[test]
    fn a_scan_reports_what_changed_since_the_last_one() {
        let mut fleet = Fleet::default();
        scan(&mut fleet, report(LOCAL_KEY, &["jq"]), report("web", &[]));
        let outcome = scan(&mut fleet, report(LOCAL_KEY, &["jq"]), report("web", &["vim"]));
        assert_eq!(
            outcome,
            ScanOutcome { pending: 2, previously_pending: 1, conclusive: true }
        );
    }
}
