//! Recipe resolution against the recorded public archive, with synthetic
//! malformed and future rows. These tests perform no network access.

use openwf_core::catalog::{CatalogEntry, CatalogKind, VersionRelation, parse_archive};
use openwf_core::recipes::{
    BootstrapperDll, GAME_EXECUTABLE, RECIPE_SCHEMA_VERSION, RecipeIssueCode, RecipeStatus,
    RecipeStep, RecipeTemplate, resolve_recipe,
};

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
fn every_recorded_row_gets_an_explicit_recipe_outcome() {
    let entries = entries();
    let mut compatible = 0;
    let mut needs_review = Vec::new();
    let mut unsupported = Vec::new();

    for catalog_entry in &entries {
        let resolution = resolve_recipe(catalog_entry);
        match resolution.status {
            RecipeStatus::CompatibleByRecipe => {
                assert!(resolution.recipe.is_some());
                assert!(resolution.issues.is_empty());
                compatible += 1;
            }
            RecipeStatus::NeedsReview => needs_review.push(resolution),
            RecipeStatus::Unsupported => unsupported.push(resolution),
        }
    }

    assert_eq!(compatible, 186, "all 129 Steam and 57 patch rows resolve");
    assert!(
        needs_review.is_empty(),
        "known well-formed rows should not need review: {needs_review:?}"
    );
    assert_eq!(unsupported.len(), 46, "45 manual installs and one Café row");
    assert!(
        unsupported
            .iter()
            .all(|resolution| resolution.recipe.is_none())
    );
}

#[test]
fn target_44_1_4_1_resolves_to_generic_patch_acquisition_steps() {
    let entries = entries();
    let target = entry(&entries, "44.1.4.1");
    let resolution = resolve_recipe(target);
    assert_eq!(resolution.status, RecipeStatus::CompatibleByRecipe);
    let recipe = resolution.recipe.expect("target recipe");

    assert_eq!(recipe.schema_version, RECIPE_SCHEMA_VERSION);
    assert_eq!(recipe.id, "builtin.steam-plus-update-patch@2");
    assert_eq!(recipe.template, RecipeTemplate::SteamPlusUpdatePatch);
    assert_eq!(recipe.template_version, 2);
    assert_eq!(recipe.catalog_id, "patch:44.1.4.1");
    assert_eq!(recipe.version_text, "44.1.4.1");
    assert_eq!(recipe.build_label.as_deref(), Some("2026.10.28.09.54/8e7"));
    assert_eq!(recipe.capabilities.game_major, Some(44));
    assert_eq!(
        recipe.capabilities.bootstrapper_dll,
        Some(BootstrapperDll::Dwmapi)
    );
    assert_eq!(recipe.capabilities.sideload_required, Some(true));

    assert_eq!(recipe.steps.len(), 7);
    assert_eq!(
        recipe.steps[0],
        RecipeStep::AcquireSteamDepot {
            manifest_id: "3355344869077358827".to_owned(),
        }
    );
    let RecipeStep::AcquirePatchArchive { archive } = &recipe.steps[1] else {
        panic!("second step should acquire the family archive");
    };
    assert_eq!(archive.file_name, "44.1.x.7z");
    assert_eq!(
        archive.info_hash,
        "2cb03c937402278e53dc7170422800c09cb376b5"
    );
    assert_eq!(archive.size_bytes, Some(1_253_898_002));
    assert!(
        archive
            .magnet_uri
            .contains("ws=https%3A%2F%2Farchive.org%2F")
    );
    assert!(
        archive
            .mega_url
            .as_deref()
            .is_some_and(|url| url.starts_with("https://mega.nz/file/"))
    );
    assert_eq!(
        recipe.steps[2],
        RecipeStep::ExtractPatchPayload {
            target_version: "44.1.4.1".to_owned(),
            build_label: Some("2026.10.28.09.54/8e7".to_owned()),
        }
    );
    assert_eq!(recipe.steps[3], RecipeStep::OverlayPayload);
    assert_eq!(
        recipe.steps[4],
        RecipeStep::SideloadGameExecutable {
            executable: GAME_EXECUTABLE.to_owned(),
        }
    );
    assert_eq!(
        recipe.steps[5],
        RecipeStep::InstallBootstrapper {
            dll: BootstrapperDll::Dwmapi,
        }
    );
    assert_eq!(
        recipe.steps.last(),
        Some(&RecipeStep::VerifyManagedPayload {
            required_paths: vec![GAME_EXECUTABLE.to_owned()],
        })
    );
}

