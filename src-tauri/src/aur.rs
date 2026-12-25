//! AUR update checks that don't depend on parsing yay's human-readable output.
//!
//! `yay -Qua` renders for people, and its format has already shifted twice
//! (colorized columns, then the `[6d18h]` staleness marker). Each shift
//! silently zeroed out the AUR section instead of failing loudly. So we ask the
//! AUR for the same data yay does: `pacman -Qm` lists foreign packages in a
//! two-column format frozen by libalpm, the AUR's RPC v5 `info` endpoint
//! returns each package's current version as JSON, and version comparison uses
//! libalpm's own algorithm (ported below rather than shelled out to `vercmp`).
//!
//! yay is still what *installs* updates — that runs in a terminal and needs no
//! parsing, so it can't break this way.
//!
//! Two deliberate differences from `yay -Qua`. VCS packages (`-git`, `-svn`)
//! are compared on their AUR pkgver, not on upstream commits, so yay's
//! opt-in `--devel` scan has no equivalent here. And `IgnorePkg` entries are
//! listed rather than filtered, which matches how `checkupdates` already
//! reports ignored repo packages, so both halves behave the same way.

use crate::checker::{looks_like_package_name, UpdateInfo};
use serde::Deserialize;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::time::Duration;

const RPC_URL: &str = "https://aur.archlinux.org/rpc/v5/info";

/// The `repository` value carried by every AUR update. Named here because
/// several call sites have to tell AUR rows apart from sync-repo ones — the
/// pacman fallback must never be handed one, and a host without an AUR helper
/// can't apply them at all.
pub const AUR_REPO: &str = "aur";

/// The AUR caps how many packages a single RPC request may name. Chunking well
/// under that cap also keeps any one request small enough to retry cheaply.
const BATCH_SIZE: usize = 200;

/// Bounds each HTTP request, not the check as a whole: chunks are fetched one
/// after another, so a machine with enough foreign packages to need several
/// batches can spend a multiple of this before an unreachable AUR gives up.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

/// Subset of the RPC v5 envelope we care about. Unknown fields are ignored, so
/// the AUR adding response fields can't break the check.
#[derive(Deserialize)]
struct RpcResponse {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    results: Vec<RpcPackage>,
}

#[derive(Deserialize)]
struct RpcPackage {
    #[serde(rename = "Name")]
    name: String,
    #[serde(rename = "Version")]
    version: String,
}

/// Split `pacman -Qm` output into (name, installed version) pairs. The format
/// is exactly two whitespace-separated columns per line.
///
/// Every non-blank line must parse. Skipping the odd unparseable one would drop
/// that package from the comparison silently, and a package that is never
/// checked looks exactly like a package that is up to date.
fn parse_foreign_packages(stdout: &str) -> Result<Vec<(String, String)>, String> {
    stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let mut parts = line.split_whitespace();
            match (parts.next(), parts.next(), parts.next()) {
                (Some(name), Some(version), None) if looks_like_package_name(name) => {
                    Ok((name.to_string(), version.to_string()))
                }
                _ => Err(format!("unexpected `pacman -Qm` line: {}", line.trim())),
            }
        })
        .collect()
}

/// What a `pacman -Qm` run reported.
#[derive(Debug, PartialEq)]
pub enum QmOutcome {
    Packages(Vec<(String, String)>),
    /// Pacman's "nothing matched" exit. On a machine with no AUR packages this
    /// is the healthy state, but the same status covers some real failures, so
    /// the caller confirms it before treating it as empty.
    NoMatches,
    Failed(String),
}

/// Classify a `pacman -Qm` run from its exit code and stdout. Split out from
/// the process call so the rules below are covered by tests.
///
/// Deliberately ignores stderr: pacman prints warnings there on perfectly
/// healthy systems (an un-synced repo, say), so treating output on stderr as
/// failure would report those machines as broken forever.
pub fn interpret_qm_output(exit_code: Option<i32>, stdout: &str) -> QmOutcome {
    match exit_code {
        Some(0) => match parse_foreign_packages(stdout) {
            Ok(packages) => QmOutcome::Packages(packages),
            Err(reason) => QmOutcome::Failed(reason),
        },
        // Exit 1 with nothing on stdout is how pacman says "no matches" — and
        // also how some failures surface, hence the caller's confirmation step.
        Some(1) if stdout.trim().is_empty() => QmOutcome::NoMatches,
        // Any other status is unambiguous. `None` means a signal killed it,
        // which leaves stderr empty and would otherwise pass as "no packages".
        Some(code) => QmOutcome::Failed(format!("pacman -Qm exited with status {code}")),
        None => QmOutcome::Failed("pacman -Qm was killed by a signal".to_string()),
    }
}

