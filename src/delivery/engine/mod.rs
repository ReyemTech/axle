//! The delivery engine: a forge-neutral model of a change request and the `Forge` trait an
//! adapter implements. Nothing here names a forge's own types; adapters live in their own
//! modules.

pub mod ancestry;
pub mod approval;
pub mod auto_restack;
pub mod backfill;
pub mod budget;
pub mod compare;
pub mod decide;
pub mod execute;
pub mod extend;
pub mod forge;
pub mod github;
pub mod handle;
pub mod hints;
pub mod checklist;
pub mod labels;
pub mod local_review;
pub mod log;
pub mod merge_queue;
pub mod merges;
pub mod model;
pub mod observe;
pub mod owner_merge;
pub mod owners;
pub mod patch;
pub mod perform;
pub mod project;
pub mod queue;
pub mod registry;
pub mod registry_handler;
pub mod restack;
pub mod review;
pub mod risk_tiers;
pub mod rules;
pub mod runner;
pub mod source;
pub mod status;
pub mod tier_presets;
pub mod waits;
pub mod webhook;

pub use extend::{ExtensionError, ObserverExtension};
pub use forge::{Forge, ObserveError};
pub use model::{ForgeRepo, PrSnapshot};
pub use registry::{ActionHandler, ActionHandlers, Rule, RuleRegistry};
