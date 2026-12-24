//! Contract tests against a saved response from the real OpenWF archive.
//!
//! These tests make no network request. The fixture and its provenance are
//! recorded in tests/fixtures/archive/README.md.

use openwf_core::catalog::{CatalogEntry, CatalogKind, VersionRelation, parse_archive};

const ARCHIVE_HTML: &str = include_str!("../../fixtures/archive/versions_2026-12-21.html");

fn entries() -> Vec<CatalogEntry> {
    parse_archive(ARCHIVE_HTML)
        .expect("the recorded archive fixture remains parseable")
        .entries
}

fn entry<'a>(entries: &'a [CatalogEntry], archive_id: &str) -> &'a CatalogEntry {
    entries
        .iter()
        .find(|entry| entry.archive_id == archive_id)
        .unwrap_or_else(|| panic!("archive entry {archive_id} should exist"))
}

#[test]
fn parses_all_archive_rows_into_the_expected_kinds() {
    let parsed = parse_archive(ARCHIVE_HTML).expect("archive fixture should parse");
    let count = |kind| {
        parsed
            .entries
            .iter()
            .filter(|entry| entry.kind == kind)
            .count()
    };

    assert_eq!(parsed.entries.len(), 232);
    assert_eq!(count(CatalogKind::SteamRelease), 129);
    assert_eq!(count(CatalogKind::UpdatePatch), 57);
    assert_eq!(count(CatalogKind::UserInstallation), 45);
    assert_eq!(count(CatalogKind::CafeRelease), 1);
    assert!(
        parsed.warnings.is_empty(),
        "known archive rows should parse without warnings: {:?}",
        parsed.warnings
    );
}

#[test]
fn steam_row_uses_its_manifest_as_stable_delivery_identity() {
    let entries = entries();
    let row = entry(&entries, "3355344869077358827");

    assert_eq!(row.kind, CatalogKind::SteamRelease);
    assert_eq!(row.stable_id, "steam:3355344869077358827");
    assert_eq!(
        row.steam_manifest_id.as_deref(),
        Some("3355344869077358827")
    );
    assert_eq!(row.version_relation, VersionRelation::Before);
    assert_eq!(row.version_text, "44.1.0");
    assert!(
        row.build_label
            .as_deref()
            .unwrap_or_default()
            .starts_with("2026.10.06")
    );
    assert!(row.magnet_uri.is_none());
}

#[test]
fn links_44_1_3_to_its_base_manifest_and_family_archive() {
    let entries = entries();
    let row = entry(&entries, "44.1.3");

    assert_eq!(row.kind, CatalogKind::UpdatePatch);
    assert_eq!(row.stable_id, "patch:44.1.3");
    assert_eq!(row.version_relation, VersionRelation::Exact);
    assert_eq!(row.version_text, "44.1.3");
    assert_eq!(row.build_label.as_deref(), Some("2026.10.22.13.12/435"));
    assert_eq!(row.base_manifest_id.as_deref(), Some("3355344869077358827"));
    assert!(
        row.mega_url
            .as_deref()
            .unwrap_or_default()
            .starts_with("https://mega.nz/file/")
    );
    assert!(
        row.magnet_uri
            .as_deref()
            .unwrap_or_default()
            .contains("dn=44.1.x.7z")
    );
    assert!(row.discovery_warnings.is_empty());
}

#[test]
fn patch_classification_wins_even_when_language_attributes_are_present() {
    let entries = entries();
    let row = entry(&entries, "44.0.0");

    assert_eq!(row.kind, CatalogKind::UpdatePatch);
    assert_eq!(
        row.base_manifest_id.as_deref(),
        Some("3771220686953344229"),
        "the hidden pre-release base comes from data-base-manifest"
    );
    assert_eq!(row.languages, ["en"]);
    assert_eq!(row.graphics_drivers, ["dx11"]);
    assert!(
        row.magnet_uri
            .as_deref()
            .unwrap_or_default()
            .contains("dn=44.0.x.7z")
    );
}

#[test]
fn identifies_the_wim_archive_without_special_casing_its_version_in_the_parser() {
    let entries = entries();
    let row = entry(&entries, "42.0.0");

    assert_eq!(row.kind, CatalogKind::UpdatePatch);
    assert!(
        row.magnet_uri
            .as_deref()
            .unwrap_or_default()
            .contains("42.0.x.wim.7z")
    );
}

#[test]
fn preserves_user_installation_capabilities_and_optional_cat_labels() {
    let entries = entries();
    let user_rows: Vec<&CatalogEntry> = entries
        .iter()
        .filter(|entry| entry.kind == CatalogKind::UserInstallation)
        .collect();

    assert_eq!(
        user_rows
            .iter()
            .filter(|entry| entry.cat_labels_magnet.is_some())
            .count(),
        9
    );

    let row = entry(&entries, "39.1.2");
    assert_eq!(row.languages, ["en"]);
    assert_eq!(row.graphics_drivers, ["dx11"]);
    assert!(row.cat_labels_magnet.is_some());

    let multilingual = entry(&entries, "16.11.5");
    assert_eq!(multilingual.languages.len(), 14);

    let old_x86 = entry(&entries, "13.1.1");
    assert_eq!(old_x86.languages, ["zh"]);
    assert!(
        old_x86
            .graphics_drivers
            .iter()
            .any(|driver| driver == "dx9")
    );
}

#[test]
fn keeps_notes_as_text_and_extracts_supplemental_links() {
    let entries = entries();
    let row = entry(&entries, "174676543101364914");

    assert_eq!(row.version_text, "24.2.0");
    assert_eq!(row.kind, CatalogKind::SteamRelease);
    assert!(row.notes.contains("Fonts are broken"));
    assert!(
        row.note_links.iter().any(|link| {
            link.text == "here" && link.href.contains("24.2.0 hacky font patch.7z")
        })
    );

    let notes_count = entries
        .iter()
        .filter(|entry| !entry.notes.is_empty())
        .count();
    assert_eq!(notes_count, 46);
}

#[test]
fn returns_an_error_for_html_without_an_archive_table() {
    let error = parse_archive("<html><body><p>maintenance</p></body></html>")
        .expect_err("a page without a version table must not be treated as an empty archive");
    assert!(error.to_string().contains("version table"));
}
