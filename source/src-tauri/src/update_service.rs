//! Tauri-facing orchestration for toggleable component updates.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::Utc;
use tauri::State;

use crate::bootstrapper_updates::{
    load_state, sync_bootstrapper_to_all_installed, sync_bootstrapper_to_instance,
    update_bootstrapper,
};
use crate::jobs::JobManager;
use crate::layout::LauncherLayout;
use crate::log_rotation::append_line;
use crate::preferences::LauncherPreferences;
use crate::server_updates::update_space_ninja_server;
use crate::session_service::{AppPaths, SessionCommandError, SessionManager, ensure_configured};
use crate::update_models::{UpdateOutcome, UpdateRunReceipt};

pub(crate) static MAINTENANCE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn log_warning(root: &Path, warning: &str) {
    let _ = append_line(
        &LauncherLayout::new(root).updater_log_file(),
        &format!("[{}] {warning}", Utc::now().to_rfc3339()),
    );
}

async fn update_bootstrapper_and_sync(
    root: &Path,
    launch_instance: Option<PathBuf>,
    sync_all: bool,
) -> UpdateOutcome {
    let mut outcome = update_bootstrapper(root).await;
    let state = match load_state(root) {
        Ok(state) => state,
        Err(error) => {
            let warning =
                format!("Bootstrapper sync skipped because local state is unreadable: {error}");
            log_warning(root, &warning);
            outcome.warnings.push(warning);
            return outcome;
        }
    };
    if let Some(instance) = launch_instance {
        match sync_bootstrapper_to_instance(root, &instance, &state) {
            Ok(_) => {}
            Err(error) => {
                let warning =
                    format!("Bootstrapper sync for the selected build was skipped: {error}");
                log_warning(root, &warning);
                outcome.warnings.push(warning);
            }
        }
    } else if sync_all {
        let (_, warnings) = sync_bootstrapper_to_all_installed(root, &state);
        for warning in warnings {
            log_warning(root, &warning);
            outcome.warnings.push(warning);
        }
    }
    outcome
}

fn summary(outcomes: &[&UpdateOutcome], started: &str) -> UpdateRunReceipt {
    let mut warnings = Vec::new();
    for outcome in outcomes {
        warnings.extend(outcome.warnings.iter().cloned());
    }
    warnings.sort();
    warnings.dedup();
    UpdateRunReceipt {
        checked_at: started.to_owned(),
        bootstrapper: outcomes
            .iter()
            .find(|item| item.component == "bootstrapper")
            .map(|item| (*item).clone()),
        server: outcomes
            .iter()
            .find(|item| item.component == "spaceNinjaServer")
            .map(|item| (*item).clone()),
        warnings,
    }
}

/// Called inside the launch path while the session slot and `MAINTENANCE_LOCK`
/// are held. Network or update failures only add warnings; existing local
/// files remain usable. The caller owns the maintenance gate so no job or
/// mutation can interleave with the launch that consumes these updates.
pub async fn apply_prelaunch_updates(
    root: &Path,
    instance: &Path,
    preferences: &LauncherPreferences,
) -> UpdateRunReceipt {
    let started = Utc::now().to_rfc3339();
    let update_server = preferences.auto_update_server && preferences.auto_start_server;
    if !update_server && !preferences.auto_update_bootstrapper {
        return UpdateRunReceipt {
            checked_at: started,
            bootstrapper: None,
            server: None,
            warnings: Vec::new(),
        };
    }
    let server = async {
        if update_server {
            Some(update_space_ninja_server(root).await)
        } else {
            None
        }
    };
    let bootstrapper = async {
        if preferences.auto_update_bootstrapper {
            Some(update_bootstrapper_and_sync(root, Some(instance.to_owned()), false).await)
        } else {
            None
        }
    };
    let (server, bootstrapper) = tokio::join!(server, bootstrapper);
    let mut refs = Vec::new();
    if let Some(outcome) = &server {
        refs.push(outcome);
    }
    if let Some(outcome) = &bootstrapper {
        refs.push(outcome);
    }
    summary(&refs, &started)
}

/// Manual Settings action. Runs both component checks regardless of automatic
/// launch toggles and synchronizes managed Bootstrapper files to all installed
/// direct builds. Refused while a job, session, or other maintenance is active.
#[tauri::command]
pub async fn check_for_openwf_updates(
    paths: State<'_, Arc<AppPaths>>,
    jobs: State<'_, Arc<JobManager>>,
    sessions: State<'_, Arc<SessionManager>>,
) -> Result<UpdateRunReceipt, SessionCommandError> {
    ensure_configured(paths.as_ref(), "checking for OpenWF updates")?;
    sessions.reap_exited_game().await;
    if jobs.has_active() {
        return Err(SessionCommandError::new(
            "updates_jobs_active",
            "Wait for the active job to finish before checking for OpenWF updates.",
            true,
        ));
    }
    if sessions.is_occupied().await {
        return Err(SessionCommandError::new(
            "updates_session_active",
            "Stop the OpenWF session before checking for OpenWF updates.",
            true,
        ));
    }
    let Ok(_guard) = MAINTENANCE_LOCK.try_lock() else {
        return Err(SessionCommandError::new(
            "updates_busy",
            "Another component update or repair is already running.",
            true,
        ));
    };
    let root = paths.root();
    let started = Utc::now().to_rfc3339();
    let (bootstrapper, server) = tokio::join!(
        update_bootstrapper_and_sync(&root, None, true),
        update_space_ninja_server(&root),
    );
    Ok(summary(&[&bootstrapper, &server], &started))
}
