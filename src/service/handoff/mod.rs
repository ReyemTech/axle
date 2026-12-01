//! Session handoff (docs/superpowers/specs/2026-12-01-session-handoff-design.md): Axle asks a
//! session to write a handoff at a safe point, resets it (a pane driver, or the human typing
//! `/clear`), and continues in the fresh session.
//!
//! This step holds the pure rules (`rules`) and the exact texts (`text`); the service that
//! drives the state machine over `store::handoffs` comes with the compose and save step.

pub mod rules;
pub mod text;
