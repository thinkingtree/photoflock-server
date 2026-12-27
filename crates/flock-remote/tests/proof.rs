//! The endpoint proof (`RemoteProof`) and the proof that a device is allowed (`DeviceProof`): their golden files, and
//! what they refuse.

use flock_protocol::{AskedFrom, DeviceProof, DeviceProofRequest, RemoteProof, RemoteProofRequest};
use flock_remote::{prove, prove_device, verify_proof};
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

#[test]
fn a_device_proof_says_one_thing_about_one_device() {
    let server = SecretKey::from_bytes(&[7; 32]);
    let device = "A1B2C3D4-E5F6-4711-8899-AABBCCDDEEFF";
    let key = SecretKey::from_bytes(&[9; 32]).public().to_string();
    let nonce = "4f2d9c0b7a6e5d4c".repeat(4);
    let home = prove_device(&server, device, Some((&key, AskedFrom::Home)), &nonce);
    let away = prove_device(&server, device, Some((&key, AskedFrom::Away)), &nonce);
    let at_home = prove_device(&server, device, None, &nonce);
    let request = DeviceProofRequest { nonce: nonce.clone(), key: Some(key.clone()) };
    let keyless = DeviceProofRequest { nonce: nonce.clone(), key: None };
    golden("device-proof-request.json", &request.to_json().to_compact());
    golden("device-proof-request-keyless.json", &keyless.to_json().to_compact());
    golden("device-proof-home.json", &home.to_json().to_compact());
    golden("device-proof-away.json", &away.to_json().to_compact());
    golden("device-proof-keyless.json", &at_home.to_json().to_compact());
    for asked in [request, keyless] {
        assert_eq!(DeviceProofRequest::decode(asked.to_json().to_compact().as_bytes()).unwrap(), asked);
    }

    let messages = [
        DeviceProof::key_message(device, &key, AskedFrom::Home, &nonce),
        DeviceProof::key_message(device, &key, AskedFrom::Away, &nonce),
        DeviceProof::home_message(device, &nonce),
    ];
    assert_eq!(String::from_utf8(messages[0].clone()).unwrap(), format!("photoflock-device-proof-v1\n{device}\n{key}\nhome\n{nonce}"));
    assert_eq!(String::from_utf8(messages[2].clone()).unwrap(), format!("photoflock-server-proof-v1\n{device}\n{nonce}"));
    // Each signature holds for its own statement and for neither of the others.
    for (n, proof) in [home, away, at_home].iter().enumerate() {
        assert_eq!(&DeviceProof::decode(proof.to_json().to_compact().as_bytes()).unwrap(), proof);
        let bytes: [u8; 64] = flock_format::hashes::unhex(&proof.signature).unwrap().try_into().unwrap();
        let signature = iroh::Signature::from_bytes(&bytes);
        for (m, message) in messages.iter().enumerate() {
            assert_eq!(server.public().verify(message, &signature).is_ok(), n == m, "{n} {m}");
        }
    }
}

#[test]
fn a_device_proof_request_with_an_unreadable_key_isnt_one_without_a_key() {
    let nonce = "a".repeat(64);
    for key in ["null", "\"\"", "7", "\"abcd\"", &format!("\"{}\"", "A".repeat(64)), &format!("\"{}\\n\"", "a".repeat(63))] {
        assert!(DeviceProofRequest::decode(format!("{{\"key\":{key},\"nonce\":\"{nonce}\"}}").as_bytes()).is_err(), "{key}");
    }
    assert!(DeviceProofRequest::decode(b"{}").is_err());
}
