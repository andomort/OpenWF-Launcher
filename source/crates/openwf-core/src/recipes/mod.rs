//! Versioned installation recipes and capability rules.
//!
//! A recipe describes what must be acquired and applied using a closed set of
//! operations. Recipes are derived from catalog entries; they are never loaded
//! from archive notes or executed as scripts.

mod capabilities;
mod magnet;
mod model;
mod resolver;

pub use capabilities::{
    BOOTSTRAPPER_DWMAPI_MIN_MAJOR, BootstrapperDll, BuildCapabilities,
    capabilities_for_game_version, game_major_version,
};
pub use magnet::{ParsedMagnetUri, parse_magnet_uri};
pub use model::{
    GAME_EXECUTABLE, PatchArchive, RECIPE_SCHEMA_VERSION, Recipe, RecipeIssue, RecipeIssueCode,
    RecipeResolution, RecipeStatus, RecipeStep, RecipeTemplate,
};
pub use resolver::resolve_recipe;
