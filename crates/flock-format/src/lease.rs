//! A writer lease's value: which device holds a folder, with a
//! heartbeat. The taking, renewing and releasing rules are `flock-store`'s.

use crate::envelope::Envelope;
use crate::json::{Json, ObjectBuilder};
use crate::time::{iso8601, parse_iso8601};

pub const KIND: &str = "lease";
pub const FILE_NAME: &str = "lease.json";
/// Seconds between heartbeats.
pub const HEARTBEAT: i64 = 30;
/// A lease whose heartbeat is this old is abandoned.
pub const STALE_AFTER: i64 = 5 * 60;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lease {
    pub device: String,
    pub device_name: String,
    pub operation: String,
    pub started_at: i64,
    pub heartbeat_at: i64,
}

impl Lease {
    pub fn is_live(&self, now: i64) -> bool {
        now - self.heartbeat_at < STALE_AFTER
    }

    pub fn to_json(&self) -> Json {
        ObjectBuilder::new()
            .set("device", &self.device)
            .set("deviceName", &self.device_name)
            .set("operation", &self.operation)
            .set("startedAt", iso8601(self.started_at))
            .set("heartbeatAt", iso8601(self.heartbeat_at))
            .build()
    }

    pub fn from_json(value: &Json) -> Option<Lease> {
        let text = |key: &str| value.get(key).and_then(Json::as_str);
        Some(Lease {
            device: text("device")?.into(),
            device_name: text("deviceName")?.into(),
            operation: text("operation")?.into(),
            started_at: parse_iso8601(text("startedAt")?)?,
            heartbeat_at: parse_iso8601(text("heartbeatAt")?)?,
        })
    }

    /// The lease's file, as the app writes a lease when it takes or renews one.
    pub fn envelope(&self, revision: i64, now: i64) -> Envelope {
        Envelope::new(KIND, &self.device, revision, now, &self.device, self.to_json())
    }

    pub fn from_envelope(envelope: &Envelope) -> Option<Lease> {
        Self::from_json(&envelope.value)
    }
}
