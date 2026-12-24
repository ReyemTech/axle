//! The `wake` integration test binary: one module per file under `tests/`, named
//! after the file, so `tests/<file>.rs`'s tests run as `<file>::…`. The list is
//! `scripts/ci/test-units.sh`'s source; `misc`'s `every_test_file_is_in_an_area` checks it.

#[macro_use]
#[allow(unused_macros)]
#[path = "../common/mod.rs"]
mod common;

#[path = "../autonomy_fleet.rs"]
mod autonomy_fleet;
#[path = "../autonomy_pickup.rs"]
mod autonomy_pickup;
#[path = "../autonomy_resume.rs"]
mod autonomy_resume;
#[path = "../autonomy_snapshot.rs"]
mod autonomy_snapshot;
#[path = "../autonomy_status.rs"]
mod autonomy_status;
#[path = "../wake_deferred.rs"]
mod wake_deferred;
#[path = "../wake_files.rs"]
mod wake_files;
#[path = "../wake_new_task.rs"]
mod wake_new_task;
#[path = "../wake_nudge.rs"]
mod wake_nudge;
#[path = "../wake_replicas.rs"]
mod wake_replicas;
#[path = "../wake_requests.rs"]
mod wake_requests;
#[path = "../wake_router.rs"]
mod wake_router;
#[path = "../wake_triggers.rs"]
mod wake_triggers;
