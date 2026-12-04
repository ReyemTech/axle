use super::*;
use async_trait::async_trait;
use axle::store::StoreResult;
use axle::store::archive::{ArchiveRow, ArchiveSink, ArchiveSnapshot, ArchiveSource, ImportPlan};

#[derive(Default)]
struct VecSink {
    rows: Vec<(String, ArchiveRow)>,
}

#[async_trait]
impl ArchiveSink for VecSink {
    async fn begin(&mut self, _: &ArchiveSnapshot) -> StoreResult<()> {
        Ok(())
    }
    async fn row(&mut self, table: &'static str, row: ArchiveRow) -> StoreResult<()> {
        self.rows.push((table.to_string(), row));
        Ok(())
    }
}

struct VecSource(std::vec::IntoIter<(String, ArchiveRow)>);

#[async_trait]
impl ArchiveSource for VecSource {
    async fn next_row(&mut self) -> StoreResult<Option<(String, ArchiveRow)>> {
        Ok(self.0.next())
    }
}

async fn export(store: &dyn Store) -> Vec<String> {
    let mut sink = VecSink::default();
    store.archive_export(&mut sink).await.expect("export");
    let mut rows: Vec<String> = sink
        .rows
        .iter()
        .map(|(t, r)| format!("{t} {}", serde_json::to_string(r).unwrap()))
        .collect();
    rows.sort();
    rows
}

pg_scope_matrix!(
    scope_isolation_archive,
    |a: Arc<dyn Store>, b: Arc<dyn Store>| async move {
        let w = World::new(a, b).await;
        let counts = w.a.archive_counts().await.unwrap();
        let rows = export(&*w.a).await;
        assert!(
            rows.iter().any(|r| r.starts_with("tasks ")),
            "A exports its task"
        );
        // B counts and exports none of A's rows (tokens are server-level: B's export lists
        // only the tokens granted to B, and there are none).
        let in_b = w.b.archive_counts().await.unwrap();
        assert!(in_b.values().all(|n| *n == 0), "{in_b:?}");
        assert!(export(&*w.b).await.is_empty());

        // Importing A's own archive into B cannot reach A's rows, whatever it does in B.
        let mut sink = VecSink::default();
        w.a.archive_export(&mut sink).await.unwrap();
        let plan = ImportPlan {
            outbox_seq: 0,
            require_empty: true,
            merge: None,
        };
        let _ =
            w.b.archive_import(&plan, &mut VecSource(sink.rows.into_iter()))
                .await;
        assert_eq!(w.a.archive_counts().await.unwrap(), counts);
        assert_eq!(export(&*w.a).await, rows);
    }
);
