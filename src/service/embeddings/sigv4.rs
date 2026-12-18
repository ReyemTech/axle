//! AWS Signature Version 4 for header-signed requests: what Bedrock's InvokeModel needs,
//! on the HMAC and SHA-256 crates already in the tree instead of the AWS SDK.

use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use time::macros::format_description;

/// One request to sign. `path` is URI-encoded once more for the canonical request (AWS's
/// rule for every service but S3), so pass it as it goes on the wire.
pub struct Request<'a> {
    pub method: &'a str,
    pub path: &'a str,
    /// Lower-case names; must hold `host`. `x-amz-date` is added.
    pub headers: &'a [(&'a str, &'a str)],
    pub body: &'a [u8],
    pub region: &'a str,
    pub service: &'a str,
    pub access_key_id: &'a str,
    pub secret: &'a str,
    pub at: OffsetDateTime,
}

/// `X-Amz-Date` for `at`: `20150830T123600Z`.
pub fn amz_date(at: OffsetDateTime) -> String {
    let at = at.to_offset(time::UtcOffset::UTC);
    at.format(format_description!(
        "[year][month][day]T[hour][minute][second]Z"
    ))
    .expect("a UTC time formats")
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn hmac(key: &[u8], msg: &str) -> Vec<u8> {
    let mut mac = <Hmac<Sha256> as hmac::KeyInit>::new_from_slice(key).expect("HMAC takes any key");
    mac.update(msg.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

/// RFC 3986 encoding: every byte but `A-Z a-z 0-9 - _ . ~` as `%XX`.
pub fn uri_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// The `x-amz-date` and `authorization` headers for `r`.
pub fn sign(r: &Request<'_>) -> [(&'static str, String); 2] {
    let amz = amz_date(r.at);
    let date = &amz[..8];
    let mut headers: Vec<(String, String)> = r
        .headers
        .iter()
        .map(|(k, v)| (k.to_ascii_lowercase(), v.trim().to_string()))
        .chain([("x-amz-date".to_string(), amz.clone())])
        .collect();
    headers.sort();
    let canonical_headers: String = headers.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
    let signed: Vec<&str> = headers.iter().map(|(k, _)| k.as_str()).collect();
    let signed = signed.join(";");
    let uri: Vec<String> = r.path.split('/').map(uri_encode).collect();
    let canonical = format!(
        "{}\n{}\n\n{canonical_headers}\n{signed}\n{}",
        r.method,
        uri.join("/"),
        hex(&Sha256::digest(r.body))
    );
    let scope = format!("{date}/{}/{}/aws4_request", r.region, r.service);
    let to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz}\n{scope}\n{}",
        hex(&Sha256::digest(canonical.as_bytes()))
    );
    let mut key = hmac(format!("AWS4{}", r.secret).as_bytes(), date);
    for part in [r.region, r.service, "aws4_request"] {
        key = hmac(&key, part);
    }
    let signature = hex(&hmac(&key, &to_sign));
    [
        ("x-amz-date", amz),
        (
            "authorization",
            format!(
                "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed}, Signature={signature}",
                r.access_key_id
            ),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    /// AWS's published SigV4 test suite (`aws-signing-test-suite/v4`).
    fn suite(method: &str, path: &str) -> String {
        let [(_, date), (_, auth)] = sign(&Request {
            method,
            path,
            headers: &[("host", "example.amazonaws.com")],
            body: b"",
            region: "us-east-1",
            service: "service",
            access_key_id: "AKIDEXAMPLE",
            secret: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
            at: datetime!(2015-08-30 12:36:00 UTC),
        });
        assert_eq!(date, "20150830T123600Z");
        auth
    }

    #[test]
    fn matches_the_published_test_vectors() {
        let head = "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, \
                    SignedHeaders=host;x-amz-date, Signature=";
        assert_eq!(
            suite("GET", "/"),
            format!("{head}5fa00fa31553b73ebf1942676e86291e8372ff2a2260956d9b8aae1d763fbf31")
        );
        assert_eq!(
            suite("POST", "/"),
            format!("{head}5da7c1a2acd57cee7505fc6676e4e544621c30862966e37dddb68e92efbe5d6b")
        );
        assert_eq!(
            suite("GET", "/ሴ"),
            format!("{head}8318018e0b0f223aa2bbf98705b62bb787dc9c0e678f255a891fd03141be5d85")
        );
    }

    #[test]
    fn encodes_reserved_bytes() {
        assert_eq!(
            uri_encode("amazon.titan-embed-text-v2:0"),
            "amazon.titan-embed-text-v2%3A0"
        );
        assert_eq!(uri_encode("a%3A"), "a%253A");
    }
}
