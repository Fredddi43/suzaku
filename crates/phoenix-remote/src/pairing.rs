//! Short-lived QR / QuickConnect pairing ticket generation and verification.

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use phoenix_core::{PhoenixError, Result};
use phoenix_protocol::PairingTicket;

/// Default challenge lifetime: 5 minutes.
pub const DEFAULT_TTL_MS: i64 = 5 * 60 * 1000;
const URI_SCHEME: &str = "phoenix-pair://";
const QR_SCHEME: &str = "phoenix-pair-b64://";

#[cfg(windows)]
#[link(name = "bcrypt")]
unsafe extern "system" {
    fn BCryptGenRandom(
        h_algorithm: *mut core::ffi::c_void,
        pb_buffer: *mut u8,
        cb_buffer: u32,
        dw_flags: u32,
    ) -> i32;
}

/// Issues and redeems short-lived pairing challenges.
///
/// Challenges live in an in-memory map keyed by their (unpredictable) token and
/// are single-use: redemption removes the ticket, so a replayed token is
/// rejected. Expired challenges are purged on every mint and redeem.
pub struct PairingManager {
    key: [u8; 32],
    counter: u64,
    challenges: HashMap<String, PairingTicket>,
}

impl PairingManager {
    /// Create a manager whose challenge tokens are keyed by a fresh 256-bit
    /// secret drawn from the operating system's cryptographic RNG. Fails
    /// closed with an error when no OS randomness source is available.
    pub fn new() -> std::io::Result<Self> {
        let mut key = [0u8; 32];
        os_random_bytes(&mut key)?;
        Ok(Self {
            key,
            counter: 0,
            challenges: HashMap::new(),
        })
    }

    fn mint_token(&mut self) -> String {
        self.counter += 1;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let mut input = [0u8; 16];
        input[0..8].copy_from_slice(&self.counter.to_le_bytes());
        input[8..16].copy_from_slice(&now.to_le_bytes());
        let hash = blake3::keyed_hash(&self.key, &input);
        URL_SAFE_NO_PAD.encode(hash.as_bytes())
    }

    fn purge_expired(&mut self, now_ms: i64) {
        self.challenges.retain(|_, t| now_ms <= t.expires_at_ms);
    }

    /// Mint a new one-time pairing ticket valid for `ttl_ms` from `now_ms`.
    pub fn mint_ticket(
        &mut self,
        daemon_node_id: &str,
        relay_url: Option<String>,
        https_fallback_url: Option<String>,
        now_ms: i64,
        ttl_ms: i64,
    ) -> PairingTicket {
        self.purge_expired(now_ms);
        let token = self.mint_token();
        let ticket = PairingTicket {
            version: 1,
            daemon_node_id: daemon_node_id.to_string(),
            relay_url,
            https_fallback_url,
            challenge_token: token.clone(),
            expires_at_ms: now_ms + ttl_ms,
        };
        self.challenges.insert(token, ticket.clone());
        ticket
    }

    /// Redeem a single-use challenge token, consuming the ticket.
    ///
    /// Rejects expired and already-redeemed tokens with
    /// [`PhoenixError::Unauthorized`].
    pub fn redeem_ticket(&mut self, challenge_token: &str, now_ms: i64) -> Result<PairingTicket> {
        self.purge_expired(now_ms);
        let ticket = self.challenges.remove(challenge_token).ok_or_else(|| {
            PhoenixError::Unauthorized("pairing token expired or already redeemed".into())
        })?;
        if now_ms > ticket.expires_at_ms {
            return Err(PhoenixError::Unauthorized("pairing token expired".into()));
        }
        Ok(ticket)
    }

    /// Number of currently valid, unredeemed challenges.
    pub fn challenge_count(&self) -> usize {
        self.challenges.len()
    }
}

