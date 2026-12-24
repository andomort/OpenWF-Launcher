use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateOutcome {
    /// `bootstrapper` or `spaceNinjaServer`.
    pub component: &'static str,
    /// updated, upToDate, offline, skipped, or failed.
    pub status: &'static str,
    pub version: Option<String>,
    pub updated: bool,
    pub message: String,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateRunReceipt {
    pub checked_at: String,
    pub bootstrapper: Option<UpdateOutcome>,
    pub server: Option<UpdateOutcome>,
    pub warnings: Vec<String>,
}
