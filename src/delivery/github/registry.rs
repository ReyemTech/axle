//! Bounded reads used by configuration snapshots and the extension registry.

use serde::Deserialize;

use crate::delivery::engine::ObserveError;
use crate::delivery::engine::github::transport::Transport;
use crate::delivery::links::RepoRef;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForgeFile {
    pub blob_sha: String,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct TreeEntry {
    pub path: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub sha: String,
    pub size: Option<u64>,
}

#[derive(Deserialize)]
struct ContentResponse {
    sha: String,
    encoding: String,
    content: String,
    size: u64,
}

#[derive(Deserialize)]
struct TreeResponse {
    truncated: bool,
    tree: Vec<TreeEntry>,
}

fn valid_commit(commit: &str) -> bool {
    commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit())
}

fn valid_path(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

fn segment(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn query_error(message: &str) -> ObserveError {
    ObserveError::Query {
        messages: vec![message.to_string()],
    }
}

pub async fn read_file(
    transport: &Transport,
    repo: &RepoRef,
    commit: &str,
    path: &str,
    max_bytes: usize,
) -> Result<ForgeFile, ObserveError> {
    if !valid_commit(commit) || !valid_path(path) {
        return Err(query_error("invalid commit or path"));
    }
    let path = path.split('/').map(segment).collect::<Vec<_>>().join("/");
    let url = format!(
        "/repos/{}/{}/contents/{}?ref={}",
        segment(&repo.owner),
        segment(&repo.name),
        path,
        commit
    );
    // The API wraps base64 file bytes in JSON, so allow for 2x encoding and metadata
    // while still bounding the response before it is buffered.
    let response_limit = max_bytes.saturating_mul(2).saturating_add(4096);
    let (content, _) = transport
        .rest_get_public_bounded::<ContentResponse>(repo, &url, response_limit)
        .await?;
    if content.encoding != "base64" || content.size > max_bytes as u64 {
        return Err(query_error(
            "file exceeds the byte limit or has unsupported encoding",
        ));
    }
    let bytes = base64::Engine::decode(
        &base64::engine::general_purpose::STANDARD,
        content.content.replace('\n', ""),
    )
    .map_err(|_| ObserveError::Decode)?;
    if bytes.len() > max_bytes {
        return Err(query_error("file exceeds the byte limit"));
    }
    Ok(ForgeFile {
        blob_sha: content.sha,
        bytes,
    })
}

/// A repository's identity: its numeric id, `owner/repo` and default branch, and the licence
/// GitHub detected.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RepoInfo {
    pub id: i64,
    pub full_name: String,
    pub default_branch: String,
    #[serde(default)]
    pub license: Option<RepoLicense>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RepoLicense {
    pub spdx_id: Option<String>,
}

#[derive(Deserialize)]
struct CompareCount {
    ahead_by: i64,
}

/// How many commits `head` is ahead of `base`. `per_page=1` keeps the commit list short; a
/// compare with many changed files can still outgrow the bound, which is an error.
pub async fn commits_ahead(
    transport: &Transport,
    repo: &RepoRef,
    base: &str,
    head: &str,
) -> Result<i64, ObserveError> {
    if !valid_commit(base) || !valid_commit(head) {
        return Err(query_error("invalid commit"));
    }
    let url = format!(
        "/repos/{}/{}/compare/{base}...{head}?per_page=1",
        segment(&repo.owner),
        segment(&repo.name)
    );
    let (c, _) = transport
        .rest_get_public_bounded::<CompareCount>(repo, &url, 1024 * 1024)
        .await?;
    Ok(c.ahead_by)
}

pub async fn repo_info(transport: &Transport, repo: &RepoRef) -> Result<RepoInfo, ObserveError> {
    let url = format!("/repos/{}/{}", segment(&repo.owner), segment(&repo.name));
    let (info, _) = transport
        .rest_get_public_bounded::<RepoInfo>(repo, &url, 256 * 1024)
        .await?;
    Ok(info)
}

#[derive(Deserialize)]
struct CommitSummary {
    sha: String,
}

/// The commit `rev` (a branch, tag or SHA; the default branch when `None`) names now.
pub async fn resolve_commit(
    transport: &Transport,
    repo: &RepoRef,
    rev: Option<&str>,
) -> Result<String, ObserveError> {
    // `commits?sha=` lists summaries without files, so the answer stays small.
    let mut url = format!(
        "/repos/{}/{}/commits?per_page=1",
        segment(&repo.owner),
        segment(&repo.name)
    );
    if let Some(rev) = rev {
        if rev.is_empty() || rev.len() > 255 {
            return Err(query_error("invalid revision"));
        }
        url.push_str("&sha=");
        url.push_str(&segment(rev));
    }
    let (commits, _) = transport
        .rest_get_public_bounded::<Vec<CommitSummary>>(repo, &url, 64 * 1024)
        .await?;
    match commits.into_iter().next() {
        Some(c) if valid_commit(&c.sha) => Ok(c.sha),
        _ => Err(query_error("revision not found")),
    }
}

pub async fn list_tree(
    transport: &Transport,
    repo: &RepoRef,
    commit: &str,
    max_entries: usize,
) -> Result<Vec<TreeEntry>, ObserveError> {
    if !valid_commit(commit) || max_entries == 0 {
        return Err(query_error("invalid commit or tree limit"));
    }
    let url = format!(
        "/repos/{}/{}/git/trees/{}?recursive=1",
        segment(&repo.owner),
        segment(&repo.name),
        commit
    );
    // Bound JSON size along with entry count; a malicious or malformed tree must not
    // be fully buffered before its advertised entry limit is checked.
    let response_limit = max_entries.saturating_mul(2048).saturating_add(4096);
    let (tree, _) = transport
        .rest_get_public_bounded::<TreeResponse>(repo, &url, response_limit)
        .await?;
    if tree.truncated || tree.tree.len() > max_entries {
        return Err(query_error(
            "repository tree is truncated or exceeds the entry limit",
        ));
    }
    Ok(tree.tree)
}

/// Lists one directory at an immutable commit through the Contents API. Unlike a recursive
/// tree, its size depends only on this directory, not on the size of the repository.
pub async fn list_directory(
    transport: &Transport,
    repo: &RepoRef,
    commit: &str,
    path: &str,
    max_entries: usize,
) -> Result<Vec<TreeEntry>, ObserveError> {
    if !valid_commit(commit) || !valid_path(path) || max_entries == 0 {
        return Err(query_error("invalid commit, path or directory limit"));
    }
    let path = path.split('/').map(segment).collect::<Vec<_>>().join("/");
    let url = format!(
        "/repos/{}/{}/contents/{}?ref={}",
        segment(&repo.owner),
        segment(&repo.name),
        path,
        commit
    );
    let (body, _) = transport
        .rest_get_public_bounded::<serde_json::Value>(
            repo,
            &url,
            max_entries.saturating_mul(4096).saturating_add(4096),
        )
        .await?;
    if body.get("type").and_then(serde_json::Value::as_str) == Some("file")
        && serde_json::from_value::<ContentResponse>(body.clone()).is_ok()
    {
        return Err(ObserveError::NotDirectory);
    }
    let entries: Vec<TreeEntry> = serde_json::from_value(body).map_err(|_| ObserveError::Decode)?;
    if entries.len() > max_entries {
        return Err(query_error("directory exceeds the entry limit"));
    }
    Ok(entries)
}

/// Resolve a branch or tag once to the immutable commit used by subsequent bounded reads.
#[derive(Deserialize)]
struct CompareStatus {
    status: String,
}

/// Whether `head` contains `base` (`GET /compare/{base}...{head}`). `false` also when GitHub
/// knows no `base`: the history was rewritten or the repository re-created.
pub async fn contains(
    transport: &Transport,
    repo: &RepoRef,
    base: &str,
    head: &str,
) -> Result<bool, ObserveError> {
    if !valid_commit(base) || !valid_commit(head) {
        return Err(query_error("invalid commit"));
    }
    let url = format!(
        "/repos/{}/{}/compare/{base}...{head}?per_page=1",
        segment(&repo.owner),
        segment(&repo.name)
    );
    // The first page lists every changed file (GitHub caps it at 300) beside the status.
    match transport
        .rest_get_public_bounded::<CompareStatus>(repo, &url, 16 * 1024 * 1024)
        .await
    {
        Ok((c, _)) => Ok(crate::delivery::engine::github::releases::compare_contains(
            &c.status,
        )),
        Err(ObserveError::NotFound) => Ok(false),
        Err(e) => Err(e),
    }
}

pub async fn resolve_ref(
    transport: &Transport,
    repo: &RepoRef,
    reference: &str,
) -> Result<String, ObserveError> {
    resolve_commit(transport, repo, Some(reference)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[test]
    fn commit_and_relative_path_are_strict() {
        assert!(valid_commit(&"a".repeat(40)));
        assert!(!valid_commit(&"a".repeat(39)));
        assert!(!valid_commit(&"g".repeat(40)));
        assert!(valid_path(".axle/config.toml"));
        assert!(!valid_path("../secret"));
        assert!(!valid_path("a//b"));
        assert!(!valid_path("/absolute"));
    }

    #[tokio::test]
    async fn anonymous_reads_cache_304_and_enforce_limits() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let not_modified = Arc::new(AtomicUsize::new(0));
        let seen = not_modified.clone();
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = vec![0; 4096];
                let n = socket.read(&mut request).await.unwrap();
                let request = String::from_utf8_lossy(&request[..n]).to_ascii_lowercase();
                let path = request.lines().next().unwrap_or_default();
                if request.contains("if-none-match: \"file-v1\"") {
                    seen.fetch_add(1, Ordering::SeqCst);
                    let _ = socket.write_all(b"HTTP/1.1 304 Not Modified\r\nconnection: close\r\ncontent-length: 0\r\n\r\n").await;
                } else if path.contains("/commits?per_page=1") {
                    let body = r#"[{"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}]"#;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                } else if path.contains("contents/large") {
                    let body =
                        r#"{"sha":"blob","encoding":"base64","content":"YWJjZA==","size":4}"#;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nETag: \"file-v1\"\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                } else if path.contains("git/trees") {
                    let body = r#"{"truncated":false,"tree":[{"path":"a","type":"blob","sha":"1","size":1},{"path":"b","type":"blob","sha":"2","size":1}]}"#;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                } else if path.contains("oversized") {
                    let body = "x".repeat(128);
                    let head = "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n";
                    let chunk = format!("{:x}\r\n{}\r\n0\r\n\r\n", body.len(), body);
                    let _ = socket.write_all(head.as_bytes()).await;
                    let _ = socket.write_all(chunk.as_bytes()).await;
                } else {
                    let body = r#"{"sha":"blob","encoding":"base64","content":"YWJj","size":3}"#;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nETag: \"file-v1\"\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                }
            }
        });
        let transport = Transport::new(
            url,
            Arc::new(crate::delivery::github::credentials::StaticToken(None)),
            Arc::new(crate::clock::TestClock::new(
                time::macros::datetime!(2026-12-19 12:00 UTC),
            )),
            2,
            None,
        );
        let repo = RepoRef {
            owner: "owner".into(),
            name: "repo".into(),
        };
        let commit = "a".repeat(40);
        assert!(
            transport
                .rest_get_public_bounded::<serde_json::Value>(&repo, "/oversized", 16)
                .await
                .is_err()
        );
        let first = read_file(&transport, &repo, &commit, "small", 3)
            .await
            .unwrap();
        let second = read_file(&transport, &repo, &commit, "small", 3)
            .await
            .unwrap();
        assert_eq!(first, second);
        assert_eq!(first.bytes, b"abc");
        assert_eq!(not_modified.load(Ordering::SeqCst), 1);
        assert_eq!(
            resolve_ref(&transport, &repo, "v1").await.unwrap(),
            "a".repeat(40)
        );
        assert!(
            read_file(&transport, &repo, &commit, "large", 3)
                .await
                .is_err()
        );
        assert!(list_tree(&transport, &repo, &commit, 1).await.is_err());
    }
}
