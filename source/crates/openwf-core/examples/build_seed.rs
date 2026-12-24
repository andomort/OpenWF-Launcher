//! Build the bundled seed snapshot from a saved archive response.
//!
//! Usage:
//!   cargo run -p openwf-core --example build_seed -- <archive.html> <seed.json> [rfc3339-time]

use std::env;
use std::error::Error;
use std::fs;
use std::path::PathBuf;

use chrono::{DateTime, Utc};
use openwf_core::catalog::{ARCHIVE_URL, CATALOG_SCHEMA_VERSION, CatalogSnapshot, parse_archive};

fn main() -> Result<(), Box<dyn Error>> {
    let mut arguments = env::args_os().skip(1);
    let input = PathBuf::from(arguments.next().ok_or("missing input HTML path")?);
    let output = PathBuf::from(arguments.next().ok_or("missing output JSON path")?);
    let fetched_at = match arguments.next() {
        Some(value) => DateTime::parse_from_rfc3339(&value.to_string_lossy())?.with_timezone(&Utc),
        None => Utc::now(),
    };

    let html = fs::read_to_string(&input)?;
    let parsed = parse_archive(&html)?;
    let snapshot = CatalogSnapshot {
        schema_version: CATALOG_SCHEMA_VERSION,
        fetched_at,
        source_url: ARCHIVE_URL.to_string(),
        entries: parsed.entries,
        warnings: parsed.warnings,
    };

    if let Some(parent) = output.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let mut json = serde_json::to_string_pretty(&snapshot)?;
    json.push('\n');
    fs::write(&output, json)?;

    eprintln!(
        "Wrote {} entries and {} warnings to {}",
        snapshot.entries.len(),
        snapshot.warnings.len(),
        output.display()
    );
    Ok(())
}