/// Fill `buf` with cryptographically secure random bytes from the operating
/// system's CSPRNG and fail closed when none is reachable: `/dev/urandom` on
/// Unix, `BCryptGenRandom` on Windows.
fn os_random_bytes(buf: &mut [u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Read;
        let mut f = std::fs::File::open("/dev/urandom")?;
        f.read_exact(buf)
    }
    #[cfg(windows)]
    {
        const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;
        // Safety: with BCRYPT_USE_SYSTEM_PREFERRED_RNG the first argument is
        // ignored, and BCryptGenRandom writes exactly `buf.len()` bytes into
        // the provided buffer on success.
        let status = unsafe {
            BCryptGenRandom(
                core::ptr::null_mut(),
                buf.as_mut_ptr(),
                buf.len() as u32,
                BCRYPT_USE_SYSTEM_PREFERRED_RNG,
            )
        };
        if status == 0 {
            Ok(())
        } else {
            Err(std::io::Error::other(format!(
                "BCryptGenRandom failed: 0x{status:x}"
            )))
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        Err(std::io::Error::other(
            "no OS-backed CSPRNG available on this target",
        ))
    }
}

/// Encode a ticket as the compact QR payload (`phoenix-pair-b64://…`).
pub fn encode_pairing_qr_payload(ticket: &PairingTicket) -> Result<String> {
    let json = serde_json::to_string(ticket)
        .map_err(|e| PhoenixError::Protocol(format!("encode pairing qr payload: {e}")))?;
    Ok(format!("{QR_SCHEME}{}", URL_SAFE_NO_PAD.encode(json)))
}

/// Decode a ticket from the compact QR payload (`phoenix-pair-b64://…`).
pub fn decode_pairing_qr_payload(qr: &str) -> Result<PairingTicket> {
    let payload = qr
        .strip_prefix(QR_SCHEME)
        .ok_or_else(|| PhoenixError::InvalidInput("missing phoenix-pair-b64:// scheme".into()))?;
    let json = URL_SAFE_NO_PAD
        .decode(payload)
        .map_err(|e| PhoenixError::InvalidInput(format!("invalid base64 pairing payload: {e}")))?;
    serde_json::from_slice(&json)
        .map_err(|e| PhoenixError::Protocol(format!("decode pairing qr payload: {e}")))
}

pub fn encode_pairing_uri(ticket: &PairingTicket) -> Result<String> {
    let json = serde_json::to_string(ticket)
        .map_err(|e| PhoenixError::Protocol(format!("encode pairing ticket: {e}")))?;
    Ok(format!("{URI_SCHEME}{json}"))
}

pub fn decode_pairing_uri(uri: &str) -> Result<PairingTicket> {
    let payload = uri
        .strip_prefix(URI_SCHEME)
        .ok_or_else(|| PhoenixError::InvalidInput("missing phoenix-pair:// scheme".into()))?;
    serde_json::from_str(payload)
        .map_err(|e| PhoenixError::Protocol(format!("decode pairing ticket: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_ticket() -> PairingTicket {
        PairingTicket {
            version: 1,
            daemon_node_id: "node-123".into(),
            relay_url: Some("https://relay.example.invalid".into()),
            https_fallback_url: None,
            challenge_token: "tok".into(),
            expires_at_ms: 1_800_000_000_000,
        }
    }

    #[test]
    fn mints_and_redeems_ticket() {
        let mut mgr = PairingManager::new().expect("os randomness");
        let ticket = mgr.mint_ticket(
            "node-123",
            Some("https://relay.example.invalid".into()),
            None,
            1_000_000,
            DEFAULT_TTL_MS,
        );
        assert_eq!(ticket.version, 1);
        assert_eq!(ticket.daemon_node_id, "node-123");
        assert_eq!(ticket.expires_at_ms, 1_000_000 + DEFAULT_TTL_MS);
        assert!(!ticket.challenge_token.is_empty());
        assert_eq!(mgr.challenge_count(), 1);

        let redeemed = mgr
            .redeem_ticket(&ticket.challenge_token, 1_100_000)
            .expect("redeem");
        assert_eq!(redeemed, ticket);
        assert_eq!(mgr.challenge_count(), 0);
    }

    #[test]
    fn tokens_are_unique_and_high_entropy() {
        let mut a = PairingManager::new().expect("os randomness");
        let mut b = PairingManager::new().expect("os randomness");
        let ta = a.mint_ticket("node-a", None, None, 1_000_000, DEFAULT_TTL_MS);
        let tb = a.mint_ticket("node-a", None, None, 1_000_000, DEFAULT_TTL_MS);
        let tc = b.mint_ticket("node-a", None, None, 1_000_000, DEFAULT_TTL_MS);
        assert_eq!(ta.challenge_token.len(), 43); // 32 random bytes, base64 no-pad
        assert_ne!(ta.challenge_token, tb.challenge_token);
        assert_ne!(ta.challenge_token, tc.challenge_token);
        assert_ne!(tb.challenge_token, tc.challenge_token);
    }

    #[test]
    fn rejects_expired_ticket() {
        let mut mgr = PairingManager::new().expect("os randomness");
        let ticket = mgr.mint_ticket(
            "node-123", None, None, 1_000_000, 60_000, // expires at 1_060_000
        );
        let err = mgr
            .redeem_ticket(&ticket.challenge_token, 1_060_001)
            .expect_err("expired redeem must fail");
        assert!(matches!(err, PhoenixError::Unauthorized(_)));
        assert_eq!(mgr.challenge_count(), 0);
    }

    #[test]
    fn rejects_replayed_ticket() {
        let mut mgr = PairingManager::new().expect("os randomness");
        let ticket = mgr.mint_ticket("node-123", None, None, 1_000_000, 300_000);
        mgr.redeem_ticket(&ticket.challenge_token, 1_050_000)
            .expect("first redeem");
        let err = mgr
            .redeem_ticket(&ticket.challenge_token, 1_100_000)
            .expect_err("second redeem must fail");
        assert!(matches!(err, PhoenixError::Unauthorized(_)));
    }

    #[test]
    fn rejects_unknown_token_at_expiry_boundary() {
        let mut mgr = PairingManager::new().expect("os randomness");
        let err = mgr
            .redeem_ticket("never-minted", 1_000_000)
            .expect_err("unknown token must fail");
        assert!(matches!(err, PhoenixError::Unauthorized(_)));
    }

    #[test]
    fn redeems_within_ttl() {
        let mut mgr = PairingManager::new().expect("os randomness");
        let ticket = mgr.mint_ticket("node-123", None, None, 1_000_000, 300_000);
        // now_ms == expires_at_ms is still valid.
        mgr.redeem_ticket(&ticket.challenge_token, 1_300_000)
            .expect("redeem at exactly expiry");
    }

    #[test]
    fn purges_expired_on_mint() {
        let mut mgr = PairingManager::new().expect("os randomness");
        mgr.mint_ticket("a", None, None, 1_000_000, 10_000);
        let live = mgr.mint_ticket("b", None, None, 2_000_000, 300_000);
        assert_eq!(mgr.challenge_count(), 1);
        assert_eq!(live.daemon_node_id, "b");
    }

    #[test]
    fn roundtrips_pairing_uri() {
        let ticket = sample_ticket();
        let uri = encode_pairing_uri(&ticket).expect("encode");
        assert!(uri.starts_with("phoenix-pair://"));
        assert_eq!(decode_pairing_uri(&uri).expect("decode"), ticket);
    }

    #[test]
    fn rejects_malformed_uri() {
        assert!(decode_pairing_uri("not-a-pairing-uri").is_err());
        assert!(decode_pairing_uri("https://example.invalid").is_err());
        assert!(decode_pairing_uri("phoenix-pair://{not json").is_err());
    }

    #[test]
    fn roundtrips_qr_payload() {
        let ticket = sample_ticket();
        let qr = encode_pairing_qr_payload(&ticket).expect("encode");
        assert!(qr.starts_with("phoenix-pair-b64://"));
        assert_eq!(decode_pairing_qr_payload(&qr).expect("decode"), ticket);
    }

    #[test]
    fn rejects_malformed_qr_payload() {
        assert!(decode_pairing_qr_payload("https://example.invalid").is_err());
        assert!(decode_pairing_qr_payload("phoenix-pair-b64://!!!").is_err());
        assert!(decode_pairing_qr_payload("phoenix-pair-b64://bm90LWpzb24").is_err());
    }
}
