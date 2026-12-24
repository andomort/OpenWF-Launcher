use crate::catalog::{CatalogEntry, CatalogKind};
use crate::file_names::is_windows_reserved_device_name;

use super::capabilities::capabilities_for_game_version;
use super::magnet::parse_magnet_uri;
use super::model::{
    GAME_EXECUTABLE, PatchArchive, RECIPE_SCHEMA_VERSION, Recipe, RecipeIssue, RecipeIssueCode,
    RecipeResolution, RecipeStatus, RecipeStep, RecipeTemplate,
};

/// Match a catalog row against the maintained generic recipes.
///
/// Resolution is deterministic and performs no network or filesystem access.
/// Unknown versions are not listed here: a well-formed new Steam or patch row
/// resolves through the same templates as the archived rows. A row with
/// missing or malformed required delivery data is kept as `NeedsReview`.
pub fn resolve_recipe(entry: &CatalogEntry) -> RecipeResolution {
    match entry.kind {
        CatalogKind::SteamRelease => resolve_steam_release(entry),
        CatalogKind::UpdatePatch => resolve_update_patch(entry),
        CatalogKind::UserInstallation => unsupported(
            entry,
            RecipeIssueCode::ManualImportNotEnabled,
            "User installations need manual import, which is not enabled in this recipe engine yet.",
        ),
        CatalogKind::CafeRelease => unsupported(
            entry,
            RecipeIssueCode::CafeLayoutUnverified,
            "Café releases use a layout that has not been verified for installation.",
        ),
    }
}

fn resolve_steam_release(entry: &CatalogEntry) -> RecipeResolution {
    let mut issues = Vec::new();
    require_version_label(entry, &mut issues);

    let manifest_id = match entry.steam_manifest_id.as_deref() {
        None => {
            issues.push(issue(
                RecipeIssueCode::SteamManifestMissing,
                "This Steam release row does not identify a manifest.",
            ));
            None
        }
        Some(value) if !is_numeric_id(value) => {
            issues.push(issue(
                RecipeIssueCode::SteamManifestInvalid,
                "The Steam manifest ID must contain digits only.",
            ));
            None
        }
        Some(value) => Some(value.to_owned()),
    };

    let Some(manifest_id) = manifest_id else {
        return needs_review(entry, issues);
    };
    if !issues.is_empty() {
        return needs_review(entry, issues);
    }

    let steps = vec![RecipeStep::AcquireSteamDepot { manifest_id }];
    let steps = with_setup_and_verification(entry, steps);
    matched(entry, RecipeTemplate::SteamRelease, steps)
}

fn resolve_update_patch(entry: &CatalogEntry) -> RecipeResolution {
    let mut issues = Vec::new();
    require_version_label(entry, &mut issues);

    let base_manifest_id = match entry.base_manifest_id.as_deref() {
        None => {
            issues.push(issue(
                RecipeIssueCode::BaseManifestMissing,
                "This update patch does not identify the base depot manifest it applies to.",
            ));
            None
        }
        Some(value) if !is_numeric_id(value) => {
            issues.push(issue(
                RecipeIssueCode::BaseManifestInvalid,
                "The base manifest ID must contain digits only.",
            ));
            None
        }
        Some(value) => Some(value.to_owned()),
    };

    let archive = match parse_patch_archive(entry) {
        Ok(archive) => Some(archive),
        Err(problem) => {
            issues.push(problem);
            None
        }
    };

    let (Some(base_manifest_id), Some(archive)) = (base_manifest_id, archive) else {
        return needs_review(entry, issues);
    };
    if !issues.is_empty() {
        return needs_review(entry, issues);
    }

    let steps = vec![
        RecipeStep::AcquireSteamDepot {
            manifest_id: base_manifest_id,
        },
        RecipeStep::AcquirePatchArchive {
            archive: archive.clone(),
        },
        RecipeStep::ExtractPatchPayload {
            target_version: entry.version_text.clone(),
            build_label: entry.build_label.clone(),
        },
        RecipeStep::OverlayPayload,
    ];
    let steps = with_setup_and_verification(entry, steps);
    matched(entry, RecipeTemplate::SteamPlusUpdatePatch, steps)
}

fn parse_patch_archive(entry: &CatalogEntry) -> Result<PatchArchive, RecipeIssue> {
    let invalid = |message: &str| issue(RecipeIssueCode::PatchSourceInvalid, message);
    let raw_magnet = entry
        .magnet_uri
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            issue(
                RecipeIssueCode::PatchSourceMissing,
                "This update patch does not provide a usable torrent source.",
            )
        })?;

    let parsed = parse_magnet_uri(raw_magnet).map_err(|message| invalid(&message))?;
    let file_name = parsed
        .display_name
        .ok_or_else(|| invalid("The patch magnet does not name the archive file."))?;
    if !is_safe_archive_file_name(&file_name) {
        return Err(invalid(
            "The patch archive name must be a plain file name, not a path.",
        ));
    }

    Ok(PatchArchive {
        file_name,
        info_hash: parsed.info_hash,
        size_bytes: parsed.size_bytes,
        magnet_uri: raw_magnet.to_owned(),
        mega_url: entry.mega_url.clone(),
    })
}

