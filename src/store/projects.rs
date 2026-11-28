//! Project helpers shared by both backends.

/// The key a local project gets when another project already has `key`: `<key>-<first 6
/// characters of the folder hash>`, so same-named folders on one host stay distinct.
pub fn suffixed_local_key(key: &str, folder: &str) -> String {
    let short: String = folder.chars().take(6).collect();
    format!("{key}-{short}")
}
