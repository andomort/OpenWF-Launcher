use scraper::{ElementRef, Html, Selector};
use thiserror::Error;

use super::model::{
    CatalogEntry, CatalogKind, CatalogWarning, NoteLink, VersionRelation, stable_id_for,
};

/// Canonical page from which the live catalog is discovered.
pub const ARCHIVE_URL: &str = "https://about.openwf.io/versions";

/// Fatal problems with the page as a whole.
///
/// Problems confined to one row are recorded in [`ParsedArchive::warnings`] so
/// one new upstream shape does not discard the other 231 known rows.
#[derive(Debug, Error)]
pub enum ArchiveParseError {
    #[error("the archive response did not contain the expected version table")]
    MissingVersionTable,
    #[error("the archive version table contained no usable entries")]
    NoEntries,
    #[error("the archive parser selector was invalid: {0}")]
    InvalidSelector(String),
}

/// Result of parsing one archive response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedArchive {
    pub entries: Vec<CatalogEntry>,
    pub warnings: Vec<CatalogWarning>,
}

/// Parse the server-rendered OpenWF version archive into normalized entries.
///
/// The archive is untrusted input. This function only reads known attributes,
/// visible text, and links. It never interprets note prose as an instruction.
pub fn parse_archive(html: &str) -> Result<ParsedArchive, ArchiveParseError> {
    let document = Html::parse_document(html);
    let row_selector = selector("table tbody tr[id]")?;
    let cell_selector = selector("td")?;
    let link_selector = selector("a[href]")?;

    let rows: Vec<ElementRef<'_>> = document.select(&row_selector).collect();
    if rows.is_empty() {
        return Err(ArchiveParseError::MissingVersionTable);
    }

    let mut entries = Vec::with_capacity(rows.len());
    let mut warnings = Vec::new();

    for row in rows {
        let archive_id = row
            .value()
            .attr("id")
            .unwrap_or_default()
            .trim()
            .to_string();
        if archive_id.is_empty() {
            warnings.push(CatalogWarning {
                archive_id: None,
                message: "Skipped a version row with an empty ID.".to_string(),
            });
            continue;
        }

        let cells: Vec<ElementRef<'_>> = row.select(&cell_selector).collect();
        if cells.len() < 6 {
            warnings.push(CatalogWarning {
                archive_id: Some(archive_id),
                message: format!(
                    "Skipped a version row with {} cells; expected 6.",
                    cells.len()
                ),
            });
            continue;
        }

        let build_label = normalized_text(cells[0]);
        let version_label = normalized_text(cells[1]);
        let title = normalized_text(cells[2]);
        let notes = normalized_text(cells[3]);
        let note_links = collect_links(cells[3], &link_selector);

        let mut entry_warnings = Vec::new();

        let raw_magnet = non_empty_attr(row, "data-magnet");
        let raw_base_manifest = non_empty_attr(row, "data-base-manifest");
        let raw_mega = non_empty_attr(row, "data-mega");
        let raw_languages = non_empty_attr(row, "data-langs");
        let raw_drivers = non_empty_attr(row, "data-drivers");
        let raw_cat_labels = non_empty_attr(row, "data-cat-labels");

        // Attribute precedence mirrors the archive's own classifier. A patch
        // can also carry language/driver hints, so base-manifest wins.
        let kind = if raw_magnet.is_some() {
            if raw_base_manifest.is_some() {
                CatalogKind::UpdatePatch
            } else if raw_languages.is_some() || raw_drivers.is_some() {
                CatalogKind::UserInstallation
            } else {
                CatalogKind::CafeRelease
            }
        } else {
            CatalogKind::SteamRelease
        };

        let base_manifest_id = raw_base_manifest.and_then(|value| {
            if value.chars().all(|c| c.is_ascii_digit()) {
                Some(value)
            } else {
                entry_warnings.push(
                    "The base manifest ID is not numeric and was ignored for delivery.".to_string(),
                );
                None
            }
        });

        let magnet_uri = raw_magnet.and_then(|value| {
            if !value.to_ascii_lowercase().starts_with("magnet:?") {
                entry_warnings.push("The magnet URI has an unexpected scheme.".to_string());
                return None;
            }
            match crate::recipes::parse_magnet_uri(&value) {
                Ok(_) => Some(value),
                Err(_) => {
                    entry_warnings.push("The magnet URI failed validation.".to_string());
                    None
                }
            }
        });

        let mega_url = raw_mega.and_then(|value| {
            if value.starts_with("https://mega.nz/") {
                Some(value)
            } else {
                entry_warnings.push("The Mega URL is not an HTTPS mega.nz address.".to_string());
                None
            }
        });

        let cat_labels_magnet = raw_cat_labels.and_then(|value| {
            if !value.to_ascii_lowercase().starts_with("magnet:?") {
                entry_warnings
                    .push("The optional Cat-label magnet has an unexpected scheme.".to_string());
                return None;
            }
            match crate::recipes::parse_magnet_uri(&value) {
                Ok(_) => Some(value),
                Err(_) => {
                    entry_warnings
                        .push("The optional Cat-label magnet failed validation.".to_string());
                    None
                }
            }
        });

        if kind == CatalogKind::SteamRelease && !archive_id.chars().all(|c| c.is_ascii_digit()) {
            entry_warnings.push("The Steam manifest ID is not purely numeric.".to_string());
        }
        if kind == CatalogKind::UpdatePatch && base_manifest_id.is_none() {
            entry_warnings.push("This update patch has no usable base manifest.".to_string());
        }
        if matches!(
            kind,
            CatalogKind::UpdatePatch | CatalogKind::UserInstallation
        ) && magnet_uri.is_none()
            && mega_url.is_none()
        {
            entry_warnings
                .push("No usable download source was recognized for this row.".to_string());
        }

        let (version_relation, version_text) = split_version_label(&version_label);
        let stable_id = stable_id_for(kind, &archive_id);

        entries.push(CatalogEntry {
            stable_id,
            archive_id: archive_id.clone(),
            kind,
            build_label: (!build_label.is_empty()).then_some(build_label),
            version_label,
            version_text,
            version_relation,
            title,
            notes,
            note_links,
            base_manifest_id,
            steam_manifest_id: (kind == CatalogKind::SteamRelease).then_some(archive_id),
            mega_url,
            magnet_uri,
            languages: split_csv(raw_languages.as_deref()),
            graphics_drivers: split_csv(raw_drivers.as_deref()),
            cat_labels_magnet,
            discovery_warnings: entry_warnings,
        });
    }

    if entries.is_empty() {
        return Err(ArchiveParseError::NoEntries);
    }

    Ok(ParsedArchive { entries, warnings })
}

