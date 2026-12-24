//! Strict parsing for the catalog's BitTorrent v1 magnet links.
//!
//! The launcher never downloads torrent metadata itself. This parser is the
//! shared boundary that decides whether a catalog-provided magnet is complete
//! enough to hand to the user's own BitTorrent client or to use as a patch
//! archive source.

use url::Url;

const MAX_MAGNET_URI_BYTES: usize = 32 * 1024;

/// The information needed to validate a magnet URI before handing it off.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedMagnetUri {
    /// Lowercase 40-character hexadecimal BitTorrent v1 info hash.
    pub info_hash: String,
    /// Torrent display name from `dn`, when present.
    pub display_name: Option<String>,
    /// Positive advertised content size from `xl`, when present.
    pub size_bytes: Option<u64>,
}

/// Parse a complete `magnet:?xt=urn:btih:...` URI.
///
/// Raw control characters and decoded control characters are both rejected so
/// the value is safe to copy and pass to a Windows URI handler or BitTorrent
/// client. Arbitrary URI schemes are not accepted.
pub fn parse_magnet_uri(uri: &str) -> Result<ParsedMagnetUri, String> {
    if uri.is_empty() {
        return Err("The magnet URI is empty.".to_owned());
    }
    if uri.len() > MAX_MAGNET_URI_BYTES {
        return Err("The magnet URI is too large.".to_owned());
    }
    if uri.chars().any(char::is_control) {
        return Err("The magnet URI contains control characters.".to_owned());
    }
    if uri
        .chars()
        .any(|character| matches!(character, ' ' | '"' | '\''))
    {
        return Err("The magnet URI contains raw spaces or quotes.".to_owned());
    }
    if uri.contains('#') {
        return Err("The magnet URI must not contain a fragment.".to_owned());
    }
    let has_magnet_scheme = uri
        .get(..7)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("magnet:"))
        && uri.as_bytes().get(7) == Some(&b'?');
    if !has_magnet_scheme {
        return Err("The magnet URI must start with magnet:?.".to_owned());
    }
    let parsed =
        Url::parse(uri).map_err(|error| format!("The magnet URI is malformed: {error}."))?;
    if parsed.scheme() != "magnet" {
        return Err("The magnet URI has a different URI scheme.".to_owned());
    }
    if parsed.fragment().is_some() {
        return Err("The magnet URI must not contain a fragment.".to_owned());
    }

    let mut info_hash = None;
    let mut display_name = None;
    let mut size_bytes = None;
    let mut seen_xt = false;
    let mut seen_dn = false;
    let mut seen_xl = false;
    for (key, value) in parsed.query_pairs() {
        if key.is_empty() || key.chars().any(char::is_control) {
            return Err("The magnet URI contains an invalid query key.".to_owned());
        }
        if value.chars().any(char::is_control) {
            return Err("The magnet URI contains a control character in a value.".to_owned());
        }
        match key.as_ref() {
            "xt" => {
                if seen_xt {
                    return Err("The magnet URI repeats the xt parameter.".to_owned());
                }
                seen_xt = true;
                if value.to_ascii_lowercase().starts_with("urn:btih:") {
                    let hash = &value["urn:btih:".len()..];
                    if hash.len() != 40 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                        return Err(
                            "The magnet torrent info hash must be a 40-digit hexadecimal string."
                                .to_owned(),
                        );
                    }
                    info_hash = Some(hash.to_ascii_lowercase());
                }
            }
            "dn" => {
                if seen_dn {
                    return Err("The magnet URI repeats the dn parameter.".to_owned());
                }
                seen_dn = true;
                if value.is_empty() {
                    return Err("The magnet display name is empty.".to_owned());
                }
                display_name = Some(value.into_owned());
            }
            "xl" => {
                if seen_xl {
                    return Err("The magnet URI repeats the xl parameter.".to_owned());
                }
                seen_xl = true;
                let size = value
                    .parse::<u64>()
                    .ok()
                    .filter(|size| *size > 0)
                    .ok_or_else(|| {
                        "The magnet content size must be a positive integer.".to_owned()
                    })?;
                size_bytes = Some(size);
            }
            _ => {}
        }
    }
    let info_hash = info_hash
        .ok_or_else(|| "The magnet URI does not contain a BitTorrent v1 info hash.".to_owned())?;
    Ok(ParsedMagnetUri {
        info_hash,
        display_name,
        size_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::parse_magnet_uri;

    #[test]
    fn accepts_valid_btih_magnets_and_normalizes_the_info_hash() {
        let parsed = parse_magnet_uri(
            "magnet:?xt=urn:btih:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA&dn=Build%2013.1.1%20%28zh%29&tr=udp%3A%2F%2Fexample.invalid%3A80",
        )
        .expect("valid magnet");
        assert_eq!(parsed.info_hash, "a".repeat(40));
        assert_eq!(parsed.display_name.as_deref(), Some("Build 13.1.1 (zh)"));
        assert_eq!(parsed.size_bytes, None);
    }

    #[test]
    fn rejects_missing_wrong_scheme_malformed_and_control_character_uris() {
        for bad in [
            "",
            "magnet:?",
            "magnet:?dn=no-hash",
            "magnet:?xt=urn:btih:abc&dn=short",
            "magnet:?xt=urn:btih:zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz",
            "https://example.invalid/archive.7z",
            " magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n",
            "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\u{0000}",
            "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&dn=bad%00value",
            "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&xl=0",
            "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&xl=-1",
            "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&xt=urn:btih:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&dn=one.7z&dn=two.7z",
            "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&xl=1&xl=2",
            "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa#frag",
            "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&dn=raw space.7z",
            "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&dn=raw\"quote.7z",
            "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&dn=raw'quote.7z",
        ] {
            assert!(parse_magnet_uri(bad).is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn accepts_magnet_scheme_in_any_case() {
        for prefix in ["magnet:?", "MAGNET:?", "Magnet:?", "mAgNeT:?"] {
            let uri = format!(
                "{prefix}xt=urn:btih:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA&dn=Build%2013.1.1"
            );
            let parsed = parse_magnet_uri(&uri).expect("case-insensitive magnet scheme");
            assert_eq!(parsed.info_hash, "a".repeat(40));
            assert_eq!(parsed.display_name.as_deref(), Some("Build 13.1.1"));
        }
        assert!(
            parse_magnet_uri("MAGNET:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa#x")
                .is_err()
        );
    }
}
