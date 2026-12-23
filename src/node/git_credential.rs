//! `axl node git-credential`: the git credential helper a fleet run's git uses for
//! `https://github.com` (set through `GIT_CONFIG_*`, never `.git/config`), and `--print-token`
//! for the `gh` shim. It reads the run from its environment (`AXL_SERVER_URL`, `AXL_TOKEN`,
//! `AXL_FLEET_RUN`, `AXL_FLEET_EPOCH`) and asks the server for the run's GitHub App token.

use std::io::{Read, Write};

use super::api::{GitTokenReply, NodeApi};
use crate::shared::fleet as wire;

/// The run's token, or why there is none.
async fn token(env: &dyn Fn(&str) -> Option<String>) -> Result<String, String> {
    let get = |k: &str| {
        env(k)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .ok_or_else(|| format!("{k} is not set: not inside a fleet run"))
    };
    let server = get("AXL_SERVER_URL")?;
    let run_token = get("AXL_TOKEN")?;
    let run: uuid::Uuid = get(wire::RUN_ENV)?
        .parse()
        .map_err(|_| format!("{} is not a run id", wire::RUN_ENV))?;
    let epoch: i64 = get(wire::EPOCH_ENV)?
        .parse()
        .map_err(|_| format!("{} is not a number", wire::EPOCH_ENV))?;
    match NodeApi::new(&server)
        .git_token(run, &run_token, epoch)
        .await
    {
        Ok(GitTokenReply::Token(t)) => Ok(t.token),
        Ok(GitTokenReply::NoApp(why)) => Err(format!("no App token: {why}")),
        Err(e) => Err(e.to_string()),
    }
}

/// Runs the helper: `args` are what follows `git-credential` (`get`, `store`, `erase`, or
/// `--print-token`). The exit code: `get` and `--print-token` fail (1) when there is no
/// token, so git and `gh` fall back to their own credentials.
pub async fn run(
    args: &[String],
    env: &dyn Fn(&str) -> Option<String>,
    stdin: &mut dyn Read,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let print_token = args.iter().any(|a| a == "--print-token");
    let op = args
        .iter()
        .find(|a| !a.starts_with('-'))
        .map(String::as_str);
    if !print_token {
        // git writes the request's attributes; read them so it never blocks on the pipe.
        let mut ignored = String::new();
        let _ = stdin.read_to_string(&mut ignored);
        if op != Some("get") {
            return 0; // `store` and `erase`: the server owns the token.
        }
    }
    match token(env).await {
        Ok(t) if print_token => {
            let _ = writeln!(out, "{t}");
            0
        }
        Ok(t) => {
            let _ = write!(out, "username=x-access-token\npassword={t}\n");
            0
        }
        Err(why) => {
            let _ = writeln!(err, "axl node git-credential: {why}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(args: &[&str], env: &dyn Fn(&str) -> Option<String>) -> (i32, String, String) {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let code = rt.block_on(run(
            &args,
            env,
            &mut &b"protocol=https\nhost=github.com\n\n"[..],
            &mut out,
            &mut err,
        ));
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    #[test]
    fn store_and_erase_do_nothing_and_get_outside_a_run_fails_quietly() {
        let none = |_: &str| None;
        assert_eq!(call(&["store"], &none), (0, String::new(), String::new()));
        assert_eq!(call(&["erase"], &none), (0, String::new(), String::new()));
        let (code, out, err) = call(&["get"], &none);
        assert_eq!((code, out.as_str()), (1, ""));
        assert!(err.contains("not inside a fleet run"), "{err}");
        let (code, out, _) = call(&["--print-token"], &none);
        assert_eq!((code, out.as_str()), (1, ""));
    }
}
