//! The cluster topology for the infrastructure dashboard
//! (`GET /api/v2/admin/cluster`): which processes run where, in which role
//! and version, when each was last heard from, which worker holds which
//! queue leases, and the addresses the installation sends and receives on.
//!
//! The processes write their own entries (`camelmailer::cluster`); this
//! endpoint only reads. Each node carries the addresses it is known by and
//! hints for settings that are missing (private addresses only, a random
//! container host name). Reserved for administrators of the installation.

use crate::app::{render_store_error, render_success, ApiResponse, ApiState, RequestStart};
use axum::extract::State;
use axum::http::StatusCode;
use camelmailer_core::{ClusterNode, NodeLeases};
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::sync::Arc;

/// How a registered process is doing, from its heartbeat.
pub(crate) fn node_status(
    node: &ClusterNode,
    now: DateTime<Utc>,
    stale_seconds: u32,
) -> &'static str {
    if node.stopped_at.is_some() {
        "stopped"
    } else if (now - node.last_seen_at).num_seconds() <= i64::from(stale_seconds) {
        "live"
    } else {
        "stale"
    }
}

/// The addresses a node is known by: the configured public addresses, else
/// the ones the process detected itself, with where they came from
/// (`configured`, `detected`, or `None` for an entry without either).
pub(crate) fn node_addresses(node: &ClusterNode) -> (Vec<String>, Option<&'static str>) {
    let list = |key: &str| -> Vec<String> {
        node.details[key]
            .as_array()
            .map(|values| {
                values
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };
    let configured = list("public_addresses");
    if !configured.is_empty() {
        return (configured, Some("configured"));
    }
    let detected = list("detected_addresses");
    if !detected.is_empty() {
        return (detected, Some("detected"));
    }
    (Vec::new(), None)
}

/// A host name Docker gives a container by default: the first 12 hex
/// characters of the container id, or the full 64. Deliberately narrow, so
/// a real host name is never flagged.
pub(crate) fn looks_like_container_id(name: &str) -> bool {
    matches!(name.len(), 12 | 64)
        && name
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// What the operator should configure for this node, as `{code, message}`:
/// `private_addresses` when every address it is known by is private,
/// loopback or link-local; `container_host_name` when its name is a random
/// container id and `cluster.node_name` is not set.
pub(crate) fn node_hints(node: &ClusterNode) -> Vec<Value> {
    let mut hints = Vec::new();
    let (addresses, source) = node_addresses(node);
    let parsed: Vec<std::net::IpAddr> = addresses.iter().filter_map(|a| a.parse().ok()).collect();
    if !parsed.is_empty()
        && !parsed
            .iter()
            .any(|ip| camelmailer_core::net::is_public(*ip))
    {
        let message = if source == Some("configured") {
            format!(
                "cluster.public_addresses lists only private addresses ({}). List the addresses receivers see, \
                 in the config file or in the env variable CAMELMAILER_PUBLIC_ADDRESSES.",
                addresses.join(", ")
            )
        } else {
            format!(
                "This host only knows private addresses ({}), as inside a Docker network. Set \
                 cluster.public_addresses (env CAMELMAILER_PUBLIC_ADDRESSES) to the addresses receivers see.",
                addresses.join(", ")
            )
        };
        hints.push(json!({ "code": "private_addresses", "message": message }));
    }
    let configured_name = node.details["node_name_configured"].as_bool() == Some(true);
    if !configured_name && looks_like_container_id(&node.node_name) {
        hints.push(json!({
            "code": "container_host_name",
            "message": "The host name looks like a container id, which changes with every new \
                        container. Set cluster.node_name (env CAMELMAILER_NODE_NAME) to keep one \
                        entry per host.",
        }));
    }
    hints
}

fn leases_json(leases: Option<&NodeLeases>, now: DateTime<Utc>) -> Value {
    let leases = leases.cloned().unwrap_or_default();
    json!({
        "queued_messages": leases.queued_messages,
        "webhook_requests": leases.webhook_requests,
        "lifecycle_events": leases.lifecycle_events,
        "oldest_lock_at": leases.oldest_lock_at,
        "oldest_lock_age_seconds": leases.oldest_lock_at.map(|at| (now - at).num_seconds().max(0)),
    })
}

/// The topology document, built from what the store returned.
pub(crate) fn topology_json(
    config: &camelmailer_config::Config,
    nodes: &[ClusterNode],
    leases: &[NodeLeases],
    pools: Vec<Value>,
    now: DateTime<Utc>,
) -> Value {
    let stale = config.cluster.node_stale_seconds;
    let mut live_versions = BTreeSet::new();
    let nodes_json: Vec<Value> = nodes
        .iter()
        .map(|node| {
            let status = node_status(node, now, stale);
            if status == "live" {
                live_versions.insert(node.version.clone());
            }
            let held = leases.iter().find(|l| l.locked_by == node.instance_id);
            let (addresses, address_source) = node_addresses(node);
            json!({
                "instance_id": node.instance_id,
                "role": node.role,
                "node_name": node.node_name,
                "version": node.version,
                "status": status,
                "started_at": node.started_at,
                "last_seen_at": node.last_seen_at,
                "seconds_since_seen": (now - node.last_seen_at).num_seconds().max(0),
                "stopped_at": node.stopped_at,
                "details": node.details,
                "addresses": addresses,
                "address_source": address_source,
                "hints": node_hints(node),
                "leases": if node.role == "worker" { leases_json(held, now) } else { Value::Null },
            })
        })
        .collect();
    // Locks held under an id no registered worker has: a worker from before
    // registration existed, or one whose entry was pruned. They are taken
    // over once their lease runs out.
    let unregistered: Vec<Value> = leases
        .iter()
        .filter(|l| !nodes.iter().any(|n| n.instance_id == l.locked_by))
        .map(|l| {
            let mut value = leases_json(Some(l), now);
            value["locked_by"] = json!(l.locked_by);
            value
        })
        .collect();
    json!({
        "cluster": {
            "load_balancer_address": config.cluster.load_balancer(),
            "inbound_hostname": config.cluster.inbound_host(),
            "heartbeat_interval_seconds": config.cluster.heartbeat_interval_seconds,
            "node_stale_seconds": stale,
        },
        "nodes": nodes_json,
        "unregistered_leases": unregistered,
        "versions": live_versions.iter().collect::<Vec<_>>(),
        "mixed_versions": live_versions.len() > 1,
        "ip_pools": pools,
    })
}

/// `GET /api/v2/admin/cluster`.
pub(crate) async fn cluster_show(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
) -> ApiResponse {
    let store = &state.store;
    let result = async {
        let nodes = store.list_cluster_nodes().await?;
        let leases = store.cluster_leases().await?;
        let mut pools = Vec::new();
        for pool in store.list_ip_pools().await? {
            let addresses = store.list_ip_addresses(pool.id).await?;
            pools.push(json!({
                "id": pool.id,
                "name": pool.name,
                "default": pool.default,
                "address_family": pool.address_family,
                "addresses": addresses.iter().map(|a| json!({
                    "id": a.id,
                    "ipv4": a.ipv4,
                    "ipv6": a.ipv6,
                    "hostname": a.hostname,
                    "priority": a.priority,
                })).collect::<Vec<_>>(),
            }));
        }
        Ok::<_, camelmailer_core::StoreError>((nodes, leases, pools))
    }
    .await;
    match result {
        Ok((nodes, leases, pools)) => render_success(
            Some(&start),
            StatusCode::OK,
            topology_json(&state.config, &nodes, &leases, pools, Utc::now()),
        ),
        Err(error) => render_store_error(Some(&start), error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: &str, role: &str, version: &str, seen_ago: i64, stopped: bool) -> ClusterNode {
        let now = Utc::now();
        ClusterNode {
            instance_id: id.into(),
            role: role.into(),
            node_name: "mail-1".into(),
            version: version.into(),
            details: json!({}),
            started_at: now - chrono::Duration::hours(1),
            last_seen_at: now - chrono::Duration::seconds(seen_ago),
            stopped_at: stopped.then_some(now),
        }
    }

    #[test]
    fn status_follows_the_heartbeat() {
        let now = Utc::now();
        assert_eq!(
            node_status(&node("a", "web", "1", 10, false), now, 90),
            "live"
        );
        assert_eq!(
            node_status(&node("a", "web", "1", 200, false), now, 90),
            "stale"
        );
        assert_eq!(
            node_status(&node("a", "web", "1", 10, true), now, 90),
            "stopped"
        );
    }

    #[test]
    fn leases_map_to_workers_and_versions_are_compared_among_live_nodes() {
        let config = camelmailer_config::Config::default();
        let nodes = vec![
            node("worker-1", "worker", "0.15.0", 5, false),
            node("smtp-1", "smtp", "0.14.0", 5, false),
            node("worker-old", "worker", "0.13.0", 5000, false),
        ];
        let leases = vec![
            NodeLeases {
                locked_by: "worker-1".into(),
                queued_messages: 3,
                webhook_requests: 1,
                lifecycle_events: 0,
                oldest_lock_at: Some(Utc::now()),
            },
            NodeLeases {
                locked_by: "worker-gone".into(),
                queued_messages: 2,
                ..NodeLeases::default()
            },
        ];
        let doc = topology_json(&config, &nodes, &leases, vec![], Utc::now());
        assert_eq!(doc["nodes"][0]["leases"]["queued_messages"], 3);
        assert_eq!(doc["nodes"][1]["leases"], Value::Null);
        assert_eq!(doc["nodes"][2]["status"], "stale");
        assert_eq!(doc["unregistered_leases"][0]["locked_by"], "worker-gone");
        assert_eq!(doc["mixed_versions"], true, "0.15.0 and 0.14.0 are live");
        assert_eq!(doc["versions"], json!(["0.14.0", "0.15.0"]));
    }

    fn with_details(mut node: ClusterNode, details: Value, name: &str) -> ClusterNode {
        node.details = details;
        node.node_name = name.into();
        node
    }

    #[test]
    fn container_ids_are_recognised_narrowly() {
        assert!(looks_like_container_id("3f4e5a6b7c8d"));
        assert!(looks_like_container_id(&"a".repeat(64)));
        assert!(!looks_like_container_id("mail-1"));
        assert!(!looks_like_container_id("3F4E5A6B7C8D"));
        assert!(!looks_like_container_id("deadbeef"));
        assert!(!looks_like_container_id("3f4e5a6b7c8g"));
    }

    #[test]
    fn a_docker_node_gets_hints_for_its_addresses_and_name() {
        let base = node("web-1", "web", "1", 5, false);
        let docker = with_details(
            base.clone(),
            json!({ "public_addresses": [], "detected_addresses": ["172.18.0.5"] }),
            "3f4e5a6b7c8d",
        );
        let (addresses, source) = node_addresses(&docker);
        assert_eq!(addresses, vec!["172.18.0.5"]);
        assert_eq!(source, Some("detected"));
        let codes: Vec<Value> = node_hints(&docker)
            .iter()
            .map(|h| h["code"].clone())
            .collect();
        assert_eq!(
            codes,
            vec![json!("private_addresses"), json!("container_host_name")]
        );
        assert!(node_hints(&docker)[0]["message"]
            .as_str()
            .unwrap()
            .contains("CAMELMAILER_PUBLIC_ADDRESSES"));

        // Configured: public addresses win and a configured name is kept.
        let configured = with_details(
            base.clone(),
            json!({
                "public_addresses": ["49.13.35.233"],
                "detected_addresses": ["172.18.0.5"],
                "node_name_configured": true,
            }),
            "3f4e5a6b7c8d",
        );
        assert_eq!(node_addresses(&configured).1, Some("configured"));
        assert!(node_hints(&configured).is_empty());

        // A host without any address information (an entry from before
        // detection existed) gets no address hint.
        let old = with_details(base, json!({}), "mail-1");
        assert_eq!(node_addresses(&old), (Vec::new(), None));
        assert!(node_hints(&old).is_empty());
    }

    #[test]
    fn the_topology_carries_addresses_and_hints_per_node() {
        let config = camelmailer_config::Config::default();
        let nodes = vec![with_details(
            node("smtp-1", "smtp", "1", 5, false),
            json!({ "detected_addresses": ["10.0.0.4", "fd00::4"] }),
            "mail-1",
        )];
        let doc = topology_json(&config, &nodes, &[], vec![], Utc::now());
        assert_eq!(doc["nodes"][0]["addresses"], json!(["10.0.0.4", "fd00::4"]));
        assert_eq!(doc["nodes"][0]["address_source"], "detected");
        assert_eq!(doc["nodes"][0]["hints"][0]["code"], "private_addresses");
    }
}
