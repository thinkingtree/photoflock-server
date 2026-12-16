//! Bonjour: the helper advertises `_photoflock._tcp` with its helper ID in the TXT record, so a device finds it after
//! the NAS's address changes. It works only where the helper's multicast reaches the LAN: in a container, that takes
//! host networking (`network_mode: host`); on a bridge network the advertisement stays inside Docker, and devices use
//! the addresses in the helper's device file instead.

use mdns_sd::{ServiceDaemon, ServiceInfo};

pub const SERVICE_TYPE: &str = "_photoflock._tcp.local.";

/// Advertises the API's `port` under `name` until the returned daemon is dropped.
pub fn advertise(name: &str, helper: &str, port: u16) -> Result<ServiceDaemon, String> {
    let daemon = ServiceDaemon::new().map_err(|e| e.to_string())?;
    let short: String = helper.chars().filter(|c| c.is_ascii_alphanumeric()).take(12).collect();
    let host = format!("photoflock-{short}.local.");
    let protocol = flock_protocol::PROTOCOL.to_string();
    let properties = [("helper", helper), ("protocol", protocol.as_str())];
    let info = ServiceInfo::new(SERVICE_TYPE, name, &host, "", port, &properties[..]).map_err(|e| e.to_string())?.enable_addr_auto();
    daemon.register(info).map_err(|e| e.to_string())?;
    Ok(daemon)
}
