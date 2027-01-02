//! `ui/openapi.json` is the operator API's OpenAPI document (`GET /v1/openapi.json`), which
//! the React UI generates its client types from (`ui/src/api/schema.ts`), so a changed
//! answer fails here and in the `ui` job.

#[test]
fn the_ui_openapi_snapshot_matches_the_server() {
    let live = serde_json::to_string_pretty(&axle::http::operator::openapi()).unwrap() + "\n";
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/ui/openapi.json");
    if std::env::var_os("AXL_BLESS").is_some() {
        std::fs::write(path, &live).unwrap();
        return;
    }
    let pinned = std::fs::read_to_string(path).unwrap_or_default();
    assert!(
        pinned == live,
        "ui/openapi.json is stale; run `AXL_BLESS=1 cargo test --test misc http_openapi_snapshot::` \
         then `npm run api:gen` in ui/"
    );
}
