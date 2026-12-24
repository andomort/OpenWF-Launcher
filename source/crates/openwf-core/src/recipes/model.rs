use serde::{Deserialize, Serialize};

use super::capabilities::{BootstrapperDll, BuildCapabilities};

/// Serialization version for a resolved recipe.
///
/// Increment when consumers must distinguish a new step shape or meaning.
pub const RECIPE_SCHEMA_VERSION: u32 = 2;

/// Final executable expected at the root of a complete managed game tree.
pub const GAME_EXECUTABLE: &str = "Warframe.x64.exe";

/// Maintained generic templates. Individual versions are not templates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RecipeTemplate {
    SteamRelease,
    SteamPlusUpdatePatch,
}

impl RecipeTemplate {
    /// Stable template identifier independent of its version.
    pub const fn id(self) -> &'static str {
        match self {
            Self::SteamRelease => "builtin.steam-release",
            Self::SteamPlusUpdatePatch => "builtin.steam-plus-update-patch",
        }
    }

    /// Version of this template's step sequence and semantics.
    pub const fn version(self) -> u32 {
        2
    }

    /// Human-readable template name for diagnostics.
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::SteamRelease => "Steam release",
            Self::SteamPlusUpdatePatch => "Steam base plus update patch",
        }
    }
}

/// Patch family archive normalized from the catalog's magnet and optional Mega URL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PatchArchive {
    /// Single archive file name advertised by the torrent metadata.
    pub file_name: String,
    /// Lowercase hexadecimal BitTorrent v1 info hash.
    pub info_hash: String,
    /// Expected archive size when advertised by the magnet, in bytes.
    pub size_bytes: Option<u64>,
    /// Original magnet URI, including trackers and web seeds.
    pub magnet_uri: String,
    /// Optional HTTPS Mega fallback from the same archive row.
    pub mega_url: Option<String>,
}

/// Closed vocabulary of recipe operations.
///
/// Variants carry only typed arguments. There is deliberately no shell,
/// script, arbitrary download URL, or free-form transform step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum RecipeStep {
    /// Resolve a Steam depot manifest and materialize its verified file tree.
    AcquireSteamDepot { manifest_id: String },
    /// Obtain the patch family archive using a provider allowed by the row.
    AcquirePatchArchive { archive: PatchArchive },
    /// Inspect the downloaded archive and select the target's payload.
    ExtractPatchPayload {
        target_version: String,
        build_label: Option<String>,
    },
    /// Copy the selected payload over a fresh staged Steam base.
    OverlayPayload,
    /// Apply the official Sideloadify import transform to a modern executable.
    SideloadGameExecutable { executable: String },
    /// Install the version-appropriate Bootstrapper DLL and any required hotfix.
    InstallBootstrapper { dll: BootstrapperDll },
    /// Check the staged tree before it can ever be committed as an instance.
    VerifyManagedPayload { required_paths: Vec<String> },
}

/// A resolved, immutable instruction for obtaining and assembling a target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Recipe {
    pub schema_version: u32,
    /// Template identifier plus template version, for example `builtin.steam-release@1`.
    pub id: String,
    pub template: RecipeTemplate,
    pub template_version: u32,
    /// Catalog row from which this recipe was derived.
    pub catalog_id: String,
    /// Normalized display version without the archive's relation marker.
    pub version_text: String,
    pub build_label: Option<String>,
    pub steps: Vec<RecipeStep>,
    pub capabilities: BuildCapabilities,
}

/// Support classification for a recipe match.
///
/// `Verified` is intentionally absent: it comes from a test matrix for an exact
/// build and options, never from a version comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RecipeStatus {
    /// The row matches an implemented generic recipe pattern.
    CompatibleByRecipe,
    /// An expected field is malformed or missing and needs investigation.
    NeedsReview,
    /// The row belongs to a feature that is not implemented in this engine.
    Unsupported,
}

/// Stable machine-readable reasons that a recipe could not be produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RecipeIssueCode {
    SteamManifestMissing,
    SteamManifestInvalid,
    BaseManifestMissing,
    BaseManifestInvalid,
    VersionLabelMissing,
    PatchSourceMissing,
    PatchSourceInvalid,
    ManualImportNotEnabled,
    CafeLayoutUnverified,
}

/// Explanation of one missing or rejected requirement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecipeIssue {
    pub code: RecipeIssueCode,
    pub message: String,
}

/// Result of matching one catalog entry. A recipe is present only when the
/// status is [`RecipeStatus::CompatibleByRecipe`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecipeResolution {
    pub catalog_id: String,
    pub status: RecipeStatus,
    pub recipe: Option<Recipe>,
    pub issues: Vec<RecipeIssue>,
}
