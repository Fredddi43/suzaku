use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub device_id: String,
    pub name: String,
    pub platform: String,
    pub public_key_hex: String,
    pub paired_at_ms: i64,
    pub last_seen_ms: Option<i64>,
    pub revoked: bool,
}

/// Short-lived QR / QuickConnect pairing ticket (D8).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingTicket {
    pub version: u8,
    pub daemon_node_id: String,
    pub relay_url: Option<String>,
    pub https_fallback_url: Option<String>,
    pub challenge_token: String,
    pub expires_at_ms: i64,
}