/// The AUR's current versions, shared by every host in one scan.
///
/// Fleets run largely the same foreign packages, so each name is asked for once
/// however many hosts have it installed. A failure is shared as well: the AUR
/// is queried from this machine, so an outage for one host is an outage for all
/// of them, and letting each wait out its own timeout would only add up.
pub struct AurLookup(tokio::sync::Mutex<Known>);

#[derive(Default)]
struct Known {
    client: Option<reqwest::Client>,
    /// `None` for a name the AUR was asked about and doesn't have.
    versions: HashMap<String, Option<String>>,
    failure: Option<String>,
}

impl AurLookup {
    pub fn new() -> Self {
        Self(tokio::sync::Mutex::new(Known::default()))
    }

    /// A lookup that already has its answers and never touches the network.
    #[cfg(test)]
    pub fn answering(versions: &[(&str, Option<&str>)], failure: Option<&str>) -> Self {
        Self(tokio::sync::Mutex::new(Known {
            client: None,
            versions: versions
                .iter()
                .map(|(n, v)| (n.to_string(), v.map(String::from)))
                .collect(),
            failure: failure.map(String::from),
        }))
    }

    /// Which of a host's foreign packages have a newer version in the AUR.
    ///
    /// The package list may come from any host, but the query and the version
    /// comparison happen here, so a monitored host needs neither yay nor its
    /// own route to the AUR.
    ///
    /// Errors are returned rather than swallowed: an unreachable AUR must not
    /// look the same as "no AUR updates".
    pub async fn updates_for(
        &self,
        installed: Vec<(String, String)>,
    ) -> Result<Vec<UpdateInfo>, String> {
        if installed.is_empty() {
            return Ok(Vec::new());
        }

        // Held across the request on purpose: hosts that arrive meanwhile are
        // mostly after the same names, and find them answered.
        let mut known = self.0.lock().await;
        if let Some(failure) = &known.failure {
            return Err(failure.clone());
        }
        let missing: Vec<String> = installed
            .iter()
            .filter(|(name, _)| !known.versions.contains_key(name))
            .map(|(name, _)| name.clone())
            .collect();
        if !missing.is_empty() {
            match known.fetch(&missing).await {
                Ok(mut found) => {
                    for name in missing {
                        let version = found.remove(&name);
                        known.versions.insert(name, version);
                    }
                }
                Err(reason) => {
                    known.failure = Some(reason.clone());
                    return Err(reason);
                }
            }
        }
        Ok(newer_versions(installed, &known.versions))
    }
}

impl Known {
    /// Ask the AUR for the current version of each named package. Names the AUR
    /// doesn't know are simply absent from the returned map.
    async fn fetch(&mut self, names: &[String]) -> Result<HashMap<String, String>, String> {
        let client = match &self.client {
            Some(client) => client.clone(),
            None => {
                let client = reqwest::Client::builder()
                    .user_agent(concat!("yay-sys-tray/", env!("CARGO_PKG_VERSION")))
                    .timeout(REQUEST_TIMEOUT)
                    .build()
                    .map_err(|e| format!("Failed to build HTTP client: {e}"))?;
                self.client.insert(client).clone()
            }
        };

        let mut versions = HashMap::new();
        for chunk in names.chunks(BATCH_SIZE) {
            // POST rather than GET: the query form has no practical length limit,
            // so package counts never need a second encoding strategy.
            let form: Vec<(&str, &str)> = chunk.iter().map(|n| ("arg[]", n.as_str())).collect();
            let response = client
                .post(RPC_URL)
                .form(&form)
                .send()
                .await
                .map_err(|e| format!("AUR request failed: {e}"))?;

            let status = response.status();
            if !status.is_success() {
                return Err(format!("AUR returned HTTP {status}"));
            }

            let body: RpcResponse = response
                .json()
                .await
                .map_err(|e| format!("AUR returned unreadable JSON: {e}"))?;

            if body.kind == "error" {
                let msg = body.error.unwrap_or_else(|| "unknown error".to_string());
                return Err(format!("AUR error: {msg}"));
            }

            for pkg in body.results {
                versions.insert(pkg.name, pkg.version);
            }
        }
        Ok(versions)
    }
}