#[test]
fn catalog_patches_all_use_the_generic_template_including_wim_family() {
    let entries = entries();
    let patches: Vec<_> = entries
        .iter()
        .filter(|entry| entry.kind == CatalogKind::UpdatePatch)
        .collect();
    assert_eq!(patches.len(), 57);

    for row in &patches {
        let resolution = resolve_recipe(row);
        let recipe = resolution
            .recipe
            .unwrap_or_else(|| panic!("{} recipe", row.archive_id));
        assert_eq!(
            recipe.template,
            RecipeTemplate::SteamPlusUpdatePatch,
            "{}",
            row.archive_id
        );
        assert_eq!(
            recipe.capabilities.bootstrapper_dll,
            Some(BootstrapperDll::Dwmapi),
            "{} is a modern target",
            row.archive_id
        );
    }

    let wim = resolve_recipe(entry(&entries, "42.0.11"))
        .recipe
        .expect("42.0.x target resolves");
    let RecipeStep::AcquirePatchArchive { archive } = &wim.steps[1] else {
        panic!("patch archive requirement missing");
    };
    assert_eq!(archive.file_name, "42.0.x.wim.7z");
    assert!(
        wim.steps.contains(&RecipeStep::ExtractPatchPayload {
            target_version: "42.0.11".to_owned(),
            build_label: entry(&entries, "42.0.11").build_label.clone(),
        }),
        "WIM handling belongs to dynamic inspection, not a version branch here"
    );
}

#[test]
fn update_patch_uses_hidden_base_manifest_instead_of_looking_up_a_release_row() {
    let entries = entries();
    let row = entry(&entries, "44.0.0");
    assert_eq!(row.kind, CatalogKind::UpdatePatch);
    assert_eq!(row.base_manifest_id.as_deref(), Some("3771220686953344229"));
    assert!(
        entries.iter().all(|candidate| {
            candidate.steam_manifest_id.as_deref() != Some("3771220686953344229")
        }),
        "the hidden base is not required to be a standalone Steam archive row"
    );

    let recipe = resolve_recipe(row).recipe.expect("44.0.x recipe");
    assert_eq!(
        recipe.steps[0],
        RecipeStep::AcquireSteamDepot {
            manifest_id: "3771220686953344229".to_owned(),
        }
    );
}

#[test]
fn steam_release_including_approximate_rows_uses_only_manifest_delivery() {
    let entries = entries();
    let approximate = entries
        .iter()
        .find(|entry| {
            entry.kind == CatalogKind::SteamRelease
                && entry.version_relation == VersionRelation::Approximate
        })
        .expect("archive has approximate Steam rows");
    let manifest_id = approximate
        .steam_manifest_id
        .clone()
        .expect("Steam manifest");
    let recipe = resolve_recipe(approximate)
        .recipe
        .expect("generic Steam recipe");

    assert_eq!(recipe.template, RecipeTemplate::SteamRelease);
    assert_eq!(recipe.id, "builtin.steam-release@2");
    assert_eq!(
        recipe.steps,
        vec![
            RecipeStep::AcquireSteamDepot { manifest_id },
            RecipeStep::SideloadGameExecutable {
                executable: GAME_EXECUTABLE.to_owned(),
            },
            RecipeStep::InstallBootstrapper {
                dll: BootstrapperDll::Dwmapi,
            },
            RecipeStep::VerifyManagedPayload {
                required_paths: vec![GAME_EXECUTABLE.to_owned()],
            },
        ]
    );
}

