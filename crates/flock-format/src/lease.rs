//! A writer lease's value: which device holds a folder, with a
//! heartbeat. The taking, renewing and releasing rules are `flock-store`'s.

use crate::envelope::Envelope;
use crate::json::{Json, ObjectBuilder};
use crate::time::{iso8601, parse_iso8601};

pub const KIND: &str = "lease";
pub const FILE_NAME: &str = "lease.json";

/// How often a holder heartbeats, and how long after its last heartbeat its lease is abandoned. The holder writes the
/// window into the lease (`stale_after`) and readers go by it, so each kind of lease can allow for a sync client that
/// delivers heartbeats late, and a later build can change its timing without older readers misjudging it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timing {
    /// Seconds between heartbeats.
    pub heartbeat: i64,
    /// Seconds after the last heartbeat that the lease is abandoned.
    pub stale_after: i64,
}

impl Timing {
    /// Library-wide restructuring by a Mac (`lease.json` at the top).
    pub const RESTRUCTURING: Timing = Timing { heartbeat: 30, stale_after: 15 * 60 };
    /// A browse index or base layer.
    pub const BROWSE_INDEX: Timing = Timing { heartbeat: 5 * 60, stale_after: 45 * 60 };
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lease {
    pub device: String,
    pub device_name: String,
    pub operation: String,
    pub started_at: i64,
    pub heartbeat_at: i64,
    /// Seconds after `heartbeat_at` that the lease is abandoned, as the holder set it.
    pub stale_after: i64,
}

/// The longest window a reader honors, whatever a holder wrote: a lease no heartbeat has renewed for a day is
/// abandoned, so a damaged or careless value can't hold a lease forever.
pub const MAX_STALE_AFTER: i64 = 24 * 60 * 60;

impl Lease {
    pub fn is_live(&self, now: i64) -> bool {
        now - self.heartbeat_at < self.stale_after.min(MAX_STALE_AFTER)
    }

    /// This lease given back but left in its file: its last heartbeat at the start of 1970, so every reader takes it
    /// as abandoned, however far apart two devices' clocks are.
    pub fn ended(&self) -> Lease {
        Lease { heartbeat_at: 0, ..self.clone() }
    }

    pub fn is_ended(&self) -> bool {
        self.heartbeat_at <= 0
    }

    pub fn to_json(&self) -> Json {
        ObjectBuilder::new()
            .set("device", &self.device)
            .set("deviceName", &self.device_name)
            .set("operation", &self.operation)
            .set("startedAt", iso8601(self.started_at))
            .set("heartbeatAt", iso8601(self.heartbeat_at))
            .set("staleAfter", self.stale_after)
            .build()
    }

    /// Nil for a value that isn't a whole lease, `staleAfter` included: the file is then unreadable, and taking the
    /// lease moves it aside.
    pub fn from_json(value: &Json) -> Option<Lease> {
        let text = |key: &str| value.get(key).and_then(Json::as_str);
        Some(Lease {
            device: text("device")?.into(),
            device_name: text("deviceName")?.into(),
            operation: text("operation")?.into(),
            started_at: parse_iso8601(text("startedAt")?)?,
            heartbeat_at: parse_iso8601(text("heartbeatAt")?)?,
            stale_after: value.get("staleAfter").and_then(Json::as_f64).filter(|s| s.is_finite() && *s > 0.0)? as i64,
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
