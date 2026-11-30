//! Project helpers shared by both backends.

/// The key a local project gets when another project already has `key`: `<key>-<first 6
/// characters of the folder hash>`, so same-named folders on one host stay distinct.
pub fn suffixed_local_key(key: &str, folder: &str) -> String {
    let short: String = folder.chars().take(6).collect();
    format!("{key}-{short}")
}

/// How many numbered keys `local_key_candidates` offers after the two plain ones.
pub const LOCAL_KEY_TRIES: u32 = 100;

/// The keys a new local project tries, in order: `key`, then `suffixed_local_key`, then
/// `<suffixed>-2`, `-3`, … Retired local projects keep their keys (a reclaimed host name, see
/// `Store::release_host`, can leave both plain ones taken), so a new folder still gets one.
pub fn local_key_candidates(key: &str, folder: &str) -> impl Iterator<Item = String> {
    let suffixed = suffixed_local_key(key, folder);
    [key.to_string(), suffixed.clone()]
        .into_iter()
        .chain((2..=LOCAL_KEY_TRIES).map(move |n| format!("{suffixed}-{n}")))
}
