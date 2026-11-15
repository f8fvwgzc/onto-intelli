//! `builtin:code-graph`: the vocabulary local-graph-intelli-engine ("lge")
//! projects a code index onto (docs/design/TYPED.md section 10, D9), and the
//! frozen recipe lge computes object ids with (docs/CODE_GRAPH.md).
//!
//! lge owns code instances; onto-intelli owns the vocabulary. lge writes a
//! coarse projection (components, endpoints, tables, channels and the
//! observed edges between them) as JSONL mutations, so it has to compute
//! every id itself. [`id`] is that computation, and changing what it
//! returns for any input breaks every store that holds a projection.

use std::fmt::Write as _;

use crate::{Error, Result};

/// The package's TOML, `builtin:code-graph`.
pub use crate::schema::CODE_GRAPH_SCHEMA as SCHEMA;

/// The projection version this vocabulary follows (`[pack] projection`,
/// and the `projection` every `code_index` carries). It is the shape of
/// lge's export, not lge's storage schema version.
pub const PROJECTION: u32 = 1;

/// Longest id, in bytes (the engine refuses longer ids as well).
pub const MAX_ID_BYTES: usize = 256;

/// Longest index name (`source`), in characters.
pub const MAX_SOURCE_CHARS: usize = 40;

/// The projected kinds with their identity: the properties of the kind's
/// unique tuple, in order. Their values, in this order, are the parts of
/// the kind's id.
pub const KINDS: &[(&str, &[&str])] = &[
    ("code_index", &["source"]),
    ("code_component", &["source", "path"]),
    ("api_endpoint", &["source", "http_method", "route"]),
    ("code_table", &["source", "name"]),
    ("message_channel", &["source", "name"]),
];

/// The identity properties of a projected `kind`, or `None` when the kind
/// is not one of [`KINDS`].
pub fn identity(kind: &str) -> Option<&'static [&'static str]> {
    KINDS.iter().find(|(k, _)| *k == kind).map(|(_, parts)| *parts)
}

