//! Configuration defaults, path helpers, and layer merging. Split 1:1 into
//! `defaults`, `paths`, and `layers` (v5.23.0).

pub mod defaults;
pub mod layers;
pub mod paths;

pub use defaults::{default_config, provider_presets};
pub use layers::{invalidate_config_cache, load_config, load_config_cached};
pub(crate) use paths::which_exists;
pub use paths::{
    get_default_workspace, get_default_workspaces, get_disk_paths, get_host_user, get_log_dir,
    get_scripts_dir, get_share_max_bytes, get_shared_files_dir, get_shared_max_age_secs,
    get_upload_dir, host_exec_available, in_docker, rewrite_loopback_for_docker,
};
