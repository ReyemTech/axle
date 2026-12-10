//! The delivery engine: a forge-neutral model of a change request and the `Forge` trait an
//! adapter implements. Nothing here names a forge's own types; adapters live in their own
//! modules.

pub mod compare;
pub mod decide;
pub mod execute;
pub mod forge;
pub mod github;
pub mod hints;
pub mod model;
pub mod observe;
pub mod queue;
pub mod review;
pub mod rules;
pub mod shadow;
pub mod webhook;

pub use forge::{Forge, ObserveError};
pub use model::{ForgeRepo, PrSnapshot};
