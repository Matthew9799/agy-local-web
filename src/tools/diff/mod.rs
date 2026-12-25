//! File snapshots, shared edit text transformation, structured diff entries, and approval previews.
//! Split 1:1 into `entries` and `shell_state` (v5.22.0).

pub mod entries;
pub mod shell_state;

pub(crate) use entries::apply_edits_with_meta;
pub use entries::{
    build_file_diff_entry, compute_approval_diff, compute_approval_diff_with_policy,
    read_text_snapshot, DIFF_SNAPSHOT_MAX_BYTES,
};
pub use shell_state::{capture_pre_shell_state, collect_post_shell_changes, PreShellFileState};
