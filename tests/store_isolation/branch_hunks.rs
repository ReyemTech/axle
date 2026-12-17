use super::*;
use axle::delivery::hunks::{FileHunks, HunkSet};
use axle::store::{BranchHunksWrite, HunkSource};

pg_scope_matrix!(
    scope_isolation_branch_hunks,
    |a: Arc<dyn Store>, b: Arc<dyn Store>| async move {
        let w = World::new(a, b).await;
        let set = HunkSet {
            base: None,
            files: vec![FileHunks {
                path: "src/a.rs".into(),
                old_path: None,
                status: "modified".into(),
                ranges: vec![[1, 9]],
            }],
            truncated: false,
        };
        let write = BranchHunksWrite {
            task: w.task.id,
            branch: "feat/a",
            head: "1111111111111111111111111111111111111111",
            source: HunkSource::Pr,
            set: &set,
            observed: T0,
            now: T0,
        };
        assert!(w.a.record_branch_hunks(&write).await.unwrap());
        let in_a = w.a.task_branch_hunks(w.task.id).await.unwrap();
        assert_eq!(in_a.len(), 1);
        // B sees none of A's sets, and writes nothing on A's task.
        assert!(w.b.task_branch_hunks(w.task.id).await.unwrap().is_empty());
        let newer = BranchHunksWrite {
            head: "2222222222222222222222222222222222222222",
            source: HunkSource::Hook,
            observed: T0 + Duration::minutes(1),
            ..write
        };
        assert!(!w.b.record_branch_hunks(&newer).await.unwrap());
        assert_eq!(w.a.task_branch_hunks(w.task.id).await.unwrap(), in_a);
    }
);
