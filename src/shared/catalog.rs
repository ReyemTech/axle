//! The MCP tool list `/mcp` serves, as data: the bridge answers `tools/list` with it while the
//! server is unreachable, in builds with and without the server. `catalog.json` is
//! `AxleMcp::tool_definitions()` written out; `tests/mcp_catalog.rs` fails when it is stale
//! (`AXL_BLESS=1 cargo test --test misc mcp_catalog::` writes it again).

use rmcp::model::Tool;

/// The committed catalog, as written.
pub const JSON: &str = include_str!("catalog.json");

/// Every tool `/mcp` lists.
pub fn tools() -> Vec<Tool> {
    serde_json::from_str(JSON).expect("src/shared/catalog.json is a list of MCP tools")
}
