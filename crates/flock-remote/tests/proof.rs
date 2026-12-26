//! The endpoint proof (`RemoteProof`): its golden files, and what it refuses.

use flock_protocol::{RemoteProof, RemoteProofRequest};
use flock_remote::{prove, verify_proof};
use iroh::SecretKey;

const HELPER: &str = "6f1c2a4e-0d2b-4c39-9a51-3f7d0e8b1c22";

/// Ed25519 signatures are deterministic, so the whole answer is fixed. `UPDATE_GOLDENS=1` rewrites it.
fn golden(name: &str, text: &str) {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../conformance/protocol").join(name);
    if std::env::var_os("UPDATE_GOLDENS").is_some() {
        std::fs::write(&path, text).unwrap();
    }
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text, "{name} differs from its golden");
}

#[test]
fn a_proof_holds_for_its_endpoint_server_and_nonce_only() {
    let key = SecretKey::from_bytes(&[7; 32]);
    let nonce = "4f2d9c0b7a6e5d4c".repeat(4);
    let certificate = "ab".repeat(32);
    let proof = prove(&key, HELPER, &certificate, &nonce);
    golden("remote-proof-request.json", &RemoteProofRequest { nonce: nonce.clone() }.to_json().to_compact());
    golden("remote-proof.json", &proof.to_json().to_compact());
    assert_eq!(RemoteProof::decode(proof.to_json().to_compact().as_bytes()).unwrap(), proof);
    assert_eq!(verify_proof(&proof, HELPER, &certificate, &nonce).unwrap(), key.public().to_string());

    assert!(verify_proof(&proof, "another-server", &certificate, &nonce).is_err());
    assert!(verify_proof(&proof, HELPER, &"cd".repeat(32), &nonce).is_err());
    assert!(verify_proof(&proof, HELPER, &certificate, &"0".repeat(64)).is_err());
    let other = SecretKey::from_bytes(&[8; 32]).public().to_string();
    assert!(verify_proof(&RemoteProof { endpoint: other, ..proof.clone() }, HELPER, &certificate, &nonce).is_err());
    assert!(verify_proof(&RemoteProof { signature: "00".into(), ..proof }, HELPER, &certificate, &nonce).is_err());
}

#[test]
fn a_nonce_is_64_lowercase_hex_digits() {
    for nonce in ["", "abc", &"g".repeat(64), &"A".repeat(64), &"a".repeat(66)] {
        assert!(RemoteProofRequest::decode(format!("{{\"nonce\":\"{nonce}\"}}").as_bytes()).is_err(), "{nonce}");
    }
}
