//! Vendor model families whose *wire* behaviour differs from the protocol
//! default.
//!
//! A protocol module normally forwards whatever the request carries. Some
//! endpoints refuse a perfectly legal value, and then the only safe body is the
//! default one; this module owns that knowledge so the lexicon of vendor names
//! has exactly one home rather than a copy in each wire layer.
//!
//! Only wire facts belong here. What the harness *steers* for a family (prompt
//! text, bounded continuations) is the engine's business — see
//! `crates/ox-engine/src/runner/muse.rs`.

/// Marker substrings of the Meta Muse family (`muse-ember-*`, `muse-spark-*`,
/// `muse-wonder-*`). Aggregators prefix model ids (`meta/muse-spark-1.3`,
/// `vendor/muse-ember-1.1`), so identity is a substring match and never a
/// prefix match.
pub const MUSE_MODEL_MARKERS: [&str; 3] = ["muse-ember", "muse-spark", "muse-wonder"];

/// Whether `model_id` names a Meta Muse-family model.
///
/// The Muse endpoints reject every `tool_choice` but `auto` with
/// `invalid_request_error` (`only "auto" is supported for tool_choice`), so a
/// wire layer that would emit `none`, `required` or a named choice must emit
/// `auto` instead. The match is ASCII case-insensitive because aggregators
/// spell ids either way (`MUSE-EMBER-1.0`), and allocation-free because it runs
/// per request.
#[must_use]
pub fn is_muse_model_id(model_id: &str) -> bool {
    let haystack = model_id.as_bytes();
    MUSE_MODEL_MARKERS.iter().any(|marker| {
        let needle = marker.as_bytes();
        haystack.len() >= needle.len()
            && haystack
                .windows(needle.len())
                .any(|window| window.eq_ignore_ascii_case(needle))
    })
}
