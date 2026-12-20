//! Labels a client checks before it sends them: project keys, host and harness names, machine
//! names. The server checks the same rules (`service::identity`, `service::hosts`).

use crate::bridge::sanitize_label;
use crate::shared::protocol::UNKNOWN;

/// Why a label was refused; shown as `invalid <field>: <reason>`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid {field}: {reason}")]
pub struct LabelError {
    pub field: &'static str,
    pub reason: &'static str,
}

/// Longest accepted host or harness, in bytes.
pub const NAME_MAX: usize = 64;

/// Longest accepted project key, in bytes.
pub const PROJECT_KEY_MAX: usize = 200;

/// Accepts only `[A-Za-z0-9._:@-]` (plus `/` when `slash`), at most `max` bytes. Hosts and
/// harnesses may not contain `/`, which separates the parts of an agent label.
pub fn check_label(
    field: &'static str,
    value: &str,
    max: usize,
    slash: bool,
) -> Result<(), LabelError> {
    if value.len() > max {
        return Err(LabelError {
            field,
            reason: "too long",
        });
    }
    let ok = value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b".:_@-".contains(&b) || (slash && b == b'/'));
    if !ok {
        return Err(LabelError {
            field,
            reason: if slash {
                "only letters, digits and . _ : @ - / are allowed"
            } else {
                "only letters, digits and . _ : @ - are allowed"
            },
        });
    }
    Ok(())
}

/// The first segment of every local project key (`local/<host>/<folder>`).
pub const LOCAL_PREFIX: &str = "local/";

/// A machine name as the bridge would send it, or why it cannot be one: `unknown` (what an
/// empty name becomes) is refused, since every client without a name shares it.
pub fn machine_name(raw: &str) -> Result<String, String> {
    let name = sanitize_label(raw);
    if name == UNKNOWN || raw.trim().is_empty() {
        return Err("name the machine with letters, digits and . _ : @ - (at most 64)".into());
    }
    Ok(name)
}

/// The command the connect panel tells a person with `axl` already installed to paste. It
/// is `axl install`, not `axl login`, so the harnesses get configured too.
pub fn login_command(url: &str, code: &str) -> String {
    format!("axl install --server {url} --code {code}")
}
