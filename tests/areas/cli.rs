//! The `cli` integration test binary: one module per file under `tests/`, named
//! after the file, so `tests/<file>.rs`'s tests run as `<file>::…`. The list is
//! `scripts/ci/test-units.sh`'s source; `misc`'s `every_test_file_is_in_an_area` checks it.

#[macro_use]
#[allow(unused_macros)]
#[path = "../common/mod.rs"]
mod common;

#[path = "../brew_formula.rs"]
mod brew_formula;
#[path = "../check.rs"]
mod check;
#[path = "../cli.rs"]
mod cli;
#[path = "../cli_accounts.rs"]
mod cli_accounts;
#[path = "../cli_config.rs"]
mod cli_config;
#[path = "../cli_db.rs"]
mod cli_db;
#[path = "../cli_doctor.rs"]
mod cli_doctor;
#[path = "../cli_github.rs"]
mod cli_github;
#[path = "../cli_handoff_status.rs"]
mod cli_handoff_status;
#[path = "../cli_hosts.rs"]
mod cli_hosts;
#[path = "../cli_login.rs"]
mod cli_login;
#[path = "../cli_man.rs"]
mod cli_man;
#[path = "../cli_move.rs"]
mod cli_move;
#[path = "../cli_onboarding.rs"]
mod cli_onboarding;
#[path = "../cli_opencode.rs"]
mod cli_opencode;
#[path = "../cli_plain_output.rs"]
mod cli_plain_output;
#[path = "../cli_report.rs"]
mod cli_report;
#[path = "../cli_reviewer.rs"]
mod cli_reviewer;
#[path = "../cli_server.rs"]
mod cli_server;
#[path = "../cli_sources.rs"]
mod cli_sources;
#[path = "../cli_upgrade.rs"]
mod cli_upgrade;
#[path = "../eval_harness.rs"]
mod eval_harness;
#[path = "../latest_release.rs"]
mod latest_release;
#[path = "../usage_collect.rs"]
mod usage_collect;
#[path = "../usage_local.rs"]
mod usage_local;
#[path = "../usage_parsers.rs"]
mod usage_parsers;
#[path = "../usage_prices.rs"]
mod usage_prices;
#[path = "../usage_reprice.rs"]
mod usage_reprice;
#[path = "../worktree_add.rs"]
mod worktree_add;
#[path = "../worktree_cleanup.rs"]
mod worktree_cleanup;
