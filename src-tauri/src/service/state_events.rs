//! The store holds full, immutable-at-publication snapshots. Only the field
//! being replaced crosses IPC, except when a profile is created or reset.
use serde_json::{json, Value};

pub(super) enum Change<'a> {
    Full,
    Status { reset: bool },
    Field(&'a str),
    SlurmMeta(&'a Value),
    SlurmIndices(&'a Value),
}

pub(super) struct StateEvents {
    incremental: bool,
    // Monotonic across all profiles, including re-use of a deleted profile ID.
    // Each delta also names that profile's exact preceding revision.
    next: u64,
}

pub(super) fn initial(profile: &Value) -> Value {
    let mut state = crate::model::blank_state(profile);
    state["revision"] = json!(0);
    state
}

impl StateEvents {
    pub(super) fn new(incremental: bool) -> Self {
        Self {
            incremental,
            next: 0,
        }
    }

    pub(super) fn encode(&mut self, state: &mut Value, change: Change<'_>) -> Value {
        let base = state["revision"].as_u64().unwrap_or(0);
        self.next += 1;
        state["revision"] = json!(self.next);
        if !self.incremental || matches!(change, Change::Full) {
            return state.clone();
        }
        let mut packet = json!({
            "profileId": state["profileId"],
            "baseRevision": base,
            "revision": self.next,
            "changes": {}
        });
        match change {
            Change::Field(name) => packet["changes"][name] = state[name].clone(),
            Change::SlurmMeta(metadata) => packet["slurmMeta"] = metadata.clone(),
            Change::SlurmIndices(indices) => packet["slurmIndices"] = indices.clone(),
            Change::Status { reset } => {
                packet["changes"]["status"] = state["status"].clone();
                packet["changes"]["error"] = state["error"].clone();
                // Reset polling metadata without resending the retained GPU cards and jobs.
                if reset {
                    packet["resetPolling"] = json!(true);
                }
            }
            Change::Full => unreachable!(),
        }
        packet
    }
}

/// Detached tools depend only on their connection. Their events are always
/// self-contained so skipped monitor revisions never create a gap to recover.
pub(crate) fn detached_state(packet: &Value) -> Option<Value> {
    let fields = packet.get("changes").unwrap_or(packet);
    let status = fields.get("status")?.as_str()?;
    Some(json!({
        "profileId": packet["profileId"],
        "revision": packet["revision"],
        "status": status,
        "error": fields["error"],
        "gpu": {"status":"unknown", "cards":[], "idleCount":0, "total":0, "intervalSec":0},
        "events": [], "tunnels": []
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deltas_follow_each_profile_and_detached_tools_only_observe_connection_changes() {
        let mut events = StateEvents::new(true);
        let mut a = initial(&json!({"id":"a"}));
        let mut b = initial(&json!({"id":"b"}));
        assert_eq!(a["revision"], 0);
        a["slurm"]["jobs"] = json!([{"name":"private task"}]);
        a["gpu"]["cards"] = json!([{"index":1}]);
        let gpu = events.encode(&mut a, Change::Field("gpu"));
        assert_eq!(gpu["baseRevision"], 0);
        assert_eq!(gpu["changes"], json!({"gpu":a["gpu"]}));
        assert!(detached_state(&gpu).is_none());

        let other = events.encode(&mut b, Change::Full);
        a["status"] = json!("connected");
        let status = events.encode(&mut a, Change::Status { reset: false });
        assert_eq!(status["baseRevision"], gpu["revision"]);
        assert!(status["revision"].as_u64() > other["revision"].as_u64());
        assert_eq!(detached_state(&status), detached_state(&a));
        let detached = detached_state(&status).unwrap();
        assert!(detached.get("slurm").is_none());
        assert_eq!(detached["gpu"]["cards"], json!([]));

        a["status"] = json!("disconnected");
        let reset = events.encode(&mut a, Change::Status { reset: true });
        assert_eq!(reset["resetPolling"], true);
        assert!(reset["changes"].get("slurm").is_none());
        let full = events.encode(&mut a, Change::Full);
        assert_eq!(full, a);
        assert!(full["revision"].as_u64() > reset["revision"].as_u64());
    }
}