fn is_safe_archive_file_name(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && value != ".."
        && !value.ends_with('.')
        && !value.ends_with(' ')
        && !is_windows_reserved_device_name(value)
        && !value.chars().any(|character| {
            character.is_control()
                || matches!(
                    character,
                    '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'
                )
        })
}

fn is_numeric_id(value: &str) -> bool {
    !value.is_empty() && value.chars().all(|character| character.is_ascii_digit())
}

fn require_version_label(entry: &CatalogEntry, issues: &mut Vec<RecipeIssue>) {
    if entry.version_text.trim().is_empty() {
        issues.push(issue(
            RecipeIssueCode::VersionLabelMissing,
            "The row has no usable target version label.",
        ));
    }
}

fn issue(code: RecipeIssueCode, message: &str) -> RecipeIssue {
    RecipeIssue {
        code,
        message: message.to_owned(),
    }
}

fn needs_review(entry: &CatalogEntry, issues: Vec<RecipeIssue>) -> RecipeResolution {
    RecipeResolution {
        catalog_id: entry.stable_id.clone(),
        status: RecipeStatus::NeedsReview,
        recipe: None,
        issues,
    }
}

fn unsupported(entry: &CatalogEntry, code: RecipeIssueCode, message: &str) -> RecipeResolution {
    RecipeResolution {
        catalog_id: entry.stable_id.clone(),
        status: RecipeStatus::Unsupported,
        recipe: None,
        issues: vec![issue(code, message)],
    }
}

fn matched(
    entry: &CatalogEntry,
    template: RecipeTemplate,
    steps: Vec<RecipeStep>,
) -> RecipeResolution {
    let template_version = template.version();
    let recipe = Recipe {
        schema_version: RECIPE_SCHEMA_VERSION,
        id: format!("{}@{template_version}", template.id()),
        template,
        template_version,
        catalog_id: entry.stable_id.clone(),
        version_text: entry.version_text.clone(),
        build_label: entry.build_label.clone(),
        steps,
        capabilities: capabilities_for_game_version(&entry.version_text),
    };
    RecipeResolution {
        catalog_id: entry.stable_id.clone(),
        status: RecipeStatus::CompatibleByRecipe,
        recipe: Some(recipe),
        issues: Vec::new(),
    }
}

fn with_setup_and_verification(
    entry: &CatalogEntry,
    mut steps: Vec<RecipeStep>,
) -> Vec<RecipeStep> {
    let capabilities = capabilities_for_game_version(&entry.version_text);
    if capabilities.sideload_required == Some(true) {
        steps.push(RecipeStep::SideloadGameExecutable {
            executable: GAME_EXECUTABLE.to_owned(),
        });
    }
    if let Some(dll) = capabilities.bootstrapper_dll {
        steps.push(RecipeStep::InstallBootstrapper { dll });
    }
    steps.push(RecipeStep::VerifyManagedPayload {
        required_paths: vec![GAME_EXECUTABLE.to_owned()],
    });
    steps
}

#[cfg(test)]
mod tests {
    use super::parse_patch_archive;
    use crate::catalog::{CatalogEntry, CatalogKind, VersionRelation};
    use crate::recipes::{RecipeIssueCode, resolve_recipe};

    fn entry(kind: CatalogKind) -> CatalogEntry {
        CatalogEntry {
            stable_id: "patch:future".to_owned(),
            archive_id: "future".to_owned(),
            kind,
            build_label: Some("2027.01.01.00.00/test".to_owned()),
            version_label: "= 99.2.1".to_owned(),
            version_text: "99.2.1".to_owned(),
            version_relation: VersionRelation::Exact,
            title: "Synthetic future build".to_owned(),
            notes: String::new(),
            note_links: Vec::new(),
            base_manifest_id: Some("123456789".to_owned()),
            steam_manifest_id: None,
            mega_url: Some("https://mega.nz/file/synthetic".to_owned()),
            magnet_uri: Some(
                "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&dn=99.2.x.7z&xl=4096"
                    .to_owned(),
            ),
            languages: Vec::new(),
            graphics_drivers: Vec::new(),
            cat_labels_magnet: None,
            discovery_warnings: Vec::new(),
        }
    }