/// Is `source` a valid index name: 1 to [`MAX_SOURCE_CHARS`] characters of
/// `a-z`, `0-9`, `_` and `-` (the pattern of every `source` property)?
pub fn valid_source(source: &str) -> bool {
    (1..=MAX_SOURCE_CHARS).contains(&source.len())
        && source.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// Escape one id part (frozen): `%` becomes `%25`, `.` becomes `%2E`, `>`
/// becomes `%3E`, and a control character (Unicode category Cc: U+0000 to
/// U+001F and U+007F to U+009F) becomes `%XX` for each of its UTF-8 bytes,
/// in upper-case hex. Every other character is kept as it is, `/` and
/// non-ASCII letters included.
pub fn escape_part(part: &str) -> String {
    let mut out = String::with_capacity(part.len());
    for c in part.chars() {
        match c {
            '%' => out.push_str("%25"),
            '.' => out.push_str("%2E"),
            '>' => out.push_str("%3E"),
            c if c.is_control() => {
                let mut buf = [0u8; 4];
                for b in c.encode_utf8(&mut buf).bytes() {
                    // Writing to a String cannot fail.
                    let _ = write!(out, "%{b:02X}");
                }
            }
            c => out.push(c),
        }
    }
    out
}

/// The id of a projected object (frozen recipe): `{kind}:{parts}`, where
/// `parts` are the values of the kind's identity ([`KINDS`]), in order,
/// each escaped by [`escape_part`] and joined with `.`.
///
/// Refused: a kind that is not projected, the wrong number of parts, an
/// empty part, a first part (the `source`) that is not a valid index name,
/// and an id the engine refuses: one longer than [`MAX_ID_BYTES`] bytes, or
/// one that ends with `:` (the recipe never escapes `:`, so a last part
/// such as a channel `events:` gives one). The exporter skips and reports
/// such an object.
pub fn id(kind: &str, parts: &[&str]) -> Result<String> {
    let names = identity(kind).ok_or_else(|| {
        let kinds: Vec<&str> = KINDS.iter().map(|(k, _)| *k).collect();
        Error::invalid(format!("code-graph id: unknown kind '{kind}' (one of {})", kinds.join(", ")))
    })?;
    if parts.len() != names.len() {
        return Err(Error::invalid(format!(
            "code-graph id: {kind} takes {} part(s) ({}), got {}",
            names.len(),
            names.join(", "),
            parts.len()
        )));
    }
    if let Some(i) = parts.iter().position(|p| p.is_empty()) {
        return Err(Error::invalid(format!("code-graph id: {kind}: {} is empty", names[i])));
    }
    if !valid_source(parts[0]) {
        return Err(Error::invalid(format!(
            "code-graph id: source '{}' must be 1 to {MAX_SOURCE_CHARS} characters of a-z, 0-9, _ and -",
            parts[0]
        )));
    }
    let escaped: Vec<String> = parts.iter().map(|p| escape_part(p)).collect();
    let id = format!("{kind}:{}", escaped.join("."));
    if id.len() > MAX_ID_BYTES {
        return Err(Error::invalid(format!(
            "code-graph id: the {kind} id is {} bytes, more than {MAX_ID_BYTES}",
            id.len()
        )));
    }
    if id.ends_with(':') {
        return Err(Error::invalid(format!(
            "code-graph id: the {kind} id '{id}' ends with ':', which the engine refuses"
        )));
    }
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(kind: &str, parts: &[&str]) -> String {
        id(kind, parts).unwrap_or_else(|e| panic!("{kind} {parts:?}: {e}"))
    }

    #[test]
    fn ids_match_the_frozen_golden_values() {
        let golden = [
            ("code_index", vec!["shop"], "code_index:shop"),
            ("code_component", vec!["shop", "services/orders"], "code_component:shop.services/orders"),
            ("code_component", vec!["shop", "."], "code_component:shop.%2E"),
            ("api_endpoint", vec!["shop", "GET", "/v1/orders/{id}"], "api_endpoint:shop.GET./v1/orders/{id}"),
            (
                "api_endpoint",
                vec!["shop", "GET", "/v1/rates/{from}>{to}.json"],
                "api_endpoint:shop.GET./v1/rates/{from}%3E{to}%2Ejson",
            ),
            ("api_endpoint", vec!["shop", "GET", "/v1/search%20all"], "api_endpoint:shop.GET./v1/search%2520all"),
            ("code_table", vec!["shop", "orders"], "code_table:shop.orders"),
            ("code_table", vec!["shop", "größe"], "code_table:shop.größe"),
            ("code_table", vec!["shop", "public.orders"], "code_table:shop.public%2Eorders"),
            ("message_channel", vec!["shop", "commandes.reçues"], "message_channel:shop.commandes%2Ereçues"),
            ("message_channel", vec!["a-b_9", "注文>作成"], "message_channel:a-b_9.注文%3E作成"),
        ];
        for (kind, parts, want) in golden {
            assert_eq!(ok(kind, &parts), want, "{kind} {parts:?}");
        }
    }

    #[test]
    fn control_characters_are_escaped_per_utf8_byte_in_upper_case_hex() {
        assert_eq!(escape_part("a\tb\nc"), "a%09b%0Ac");
        assert_eq!(escape_part("\u{0}\u{1f}\u{7f}"), "%00%1F%7F");
        assert_eq!(escape_part("x\u{85}y\u{9f}"), "x%C2%85y%C2%9F");
        // Not control characters: kept as they are.
        assert_eq!(escape_part("\u{a0}\u{2028} é/{}"), "\u{a0}\u{2028} é/{}");
        assert_eq!(ok("message_channel", &["shop", "jobs\r\n"]), "message_channel:shop.jobs%0D%0A");
        assert_eq!(ok("message_channel", &["shop", "x\u{85}"]), "message_channel:shop.x%C2%85");
    }

    #[test]
    fn escaping_keeps_distinct_parts_distinct() {
        // A '.' inside a part never reads as the separator, and an escape
        // sequence written literally never reads as an escaped character.
        assert_ne!(ok("code_table", &["shop", "a.b"]), ok("api_endpoint", &["shop", "a", "b"]));
        assert_ne!(ok("code_table", &["shop", "a.b"]), ok("code_table", &["shop", "a%2Eb"]));
        assert_eq!(ok("code_table", &["shop", "a%2Eb"]), "code_table:shop.a%252Eb");
    }

    #[test]
    fn ids_longer_than_256_bytes_are_refused_after_escaping() {
        let prefix = "api_endpoint:shop.GET.".len();
        let fits = "a".repeat(MAX_ID_BYTES - prefix);
        assert_eq!(ok("api_endpoint", &["shop", "GET", &fits]).len(), MAX_ID_BYTES);
        let over = "a".repeat(MAX_ID_BYTES - prefix + 1);
        let e = id("api_endpoint", &["shop", "GET", &over]).unwrap_err();
        assert_eq!(e.to_string(), "invalid: code-graph id: the api_endpoint id is 257 bytes, more than 256");
        // 80 dots fit as text but not once each is escaped to three bytes.
        let dots = ".".repeat(80);
        assert!(id("api_endpoint", &["shop", "GET", &dots]).is_err());
        // Bytes, not characters: 'é' is two bytes.
        let wide = "é".repeat((MAX_ID_BYTES - prefix) / 2 + 1);
        assert!(id("api_endpoint", &["shop", "GET", &wide]).is_err());
    }

    #[test]
    fn ids_ending_with_a_colon_are_refused_because_the_engine_refuses_them() {
        let e = id("message_channel", &["shop", "events:"]).unwrap_err();
        assert_eq!(
            e.to_string(),
            "invalid: code-graph id: the message_channel id 'message_channel:shop.events:' ends with ':', \
             which the engine refuses"
        );
        assert!(id("api_endpoint", &["shop", "GET", "/v1/jobs/{id}:"]).is_err());
        assert!(id("code_table", &["shop", ":"]).is_err());
        // A ':' anywhere else is kept as it is: the engine takes it.
        assert_eq!(ok("message_channel", &["shop", "events:created"]), "message_channel:shop.events:created");
        assert_eq!(
            ok("api_endpoint", &["shop", "POST", "/v1/jobs/{id}:run"]),
            "api_endpoint:shop.POST./v1/jobs/{id}:run"
        );
        assert_eq!(ok("code_component", &["shop", ":lib"]), "code_component:shop.:lib");
    }

    #[test]
    fn unknown_kinds_wrong_arity_empty_parts_and_bad_sources_are_refused() {
        let msg = |kind: &str, parts: &[&str]| id(kind, parts).unwrap_err().to_string();
        assert!(msg("package", &["shop"]).contains("unknown kind 'package'"));
        assert!(msg("code_component", &["shop"]).contains("code_component takes 2 part(s) (source, path), got 1"));
        assert!(msg("code_index", &["shop", "x"]).contains("takes 1 part(s)"));
        assert!(msg("code_table", &["shop", ""]).contains("code_table: name is empty"));
        assert!(msg("code_index", &[""]).contains("source is empty"));
        for bad in ["Shop", "shop.main", "shop main", "café", &"s".repeat(41)] {
            assert!(msg("code_index", &[bad]).contains("must be 1 to 40 characters"), "{bad}");
        }
        assert_eq!(ok("code_index", &["s".repeat(40).as_str()]).len(), "code_index:".len() + 40);
    }

    #[test]
    fn every_projected_kind_has_an_identity_starting_with_source() {
        for (kind, parts) in KINDS {
            assert_eq!(parts.first(), Some(&"source"), "{kind}");
            assert_eq!(identity(kind), Some(*parts));
        }
        assert_eq!(identity("service"), None);
    }
}