fn newer_versions(
    installed: Vec<(String, String)>,
    latest: &HashMap<String, Option<String>>,
) -> Vec<UpdateInfo> {
    let mut updates = Vec::new();
    for (name, current) in installed {
        // Foreign packages the AUR doesn't have (locally built packages, debug
        // packages split off during a build) have nothing to be compared
        // against, so they're not out of date.
        let Some(Some(available)) = latest.get(&name) else {
            continue;
        };
        if vercmp(available, &current) != Ordering::Greater {
            continue;
        }
        updates.push(UpdateInfo {
            url: format!("https://aur.archlinux.org/packages/{name}"),
            repository: AUR_REPO.to_string(),
            ..UpdateInfo::new(&name, &current, available)
        });
    }
    updates.sort_by(|a, b| a.package.cmp(&b.package));
    updates
}

/// Compare two pacman version strings, following libalpm's `alpm_pkg_vercmp`.
///
/// Ported instead of shelling out to `vercmp` so a check doesn't spawn a
/// process per installed package, and so the rules are pinned by the tests
/// below instead of by another program's output.
fn vercmp(a: &str, b: &str) -> Ordering {
    if a == b {
        return Ordering::Equal;
    }

    let (epoch_a, ver_a, rel_a) = parse_evr(a);
    let (epoch_b, ver_b, rel_b) = parse_evr(b);

    match rpmvercmp(epoch_a, epoch_b) {
        Ordering::Equal => {}
        ord => return ord,
    }
    match rpmvercmp(ver_a, ver_b) {
        Ordering::Equal => {}
        ord => return ord,
    }
    // A missing pkgrel compares equal to any pkgrel: libalpm treats "1.0" and
    // "1.0-2" as the same version rather than guessing a default.
    match (rel_a, rel_b) {
        (Some(x), Some(y)) => rpmvercmp(x, y),
        _ => Ordering::Equal,
    }
}

/// Split `[epoch:]version[-pkgrel]`. Unlike RPM, alpm always assumes an epoch,
/// defaulting to "0"; only a leading run of digits followed by `:` counts.
fn parse_evr(evr: &str) -> (&str, &str, Option<&str>) {
    let digits = evr
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(evr.len());

    let (epoch, rest) = if evr[digits..].starts_with(':') {
        let epoch = &evr[..digits];
        (if epoch.is_empty() { "0" } else { epoch }, &evr[digits + 1..])
    } else {
        ("0", evr)
    };

    // The pkgrel is whatever follows the *last* hyphen, so hyphens inside a
    // version string stay part of the version.
    match rest.rfind('-') {
        Some(i) => (epoch, &rest[..i], Some(&rest[i + 1..])),
        None => (epoch, rest, None),
    }
}

