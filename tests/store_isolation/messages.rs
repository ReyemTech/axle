use super::*;
use axle::store::{InboxFilter, Recipient};

pg_scope_matrix!(
    scope_isolation_messages,
    |a: Arc<dyn Store>, b: Arc<dyn Store>| async move {
        let w = World::new(a, b).await;
        let me = Recipient::Agent {
            agent: w.me.agent.id,
            session: w.me.session.id,
        };
        let filter = InboxFilter::default();
        let unread = w.a.unread_count(me, None).await.unwrap();
        let inbox = w.a.inbox(me, &filter, T0).await.unwrap();
        assert!(inbox.iter().any(|i| i.message.id == w.message));
        let found = w.a.search_messages("isolated", None, 10).await.unwrap();
        assert!(!found.is_empty());
        assert!(w.b.inbox(me, &filter, T0).await.unwrap().is_empty());
        assert!(w.b.get_message(w.message).await.unwrap().is_none());
        assert!(
            w.b.search_messages("isolated", None, 10)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(w.b.unread_count(me, None).await.unwrap(), 0);
        assert!(w.b.list_messages(None, None, 10).await.unwrap().is_empty());
        let receipts = w.b.message_receipts(&[w.message]).await.unwrap();
        assert!(
            receipts
                .iter()
                .all(|r| r.recipients == 0 && r.read == 0 && !r.replied),
            "{receipts:?}"
        );
        assert!(w.b.task_thread(w.task.id).await.unwrap().is_empty());
        assert!(
            w.b.undelivered_direct_mail(me, None)
                .await
                .unwrap()
                .is_empty()
        );

        // Acking or reading A's mail from B applies nothing.
        assert_eq!(w.b.ack_messages(me, &[w.message], T0).await.unwrap(), 0);
        assert_eq!(w.b.mark_read(me, &[w.message], T0).await.unwrap(), 0);

        assert_eq!(w.a.unread_count(me, None).await.unwrap(), unread);
        assert_eq!(w.a.inbox(me, &filter, T0).await.unwrap().len(), inbox.len());
        assert_eq!(
            w.a.search_messages("isolated", None, 10).await.unwrap(),
            found
        );
    }
);
