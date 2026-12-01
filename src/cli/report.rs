//! `axl report released|deployed`: tells Axle that a version was released or deployed, so
//! the tasks it ships move to Released or Deployed.
//!
//! With `AXL_DELIVERY_URL` and `AXL_DELIVERY_SECRET` set (CI, a Pulumi run, an ArgoCD hook)
//! it sends the project's signed webhook; otherwise it posts `/v1/delivery/report` with this
//! machine's agent token and the detected project. `--soft` never fails a script: any error
//! is one stderr line and exit 0.

use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::Value;
use time::OffsetDateTime;

use crate::bridge::project::{Env, resolve_project};
use crate::client::{AxlDir, read_token, resolve_server_url_with_warning};
use crate::delivery::signal::{ReportBody, ReportKind};

/// How long one report may take.
pub const TIMEOUT: Duration = Duration::from_secs(10);

/// What to report (the `axl report` subcommands).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReportArgs {
    Released {
        version: String,
        sha: Option<String>,
        url: Option<String>,
        tasks: Vec<String>,
        project: Option<String>,
        soft: bool,
    },
    Deployed {
        environment: String,
        /// A released version, or a merge SHA (7 to 40 hex).
        version: String,
        url: Option<String>,
        project: Option<String>,
        soft: bool,
    },
}

impl ReportArgs {
    fn soft(&self) -> bool {
        match self {
            Self::Released { soft, .. } | Self::Deployed { soft, .. } => *soft,
        }
    }

    fn project(&self) -> Option<&str> {
        match self {
            Self::Released { project, .. } | Self::Deployed { project, .. } => project.as_deref(),
        }
    }

    fn body(&self) -> ReportBody {
        match self {
            Self::Released {
                version,
                sha,
                url,
                tasks,
                ..
            } => ReportBody {
                kind: ReportKind::Released,
                version: version.clone(),
                sha: sha.clone(),
                environment: None,
                url: url.clone(),
                tasks: (!tasks.is_empty()).then(|| tasks.clone()),
                project: None,
            },
            Self::Deployed {
                environment,
                version,
                url,
                ..
            } => ReportBody {
                kind: ReportKind::Deployed,
                version: version.clone(),
                sha: None,
                environment: Some(environment.clone()),
                url: url.clone(),
                tasks: None,
                project: None,
            },
        }
    }
}

/// Where `axl report` runs: the environment, the working directory (project detection),
/// the home directory (`~/.axl`: server and token), the machine name and the time.
pub struct ReportEnv {
    pub vars: Env,
    pub cwd: PathBuf,
    pub home: PathBuf,
    pub host: String,
    pub now: OffsetDateTime,
}

/// Runs the report and returns the process exit code: 0 on success (or any error with
/// `--soft`), 1 otherwise. Prints the server's result line on `out`.
pub async fn report(
    args: ReportArgs,
    env: &ReportEnv,
    out: &mut impl Write,
    err: &mut impl Write,
) -> u8 {
    match send(&args, env).await {
        Ok(message) => {
            let _ = writeln!(out, "{message}");
            0
        }
        Err(reason) if args.soft() => {
            let _ = writeln!(
                err,
                "axl: report failed (ignored with --soft): {}",
                one_line(&reason)
            );
            0
        }
        Err(reason) => {
            let _ = writeln!(err, "axl: report failed: {reason}");
            1
        }
    }
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

async fn send(args: &ReportArgs, env: &ReportEnv) -> Result<String, String> {
    let client = reqwest::Client::builder()
        .default_headers(crate::version::client_headers())
        .timeout(TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| format!("cannot start an HTTP client: {e}"))?;
    let mut body = args.body();
    match (
        env.vars.get("AXL_DELIVERY_URL"),
        env.vars.get("AXL_DELIVERY_SECRET"),
    ) {
        (Some(url), Some(secret)) => {
            let bytes = serde_json::to_vec(&body).expect("a report serializes");
            let ts = env.now.unix_timestamp();
            let req = client
                .post(url)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .header("x-axl-timestamp", ts.to_string())
                .header(
                    "x-axl-signature",
                    crate::delivery::seal::sign(secret.as_bytes(), ts, &bytes),
                )
                .header(
                    crate::http::delivery::DELIVERY_HEADER,
                    uuid::Uuid::now_v7().to_string(),
                )
                .body(bytes);
            reply(req, "the delivery webhook").await
        }
        (Some(_), None) => Err("AXL_DELIVERY_URL is set but AXL_DELIVERY_SECRET is not".into()),
        (None, Some(_)) => Err("AXL_DELIVERY_SECRET is set but AXL_DELIVERY_URL is not".into()),
        (None, None) => {
            let project = match args.project() {
                Some(p) => p.trim().to_string(),
                None => resolve_project(&env.cwd, &env.vars, &env.host).ok_or(
                    "cannot tell the project here; pass --project <key> or set AXL_PROJECT",
                )?,
            };
            body.project = Some(project);
            let dir = AxlDir::new(&env.home);
            let token = read_token(env.vars.get("AXL_TOKEN"), &dir)
                .map_err(|e| format!("no agent token ({e}); run `axl login`"))?;
            let (base, _) = resolve_server_url_with_warning(env.vars.get("AXL_SERVER_URL"), &dir);
            let req = client
                .post(format!("{base}/v1/delivery/report"))
                .bearer_auth(token)
                .json(&body);
            reply(req, &base).await
        }
    }
}

/// Sends `req` and reads the result line, or says what went wrong (never the URL's secret
/// parts: reqwest errors are reduced to their kind).
async fn reply(req: reqwest::RequestBuilder, to: &str) -> Result<String, String> {
    let res = req.send().await.map_err(|e| {
        let why = if e.is_timeout() {
            "timed out"
        } else if e.is_connect() {
            "connection failed"
        } else {
            "request failed"
        };
        format!("{why} talking to {to}")
    })?;
    let status = res.status();
    let body: Value = res.json().await.unwrap_or(Value::Null);
    let text = |k: &str| body.get(k).and_then(Value::as_str).map(str::to_string);
    match status.as_u16() {
        202 => text("message").ok_or_else(|| "the server sent no result".to_string()),
        401 if to == "the delivery webhook" => Err(
            "the webhook refused the signature (check AXL_DELIVERY_SECRET and this machine's clock)"
                .into(),
        ),
        404 if to == "the delivery webhook" => Err(
            "no such webhook (check AXL_DELIVERY_URL; webhooks need AXL_SECRET_KEY on the server)"
                .into(),
        ),
        409 => Err("this delivery was already reported".into()),
        _ => Err(match text("error") {
            Some(e) => format!("{e} (HTTP {})", status.as_u16()),
            None => format!("the server answered HTTP {}", status.as_u16()),
        }),
    }
}