/// Segment-wise version comparison, ported from libalpm's `rpmvercmp`.
///
/// Both strings are walked in lockstep, one all-digit or all-alphabetic segment
/// at a time, with the separators between segments compared by length.
fn rpmvercmp(a: &str, b: &str) -> Ordering {
    if a == b {
        return Ordering::Equal;
    }

    let (x, y) = (a.as_bytes(), b.as_bytes());
    let (mut i, mut j) = (0usize, 0usize);

    while i < x.len() && j < y.len() {
        let (sep_x, sep_y) = (i, j);
        while i < x.len() && !x[i].is_ascii_alphanumeric() {
            i += 1;
        }
        while j < y.len() && !y[j].is_ascii_alphanumeric() {
            j += 1;
        }

        // One side ran out of segments; the tail check after the loop decides.
        if i >= x.len() || j >= y.len() {
            break;
        }

        // Separator runs of different lengths end the comparison: the shorter
        // run sorts first, so "1.a" < "1..a".
        match (i - sep_x).cmp(&(j - sep_y)) {
            Ordering::Equal => {}
            ord => return ord,
        }

        let (start_x, start_y) = (i, j);
        let numeric = x[i].is_ascii_digit();
        if numeric {
            while i < x.len() && x[i].is_ascii_digit() {
                i += 1;
            }
            while j < y.len() && y[j].is_ascii_digit() {
                j += 1;
            }
        } else {
            while i < x.len() && x[i].is_ascii_alphabetic() {
                i += 1;
            }
            while j < y.len() && y[j].is_ascii_alphabetic() {
                j += 1;
            }
        }

        // The two segments are of different types, leaving one of them empty.
        // A numeric segment always outranks an alphabetic one, so "1.10" beats
        // "1.a" but "1.a" loses to "1.10".
        if j == start_y {
            return if numeric {
                Ordering::Greater
            } else {
                Ordering::Less
            };
        }

        let (mut seg_x, mut seg_y) = (&x[start_x..i], &y[start_y..j]);
        if numeric {
            // Leading zeros carry no value, and once they're gone the longer
            // digit run is the larger number.
            while seg_x.first() == Some(&b'0') {
                seg_x = &seg_x[1..];
            }
            while seg_y.first() == Some(&b'0') {
                seg_y = &seg_y[1..];
            }
            match seg_x.len().cmp(&seg_y.len()) {
                Ordering::Equal => {}
                ord => return ord,
            }
        }
        // Equal-length digit runs and alphabetic runs both compare bytewise.
        match seg_x.cmp(seg_y) {
            Ordering::Equal => {}
            ord => return ord,
        }
    }

    // Every segment matched so far, so whatever is left over decides. Both
    // empty means the two differed only in their separators.
    let (rest_x, rest_y) = (x.get(i).copied(), y.get(j).copied());
    if rest_x.is_none() && rest_y.is_none() {
        return Ordering::Equal;
    }

    // A leftover alphabetic tail never beats an empty one, because it reads as
    // a pre-release marker: "1.0" is newer than "1.0a", but "1.0.1" is newer
    // than "1.0".
    let is_alpha = |c: Option<u8>| c.is_some_and(|c| c.is_ascii_alphabetic());
    if (rest_x.is_none() && !is_alpha(rest_y)) || is_alpha(rest_x) {
        Ordering::Less
    } else {
        Ordering::Greater
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmp(a: &str, b: &str) -> i32 {
        match vercmp(a, b) {
            Ordering::Less => -1,
            Ordering::Equal => 0,
            Ordering::Greater => 1,
        }
    }

    #[test]
    fn compares_simple_versions() {
        assert_eq!(cmp("1.0-1", "1.0-1"), 0);
        assert_eq!(cmp("1.0-1", "1.0-2"), -1);
        assert_eq!(cmp("1.1-1", "1.0-1"), 1);
        assert_eq!(cmp("1.0.1-1", "1.0-1"), 1);
    }

    #[test]
    fn compares_numeric_segments_as_numbers() {
        assert_eq!(cmp("1.10-1", "1.9-1"), 1);
        assert_eq!(cmp("1.09-1", "1.9-1"), 0);
        assert_eq!(cmp("2.1.220-1", "2.1.216-1"), 1);
        assert_eq!(cmp("30.0.0-1", "29.33.0-1"), 1);
    }

    #[test]
    fn numeric_segments_outrank_alpha_segments() {
        assert_eq!(cmp("1.1-1", "1.a-1"), 1);
        assert_eq!(cmp("1.a-1", "1.1-1"), -1);
    }

    #[test]
    fn trailing_alpha_segment_loses_to_no_segment() {
        // A trailing alpha reads as a pre-release marker, so it is older than
        // the bare version — but a trailing numeric segment is newer.
        assert_eq!(cmp("1.0a-1", "1.0-1"), -1);
        assert_eq!(cmp("1.0-1", "1.0a-1"), 1);
        assert_eq!(cmp("1.0.1-1", "1.0-1"), 1);
    }

    #[test]
    fn epoch_beats_version() {
        assert_eq!(cmp("1:1.0-1", "2.0-1"), 1);
        assert_eq!(cmp("1:29.7.1-1", "29.7.2-1"), 1);
        assert_eq!(cmp("1:1.0-1", "2:1.0-1"), -1);
        assert_eq!(cmp("1:1.0-1", "1.0-1"), 1);
    }

    #[test]
    fn missing_pkgrel_compares_equal() {
        assert_eq!(cmp("1.0", "1.0-1"), 0);
        assert_eq!(cmp("1.0-1", "1.0"), 0);
        assert_eq!(cmp("1.0", "1.1-1"), -1);
    }

    #[test]
    fn handles_vcs_and_separator_forms() {
        assert_eq!(cmp("r120.abc1234-1", "r99.abc1234-1"), 1);
        assert_eq!(cmp("1.0.r5.g1234567-1", "1.0.r4.g1234567-1"), 1);
        assert_eq!(cmp("1.0_beta-1", "1.0-1"), 1);
        assert_eq!(cmp("1..a", "1.a"), 1);
    }

    #[test]
    fn parses_foreign_package_list() {
        let out = "ai-memory-bin 1.17.1-1\nclaude-code 2.1.216-1\nyay-bin 13.0.1-1\n";
        let pkgs = parse_foreign_packages(out).unwrap();
        assert_eq!(pkgs.len(), 3);
        assert_eq!(pkgs[0], ("ai-memory-bin".to_string(), "1.17.1-1".to_string()));
        assert_eq!(pkgs[2], ("yay-bin".to_string(), "13.0.1-1".to_string()));
    }

    #[test]
    fn no_matches_is_not_reported_as_failure() {
        // pacman exits 1 when nothing matched. On a machine with no AUR
        // packages that is the healthy state, so it must not surface as an
        // error — the caller confirms it against the local database instead.
        assert_eq!(interpret_qm_output(Some(1), ""), QmOutcome::NoMatches);
    }

    #[test]
    fn warnings_on_a_healthy_system_are_not_failures() {
        // pacman warns on stderr about un-synced repos while exiting normally.
        // Treating stderr as the failure signal would report those machines as
        // broken forever, so classification ignores it entirely.
        let out = "ai-memory-bin 1.17.1-1\n";
        assert_eq!(
            interpret_qm_output(Some(0), out),
            QmOutcome::Packages(vec![("ai-memory-bin".into(), "1.17.1-1".into())])
        );
    }

    #[test]
    fn signal_death_is_a_failure_not_an_empty_result() {
        // A killed pacman leaves no exit code and no stderr. Without this case
        // it would read as "no AUR packages" — a silent zero.
        assert!(matches!(
            interpret_qm_output(None, ""),
            QmOutcome::Failed(_)
        ));
        assert!(matches!(
            interpret_qm_output(Some(4), ""),
            QmOutcome::Failed(_)
        ));
    }

    #[test]
    fn unparseable_output_errors_rather_than_reading_as_empty() {
        // If pacman -Qm ever grows a column, the check must say so instead of
        // quietly reporting zero AUR updates.
        let out = "ai-memory-bin 1.17.1-1 [installed as dependency]\n";
        assert!(matches!(
            interpret_qm_output(Some(0), out),
            QmOutcome::Failed(_)
        ));
    }

    #[test]
    fn a_single_bad_line_fails_the_whole_read() {
        // Dropping just the unparseable line would hide that one package from
        // the comparison, which looks identical to it being up to date.
        let out = "good-pkg 1.0-1\nweird line here that is wrong\nother-pkg 2.0-1\n";
        assert!(parse_foreign_packages(out).is_err());
    }

    #[test]
    fn rejects_non_package_lines() {
        // Warnings and anything that isn't two columns of package-shaped text
        // must never become a fake package name.
        for out in [
            "warning: database file for 'x' does not exist\n",
            "pkg 1.0-1 extra\n",
            "$(rm -rf) 1.0-1\n",
        ] {
            assert!(parse_foreign_packages(out).is_err(), "accepted: {out:?}");
        }
    }

    #[test]
    fn blank_lines_are_ignored() {
        let out = "\nai-memory-bin 1.17.1-1\n\n";
        assert_eq!(
            parse_foreign_packages(out).unwrap(),
            vec![("ai-memory-bin".to_string(), "1.17.1-1".to_string())]
        );
    }

    fn installed(packages: &[(&str, &str)]) -> Vec<(String, String)> {
        packages.iter().map(|(n, v)| (n.to_string(), v.to_string())).collect()
    }

    #[test]
    fn only_newer_aur_versions_are_updates() {
        let aur = AurLookup::answering(
            &[("newer", Some("2.0-1")), ("same", Some("1.0-1")), ("local-build", None)],
            None,
        );
        let updates = tauri::async_runtime::block_on(aur.updates_for(installed(&[
            ("newer", "1.0-1"),
            ("same", "1.0-1"),
            ("local-build", "1.0-1"),
        ])))
        .unwrap();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].package, "newer");
        assert!(updates[0].is_aur());
    }

    #[test]
    fn an_outage_is_reported_to_every_host_that_asks() {
        // The second host must not wait out its own timeout, nor read as having
        // no AUR updates.
        let aur = AurLookup::answering(&[], Some("AUR returned HTTP 503"));
        for _ in 0..2 {
            let result =
                tauri::async_runtime::block_on(aur.updates_for(installed(&[("a", "1.0-1")])));
            assert_eq!(result.unwrap_err(), "AUR returned HTTP 503");
        }
    }

    #[test]
    fn a_host_without_foreign_packages_needs_no_answer() {
        let aur = AurLookup::answering(&[], Some("AUR returned HTTP 503"));
        let result = tauri::async_runtime::block_on(aur.updates_for(Vec::new()));
        assert!(result.unwrap().is_empty());
    }
}
