//! Desktop composition root for OpenWF-Launcher.
//!
//! Tauri-specific commands and HTTP adapters live here. Domain behavior stays
//! in the `openwf-core` crate so it can be tested without a window.

pub mod app_updater;
mod archive_safety;
pub mod base_cache;
pub mod bootstrapper_updates;
pub mod cache_storage;
mod cancel;
pub mod catalog_identity;
mod catalog_service;
mod config_service;
mod diagnostics;
pub mod disk_space;
pub mod download;
mod existing_game_import;
mod external_links;
mod file_ops;
pub mod firewall;
pub mod generic_install;
pub mod hidden_console;
mod http_limits;
pub mod install_readiness;
pub mod install_service;
pub mod installed_manifest;
pub mod jobs;
pub mod launch_service;
mod launcher_location;
mod launcher_log;
pub mod layout;
pub mod legacy_fixes;
pub mod live_guard;
pub mod log_rotation;
pub mod mango_service;
mod mega_download;
pub mod mod_manager;
mod native_lifecycle;
pub mod optional_services;
mod orphan_cleanup;
mod paths;
mod pe_imports;
pub mod player_data;
pub mod preferences;
pub mod prepare_service;
mod process_job;
mod quick_repair;
pub mod runtime_bootstrap;
pub mod runtime_manifest;
mod runtime_provision;
pub mod server_data;
pub mod server_ports;
pub mod server_updates;
pub mod session_service;
pub mod steam_cdn;
pub mod steam_unpack;
pub mod toolchain;
pub mod update_models;
mod update_service;
pub mod user_install_import;
pub mod vc_redist;
pub mod wimlib_tool;

use std::sync::Arc;

use app_updater::LauncherUpdater;
use catalog_service::CatalogService;
use jobs::JobManager;
use session_service::{AppPaths, SessionManager};

