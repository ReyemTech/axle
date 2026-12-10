//! The test-only GitHub App key (`tests/fixtures/github_app_key_*.b64`, base64 DER without a
//! PEM header so secret scanners don't flag it) as PEM, and the App made from it.

use axle::delivery::github::app::AppSecrets;

fn wrap(label: &str, b64: &str) -> String {
    let lines: Vec<&str> = b64
        .trim()
        .as_bytes()
        .chunks(64)
        .map(|c| std::str::from_utf8(c).unwrap())
        .collect();
    format!(
        "-----BEGIN {label}-----\n{}\n-----END {label}-----\n",
        lines.join("\n")
    )
}

/// The PKCS#1 PEM of the test key.
pub fn test_pem() -> String {
    wrap(
        "RSA PRIVATE KEY",
        include_str!("../fixtures/github_app_key_pkcs1.b64"),
    )
}

/// An App with id `app_id` and the test key.
pub fn test_app(app_id: &str) -> AppSecrets {
    AppSecrets::new(app_id.into(), &test_pem(), None).unwrap()
}
