use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// The catalog format version written by this crate.
///
/// Increment this when a saved catalog can no longer be interpreted by older
/// code. Readers must reject an unknown newer version rather than guessing.
pub const CATALOG_SCHEMA_VERSION: u32 = 1;

/// The archive's own row categories, normalized to a closed set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CatalogKind {
    SteamRelease,
    UpdatePatch,
    UserInstallation,
    CafeRelease,
}

impl CatalogKind {
    /// Prefix used in stable catalog identifiers.
    pub const fn key_prefix(self) -> &'static str {
        match self {
            Self::SteamRelease => "steam",
            Self::UpdatePatch => "patch",
            Self::UserInstallation => "user",
            Self::CafeRelease => "cafe",
        }
    }
}

/// How the archive's displayed version relates to the actual build.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VersionRelation {
    Exact,
    Approximate,
    Before,
    Unknown,
}

/// A link found inside an archive note.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NoteLink {
    pub text: String,
    pub href: String,
}

/// One discovered archive row after normalization.
///
/// Fields retain the upstream values needed to deliver or describe the build.
/// Support and installability are separate derived decisions layered on top.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogEntry {
    pub stable_id: String,
    pub archive_id: String,
    pub kind: CatalogKind,
    pub build_label: Option<String>,
    pub version_label: String,
    pub version_text: String,
    pub version_relation: VersionRelation,
    pub title: String,
    pub notes: String,
    pub note_links: Vec<NoteLink>,
    pub base_manifest_id: Option<String>,
    pub steam_manifest_id: Option<String>,
    pub mega_url: Option<String>,
    pub magnet_uri: Option<String>,
    pub languages: Vec<String>,
    pub graphics_drivers: Vec<String>,
    pub cat_labels_magnet: Option<String>,
    pub discovery_warnings: Vec<String>,
}

/// Stable identity for an archive row.
///
/// Version labels are display text and are not unique across history. The
/// kind plus archive ID remains unambiguous even when labels repeat.
pub fn stable_id_for(kind: CatalogKind, archive_id: &str) -> String {
    format!("{}:{archive_id}", kind.key_prefix())
}

/// A non-fatal issue found while normalizing a row or page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogWarning {
    pub archive_id: Option<String>,
    pub message: String,
}

/// A complete, dated snapshot of the archive as parsed by one schema version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogSnapshot {
    pub schema_version: u32,
    pub fetched_at: DateTime<Utc>,
    pub source_url: String,
    pub entries: Vec<CatalogEntry>,
    pub warnings: Vec<CatalogWarning>,
}

/// State of the user-controlled archive refresh.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RefreshState {
    pub initial_refresh_completed: bool,
    pub last_attempt_at: Option<DateTime<Utc>>,
    pub last_success_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
}
