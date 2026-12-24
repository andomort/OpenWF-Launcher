//! Collision-resistant filesystem keys for stable catalog identifiers.
//!
//! Catalog display versions are not unique. A stable identifier such as
//! `steam:3355344869077358827` is unique, but `:` is illegal in Windows file
//! names. The readable encoding below is injective: a colon becomes `-`, an
//! existing literal `-` becomes `_h`, an underscore becomes `_u`, and every
//! other non-ASCII or unsafe character becomes `_x<hex>`. Consequently no two
//! different stable identifiers can map to the same plan or instance name.

const MAX_KEY_BYTES: usize = 64;

/// Encode a stable catalog identifier as one safe plan or instance folder name.
///
/// Returns an error for empty, excessively long, or dot-leading names instead
/// of silently truncating an identifier and risking a collision.
pub fn catalog_storage_id(stable_id: &str) -> Result<String, String> {
    if stable_id.is_empty() {
        return Err("the catalog identifier is empty".to_owned());
    }
    let mut encoded = String::with_capacity(stable_id.len());
    for character in stable_id.chars() {
        match character {
            ':' => encoded.push('-'),
            '-' => encoded.push_str("_h"),
            '_' => encoded.push_str("_u"),
            'A'..='Z' | 'a'..='z' | '0'..='9' | '.' => encoded.push(character),
            other => {
                use std::fmt::Write as _;
                let _ = write!(&mut encoded, "_x{:X}", other as u32);
            }
        }
        if encoded.len() > MAX_KEY_BYTES {
            return Err(format!(
                "the sanitized catalog identifier exceeds {MAX_KEY_BYTES} characters"
            ));
        }
    }
    if encoded.starts_with('.') || encoded.ends_with('.') {
        return Err("the sanitized catalog identifier starts or ends with a dot".to_owned());
    }
    Ok(encoded)
}

#[cfg(test)]
mod tests {
    use super::catalog_storage_id;

    #[test]
    fn stable_ids_become_readable_windows_safe_keys() {
        assert_eq!(catalog_storage_id("patch:44.1.0").unwrap(), "patch-44.1.0");
        assert_eq!(
            catalog_storage_id("steam:3355344869077358827").unwrap(),
            "steam-3355344869077358827"
        );
        let key = catalog_storage_id("custom:a-b_c/d").unwrap();
        assert!(
            key.bytes()
                .all(|byte| { byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_') })
        );
        assert!(!key.contains(':'));
    }

    #[test]
    fn escaped_characters_cannot_masquerade_as_another_identifier() {
        let colon = catalog_storage_id("patch:a:b").unwrap();
        let hyphen = catalog_storage_id("patch:a-b").unwrap();
        let underscore = catalog_storage_id("patch:a_b").unwrap();
        assert_ne!(colon, hyphen);
        assert_ne!(colon, underscore);
        assert_eq!(colon, "patch-a-b");
        assert_eq!(hyphen, "patch-a_hb");
        assert_eq!(underscore, "patch-a_ub");
    }

    #[test]
    fn unsafe_or_unrepresentable_keys_are_rejected() {
        assert!(catalog_storage_id("").is_err());
        assert!(catalog_storage_id(".hidden:1").is_err());
        assert!(catalog_storage_id(&format!("patch:{}", "1".repeat(80))).is_err());
    }
}
