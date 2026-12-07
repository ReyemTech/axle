//! Hook payload and output shapes for harnesses whose hooks do not speak Claude Code's.
//! The hook's own logic reads and writes Claude Code's shapes; a format module translates a
//! harness's payload into them on the way in and the output back on the way out.

pub mod antigravity;
pub mod copilot;
pub mod cursor;
pub mod devin;
pub mod gemini;
pub mod grok;
pub mod kiro;
pub mod openhands;
