//! A scripted stub of the GitHub REST API on a loopback port, for `AXL_GITHUB_API_URL`.
//! Tests never reach the real API.
//!
//! `on(method, path_and_query, responses)` serves the responses in order, the last one
//! repeating; an unscripted request gets a `404`. Every request is recorded.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, Response, StatusCode};

#[derive(Debug, Clone)]
pub struct StubResponse {
    status: u16,
    body: Option<serde_json::Value>,
    headers: Vec<(String, String)>,
    /// Answers `304` when the request's `If-None-Match` is this response's ETag.
    conditional: bool,
    /// Milliseconds the stub waits before answering.
    delay_ms: u64,
}

impl StubResponse {
    pub fn json(status: u16, value: serde_json::Value) -> Self {
        Self {
            status,
            body: Some(value),
            headers: Vec::new(),
            conditional: false,
            delay_ms: 0,
        }
    }

    pub fn ok(value: serde_json::Value) -> Self {
        Self::json(200, value)
    }

    pub fn etag(self, etag: &str) -> Self {
        self.header("etag", etag)
    }

    /// Like GitHub: a `304` when the request already holds this response's ETag.
    pub fn conditional(mut self) -> Self {
        self.conditional = true;
        self
    }

    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }

    /// Waits `ms` milliseconds before answering.
    pub fn delay(mut self, ms: u64) -> Self {
        self.delay_ms = ms;
        self
    }

    pub fn not_modified() -> Self {
        Self::status(304)
    }

    /// A primary rate limit: `403` with `x-ratelimit-remaining: 0` and the reset time.
    pub fn rate_limited(reset_unix: i64) -> Self {
        Self::json(
            403,
            serde_json::json!({ "message": "API rate limit exceeded" }),
        )
        .header("x-ratelimit-remaining", "0")
        .header("x-ratelimit-reset", &reset_unix.to_string())
    }

    pub fn retry_after(secs: u64) -> Self {
        Self::json(429, serde_json::json!({ "message": "slow down" }))
            .header("retry-after", &secs.to_string())
    }

    pub fn status(code: u16) -> Self {
        Self {
            status: code,
            body: None,
            headers: Vec::new(),
            conditional: false,
            delay_ms: 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedRequest {
    pub method: String,
    pub path_and_query: String,
    pub if_none_match: Option<String>,
    pub authorization: Option<String>,
    /// The request body as text (empty for a GET).
    pub body: String,
}

type Routes = Arc<Mutex<HashMap<(String, String), (Vec<StubResponse>, usize)>>>;

/// Clones share the routes and the recorded requests.
#[derive(Clone)]
pub struct GithubStub {
    pub url: String,
    routes: Routes,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    max_in_flight: Arc<AtomicUsize>,
}

/// Counts a request as in flight until dropped.
struct InFlight(Arc<AtomicUsize>);

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl GithubStub {
    pub async fn start() -> Self {
        let routes: Routes = Arc::default();
        let requests: Arc<Mutex<Vec<RecordedRequest>>> = Arc::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (r, q) = (routes.clone(), requests.clone());
        let max_in_flight: Arc<AtomicUsize> = Arc::default();
        let in_flight: Arc<AtomicUsize> = Arc::default();
        let (peak, now_in) = (max_in_flight.clone(), in_flight);
        let app = axum::Router::new().fallback(move |req: Request<Body>| {
            let (routes, requests) = (r.clone(), q.clone());
            let (peak, now_in) = (peak.clone(), now_in.clone());
            async move {
                let current = now_in.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(current, Ordering::SeqCst);
                let _in_flight = InFlight(now_in);
                let (parts, body) = req.into_parts();
                let header = |n: &str| {
                    parts
                        .headers
                        .get(n)
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string)
                };
                let path = parts
                    .uri
                    .path_and_query()
                    .map(|p| p.as_str().to_string())
                    .unwrap_or_default();
                let method = parts.method.as_str().to_string();
                let inm = header("if-none-match");
                let authorization = header("authorization");
                let sent = axum::body::to_bytes(body, 1 << 20)
                    .await
                    .map(|b| String::from_utf8_lossy(&b).into_owned())
                    .unwrap_or_default();
                requests.lock().unwrap().push(RecordedRequest {
                    method: method.clone(),
                    path_and_query: path.clone(),
                    if_none_match: inm.clone(),
                    authorization: authorization.clone(),
                    body: sent.clone(),
                });
                let scripted = {
                    let mut routes = routes.lock().unwrap();
                    // A route scripted for this Authorization header wins (see `on_as`).
                    let as_key = (method.clone(), as_route(&path, authorization.as_deref()));
                    // Then a route scripted for a body holding some text (see `on_body`).
                    let prefix = body_route(&path, "");
                    let body_key = routes
                        .keys()
                        .filter(|(m, k)| *m == method && k.starts_with(&prefix))
                        .find(|(_, k)| sent.contains(&k[prefix.len()..]))
                        .cloned();
                    let key = if routes.contains_key(&as_key) {
                        as_key
                    } else if let Some(k) = body_key {
                        k
                    } else {
                        (method, path)
                    };
                    routes.get_mut(&key).map(|(list, at)| {
                        let r = list[(*at).min(list.len() - 1)].clone();
                        *at += 1;
                        r
                    })
                };
                let mut r = scripted.unwrap_or_else(|| StubResponse::status(404));
                if r.conditional
                    && inm.is_some()
                    && r.headers
                        .iter()
                        .any(|(n, v)| n == "etag" && Some(v) == inm.as_ref())
                {
                    r = StubResponse::not_modified();
                }
                if r.delay_ms > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(r.delay_ms)).await;
                }
                let mut res = Response::builder().status(StatusCode::from_u16(r.status).unwrap());
                for (n, v) in &r.headers {
                    res = res.header(n, v);
                }
                let body = r.body.map(|b| b.to_string()).unwrap_or_default();
                res.header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap()
            }
        });
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            url,
            routes,
            requests,
            max_in_flight,
        }
    }

    pub fn on(&self, method: &str, path_and_query: &str, responses: Vec<StubResponse>) {
        assert!(!responses.is_empty());
        self.routes.lock().unwrap().insert(
            (method.to_string(), path_and_query.to_string()),
            (responses, 0),
        );
    }

    /// `on`, only for requests whose `Authorization` header is `authorization` (they take it
    /// over a route scripted with `on`).
    pub fn on_as(
        &self,
        method: &str,
        path_and_query: &str,
        authorization: &str,
        responses: Vec<StubResponse>,
    ) {
        self.on(
            method,
            &as_route(path_and_query, Some(authorization)),
            responses,
        );
    }

    /// `on`, only for requests whose body holds `needle` (they take it over a route
    /// scripted with `on`): GraphQL reads of different PRs share one path.
    pub fn on_body(
        &self,
        method: &str,
        path_and_query: &str,
        needle: &str,
        responses: Vec<StubResponse>,
    ) {
        self.on(method, &body_route(path_and_query, needle), responses);
    }

    pub fn get(&self, path_and_query: &str, responses: Vec<StubResponse>) {
        self.on("GET", path_and_query, responses);
    }

    /// `owner/name` as an agent context source: default branch `main` at `commit`, holding a
    /// `review` skill and a plugin hook (code that needs the owner's install approval).
    pub fn skills_repo(&self, repo: &str, commit: &str) {
        use base64::Engine;
        let skill = b"---\nname: review\ndescription: Review code\n---\nReview carefully.";
        let hook = b"{}";
        let file = |bytes: &[u8]| {
            StubResponse::ok(serde_json::json!({
                "sha": "blob", "encoding": "base64", "size": bytes.len(),
                "content": base64::engine::general_purpose::STANDARD.encode(bytes),
            }))
        };
        self.get(
            &format!("/repos/{repo}"),
            vec![StubResponse::ok(
                serde_json::json!({"id": 1, "full_name": repo, "default_branch": "main"}),
            )],
        );
        self.get(
            &format!("/repos/{repo}/commits?per_page=1&sha=main"),
            vec![StubResponse::ok(serde_json::json!([{ "sha": commit }]))],
        );
        self.get(
            &format!("/repos/{repo}/git/trees/{commit}?recursive=1"),
            vec![StubResponse::ok(serde_json::json!({"truncated": false, "tree": [
                {"path": "skills/review/SKILL.md", "type": "blob", "sha": "b1", "size": skill.len()},
                {"path": "hooks/hooks.json", "type": "blob", "sha": "b2", "size": hook.len()},
            ]}))],
        );
        self.get(
            &format!("/repos/{repo}/contents/skills/review/SKILL.md?ref={commit}"),
            vec![file(skill)],
        );
        self.get(
            &format!("/repos/{repo}/contents/hooks/hooks.json?ref={commit}"),
            vec![file(hook)],
        );
    }

    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().unwrap().clone()
    }

    pub fn paths(&self) -> Vec<String> {
        self.requests()
            .into_iter()
            .map(|r| r.path_and_query)
            .collect()
    }

    /// The most requests the stub held at once.
    pub fn max_in_flight(&self) -> usize {
        self.max_in_flight.load(Ordering::SeqCst)
    }

    pub fn clear(&self) {
        self.requests.lock().unwrap().clear();
    }
}