#[test]
fn a_future_patch_row_with_unknown_version_and_family_resolves_unchanged() {
    let entries = entries();
    let mut future = entry(&entries, "44.1.4.1").clone();
    future.stable_id = "patch:99.2.1".to_owned();
    future.archive_id = "99.2.1".to_owned();
    future.build_label = Some("2027.02.03.04.05/abc".to_owned());
    future.version_label = "= 99.2.1".to_owned();
    future.version_text = "99.2.1".to_owned();
    future.title = "Synthetic future family".to_owned();
    future.base_manifest_id = Some("9876543210987654321".to_owned());
    future.steam_manifest_id = None;
    future.magnet_uri = Some(
        "magnet:?xt=urn:btih:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb&dn=99.2.x.7z&xl=2048"
            .to_owned(),
    );
    future.mega_url = Some("https://mega.nz/file/synthetic".to_owned());

    let recipe = resolve_recipe(&future).recipe.expect("future recipe");
    assert_eq!(recipe.template, RecipeTemplate::SteamPlusUpdatePatch);
    assert_eq!(recipe.version_text, "99.2.1");
    assert_eq!(recipe.capabilities.game_major, Some(99));
    let RecipeStep::AcquireSteamDepot { manifest_id } = &recipe.steps[0] else {
        panic!("base acquisition expected");
    };
    assert_eq!(manifest_id, "9876543210987654321");
    let RecipeStep::AcquirePatchArchive { archive } = &recipe.steps[1] else {
        panic!("patch acquisition expected");
    };
    assert_eq!(archive.file_name, "99.2.x.7z");
    assert_eq!(
        archive.info_hash,
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
    );
    assert_eq!(archive.size_bytes, Some(2048));
}

#[test]
fn manual_and_cafe_rows_are_unsupported_with_actionable_reasons() {
    let entries = entries();
    let user = entry(&entries, "39.1.2");
    let user_resolution = resolve_recipe(user);
    assert_eq!(user_resolution.status, RecipeStatus::Unsupported);
    assert_eq!(
        user_resolution.issues[0].code,
        RecipeIssueCode::ManualImportNotEnabled
    );

    let cafe = entry(&entries, "19.0.3");
    let cafe_resolution = resolve_recipe(cafe);
    assert_eq!(cafe_resolution.status, RecipeStatus::Unsupported);
    assert_eq!(
        cafe_resolution.issues[0].code,
        RecipeIssueCode::CafeLayoutUnverified
    );
    assert!(
        cafe_resolution.issues[0]
            .message
            .contains("not been verified")
    );
}

#[test]
fn patch_missing_base_or_numeric_target_is_kept_for_review_not_guessed() {
    let entries = entries();
    let mut malformed = entry(&entries, "44.1.4.1").clone();
    malformed.base_manifest_id = None;
    malformed.magnet_uri = Some("not-a-magnet".to_owned());
    let resolution = resolve_recipe(&malformed);
    assert_eq!(resolution.status, RecipeStatus::NeedsReview);
    assert!(resolution.recipe.is_none());
    let codes: Vec<_> = resolution.issues.iter().map(|issue| issue.code).collect();
    assert_eq!(
        codes,
        vec![
            RecipeIssueCode::BaseManifestMissing,
            RecipeIssueCode::PatchSourceInvalid,
        ]
    );

    let mut steam = entry(&entries, "3355344869077358827").clone();
    steam.steam_manifest_id = Some("not-numeric".to_owned());
    let resolution = resolve_recipe(&steam);
    assert_eq!(resolution.status, RecipeStatus::NeedsReview);
    assert_eq!(
        resolution.issues[0].code,
        RecipeIssueCode::SteamManifestInvalid
    );
}
