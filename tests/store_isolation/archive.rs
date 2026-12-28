use super::*;
use async_trait::async_trait;
use axle::clock::TestClock;
use axle::domain::TokenId;
use axle::store::Recipient;
use axle::store::StoreResult;
use axle::store::archive::{
    ArchiveRow, ArchiveSink, ArchiveSnapshot, ArchiveSource, ImportOutcome, ImportPlan,
    MergeOptions,
};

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
        // (Row ids are unique database-wide, so it fails on A's ids; see
        // `plain_import_clears_other_scopes` for an import into a second scope.)
        let _ =
            w.b.archive_import(&plan, &mut VecSource(sink.rows.into_iter()))
                .await;
        assert_eq!(w.a.archive_counts().await.unwrap(), counts);
        assert_eq!(export(&*w.a).await, rows);
    }
);

/// Every `seq` of the `messages` rows in `rows`.
fn seqs(rows: &[(String, ArchiveRow)]) -> Vec<i64> {
    rows.iter()
        .filter(|(t, _)| t == "messages")
        .map(|(_, r)| r["seq"].as_i64().expect("seq"))
        .collect()
}

async fn rows_of(store: &dyn Store) -> Vec<(String, ArchiveRow)> {
    let mut sink = VecSink::default();
    store.archive_export(&mut sink).await.expect("export");
    sink.rows
}

async fn unread(store: &dyn Store, r: &Resolved) -> u64 {
    store
        .unread_count(
            Recipient::Agent {
                agent: r.agent.id,
                session: r.session.id,
            },
            None,
        )
        .await
        .unwrap()
}

/// Mail in `store`: a token, two agents (`me`, `peer`) of `PROJECT`, and `n` messages from
/// `peer` to `me`. Returns `(me, peer)`.
async fn mail_in(
    store: &Arc<dyn Store>,
    clock: &Arc<TestClock>,
    label: &str,
    n: usize,
) -> (Resolved, Resolved) {
    let token = TokenId::new();
    store
        .insert_token(token, label, &format!("hash-{token}"), T0)
        .await
        .unwrap();
    let me = resolve(store, clock, HOST, token).await;
    let peer = resolve(store, clock, "peer-host", token).await;
    let msgs = MessageService::new(store.clone(), clock.clone());
    for i in 0..n {
        msgs.send(
            &actor(&peer),
            NewMessage {
                to: Address::Agent(me.agent.id),
                subject: Some(format!("{label} {i}")),
                body: "mail".into(),
                importance: Importance::Normal,
                reply_to: None,
            },
        )
        .await
        .unwrap();
    }
    (me, peer)
}

pg_scope_matrix!(
    merge_offsets_clear_other_scopes,
    |a: Arc<dyn Store>, b: Arc<dyn Store>| async move {
        let clock = Arc::new(TestClock::new(T0));
        // B's mail first, so A's takes higher numbers than any of B's.
        let (me_b, peer_b) = mail_in(&b, &clock, "b", 2).await;
        mail_in(&a, &clock, "a", 6).await;
        let a_max = seqs(&rows_of(&*a).await).into_iter().max().unwrap();
        let a_rows = export(&*a).await;
        let before = (unread(&*b, &me_b).await, unread(&*b, &peer_b).await);
        assert_eq!(before.0, 2);

        // Another server's archive (numbered from 1) merged into B: the shift clears A's
        // numbers too, not only B's.
        let (other, _db) = crate::common::sqlite_store_fresh().await;
        mail_in(&other, &clock, "other", 3).await;
        let plan = ImportPlan {
            outbox_seq: 0,
            require_empty: false,
            merge: Some(MergeOptions {
                dry_run: false,
                now: T0 + Duration::hours(1),
            }),
        };
        let source = rows_of(&*other).await;
        let out = b
            .archive_import(&plan, &mut VecSource(source.into_iter()))
            .await
            .expect("merge into B");
        let ImportOutcome::Merged(report) = out else {
            panic!("{out:?}")
        };
        assert!(
            report.message_seq_offset >= a_max,
            "offset {} under A's {a_max}",
            report.message_seq_offset
        );
        // The source's agents fold into B's (same project, machine and harness): B's mail
        // stays unread and the source's joins it.
        assert_eq!(
            (unread(&*b, &me_b).await, unread(&*b, &peer_b).await),
            (before.0 + 3, before.1)
        );
        let merged = seqs(&rows_of(&*b).await);
        assert_eq!(merged.len(), 5);
        assert!(
            merged.iter().filter(|s| **s > a_max).count() == 3,
            "{merged:?}"
        );
        assert_eq!(export(&*a).await, a_rows, "A unchanged");
    }
);

pg_scope_matrix!(
    plain_import_clears_other_scopes,
    |a: Arc<dyn Store>, b: Arc<dyn Store>| async move {
        let clock = Arc::new(TestClock::new(T0));
        mail_in(&a, &clock, "a", 4).await;
        let a_max = seqs(&rows_of(&*a).await).into_iter().max().unwrap();
        let a_rows = export(&*a).await;
        // An archive from another server (its own numbering, from 1), as `axl move` brings.
        let (other, _db) = crate::common::sqlite_store_fresh().await;
        let (me, peer) = mail_in(&other, &clock, "other", 3).await;
        let source = rows_of(&*other).await;
        assert!(
            seqs(&source).iter().any(|s| *s <= a_max),
            "the numbers overlap"
        );
        let unread_src = unread(&*other, &me).await;
        assert_eq!(unread_src, 3);

        let plan = ImportPlan {
            outbox_seq: 0,
            require_empty: true,
            merge: None,
        };
        let out = b
            .archive_import(&plan, &mut VecSource(source.into_iter()))
            .await
            .expect("plain import into B");
        assert!(matches!(out, ImportOutcome::Imported(_)), "{out:?}");
        let imported = seqs(&rows_of(&*b).await);
        assert_eq!(imported.len(), 3);
        assert!(
            imported.iter().all(|s| *s > a_max),
            "{imported:?} not past A's {a_max}"
        );
        assert_eq!(
            unread(&*b, &me).await,
            unread_src,
            "cursors moved with the mail"
        );

        // A new message in B takes a fresh number.
        MessageService::new(b.clone(), clock.clone())
            .send(
                &actor(&peer),
                NewMessage {
                    to: Address::Agent(me.agent.id),
                    subject: Some("fresh".into()),
                    body: "after the import".into(),
                    importance: Importance::Normal,
                    reply_to: None,
                },
            )
            .await
            .expect("a new message in B");
        let after = seqs(&rows_of(&*b).await);
        assert!(after.iter().max() > imported.iter().max());
        assert_eq!(unread(&*b, &me).await, unread_src + 1);
        assert_eq!(export(&*a).await, a_rows, "A unchanged");
    }
);
