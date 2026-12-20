//! The offline tool catalog (`src/shared/catalog.json`) is the live router's tool list, so a
//! bridge built without the server lists exactly what `/mcp` serves.

use axle::mcp::AxleMcp;
use axle::shared::catalog;

#[test]
fn the_committed_catalog_matches_the_router() {
    let live = serde_json::to_string_pretty(&AxleMcp::tool_definitions()).unwrap() + "\n";
    if std::env::var_os("AXL_BLESS").is_some() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/src/shared/catalog.json");
        std::fs::write(path, &live).unwrap();
        return;
    }
    assert!(
        catalog::JSON == live,
        "src/shared/catalog.json is stale; run `AXL_BLESS=1 cargo test --test misc mcp_catalog::`"
    );
    // And it reads back as the same tools.
    assert_eq!(
        serde_json::to_value(catalog::tools()).unwrap(),
        serde_json::to_value(AxleMcp::tool_definitions()).unwrap()
    );
}
