//! Where a work item's data comes from, and which part of a credential's budget share its
//! reads may use, carried in task-locals: the observer runs each item in `run`, a repository
//! pass marks its secondary reads `background`, and the transport reads `class` on each
//! reserve and records each read path with `note_read`.

use std::future::Future;
use std::sync::Mutex;

use crate::store::{ReadPath, Source, WorkOrigin};

/// The part of a credential's share a read may use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetClass {
    /// Webhook, rule and manual work: the whole share.
    Priority,
    /// Reconcile work and a repository pass's secondary reads: up to `BACKGROUND_PERCENT` of
    /// the share, so the rest stays free for webhook, rule and manual work.
    Background,
}

/// The percent of a credential's share background reads may use.
pub const BACKGROUND_PERCENT: u32 = 75;

impl BudgetClass {
    /// Reconcile work is background; every other origin is priority.
    pub fn of(origin: WorkOrigin) -> Self {
        match origin {
            WorkOrigin::Reconcile => Self::Background,
            _ => Self::Priority,
        }
    }

    /// The most of `share` this class may use: background at least one unit of a share
    /// that has any, so reconcile still makes progress on a tiny share.
    pub fn cap(self, share: u64) -> u64 {
        match self {
            Self::Priority => share,
            Self::Background => (share * u64::from(BACKGROUND_PERCENT) / 100).max(share.min(1)),
        }
    }
}

tokio::task_local! {
    static CLASS: BudgetClass;
    static ITEM: Mutex<Source>;
}

/// The class of the read being made: priority outside any item.
pub fn class() -> BudgetClass {
    CLASS.try_with(|c| *c).unwrap_or(BudgetClass::Priority)
}

/// Runs `f` with its reads in the background class (a repository pass's secondary reads).
pub async fn background<F: Future>(f: F) -> F::Output {
    with_class(BudgetClass::Background, f).await
}

/// Runs `f` with its reads in `class`.
pub async fn with_class<F: Future>(class: BudgetClass, f: F) -> F::Output {
    CLASS.scope(class, f).await
}

/// Records that the current item read through `path` (nothing outside an item).
pub fn note_read(path: ReadPath) {
    let _ = ITEM.try_with(|s| {
        let mut s = s.lock().unwrap_or_else(|e| e.into_inner());
        if !s.reads.contains(&path) {
            s.reads.push(path);
        }
    });
}

/// The current item's source so far; `None` outside an item.
pub fn current() -> Option<Source> {
    ITEM.try_with(|s| s.lock().unwrap_or_else(|e| e.into_inner()).clone())
        .ok()
}

/// Runs `f` as one item queued by `origin`: its reads in `BudgetClass::of(origin)` and
/// recorded. Returns `f`'s output and the item's source.
pub async fn run<F: Future>(
    origin: WorkOrigin,
    detail: Option<String>,
    f: F,
) -> (F::Output, Source) {
    let item = async {
        let out = f.await;
        (out, current().expect("inside the item's scope"))
    };
    ITEM.scope(
        Mutex::new(Source::new(origin, detail)),
        CLASS.scope(BudgetClass::of(origin), item),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_item_records_its_reads_and_class() {
        assert_eq!(class(), BudgetClass::Priority);
        note_read(ReadPath::Rest);
        assert_eq!(current(), None, "nothing outside an item");
        let ((inner, outer), src) = run(WorkOrigin::Webhook, Some("push".into()), async {
            note_read(ReadPath::Graphql);
            let inner = background(async {
                note_read(ReadPath::Rest);
                note_read(ReadPath::Graphql);
                class()
            })
            .await;
            (inner, class())
        })
        .await;
        assert_eq!(
            (inner, outer),
            (BudgetClass::Background, BudgetClass::Priority)
        );
        assert_eq!(src.origin, WorkOrigin::Webhook);
        assert_eq!(src.detail.as_deref(), Some("push"));
        assert_eq!(src.reads, vec![ReadPath::Graphql, ReadPath::Rest]);
        let (c, _) = run(WorkOrigin::Reconcile, None, async { class() }).await;
        assert_eq!(c, BudgetClass::Background);
        assert_eq!(BudgetClass::Background.cap(1000), 750);
        assert_eq!(BudgetClass::Priority.cap(1000), 1000);
        assert_eq!(BudgetClass::Background.cap(1), 1, "at least one unit");
        assert_eq!(BudgetClass::Background.cap(0), 0);
    }
}
