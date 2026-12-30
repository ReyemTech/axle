//! A head's patch hash: what changed, independent of the line numbers a rebase moves. Shared
//! by the review rounds and the engine's GitHub adapter, so both see identical hashes.

use sha2::{Digest, Sha256};

/// One changed file as the hash sees it.
#[derive(Debug, Clone, Copy)]
pub struct FilePatch<'a> {
    pub filename: &'a str,
    pub previous_filename: Option<&'a str>,
    pub status: Option<&'a str>,
    pub patch: Option<&'a str>,
}

/// One changed file's part of a head's patch hash: its names, status and patch with every
/// hunk header (`@@ … @@`, whose line numbers move on a rebase) and `index` line left out.
/// Empty when the forge left out the file's patch, whatever the reason (binary, too large, a
/// diff cut at the forge's limits, even a pure rename): what changed is unknown, so the head
/// has no hash (`patch_hash`) and always gets its round.
pub fn file_digest(f: &FilePatch<'_>) -> String {
    let Some(patch) = f.patch else {
        return String::new();
    };
    let mut h = Sha256::new();
    for part in [
        f.filename,
        f.previous_filename.unwrap_or_default(),
        f.status.unwrap_or_default(),
    ] {
        h.update(part.as_bytes());
        h.update([0]);
    }
    for line in patch.lines() {
        if line.starts_with("@@") || line.starts_with("index ") {
            continue;
        }
        h.update(line.as_bytes());
        h.update(b"\n");
    }
    hex(&h.finalize())
}

/// A head's patch hash from its files' digests (in any order); `None` when one file's
/// patch is unknown, so no review is ever carried forward over it.
pub fn patch_hash(digests: &[String]) -> Option<String> {
    if digests.iter().any(String::is_empty) {
        return None;
    }
    let mut sorted: Vec<&String> = digests.iter().collect();
    sorted.sort();
    let mut h = Sha256::new();
    for d in sorted {
        h.update(d.as_bytes());
        h.update(b"\n");
    }
    Some(hex(&h.finalize()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delivery::github::api::PrFile;
    use crate::service::delivery::review_rounds;

    const PATCH: &str = "@@ -1,2 +1,2 @@\n-old\n+new\n ctx\nindex 1..2\n";

    #[test]
    fn patch_digest_matches_review_rounds() {
        let pr_file = PrFile {
            filename: "src/a.rs".into(),
            previous_filename: None,
            status: Some("modified".into()),
            patch: Some(PATCH.into()),
            additions: 0,
            deletions: 0,
        };
        let via_rounds = review_rounds::file_digest(&pr_file);
        let via_patch = file_digest(&FilePatch {
            filename: "src/a.rs",
            previous_filename: None,
            status: Some("modified"),
            patch: Some(PATCH),
        });
        assert_eq!(via_rounds, via_patch);
        // The literal today's code produced (sha256 of the parts, hunk and index lines out).
        assert_eq!(
            via_patch,
            "75132ac00d99258fc81b7a866162384b7880a1afd2e59b1e154510b22331b77c"
        );
        assert_eq!(
            review_rounds::patch_hash(std::slice::from_ref(&via_patch)),
            patch_hash(&[via_patch])
        );
    }

    #[test]
    fn missing_patch_means_no_hash() {
        let d = file_digest(&FilePatch {
            filename: "a",
            previous_filename: None,
            status: None,
            patch: None,
        });
        assert!(d.is_empty());
        assert_eq!(patch_hash(&[d]), None);
    }
}
