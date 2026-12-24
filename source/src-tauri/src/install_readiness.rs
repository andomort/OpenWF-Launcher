//! Machine-readable distinction between catalog metadata and installable
//! generic methods. This report is read-only and never downloads anything.
//!
//! Every structurally complete Steam-release or update-patch row resolves to
//! its generalized method without a version allowlist. Steam releases use the
//! exact numeric Steam manifest and ignore display-only version relations;
//! update patches still require an exact catalog target name plus a supported
//! archive layout and HTTPS web seed.

use std::path::Path;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use openwf_core::catalog::{CatalogEntry, CatalogKind, VersionRelation};
use openwf_core::recipes::{Recipe, RecipeIssueCode, RecipeStatus, resolve_recipe};
use serde::Serialize;
use tauri::State;

use crate::catalog_service::{CatalogOrigin, CatalogService};
use crate::generic_install::{
    PatchMethod, RuntimePatchResolution, RuntimeSteamResolution, resolve_runtime_patch,
    resolve_runtime_steam,
};
use crate::session_service::{AppPaths, SessionCommandError};

pub const INSTALL_READINESS_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum InstallReadinessStatus {
    Ready,
    Blocked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ReadinessBlockerCode {
    VersionNotExact,
    VersionLabelMissing,
    SteamManifestMissing,
    SteamManifestInvalid,
    BaseManifestMissing,
    BaseManifestInvalid,
    PatchSourceMissing,
    PatchSourceInvalid,
    ArchiveWebSeedMissing,
    ArchiveFormatUnsupported,
    InstallCapabilitiesUnavailable,
    CatalogRecipeInvalid,
    ManualImportNotImplemented,
    CafeLayoutUnverified,
    LegacyToolsBundleRequired,
    UserInstallUnsupported,
    UserInstallMagnetMissing,
    UserInstallMagnetInvalid,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadinessBlocker {
    pub code: ReadinessBlockerCode,
    pub message: String,
}

impl ReadinessBlocker {
    fn new(code: ReadinessBlockerCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionPin {
    /// Retained for schema-1 compatibility; generic rows carry no authored pin.
    pub version: String,
    pub base_manifest_id: String,
    pub depot_id: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadinessEntry {
    pub stable_id: String,
    pub kind: CatalogKind,
    pub version: String,
    pub status: InstallReadinessStatus,
    /// Generalized method selected from the row's kind, format and capabilities.
    pub method: Option<&'static str>,
    /// Version-independent typed instructions derived from catalog requirements.
    /// Presence describes the resolved method; executable coverage is still
    /// represented separately by `status` and `execution_pin`.
    pub planned_recipe: Option<Recipe>,
    pub execution_pin: Option<ExecutionPin>,
    pub blockers: Vec<ReadinessBlocker>,
    /// Concise, data-driven explanation of built-in historical fixes.
    pub legacy_fix_summary: Option<String>,
    pub has_built_in_fix: bool,
    pub requires_chat_server: bool,
    pub requires_tools_bundle: bool,
    pub tools_bundle_ready: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KindReadinessSummary {
    pub kind: CatalogKind,
    pub total: usize,
    pub ready: usize,
    pub blocked: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadinessSummary {
    pub total: usize,
    pub ready: usize,
    pub blocked: usize,
    pub by_kind: Vec<KindReadinessSummary>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallReadinessReport {
    pub schema_version: u32,
    pub generated_at: DateTime<Utc>,
    pub catalog_origin: CatalogOrigin,
    pub catalog_fetched_at: DateTime<Utc>,
    /// Retained for schema-1 compatibility and empty after compiled recipes
    /// were retired; generic readiness is represented per entry instead.
    pub compiled_recipes: Vec<ExecutionPin>,
    pub summary: ReadinessSummary,
    pub entries: Vec<ReadinessEntry>,
}

fn recipe_blocker(code: RecipeIssueCode) -> ReadinessBlockerCode {
    match code {
        RecipeIssueCode::SteamManifestMissing => ReadinessBlockerCode::SteamManifestMissing,
        RecipeIssueCode::SteamManifestInvalid => ReadinessBlockerCode::SteamManifestInvalid,
        RecipeIssueCode::BaseManifestMissing => ReadinessBlockerCode::BaseManifestMissing,
        RecipeIssueCode::BaseManifestInvalid => ReadinessBlockerCode::BaseManifestInvalid,
        RecipeIssueCode::VersionLabelMissing => ReadinessBlockerCode::VersionLabelMissing,
        RecipeIssueCode::PatchSourceMissing => ReadinessBlockerCode::PatchSourceMissing,
        RecipeIssueCode::PatchSourceInvalid => ReadinessBlockerCode::PatchSourceInvalid,
        RecipeIssueCode::ManualImportNotEnabled => ReadinessBlockerCode::ManualImportNotImplemented,
        RecipeIssueCode::CafeLayoutUnverified => ReadinessBlockerCode::CafeLayoutUnverified,
    }
}

fn runtime_blocker(code: &str, detail: String) -> ReadinessBlocker {
    let known_code = match code {
        "archiveDownloadMethodPending" => ReadinessBlockerCode::ArchiveWebSeedMissing,
        "archiveFormatPending" => ReadinessBlockerCode::ArchiveFormatUnsupported,
        "capabilitiesUnavailable" => ReadinessBlockerCode::InstallCapabilitiesUnavailable,
        _ => ReadinessBlockerCode::CatalogRecipeInvalid,
    };
    let message = if detail.is_empty() {
        "The catalog row does not contain enough installation information.".to_owned()
    } else {
        detail
    };
    ReadinessBlocker::new(known_code, message)
}

fn readiness_for(entry: &CatalogEntry, tools_bundle_ready: bool) -> ReadinessEntry {
    let resolution = resolve_recipe(entry);
    let mut blockers = Vec::new();
    let mut method = None;
    let legacy_status = match crate::legacy_fixes::status_for_with_tools_ready(
        &entry.stable_id,
        &entry.version_text,
        tools_bundle_ready,
    ) {
        Ok(status) => status,
        Err(message) => {
            blockers.push(ReadinessBlocker::new(
                ReadinessBlockerCode::CatalogRecipeInvalid,
                message,
            ));
            crate::legacy_fixes::LegacyFixStatus::default()
        }
    };
    if entry.kind == CatalogKind::UserInstallation {
        match crate::user_install_import::user_import_readiness_issue(entry) {
            Ok(Some(issue)) => {
                let code = match issue.code {
                    "userInstallUnsupported" => ReadinessBlockerCode::UserInstallUnsupported,
                    "userInstallMagnetMissing" => ReadinessBlockerCode::UserInstallMagnetMissing,
                    "userInstallMagnetInvalid" => ReadinessBlockerCode::UserInstallMagnetInvalid,
                    _ => ReadinessBlockerCode::CatalogRecipeInvalid,
                };
                blockers.push(ReadinessBlocker::new(code, issue.message));
            }
            Ok(None) => {
                method = Some("userInstallImport");
            }
            Err(message) => {
                blockers.push(ReadinessBlocker::new(
                    ReadinessBlockerCode::CatalogRecipeInvalid,
                    message,
                ));
            }
        }
        return ReadinessEntry {
            stable_id: entry.stable_id.clone(),
            kind: entry.kind,
            version: entry.version_text.clone(),
            status: if blockers.is_empty() {
                InstallReadinessStatus::Ready
            } else {
                InstallReadinessStatus::Blocked
            },
            method,
            planned_recipe: None,
            execution_pin: None,
            blockers,
            legacy_fix_summary: legacy_status.summary,
            has_built_in_fix: legacy_status.has_built_in_fix,
            requires_chat_server: legacy_status.requires_chat_server,
            requires_tools_bundle: legacy_status.requires_tools_bundle,
            tools_bundle_ready: legacy_status.tools_bundle_ready,
        };
    }
    let planned_recipe = match (resolution.status, resolution.recipe) {
        (RecipeStatus::CompatibleByRecipe, Some(recipe)) => {
            match entry.kind {
                CatalogKind::UpdatePatch => {
                    if entry.version_relation != VersionRelation::Exact {
                        blockers.push(ReadinessBlocker::new(
                            ReadinessBlockerCode::VersionNotExact,
                            "The displayed version is not an exact build identifier, so it cannot select an update-patch payload root.",
                        ));
                    }
                    match resolve_runtime_patch(entry) {
                        RuntimePatchResolution::Planned(spec) => {
                            method = Some(match spec.method {
                                PatchMethod::Directory7z => "directoryPatch7z",
                                PatchMethod::Wim7z => "wimUpdate7z",
                            });
                        }
                        RuntimePatchResolution::Unsupported { code, detail } => {
                            blockers.push(runtime_blocker(code, detail));
                        }
                    }
                }
                CatalogKind::SteamRelease => match resolve_runtime_steam(entry) {
                    RuntimeSteamResolution::Planned(_) => {
                        // Catalog relation is display metadata. The exact
                        // numeric Steam manifest is the acquisition identity.
                        method = Some("steamDepotMango");
                    }
                    RuntimeSteamResolution::Unsupported { code, detail } => {
                        blockers.push(runtime_blocker(code, detail));
                    }
                },
                CatalogKind::UserInstallation | CatalogKind::CafeRelease => {}
            }
            Some(recipe)
        }
        (_, None) => {
            for issue in resolution.issues {
                blockers.push(ReadinessBlocker::new(
                    recipe_blocker(issue.code),
                    issue.message,
                ));
            }
            None
        }
        _ => {
            blockers.push(ReadinessBlocker::new(
                ReadinessBlockerCode::CatalogRecipeInvalid,
                "The catalog row resolved inconsistently.",
            ));
            None
        }
    };
    ReadinessEntry {
        stable_id: entry.stable_id.clone(),
        kind: entry.kind,
        version: entry.version_text.clone(),
        status: if blockers.is_empty() {
            InstallReadinessStatus::Ready
        } else {
            InstallReadinessStatus::Blocked
        },
        method,
        planned_recipe,
        execution_pin: None,
        blockers,
        legacy_fix_summary: legacy_status.summary,
        has_built_in_fix: legacy_status.has_built_in_fix,
        requires_chat_server: legacy_status.requires_chat_server,
        requires_tools_bundle: legacy_status.requires_tools_bundle,
        tools_bundle_ready: legacy_status.tools_bundle_ready,
    }
}

#[cfg(test)]
fn build_report(
    entries: &[CatalogEntry],
    origin: CatalogOrigin,
    fetched_at: DateTime<Utc>,
) -> InstallReadinessReport {
    build_report_for_root(entries, origin, fetched_at, None)
}

fn build_report_for_root(
    entries: &[CatalogEntry],
    origin: CatalogOrigin,
    fetched_at: DateTime<Utc>,
    root: Option<&Path>,
) -> InstallReadinessReport {
    let tools_bundle_ready = crate::legacy_fixes::tools_bundle_ready_for_root(root);
    let readiness: Vec<ReadinessEntry> = entries
        .iter()
        .map(|entry| readiness_for(entry, tools_bundle_ready))
        .collect();
    let kinds = [
        CatalogKind::SteamRelease,
        CatalogKind::UpdatePatch,
        CatalogKind::UserInstallation,
        CatalogKind::CafeRelease,
    ];
    let by_kind = kinds
        .into_iter()
        .map(|kind| {
            let total = readiness.iter().filter(|entry| entry.kind == kind).count();
            let ready = readiness
                .iter()
                .filter(|entry| entry.kind == kind && entry.status == InstallReadinessStatus::Ready)
                .count();
            KindReadinessSummary {
                kind,
                total,
                ready,
                blocked: total - ready,
            }
        })
        .collect::<Vec<_>>();
    let ready = readiness
        .iter()
        .filter(|entry| entry.status == InstallReadinessStatus::Ready)
        .count();
    InstallReadinessReport {
        schema_version: INSTALL_READINESS_SCHEMA_VERSION,
        generated_at: Utc::now(),
        catalog_origin: origin,
        catalog_fetched_at: fetched_at,
        compiled_recipes: Vec::new(),
        summary: ReadinessSummary {
            total: readiness.len(),
            ready,
            blocked: readiness.len() - ready,
            by_kind,
        },
        entries: readiness,
    }
}

/// Read local catalog state and report which rows have executable coverage.
#[tauri::command]
pub async fn get_install_readiness(
    catalog: State<'_, Arc<CatalogService>>,
    paths: State<'_, Arc<AppPaths>>,
) -> Result<InstallReadinessReport, SessionCommandError> {
    let catalog = catalog.inner().clone();
    let root = paths.root().to_owned();
    tokio::task::spawn_blocking(move || {
        let view = catalog.current_view();
        build_report_for_root(&view.entries, view.origin, view.fetched_at, Some(&root))
    })
    .await
    .map_err(|error| {
        SessionCommandError::new(
            "readiness_worker_failed",
            format!("Building the install readiness report stopped unexpectedly: {error}"),
            true,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use openwf_core::recipes::RecipeStep;

    fn entry(id: &str, kind: CatalogKind, version: &str) -> CatalogEntry {
        CatalogEntry {
            stable_id: id.to_owned(),
            archive_id: id.rsplit(':').next().unwrap_or(id).to_owned(),
            kind,
            build_label: None,
            version_label: version.to_owned(),
            version_text: version.to_owned(),
            version_relation: VersionRelation::Exact,
            title: format!("Fixture {id}"),
            notes: String::new(),
            note_links: Vec::new(),
            base_manifest_id: None,
            steam_manifest_id: None,
            mega_url: None,
            magnet_uri: None,
            languages: Vec::new(),
            graphics_drivers: Vec::new(),
            cat_labels_magnet: None,
            discovery_warnings: Vec::new(),
        }
    }

    fn valid_patch(version: &str, archive: &str) -> CatalogEntry {
        let mut value = entry(
            &format!("patch:{version}"),
            CatalogKind::UpdatePatch,
            version,
        );
        value.base_manifest_id = Some("3355344869077358827".to_owned());
        value.magnet_uri = Some(format!(
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn={archive}&xl=4096&ws=https%3A%2F%2Farchive.org%2Fdownload%2FFamily%2F{archive}"
        ));
        value
    }

    fn valid_steam(id: &str, version: &str, relation: VersionRelation) -> CatalogEntry {
        let mut value = entry(&format!("steam:{id}"), CatalogKind::SteamRelease, version);
        value.version_relation = relation;
        value.steam_manifest_id = Some(id.to_owned());
        value
    }

    #[test]
    fn compiled_recipe_list_is_empty_after_generic_migration() {
        let report = build_report(&[], CatalogOrigin::Saved, Utc::now());
        assert!(report.compiled_recipes.is_empty());
    }

    #[test]
    fn exact_generic_patch_is_ready_while_approximate_and_incomplete_rows_are_blocked() {
        let ready = valid_patch("44.1.4", "44.1.x.7z");
        let mut approximate = valid_patch("44.1.5", "44.1.x.7z");
        approximate.version_relation = VersionRelation::Approximate;
        let mut missing_source = valid_patch("44.1.6", "44.1.x.7z");
        missing_source.magnet_uri = None;
        let report = build_report(
            &[ready.clone(), approximate, missing_source],
            CatalogOrigin::Saved,
            Utc::now(),
        );
        assert_eq!(report.schema_version, 1);
        assert_eq!(report.summary.ready, 1);
        assert_eq!(report.summary.blocked, 2);
        let ready = &report.entries[0];
        assert_eq!(ready.status, InstallReadinessStatus::Ready);
        assert_eq!(ready.method, Some("directoryPatch7z"));
        assert!(ready.execution_pin.is_none());
        assert!(ready.blockers.is_empty());
        assert_eq!(report.entries[1].status, InstallReadinessStatus::Blocked);
        assert_eq!(
            report.entries[1].blockers[0].code,
            ReadinessBlockerCode::VersionNotExact
        );
        assert_eq!(report.entries[2].status, InstallReadinessStatus::Blocked);
        assert_eq!(
            report.entries[2].blockers[0].code,
            ReadinessBlockerCode::PatchSourceMissing
        );
    }

    #[test]
    fn stale_method_blockers_are_replaced_by_the_actual_resolution_reason() {
        let mut no_web_seed = valid_patch("45.0.0", "45.0.x.7z");
        no_web_seed.magnet_uri = Some(
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=45.0.x.7z&xl=4096"
                .to_owned(),
        );
        let mut malformed_hash = valid_patch("45.0.1", "45.0.x.7z");
        malformed_hash.magnet_uri =
            Some("magnet:?xt=urn:btih:1&dn=45.0.x.7z&ws=https%3A%2F%2Farchive.org%2Fa".to_owned());
        let mut unsupported_format = valid_patch("45.0.2", "45.0.x.zip");
        unsupported_format.magnet_uri = Some(
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=45.0.x.zip&ws=https%3A%2F%2Farchive.org%2Fa"
                .to_owned(),
        );
        let report = build_report(
            &[no_web_seed, malformed_hash, unsupported_format],
            CatalogOrigin::Saved,
            Utc::now(),
        );
        assert_eq!(report.summary.ready, 0);
        assert_eq!(
            report.entries[0].blockers[0].code,
            ReadinessBlockerCode::ArchiveWebSeedMissing
        );
        assert!(report.entries[0].blockers[0].message.contains("HTTPS"));
        assert!(report.entries[0].planned_recipe.is_some());
        assert_eq!(
            report.entries[1].blockers[0].code,
            ReadinessBlockerCode::PatchSourceInvalid
        );
        assert!(report.entries[1].blockers[0].message.contains("40-digit"));
        assert_eq!(
            report.entries[2].blockers[0].code,
            ReadinessBlockerCode::ArchiveFormatUnsupported
        );
    }

    #[test]
    fn structurally_complete_steam_and_supported_manual_rows_are_ready_while_cafe_stays_blocked() {
        let report = build_report(
            &[
                valid_steam("3355344869077358827", "44.1.0", VersionRelation::Before),
                valid_steam("123456789", "25.7.0", VersionRelation::Approximate),
            ],
            CatalogOrigin::Saved,
            Utc::now(),
        );
        assert_eq!(report.summary.ready, 2);
        assert!(report.entries.iter().all(|entry| {
            entry.status == InstallReadinessStatus::Ready
                && entry.method == Some("steamDepotMango")
                && entry.planned_recipe.is_some()
        }));

        let mut bad_steam = valid_steam("bad", "44.1.0", VersionRelation::Before);
        bad_steam.stable_id = "steam:bad".to_owned();
        bad_steam.steam_manifest_id = Some("not-numeric".to_owned());
        bad_steam.version_relation = VersionRelation::Before;
        let mut manual = entry("user:39.1.2", CatalogKind::UserInstallation, "39.1.2");
        manual.magnet_uri = Some(
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=manual".to_owned(),
        );
        let mut cafe = entry("cafe:19.0.3", CatalogKind::CafeRelease, "19.0.3");
        cafe.magnet_uri =
            Some("magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=cafe".to_owned());
        let report = build_report(&[bad_steam, manual, cafe], CatalogOrigin::Saved, Utc::now());
        assert_eq!(report.summary.ready, 1);
        assert_eq!(
            report.entries[0].blockers[0].code,
            ReadinessBlockerCode::SteamManifestInvalid
        );
        assert_eq!(report.entries[1].status, InstallReadinessStatus::Ready);
        assert_eq!(report.entries[1].method, Some("userInstallImport"));
        assert!(report.entries[1].blockers.is_empty());
        assert!(report.entries[1].planned_recipe.is_none());
        assert_eq!(
            report.entries[2].blockers[0].code,
            ReadinessBlockerCode::CafeLayoutUnverified
        );
    }

    #[test]
    fn report_serializes_machine_readable_codes_and_kind_totals() {
        let entry = entry("user:one", CatalogKind::UserInstallation, "20.0.0");
        let report = build_report(&[entry], CatalogOrigin::BundledSeed, Utc::now());
        let value = serde_json::to_value(&report).expect("serialize report");
        assert_eq!(value["schemaVersion"], 1);
        assert_eq!(value["catalogOrigin"], "bundledSeed");
        assert_eq!(value["compiledRecipes"], serde_json::json!([]));
        assert_eq!(value["entries"][0]["status"], "blocked");
        assert_eq!(
            value["entries"][0]["blockers"][0]["code"],
            "userInstallMagnetMissing"
        );
        assert_eq!(
            value["summary"]["byKind"],
            serde_json::json!([
                {"kind":"steamRelease","total":0,"ready":0,"blocked":0},
                {"kind":"updatePatch","total":0,"ready":0,"blocked":0},
                {"kind":"userInstallation","total":1,"ready":0,"blocked":1},
                {"kind":"cafeRelease","total":0,"ready":0,"blocked":0}
            ])
        );
    }

    #[test]
    fn generic_patch_methods_are_classified_by_artifact_format_not_version() {
        let directory = valid_patch("50.0.0", "50.0.x.7z");
        let mut wim = valid_patch("42.0.9", "42.0.x.wim.7z");
        wim.base_manifest_id = Some("987654321".to_owned());
        let report = build_report(&[directory, wim], CatalogOrigin::Saved, Utc::now());
        assert_eq!(report.entries[0].method, Some("directoryPatch7z"));
        assert_eq!(report.entries[0].status, InstallReadinessStatus::Ready);
        assert!(report.entries[0].blockers.is_empty());
        assert_eq!(report.entries[1].method, Some("wimUpdate7z"));
        assert_eq!(report.entries[1].status, InstallReadinessStatus::Ready);
        assert!(report.entries[1].blockers.is_empty());
        assert!(
            report
                .entries
                .iter()
                .all(|entry| entry.execution_pin.is_none())
        );
    }

    #[test]
    fn future_patch_and_steam_rows_resolve_to_ready_typed_recipes_without_code_changes() {
        let mut patch = valid_patch("45.0.0", "45.0.x.7z");
        patch.base_manifest_id = Some("9876543210987654321".to_owned());
        let steam = valid_steam(
            "9000000000000000045",
            "45.0.0",
            VersionRelation::Approximate,
        );
        let report = build_report(&[patch, steam], CatalogOrigin::Saved, Utc::now());
        assert_eq!(report.summary.ready, 2);
        assert_eq!(report.summary.blocked, 0);

        let patch_entry = &report.entries[0];
        assert_eq!(patch_entry.status, InstallReadinessStatus::Ready);
        assert_eq!(patch_entry.method, Some("directoryPatch7z"));
        let patch_recipe = patch_entry
            .planned_recipe
            .as_ref()
            .expect("typed patch recipe");
        assert_eq!(patch_recipe.version_text, "45.0.0");
        assert!(patch_recipe.steps.iter().any(|step| matches!(
            step,
            RecipeStep::ExtractPatchPayload { target_version, .. } if target_version == "45.0.0"
        )));
        assert!(patch_recipe.steps.iter().any(|step| matches!(
            step,
            RecipeStep::AcquireSteamDepot { manifest_id } if manifest_id == "9876543210987654321"
        )));
        assert!(patch_recipe.steps.iter().any(|step| matches!(
            step,
            RecipeStep::SideloadGameExecutable { executable } if executable == "Warframe.x64.exe"
        )));
        assert!(patch_recipe.steps.iter().any(|step| matches!(
            step,
            RecipeStep::InstallBootstrapper { dll } if dll.file_name() == "dwmapi.dll"
        )));

        let steam_entry = &report.entries[1];
        assert_eq!(steam_entry.status, InstallReadinessStatus::Ready);
        assert_eq!(steam_entry.method, Some("steamDepotMango"));
        let steam_recipe = steam_entry
            .planned_recipe
            .as_ref()
            .expect("typed Steam recipe");
        assert_eq!(steam_recipe.version_text, "45.0.0");
        assert!(steam_recipe.steps.iter().any(|step| matches!(
            step,
            RecipeStep::AcquireSteamDepot { manifest_id } if manifest_id == "9000000000000000045"
        )));
        assert!(
            !steam_recipe
                .steps
                .iter()
                .any(|step| matches!(step, RecipeStep::AcquirePatchArchive { .. }))
        );
        assert!(
            report
                .entries
                .iter()
                .all(|entry| entry.execution_pin.is_none())
        );
    }

    #[test]
    fn bundled_catalog_is_ready_including_automatic_tools_and_beta2_with_only_cafe_blocked() {
        let snapshot: openwf_core::catalog::CatalogSnapshot =
            serde_json::from_str(include_str!("../../resources/catalog/seed.json"))
                .expect("bundled seed snapshot");
        let report = build_report(
            &snapshot.entries,
            CatalogOrigin::BundledSeed,
            snapshot.fetched_at,
        );
        assert_eq!(report.summary.total, 232);
        assert_eq!(report.summary.ready, 231);
        assert_eq!(report.summary.blocked, 1);
        assert!(report.compiled_recipes.is_empty());
        let by_kind: std::collections::HashMap<_, _> = report
            .summary
            .by_kind
            .iter()
            .map(|summary| {
                (
                    summary.kind,
                    (summary.total, summary.ready, summary.blocked),
                )
            })
            .collect();
        assert_eq!(by_kind[&CatalogKind::SteamRelease], (129, 129, 0));
        assert_eq!(by_kind[&CatalogKind::UpdatePatch], (57, 57, 0));
        assert_eq!(by_kind[&CatalogKind::UserInstallation], (45, 45, 0));
        assert_eq!(by_kind[&CatalogKind::CafeRelease], (1, 0, 1));
        for entry in &report.entries {
            match entry.kind {
                CatalogKind::SteamRelease | CatalogKind::UpdatePatch => {
                    assert_eq!(
                        entry.status,
                        InstallReadinessStatus::Ready,
                        "{}",
                        entry.stable_id
                    );
                    assert!(entry.method.is_some(), "{}", entry.stable_id);
                    assert!(entry.blockers.is_empty(), "{}", entry.stable_id);
                    assert!(entry.planned_recipe.is_some(), "{}", entry.stable_id);
                    if entry.kind == CatalogKind::SteamRelease && entry.requires_tools_bundle {
                        assert!(!entry.tools_bundle_ready);
                        assert!(entry.has_built_in_fix);
                        assert!(entry.legacy_fix_summary.as_deref().is_some_and(|summary| {
                            summary
                                .contains("Downloads and applies the 2015.10.21.12.48 Tools bundle")
                        }));
                    }
                }
                CatalogKind::UserInstallation => {
                    assert_eq!(
                        entry.status,
                        InstallReadinessStatus::Ready,
                        "{}",
                        entry.stable_id
                    );
                    assert_eq!(entry.method, Some("userInstallImport"));
                    assert!(entry.blockers.is_empty(), "{}", entry.stable_id);
                    assert!(entry.planned_recipe.is_none());
                }
                CatalogKind::CafeRelease => {
                    assert_eq!(entry.status, InstallReadinessStatus::Blocked);
                    assert_eq!(
                        entry.blockers[0].code,
                        ReadinessBlockerCode::CafeLayoutUnverified
                    );
                }
            }
        }
    }

    #[test]
    fn user_readiness_unlocks_beta2_keeps_cafe_unsupported_and_reports_bad_magnets() {
        let snapshot: openwf_core::catalog::CatalogSnapshot =
            serde_json::from_str(include_str!("../../resources/catalog/seed.json"))
                .expect("bundled seed snapshot");
        let rows: Vec<CatalogEntry> = snapshot
            .entries
            .into_iter()
            .filter(|entry| {
                matches!(
                    entry.stable_id.as_str(),
                    "user:5.1.0" | "user:5.2.0" | "user:13.1.1" | "cafe:19.0.3"
                )
            })
            .map(|mut entry| {
                if entry.stable_id == "user:5.1.0" || entry.stable_id == "user:5.2.0" {
                    entry.notes = format!("{} VERBATIM-NOTE", entry.notes);
                }
                entry
            })
            .collect();
        let report = build_report(&rows, CatalogOrigin::Saved, Utc::now());
        for id in ["user:5.1.0", "user:5.2.0"] {
            let beta = report
                .entries
                .iter()
                .find(|entry| entry.stable_id == id)
                .unwrap();
            assert_eq!(beta.status, InstallReadinessStatus::Ready, "{id}");
            assert_eq!(beta.method, Some("userInstallImport"));
            assert!(beta.blockers.is_empty(), "{id}");
        }
        let verified_32bit = report
            .entries
            .iter()
            .find(|entry| entry.stable_id == "user:13.1.1")
            .unwrap();
        assert_eq!(verified_32bit.status, InstallReadinessStatus::Ready);
        assert_eq!(verified_32bit.method, Some("userInstallImport"));
        let cafe = report
            .entries
            .iter()
            .find(|entry| entry.stable_id == "cafe:19.0.3")
            .unwrap();
        assert_eq!(cafe.status, InstallReadinessStatus::Blocked);
        assert_eq!(
            cafe.blockers[0].code,
            ReadinessBlockerCode::CafeLayoutUnverified
        );

        let mut missing = entry("user:39.1.2", CatalogKind::UserInstallation, "39.1.2");
        missing.magnet_uri = None;
        let mut wrong_scheme = entry("user:39.1.0", CatalogKind::UserInstallation, "39.1.0");
        wrong_scheme.magnet_uri = Some("https://example.invalid/not-a-magnet".to_owned());
        let mut bad_hash = entry("user:38.6.3", CatalogKind::UserInstallation, "38.6.3");
        bad_hash.magnet_uri = Some("magnet:?xt=urn:btih:abc&dn=short".to_owned());
        let report = build_report(
            &[missing, wrong_scheme, bad_hash],
            CatalogOrigin::Saved,
            Utc::now(),
        );
        assert_eq!(report.summary.ready, 0);
        assert_eq!(report.summary.blocked, 3);
        assert_eq!(
            report.entries[0].blockers[0].code,
            ReadinessBlockerCode::UserInstallMagnetMissing
        );
        assert_eq!(
            report.entries[1].blockers[0].code,
            ReadinessBlockerCode::UserInstallMagnetInvalid
        );
        assert_eq!(
            report.entries[2].blockers[0].code,
            ReadinessBlockerCode::UserInstallMagnetInvalid
        );
    }

    #[test]
    fn legacy_fix_metadata_explains_automated_tools_and_chat_requirements() {
        let root = tempfile::tempdir().unwrap();
        let tools = root
            .path()
            .join("Launcher/cache")
            .join("fixes")
            .join("tools-2015.10.21.12.48")
            .join("Tools")
            .join("data");
        std::fs::create_dir_all(&tools).unwrap();
        std::fs::write(tools.join("tool.bin"), b"supplied tools").unwrap();
        let rows = vec![
            valid_steam("174676543101364914", "24.2.0", VersionRelation::Exact),
            valid_steam("232461576962714068", "16.5.5", VersionRelation::Exact),
            valid_steam("9176710083987114410", "7.3.0", VersionRelation::Exact),
            valid_steam("9000000000000000041", "41.0.7", VersionRelation::Exact),
        ];
        let report =
            build_report_for_root(&rows, CatalogOrigin::Saved, Utc::now(), Some(root.path()));
        assert_eq!(report.summary.ready, 4);
        assert_eq!(report.summary.blocked, 0);

        let font = &report.entries[0];
        assert!(font.has_built_in_fix);
        assert_eq!(
            font.legacy_fix_summary.as_deref(),
            Some("Includes 24.2.0 font patch")
        );
        assert!(!font.requires_chat_server);
        assert!(!font.requires_tools_bundle);

        let chat = &report.entries[1];
        assert_eq!(chat.status, InstallReadinessStatus::Ready);
        assert!(chat.has_built_in_fix);
        assert!(chat.requires_chat_server);
        assert!(chat.requires_tools_bundle);
        assert!(chat.tools_bundle_ready);
        assert_eq!(
            chat.legacy_fix_summary.as_deref(),
            Some("Applies the 2015.10.21.12.48 Tools bundle")
        );
        assert!(chat.blockers.is_empty());

        let u8 = &report.entries[2];
        assert_eq!(u8.status, InstallReadinessStatus::Ready);
        assert!(u8.has_built_in_fix);
        assert_eq!(
            u8.legacy_fix_summary.as_deref(),
            Some("Uses -webserver launch argument")
        );
        assert!(!u8.requires_chat_server);

        let modern = &report.entries[3];
        assert_eq!(modern.status, InstallReadinessStatus::Ready);
        assert!(!modern.has_built_in_fix);
        assert_eq!(modern.legacy_fix_summary, None);
        assert!(!modern.requires_chat_server);
        assert!(!modern.requires_tools_bundle);

        let missing_root = tempfile::tempdir().unwrap();
        let blocked = build_report_for_root(
            &rows[1..2],
            CatalogOrigin::Saved,
            Utc::now(),
            Some(missing_root.path()),
        );
        let row = &blocked.entries[0];
        assert_eq!(row.status, InstallReadinessStatus::Ready);
        assert!(row.blockers.is_empty());
        assert!(row.requires_chat_server);
        assert!(!row.tools_bundle_ready);
        assert_eq!(
            row.legacy_fix_summary.as_deref(),
            Some("Downloads and applies the 2015.10.21.12.48 Tools bundle automatically")
        );
    }
}