fn selector(pattern: &str) -> Result<Selector, ArchiveParseError> {
    Selector::parse(pattern).map_err(|error| ArchiveParseError::InvalidSelector(error.to_string()))
}

fn non_empty_attr(row: ElementRef<'_>, name: &str) -> Option<String> {
    row.value()
        .attr(name)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

fn normalized_text(element: ElementRef<'_>) -> String {
    element
        .text()
        .flat_map(str::split_whitespace)
        .collect::<Vec<_>>()
        .join(" ")
}

fn collect_links(cell: ElementRef<'_>, link_selector: &Selector) -> Vec<NoteLink> {
    cell.select(link_selector)
        .filter_map(|link| {
            let href = link.value().attr("href")?.trim();
            if href.is_empty() {
                return None;
            }
            Some(NoteLink {
                text: normalized_text(link),
                href: href.to_string(),
            })
        })
        .collect()
}

fn split_csv(value: Option<&str>) -> Vec<String> {
    value
        .into_iter()
        .flat_map(|text| text.split(','))
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn split_version_label(label: &str) -> (VersionRelation, String) {
    let label = label.trim();
    let (relation, rest) = if let Some(rest) = label.strip_prefix('=') {
        (VersionRelation::Exact, rest)
    } else if let Some(rest) = label.strip_prefix('≈') {
        (VersionRelation::Approximate, rest)
    } else if let Some(rest) = label.strip_prefix('<') {
        (VersionRelation::Before, rest)
    } else {
        (VersionRelation::Unknown, label)
    };
    (relation, rest.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::{parse_archive, split_version_label};
    use crate::catalog::VersionRelation;

    #[test]
    fn reads_all_three_archive_version_relations() {
        assert_eq!(
            split_version_label("= 44.1.4.1"),
            (VersionRelation::Exact, "44.1.4.1".to_string())
        );
        assert_eq!(
            split_version_label("≈ 43.5.1"),
            (VersionRelation::Approximate, "43.5.1".to_string())
        );
        assert_eq!(
            split_version_label("< 44.1.0"),
            (VersionRelation::Before, "44.1.0".to_string())
        );
    }

    fn row_html(magnet: &str) -> String {
        let escaped = magnet.replace('&', "&amp;").replace('"', "&quot;");
        format!(
            "<table><tbody><tr id=\"1\"><td>build</td><td>= 1.0.0</td><td>Title</td><td>Notes</td><td></td><td></td></tr>\
             <tr id=\"2\" data-magnet=\"{escaped}\" data-base-manifest=\"123\"><td>build</td><td>= 2.0.0</td><td>Title</td><td>Notes</td><td>en</td><td>dx11</td></tr></tbody></table>"
        )
    }

    #[test]
    fn rejects_malformed_magnet_attributes_and_accepts_case_insensitive_scheme() {
        let valid = "MAGNET:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&dn=2.0.x.7z";
        let parsed = parse_archive(&row_html(valid)).expect("uppercase magnet scheme is accepted");
        let row = parsed
            .entries
            .iter()
            .find(|entry| entry.archive_id == "2")
            .expect("patch row");
        assert_eq!(row.magnet_uri.as_deref(), Some(valid));

        for bad in [
            "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&dn=2.0.x.7z#frag",
            "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&dn=2.0.x.7z&dn=other.7z",
            "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&xt=urn:btih:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb&dn=2.0.x.7z",
            "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&dn=2.0.x.7z&xl=1&xl=2",
            "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&dn=raw space.7z",
            "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&dn=raw\"quote.7z",
        ] {
            let parsed = parse_archive(&row_html(bad)).expect("archive still parses");
            let row = parsed
                .entries
                .iter()
                .find(|entry| entry.archive_id == "2")
                .expect("patch row");
            assert!(row.magnet_uri.is_none(), "accepted {bad}");
            assert!(
                row.discovery_warnings
                    .iter()
                    .any(|warning| warning.contains("magnet")),
                "expected magnet warning for {bad}: {:?}",
                row.discovery_warnings
            );
        }
    }
}
