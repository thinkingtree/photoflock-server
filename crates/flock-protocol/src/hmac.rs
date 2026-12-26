//! HMAC-SHA256 (RFC 2104), the enrolment proof, and comparisons that take the same time wherever inputs differ.

use flock_format::hashes::hex;
use sha2::{Digest, Sha256};

const BLOCK: usize = 64;

pub fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut block = [0u8; BLOCK];
    if key.len() > BLOCK {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(block.map(|b| b ^ 0x36));
    inner.update(message);
    let mut outer = Sha256::new();
    outer.update(block.map(|b| b ^ 0x5c));
    outer.update(inner.finalize());
    outer.finalize().into()
}

/// What the device signs to enrol: every field the helper checks, each on its own line, under a fixed label so the
/// key can sign nothing else by accident.
pub fn enrol_message(helper: &str, key_id: &str, nonce: &str, device: &str) -> Vec<u8> {
    format!("photoflock-enrol-v1\n{helper}\n{key_id}\n{nonce}\n{device}").into_bytes()
}

/// The proof a device sends: lowercase hex of the HMAC of `enrol_message` under the secret.
pub fn enrol_proof(secret: &[u8], helper: &str, key_id: &str, nonce: &str, device: &str) -> String {
    hex(&hmac_sha256(secret, &enrol_message(helper, key_id, nonce, device)))
}

/// `enrol_message` naming the certificate the device is connected to (`Connection.fingerprint`, lowercase), so a proof
/// made for one server is refused by another it's passed on to.
pub fn bound_enrol_message(helper: &str, key_id: &str, nonce: &str, device: &str, certificate: &str) -> Vec<u8> {
    format!("photoflock-enrol-v2\n{helper}\n{key_id}\n{nonce}\n{device}\n{certificate}").into_bytes()
}

/// The proof a device sends with `EnrolRequest.certificate`.
pub fn bound_enrol_proof(secret: &[u8], helper: &str, key_id: &str, nonce: &str, device: &str, certificate: &str) -> String {
    hex(&hmac_sha256(secret, &bound_enrol_message(helper, key_id, nonce, device, certificate)))
}

/// Equal, compared in time that doesn't depend on where they differ (only on their lengths).
pub fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_rfc_4231() {
        // Test case 2.
        assert_eq!(hex(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")), "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843");
        // Test case 6: a key longer than the block.
        assert_eq!(
            hex(&hmac_sha256(&[0xaa; 131], b"Test Using Larger Than Block-Size Key - Hash Key First")),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    #[test]
    fn compares_whole_values() {
        assert!(same(b"abc", b"abc"));
        assert!(!same(b"abc", b"abd"));
        assert!(!same(b"abc", b"ab"));
    }
}
