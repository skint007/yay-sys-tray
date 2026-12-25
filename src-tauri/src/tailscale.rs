//! Which remote hosts exist, according to Tailscale.

use crate::ssh::run_bounded;
use std::collections::BTreeSet;
use tokio::process::Command;

/// `tailscale status` answers from the local daemon, so it is instant or stuck.
const STATUS_LIMIT: std::time::Duration = std::time::Duration::from_secs(10);

async fn status() -> Result<serde_json::Value, String> {
    let mut command = Command::new("tailscale");
    command.args(["status", "--json"]);
    let output = run_bounded(command, None, STATUS_LIMIT)
        .await
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::TimedOut => "tailscale status did not answer".to_string(),
            _ => format!("could not run tailscale: {e}"),
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(match stderr.trim() {
            "" => "tailscale status failed".to_string(),
            detail => detail.to_string(),
        });
    }
    serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("tailscale status was unreadable: {e}"))
}

fn peers(status: &serde_json::Value) -> impl Iterator<Item = &serde_json::Value> {
    status
        .get("Peer")
        .and_then(|p| p.as_object())
        .into_iter()
        .flat_map(|peers| peers.values())
}

/// A peer's tags, without their `tag:` prefix.
fn tags(peer: &serde_json::Value) -> impl Iterator<Item = &str> {
    peer.get("Tags")
        .and_then(|t| t.as_array())
        .into_iter()
        .flatten()
        .filter_map(|t| t.as_str())
        .map(|t| t.strip_prefix("tag:").unwrap_or(t))
}

/// Every tag in use on the tailnet, for the settings dialog to offer.
pub async fn discover_all_tags() -> Vec<String> {
    let Ok(status) = status().await else {
        return Vec::new();
    };
    let all: BTreeSet<&str> = peers(&status).flat_map(tags).collect();
    all.into_iter().map(String::from).collect()
}

/// Online peers carrying ALL of the given tags, sorted by name.
///
/// An error means the tailnet could not be queried, which is not the same as an
/// empty result: "no remote hosts" would otherwise be claimed for an
/// unreachable tailnet.
pub async fn discover_peers(required: &[String]) -> Result<Vec<String>, String> {
    matching_peers(&status().await?, required)
}

fn matching_peers(
    status: &serde_json::Value,
    required: &[String],
) -> Result<Vec<String>, String> {
    // A stopped or logged-out tailnet answers with perfectly valid JSON and no
    // peers at all. An absent field is left alone: it means an unfamiliar
    // output shape, and refusing to discover anything on that basis would be
    // worse.
    if let Some(state) = status.get("BackendState").and_then(|s| s.as_str()) {
        if state != "Running" {
            return Err(format!("Tailscale is not running ({state})"));
        }
    }

    let mut hostnames: Vec<String> = peers(status)
        .filter(|peer| peer.get("Online").and_then(|o| o.as_bool()) == Some(true))
        .filter(|peer| required.iter().all(|r| tags(peer).any(|t| t == r)))
        .filter_map(|peer| peer.get("HostName").and_then(|h| h.as_str()))
        .filter(|hostname| !hostname.is_empty())
        .map(String::from)
        .collect();
    hostnames.sort();
    // Results are keyed by hostname, so two peers sharing one are one host.
    hostnames.dedup();
    Ok(hostnames)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn required(tags: &[&str]) -> Vec<String> {
        tags.iter().map(|t| t.to_string()).collect()
    }

    #[test]
    fn finds_online_peers_carrying_every_tag() {
        let status = json!({ "BackendState": "Running", "Peer": {
            "a": { "HostName": "web", "Online": true, "Tags": ["tag:server", "tag:arch"] },
            "b": { "HostName": "db", "Online": true, "Tags": ["tag:arch", "tag:server"] },
            "c": { "HostName": "asleep", "Online": false, "Tags": ["tag:arch", "tag:server"] },
            "d": { "HostName": "debian", "Online": true, "Tags": ["tag:server"] },
            "e": { "HostName": "phone", "Online": true },
        }});
        assert_eq!(
            matching_peers(&status, &required(&["server", "arch"])).unwrap(),
            vec!["db", "web"]
        );
    }

    #[test]
    fn a_stopped_tailnet_is_an_error_not_an_empty_fleet() {
        let status = json!({ "BackendState": "Stopped" });
        assert!(matching_peers(&status, &required(&["arch"])).is_err());
    }
}
