//! Event subscribers (`ServerBuilder::with_event_subscriber`).

use std::sync::Arc;

use super::context::ScopeContext;
use crate::events::Event;

/// A subscriber's failure on one event: logged with its name; the subscriber goes on.
pub type SubscriberError = Box<dyn std::error::Error + Send + Sync>;

/// Which events a subscriber hears.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Source {
    /// Every event, including those relayed from other replicas (`EventBus::subscribe`).
    All,
    /// Events this replica published (`EventBus::subscribe_local`). Use it for side
    /// effects, so a relayed event does not repeat the action on every replica.
    Local,
}

/// Reacts to events. Events are hints: durable state is re-read from the store.
#[async_trait::async_trait]
pub trait EventSubscriber: Send + Sync {
    /// Whether `on_event` wants `event` (checked before the call; default: every event).
    fn wants(&self, event: &Event) -> bool {
        let _ = event;
        true
    }

    async fn on_event(&self, ctx: &ScopeContext, event: &Event) -> Result<(), SubscriberError>;

    /// Called when events were missed: the subscriber lagged behind the bus, the bus
    /// relayed `Event::Lagged`, or the subscriber was restarted after a panic. Re-read
    /// durable state here. Default: nothing.
    async fn resync(&self, ctx: &ScopeContext) -> Result<(), SubscriberError> {
        let _ = ctx;
        Ok(())
    }
}

/// One subscriber registration. A subscriber runs on every replica, as one task per served
/// scope, so a slow subscriber lags alone.
#[derive(Clone)]
pub struct SubscriberSpec {
    /// Unique among jobs and subscribers: `[a-z0-9_-]`.
    pub name: &'static str,
    pub source: Source,
    pub subscriber: Arc<dyn EventSubscriber>,
}

impl SubscriberSpec {
    pub fn new(name: &'static str, source: Source, subscriber: Arc<dyn EventSubscriber>) -> Self {
        Self {
            name,
            source,
            subscriber,
        }
    }
}
