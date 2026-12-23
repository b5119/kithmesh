//! The short code both sides show when pairing by approval (ADR 0017/0013).

use sha2::{Digest, Sha256};

/// 4-digit code both sides display: first 4 bytes of
/// `SHA-256("<initiator device id>|<host certificate fingerprint>")` mod 10,000.
///
/// Must stay identical to `Sas.compute` in the Android app; both assert the same vector.
pub fn short_auth_string(initiator_device_id: &str, host_cert_fingerprint_hex: &str) -> String {
    let digest = Sha256::digest(format!("{initiator_device_id}|{host_cert_fingerprint_hex}"));
    let n = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]) % 10_000;
    format!("{n:04}")
}

/// Lower-case hex SHA-256 of a DER certificate.
pub fn der_fingerprint(der: &[u8]) -> String {
    Sha256::digest(der)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_the_shared_test_vector() {
        assert_eq!(
            short_auth_string("3f9a21bc-0000-4000-8000-000000000001", &"ab".repeat(32)),
            "0637"
        );
    }
}