/// Windows creation flag for background tools that must not allocate or
/// inherit a visible console window.
pub(crate) const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() -> i32 {
    let resolution = paths::resolve_startup_root();
    let app_paths = Arc::new(AppPaths::new(resolution.root, resolution.needs_setup));
    launcher_log::install_for_paths(Arc::clone(&app_paths));
    launcher_log::install_panic_hook();
    let _instance_guard =
        match native_lifecycle::acquire_for_launcher(&app_paths.root(), resolution.needs_setup) {
            Ok(guard) => guard,
            Err(native_lifecycle::SingleInstanceError::AlreadyRunning) => {
                native_lifecycle::show_message_box(
                    native_lifecycle::APP_TITLE,
                    "OpenWF-Launcher is already running for this folder.",
                );
                return 0;
            }
            Err(native_lifecycle::SingleInstanceError::Failed(detail)) => {
                native_lifecycle::show_startup_failure(&detail);
                return 1;
            }
        };
    launcher_log::record_startup(resolution.source);
    let is_update_handshake =
        std::env::args_os().any(|argument| argument == app_updater::UPDATE_HANDSHAKE_ARG);
    if !resolution.needs_setup && !is_update_handshake {
        app_updater::prune_stale_update_helpers(&app_paths.root());
    }
    let catalog = match CatalogService::new(Arc::clone(&app_paths)) {
        Ok(catalog) => Arc::new(catalog),
        Err(error) => {
            native_lifecycle::show_startup_failure(&format!(
                "Catalog initialization failed: {error}"
            ));
            return 1;
        }
    };
    let jobs = Arc::new(JobManager::new());
    let sessions = Arc::new(SessionManager::new());
    let sweep_paths = Arc::clone(&app_paths);
    let sweep_jobs = Arc::clone(&jobs);
    let sweep_sessions = Arc::clone(&sessions);

    let result = tauri::Builder::default()
        .manage(catalog)
        .manage(app_paths)
        .manage(sessions)
        .manage(jobs)
        .manage(Arc::new(LauncherUpdater::new()))
        .manage(Arc::new(mod_manager::ModManager::new()))
        // A replacement launcher acknowledges normal startup only after Tauri
        // has completed its setup callback. A crash during Tauri or WebView2
        // initialization therefore still lets the helper roll back.
        .setup(move |_app| {
            if let Err(error) = app_updater::acknowledge_update_handshake_if_requested() {
                native_lifecycle::show_startup_failure(&format!(
                    "Launcher update handshake failed: {error}"
                ));
                std::process::exit(1);
            }
            tauri::async_runtime::spawn(async move {
                let report = orphan_cleanup::sweep_startup_orphans_if_idle(
                    &sweep_paths,
                    &sweep_jobs,
                    &sweep_sessions,
                )
                .await;
                if report.removed > 0 || report.skipped_unsafe > 0 {
                    eprintln!(
                        "OpenWF startup scratch cleanup: removed {} item(s), skipped {} unsafe path(s).",
                        report.removed, report.skipped_unsafe
                    );
                }
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            catalog_service::load_catalog,
            catalog_service::refresh_catalog,
            live_guard::check_live_warframe,
            session_service::list_installed,
            session_service::verify_installed_files,
            session_service::open_instance_folder,
            session_service::launch_instance,
            session_service::start_server_only,
            vc_redist::check_vc_redist_status,
            vc_redist::install_vc_redist,
            vc_redist::check_windows_prerequisites,
            vc_redist::install_windows_prerequisites,
            session_service::session_status,
            session_service::stop_session,
            session_service::stop_game_keep_server,
            session_service::open_local_webui,
            external_links::open_external_link,
            session_service::remove_installed,
            session_service::backup_player_data,
            session_service::restore_player_data,
            session_service::start_fresh_player_data,
            session_service::trash_player_data,
            player_data::get_player_data_compatibility,
            player_data::get_player_data_status,
            player_data::pick_existing_database_folder,
            player_data::inspect_existing_database_folder,
            player_data::import_player_data_database,
            session_service::list_install_plans,
            prepare_service::list_acquisition_recipes,
            install_readiness::get_install_readiness,
            prepare_service::start_prepare,
            session_service::start_install,
            jobs::get_job,
            jobs::get_active_job,
            jobs::cancel_job,
            jobs::pause_job,
            preferences::get_preferences,
            preferences::set_auto_start_server,
            preferences::set_keep_server_console,
            preferences::set_auto_update_preferences,
            preferences::set_launcher_update_preferences,
            preferences::set_display_preferences,
            preferences::set_cache_preferences,
            app_updater::check_launcher_update,
            app_updater::get_last_launcher_rollback_notice,
            app_updater::start_launcher_update_download,
            app_updater::apply_staged_launcher_update,
            update_service::check_for_openwf_updates,
            quick_repair::quick_repair_instance,
            diagnostics::get_support_report,
            diagnostics::export_support_report,
            firewall::check_node_firewall_status,
            firewall::allow_node_in_firewall,
            launcher_log::log_frontend_error,
            user_install_import::open_magnet_link,
            user_install_import::pick_user_install_folder,
            user_install_import::start_user_install_import,
            user_install_import::install_optional_build_patch,
            existing_game_import::inspect_existing_game_folder,
            existing_game_import::start_existing_game_import,
            server_data::get_server_data_status,
            config_service::get_server_settings,
            config_service::save_server_settings,
            config_service::check_server_ports,
            config_service::switch_to_free_server_ports,
            config_service::get_client_settings,
            config_service::save_client_settings,
            config_service::open_instance_mod_folder,
            config_service::open_server_config_file,
            config_service::open_client_config_file,
            legacy_fixes::pick_tools_bundle_archive,
            legacy_fixes::pick_tools_bundle_folder,
            optional_services::get_optional_services_status,
            optional_services::get_stripped_assets_status,
            optional_services::start_optional_service_install,
            optional_services::start_stripped_assets_install,
            cache_storage::get_cache_storage_status,
            cache_storage::clear_download_cache,
            runtime_bootstrap::get_runtime_setup_status,
            runtime_bootstrap::start_runtime_setup,
            launcher_location::get_launcher_location,
            launcher_location::complete_initial_setup,
            launcher_location::pick_launcher_folder,
            launcher_location::set_launcher_location,
            launcher_location::restart_as_administrator,
            mod_manager::list_mod_library,
            mod_manager::pick_mod_file,
            mod_manager::pick_mod_files,
            mod_manager::import_mod,
            mod_manager::trash_library_mod,
            mod_manager::get_instance_mods,
            mod_manager::set_instance_mods,
            mod_manager::set_built_in_script_auto_start,
            mod_manager::adopt_instance_mod
        ])
        .run(tauri::generate_context!());
    match result {
        Ok(()) => 0,
        Err(error) => {
            native_lifecycle::show_startup_failure(&error.to_string());
            1
        }
    }
}
