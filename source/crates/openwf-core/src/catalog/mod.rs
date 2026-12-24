//! Reading, normalizing, and storing the OpenWF version catalog.

mod archive_parser;
mod model;
mod store;

pub use archive_parser::{ARCHIVE_URL, ArchiveParseError, ParsedArchive, parse_archive};
pub use model::{
    CATALOG_SCHEMA_VERSION, CatalogEntry, CatalogKind, CatalogSnapshot, CatalogWarning, NoteLink,
    RefreshState, VersionRelation, stable_id_for,
};
pub use store::{CatalogStore, CatalogStoreError};
