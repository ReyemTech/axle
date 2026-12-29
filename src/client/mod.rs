//! Client-side state under `~/.axl/`: the server URL, the token, and (later) the
//! enrollment manifest. Everything takes the home directory as a parameter so tests
//! never touch the real one.

pub mod api;
pub mod config;
pub mod url;

pub use api::{Api, DeviceStartReply, PollStatus, ReviewJob, ScopeInfo, SessionState, WhoAmI};

pub use config::{
    AxlDir, ClientConfig, ClientError, DEFAULT_SERVER, DEFAULT_SERVER_URL, HostSource,
    LocalProjects, RepoBinding, Selection, ServerEntry, Target, UsageConfig, binding_for,
    host_from_process, load_config, load_local_projects, process_selection, read_token,
    read_token_for, remove_token, resolve_host, resolve_server_url,
    resolve_server_url_with_warning, resolve_target, save_config, save_local_projects,
    select_for_process, target_for, target_or_default, unknown_server, usage_off, write_token,
    write_token_for,
};
