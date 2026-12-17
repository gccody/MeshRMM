//! For tests of programs that check release signatures, such as the server's,
//! which can't sign with the release key: a test release key, which the
//! process trusts instead once [`trust_test_key`] is called. Only the
//! `testing` feature builds it, which no shipped build turns on.
use std::sync::atomic::{AtomicBool, Ordering};

use ed25519_dalek::{Signer, SigningKey, VerifyingKey};

static TRUSTED: AtomicBool = AtomicBool::new(false);

fn test_key() -> SigningKey {
    SigningKey::from_bytes(&[0x42; 32])
}

/// Makes this process trust the test release key, and no longer the
/// release's, for every release signature it checks.
pub fn trust_test_key() {
    TRUSTED.store(true, Ordering::SeqCst);
}

pub(crate) fn trusted_key() -> Option<VerifyingKey> {
    TRUSTED
        .load(Ordering::SeqCst)
        .then(|| test_key().verifying_key())
}

/// The test release key's signature of `digest` (see
/// [`crate::signed_message`]), in hexadecimal, as `artifacts.json` and the
/// update manifest carry it.
pub fn sign(target: &str, version: &str, digest: &str) -> String {
    test_key()
        .sign(crate::signed_message(target, version, digest).as_bytes())
        .to_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
