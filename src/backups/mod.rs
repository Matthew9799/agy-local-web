//! v5.1.4: backup-before-write machinery for agent file-modifying tools.
//! Split 1:1 into `paths`, `record`, and `sweep` (v5.22.0).

pub mod paths;
pub mod record;
pub mod sweep;

pub use paths::{backups_root, path_component, turn_set_dir};
pub use record::record_backup;
pub use sweep::{
    backup_status, collect_stale_sets, prune_stale_sets, purge_conversation, purge_set,
    sweep_backups, StaleSet,
};