/// The route key of a request scripted for a body holding `needle`.
fn body_route(path_and_query: &str, needle: &str) -> String {
    format!("{path_and_query} body~{needle}")
}

/// The route key of a request scripted for one `Authorization` header.
fn as_route(path_and_query: &str, authorization: Option<&str>) -> String {
    format!("{path_and_query} as {}", authorization.unwrap_or("-"))
}

/// Response bodies for the release, tag, compare and deployment endpoints, as GitHub sends
/// them (with a few fields Axle ignores).
pub mod fixtures {
    use serde_json::{Value, json};

    /// `GET /releases` entry, published at `2026-11-28T11:00:00Z` (`published` overrides).
    pub fn release(id: i64, tag: &str, draft: bool, prerelease: bool) -> Value {
        json!({
            "id": id,
            "tag_name": tag,
            "name": format!("Release {tag}"),
            "draft": draft,
            "prerelease": prerelease,
            "html_url": format!("https://github.com/acme/web/releases/tag/{tag}"),
            "published_at": if draft { Value::Null } else { json!("2026-11-28T11:00:00Z") },
            "target_commitish": "main",
            "assets": [],
        })
    }

    /// A release published at `published` (RFC 3339).
    pub fn release_at(id: i64, tag: &str, published: &str) -> Value {
        let mut r = release(id, tag, false, false);
        r["published_at"] = json!(published);
        r
    }

