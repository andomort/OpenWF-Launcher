//! Shared fail-closed validation for `7z l -slt` member listings.

use std::collections::HashSet;
use std::path::Path;

use openwf_core::file_names::is_windows_reserved_device_name;

/// Parse only member blocks after the `----------` separator, rejecting links,
/// link attributes, unsafe paths, Windows device names, and case collisions.
/// Returns normalized member paths joined with `/`.
pub(crate) fn validate_seven_zip_listing(listing: &str) -> Result<Vec<String>, String> {
    let mut lines = listing.lines().map(|line| line.trim_end_matches('\r'));
    if !lines.any(|line| line.trim() == "----------") {
        return Err("7-Zip listing has no member separator".to_owned());
    }

    let mut blocks: Vec<Vec<&str>> = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    for line in lines {
        if line.trim().is_empty() {
            if !current.is_empty() {
                blocks.push(std::mem::take(&mut current));
            }
        } else {
            current.push(line);
        }
    }
    if !current.is_empty() {
        blocks.push(current);
    }
    if blocks.is_empty() {
        return Err("7-Zip listing contains no member blocks".to_owned());
    }

    let mut members = Vec::with_capacity(blocks.len());
    let mut seen = HashSet::new();
    for block in blocks {
        let mut path: Option<&str> = None;
        let mut attributes: Option<&str> = None;
        for line in block {
            let Some((key, value)) = line.split_once(" = ") else {
                return Err(format!(
                    "7-Zip listing contains a malformed member line: {line:?}"
                ));
            };
            let key = key.trim();
            if key == "Path" {
                if path.replace(value).is_some() {
                    return Err(
                        "7-Zip listing contains a member with duplicate Path fields".to_owned()
                    );
                }
            } else if key == "Attributes" {
                attributes = Some(value.trim());
            } else if key.ends_with("Link") && !value.trim().is_empty() {
                return Err(format!(
                    "archive contains a link entry ({key}), which is not allowed"
                ));
            }
        }
        let Some(path) = path else {
            return Err("7-Zip listing contains a member without a path".to_owned());
        };
        if let Some(attributes) = attributes
            && (attributes.starts_with('l') || attributes.contains('L'))
        {
            return Err(format!("archive member carries a link attribute: {path:?}"));
        }
        let normalized = validate_member_path(path)?;
        if !seen.insert(normalized.to_ascii_lowercase()) {
            return Err(format!(
                "archive contains a duplicate or case-colliding member: {path:?}"
            ));
        }
        members.push(normalized);
    }
    if members.is_empty() {
        return Err("archive contains no files".to_owned());
    }
    Ok(members)
}

fn validate_member_path(path: &str) -> Result<String, String> {
    if path.is_empty() || path.contains('\0') || path.contains(':') {
        return Err(format!("archive contains an unsafe member path: {path:?}"));
    }
    if path.starts_with(['/', '\\']) || Path::new(path).is_absolute() {
        return Err(format!(
            "archive contains an absolute member path: {path:?}"
        ));
    }
    let trimmed = path.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        return Err(format!("archive contains an unsafe member path: {path:?}"));
    }
    let mut parts = Vec::new();
    for part in trimmed.split(['/', '\\']) {
        if part.is_empty() || part == "." || part == ".." {
            return Err(format!(
                "archive member escapes its extraction root: {path:?}"
            ));
        }
        if is_windows_reserved_device_name(part) {
            return Err(format!(
                "archive contains a Windows-reserved member name: {path:?}"
            ));
        }
        parts.push(part);
    }
    Ok(parts.join("/"))
}

#[cfg(test)]
mod tests {
    use super::validate_seven_zip_listing;

    fn listing(blocks: &str) -> String {
        format!("7-Zip listing header\nPath = archive.7z\n----------\n{blocks}")
    }

    #[test]
    fn ignores_header_entries_and_accepts_safe_members() {
        let members = validate_seven_zip_listing(&listing(
            "Path = 42.0.9\nAttributes = D\n\nPath = 42.0.9\\Warframe.x64.exe\nAttributes = A\nSize = 5\n",
        ))
        .unwrap();
        assert_eq!(members, vec!["42.0.9", "42.0.9/Warframe.x64.exe"]);
    }

    #[test]
    fn rejects_links_link_attributes_and_reserved_or_unsafe_paths() {
        for block in [
            "Path = safe.txt\nSymbolic Link = ..\\outside.txt\n",
            "Path = safe.txt\nHard Link = other.txt\n",
            "Path = safe.txt\nCopy Link = other.txt\n",
            "Path = safe.txt\nAttributes = A_L\n",
            "Path = safe.txt\nAttributes = lrwxrwxrwx\n",
            "Path = CON\n",
            "Path = dir\\nul.txt\n",
            "Path = dir\\COM1 .log\n",
            "Path = dir\\LPT9.txt\n",
            "Path = ..\\outside.txt\n",
            "Path = dir\\..\\outside.txt\n",
            "Path = /absolute.txt\n",
            "Path = \\absolute.txt\n",
            "Path = C:\\drive.txt\n",
            "Path = dir\\file.txt:stream\n",
            "Path = dir//empty.txt\n",
        ] {
            assert!(
                validate_seven_zip_listing(&listing(block)).is_err(),
                "accepted {block:?}"
            );
        }
    }

    #[test]
    fn rejects_case_collisions_malformed_blocks_and_missing_separator() {
        let collision =
            "Path = Cache.Windows\\H.Font.cache\n\nPath = cache.windows\\h.font.cache\n";
        assert!(validate_seven_zip_listing(&listing(collision)).is_err());

        let duplicate = "Path = same.txt\n\nPath = same.txt\n";
        assert!(validate_seven_zip_listing(&listing(duplicate)).is_err());

        let no_path = "Size = 1\nAttributes = A\n";
        assert!(validate_seven_zip_listing(&listing(no_path)).is_err());

        let malformed = "Path = safe.txt\nthis line is not a field\n";
        assert!(validate_seven_zip_listing(&listing(malformed)).is_err());

        assert!(validate_seven_zip_listing("Path = safe.txt\n").is_err());
        assert!(validate_seven_zip_listing("header\n----------\n").is_err());
    }
}
