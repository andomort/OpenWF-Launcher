//! Pure configuration for a local OpenWF game session.
//!
//! No secrets are stored here. Manual login happens inside the game. Paths and
//! endpoints are validated before the application writes Bootstrapper config or
//! starts a managed service.

mod client_config;

pub use client_config::{
    AutoStartScriptsMerge, ClientConfigError, ClientConfigMerge, ClientQuickSettings,
    DEFAULT_HTTP_PORT, ExternalServerTarget, LocalEndpoints, merge_auto_start_scripts,
    merge_client_quick_settings, merge_external_client_config, merge_local_client_config,
    read_auto_start_scripts, read_client_quick_settings, read_external_server_target,
    set_auto_start_script_entry,
};