    /// `GET /tags` entry.
    pub fn tag(name: &str, sha: &str) -> Value {
        json!({
            "name": name,
            "commit": { "sha": sha, "url": "https://api.github.com/x" },
            "zipball_url": "https://api.github.com/z",
        })
    }

    /// `GET /commits/{ref}`: the commit, committed at `date` (RFC 3339).
    pub fn commit(sha: &str, date: &str) -> Value {
        json!({
            "sha": sha,
            "commit": { "message": "m", "committer": { "name": "x", "date": date } },
            "files": [],
        })
    }

    /// `GET /compare/{base}...{head}`; `total` is GitHub's `total_commits`.
    pub fn compare(status: &str, shas: &[&str], total: u32) -> Value {
        json!({
            "status": status,
            "ahead_by": shas.len(),
            "behind_by": 0,
            "total_commits": total,
            "commits": shas.iter().map(|s| json!({ "sha": s, "commit": {} })).collect::<Vec<_>>(),
            "files": [],
        })
    }

    /// `GET /deployments` entry, created at `2026-11-28T11:00:00Z`.
    pub fn deployment(id: i64, sha: &str, git_ref: &str, env: &str) -> Value {
        json!({
            "id": id,
            "sha": sha,
            "ref": git_ref,
            "environment": env,
            "created_at": "2026-11-28T11:00:00Z",
            "task": "deploy",
            "payload": {},
        })
    }

    /// One stack as the stacks API returns it (`GET /stacks`, `POST /stacks`, `.../add`, a
    /// `200` from `.../unstack`), in the shape github.com sent: `members` bottom to top, each
    /// `(number, merged)`; a merged member is `closed` with `merged_at`.
    pub fn stack(number: i64, open: bool, members: &[(i64, bool)]) -> Value {
        json!({
            "id": 5_000_000 + number,
            "number": number,
            "node_id": format!("PRS_{number}"),
            "url": format!("https://api.github.com/repos/acme/web/stacks/{number}"),
            "base": { "ref": "main" },
            "open": open,
            "created_at": "2026-12-12T21:19:08Z",
            "pull_requests": members.iter().map(|(n, merged)| json!({
                "number": n,
                "state": if *merged { "closed" } else { "open" },
                "draft": false,
                "merged_at": if *merged { json!("2026-12-13T02:34:11Z") } else { Value::Null },
                "head": { "ref": format!("feat/pr-{n}"), "sha": format!("{n:040}") },
            })).collect::<Vec<_>>(),
        })
    }

    /// What `POST /stacks` answered on github.com (confirmed live): the stack with each member
    /// as a full PR object (`url`, `id`, `head`/`base` with `repo`), no `state` or `merged_at`.
    pub fn stack_created(number: i64, members: &[i64]) -> Value {
        let repo = json!({ "id": 1, "name": "web", "full_name": "acme/web" });
        json!({
            "id": 5_000_000 + number,
            "number": number,
            "base": { "ref": "main" },
            "open": true,
            "pull_requests": members.iter().map(|n| json!({
                "url": format!("https://api.github.com/repos/acme/web/pulls/{n}"),
                "id": 9_000_000 + n,
                "number": n,
                "head": { "ref": format!("feat/pr-{n}"), "sha": format!("{n:040}"), "repo": repo },
                "base": { "ref": "main", "sha": "b".repeat(40), "repo": repo },
            })).collect::<Vec<_>>(),
        })
    }

    /// The stacks API's paths for `acme/web` (`GET` list page, `GET` by PR, and the writes).
    pub mod stacks {
        pub fn list(page: u32) -> String {
            format!("/repos/acme/web/stacks?per_page=100&page={page}")
        }
        pub fn for_pr(n: i64) -> String {
            format!("/repos/acme/web/stacks?pull_request={n}")
        }
        pub const CREATE: &str = "/repos/acme/web/stacks";
        pub fn add(stack: i64) -> String {
            format!("/repos/acme/web/stacks/{stack}/add")
        }
        pub fn unstack(stack: i64) -> String {
            format!("/repos/acme/web/stacks/{stack}/unstack")
        }
    }

    /// `GET /deployments/{id}/statuses?per_page=1` (the latest status first).
    pub fn deployment_status(state: &str) -> Value {
        json!([{
            "state": state,
            "environment_url": "https://web.example.com",
            "log_url": "https://ci.example.com/run/1",
            "target_url": "https://ci.example.com/old",
            "created_at": "2026-11-28T11:01:00Z",
        }])
    }
}