    #[test]
    fn magnet_parser_decodes_percent_encoding_and_validates_required_fields() {
        let mut source = entry(CatalogKind::UpdatePatch);
        source.magnet_uri = Some(
            "magnet:?xt=urn:btih:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA&dn=New%20Family.7z&xl=4096&ws=https%3A%2F%2Fexample.org%2Ffile"
                .to_owned(),
        );
        let parsed = parse_patch_archive(&source).expect("valid magnet");
        assert_eq!(parsed.file_name, "New Family.7z");
        assert_eq!(parsed.info_hash, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        assert_eq!(parsed.size_bytes, Some(4096));

        source.magnet_uri = Some("magnet:?xt=urn:btih:abc&dn=unsafe".to_owned());
        let failed = parse_patch_archive(&source).expect_err("short info hash");
        assert_eq!(failed.code, RecipeIssueCode::PatchSourceInvalid);
    }

    #[test]
    fn future_patch_row_needs_no_version_table_or_hardcoded_whitelist() {
        let resolution = resolve_recipe(&entry(CatalogKind::UpdatePatch));
        assert_eq!(resolution.status, super::RecipeStatus::CompatibleByRecipe);
        let recipe = resolution.recipe.expect("generic patch recipe");
        assert_eq!(recipe.template.id(), "builtin.steam-plus-update-patch");
        assert_eq!(recipe.version_text, "99.2.1");
        assert_eq!(recipe.capabilities.game_major, Some(99));
    }

    #[test]
    fn malformed_patch_collects_missing_base_and_source_reasons() {
        let mut source = entry(CatalogKind::UpdatePatch);
        source.base_manifest_id = Some("not-a-number".to_owned());
        source.magnet_uri = Some(
            "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&dn=..%2Fescape&xl=4096"
                .to_owned(),
        );
        let resolution = resolve_recipe(&source);
        assert_eq!(resolution.status, super::RecipeStatus::NeedsReview);
        assert!(resolution.recipe.is_none());
        let codes: Vec<_> = resolution.issues.iter().map(|issue| issue.code).collect();
        assert_eq!(
            codes,
            vec![
                RecipeIssueCode::BaseManifestInvalid,
                RecipeIssueCode::PatchSourceInvalid,
            ]
        );
    }

    #[test]
    fn missing_magnet_is_distinct_from_a_malformed_magnet() {
        let mut source = entry(CatalogKind::UpdatePatch);
        source.magnet_uri = None;
        let resolution = resolve_recipe(&source);
        assert_eq!(
            resolution.issues[0].code,
            RecipeIssueCode::PatchSourceMissing
        );
    }

    #[test]
    fn patch_archive_validation_rejects_reserved_names_and_bad_magnets() {
        for name in ["CON.7z", "nul.7z", "COM1 .7z", "lpt9.family.7z"] {
            let mut source = entry(CatalogKind::UpdatePatch);
            source.magnet_uri = Some(format!(
                "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&dn={name}&xl=4096"
            ));
            let failed = parse_patch_archive(&source).expect_err("reserved archive name");
            assert_eq!(failed.code, RecipeIssueCode::PatchSourceInvalid);
        }
        for magnet in [
            "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&dn=99.2.x.7z&dn=other.7z",
            "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&dn=99.2.x.7z&xl=1&xl=2",
            "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&xt=urn:btih:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb&dn=99.2.x.7z",
            "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&dn=99.2.x.7z#frag",
            "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&dn=99.2.x.7z raw",
            "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&dn=99.2.x.7z\"",
        ] {
            let mut source = entry(CatalogKind::UpdatePatch);
            source.magnet_uri = Some(magnet.to_owned());
            let failed = parse_patch_archive(&source).expect_err("malformed magnet");
            assert_eq!(failed.code, RecipeIssueCode::PatchSourceInvalid, "{magnet}");
        }
        let mut source = entry(CatalogKind::UpdatePatch);
        source.magnet_uri = Some(
            "MAGNET:?xt=urn:btih:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA&dn=99.2.x.7z&xl=4096"
                .to_owned(),
        );
        let parsed = parse_patch_archive(&source).expect("uppercase magnet scheme resolves");
        assert_eq!(parsed.file_name, "99.2.x.7z");
        assert_eq!(parsed.info_hash, "a".repeat(40));
        assert_eq!(parsed.size_bytes, Some(4096));
    }

    #[test]
    fn archive_file_name_rejects_windows_forbidden_chars_controls_and_trailing_dots_or_spaces() {
        for name in [
            "bad*.7z",
            "bad?.7z",
            "bad\".7z",
            "bad<.7z",
            "bad>.7z",
            "bad|.7z",
            "trailing..7z.",
            "trailing.7z ",
            "tab\t.7z",
            "newline\n.7z",
            "delete\x7f.7z",
            "nul\0.7z",
        ] {
            assert!(
                !super::is_safe_archive_file_name(name),
                "unsafe Windows filename accepted: {name:?}"
            );
        }
        for name in ["99.2.x.7z", "New Family.7z", "44.1.x.zip"] {
            assert!(
                super::is_safe_archive_file_name(name),
                "safe archive filename rejected: {name}"
            );
        }
    }
}
