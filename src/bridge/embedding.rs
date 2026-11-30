//! Embedding hosts (harness adapters design, "Embedding hosts"): apps that run a harness's
//! controller themselves and are the only writer of its sessions. A controller adapter
//! (Codex's app-server) refuses to attach under one, so Axle never becomes a competing
//! writer whose turns the host's UI does not show. Hooks keep delivering mail there.

/// A host that owns the session's writer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbeddingHost {
    /// Conductor runs its own `codex app-server`; it sets `CONDUCTOR_SESSION_ID`.
    Conductor,
    /// T3 Code. Its marker is not confirmed yet: any `T3CODE_*` variable counts.
    T3,
}

impl EmbeddingHost {
    pub fn name(self) -> &'static str {
        match self {
            EmbeddingHost::Conductor => "conductor",
            EmbeddingHost::T3 => "t3",
        }
    }

    /// The host named by `name` (as `name()` gives it).
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "conductor" => Some(EmbeddingHost::Conductor),
            "t3" => Some(EmbeddingHost::T3),
            _ => None,
        }
    }

    /// Why a controller adapter will not attach.
    pub fn refusal(self) -> String {
        let host = match self {
            EmbeddingHost::Conductor => "Conductor",
            EmbeddingHost::T3 => "T3 Code",
        };
        format!("{host} owns this thread")
    }
}

/// The embedding host the environment names, if any. `vars` lists `(name, value)` pairs.
pub fn embedding_host<'a>(
    vars: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Option<EmbeddingHost> {
    let mut t3 = false;
    for (name, value) in vars {
        if name == "CONDUCTOR_SESSION_ID" && !value.trim().is_empty() {
            return Some(EmbeddingHost::Conductor);
        }
        if name.starts_with("T3CODE_") {
            t3 = true;
        }
    }
    t3.then_some(EmbeddingHost::T3)
}

/// `embedding_host` over this process's environment.
pub fn from_process() -> Option<EmbeddingHost> {
    let vars: Vec<(String, String)> = std::env::vars().collect();
    embedding_host(vars.iter().map(|(k, v)| (k.as_str(), v.as_str())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_conductor_before_t3() {
        assert_eq!(
            embedding_host([("T3CODE_X", "1"), ("CONDUCTOR_SESSION_ID", "abc")]),
            Some(EmbeddingHost::Conductor)
        );
        assert_eq!(
            embedding_host([("T3CODE_PORT", "1")]),
            Some(EmbeddingHost::T3)
        );
        assert_eq!(embedding_host([("CONDUCTOR_SESSION_ID", " ")]), None);
        assert_eq!(embedding_host([("HOME", "/h")]), None);
    }
}
