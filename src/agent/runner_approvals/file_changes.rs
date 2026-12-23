//! File-change bookkeeping: record_changed_paths_into_turn, refresh_turn_file_changes, merge_subagent_file_changes. Split 1:1 from `runner_approvals.rs` (v5.22.0).

use std::collections::HashMap;

use std::path::Path;

use std::sync::{Arc, Mutex};

use crate::tools::{build_file_diff_entry, read_text_snapshot, DIFF_SNAPSHOT_MAX_BYTES};

use crate::util::lock_unpoison;

use super::super::live_turn::LiveTurn;
use super::super::AgentManager;

impl AgentManager {
    pub(in crate::agent) async fn record_changed_paths_into_turn(
        &self,
        turn: &Arc<Mutex<LiveTurn>>,
        workspace: &str,
        entries: Vec<(String, Option<String>)>,
    ) {
        if entries.is_empty() {
            return;
        }
        {
            let mut g = lock_unpoison(turn);
            for (path_str, before_opt) in entries {
                if !g.file_snapshots.contains_key(&path_str) {
                    g.file_snapshots.insert(path_str.clone(), before_opt);
                    g.edited_file_order.push(path_str);
                }
            }
        }
        self.refresh_turn_file_changes(turn, workspace).await;
    }

    /// Recompute the live turn's file-change diff set from recorded snapshots.
    pub(in crate::agent) async fn refresh_turn_file_changes(
        &self,
        turn: &Arc<Mutex<LiveTurn>>,
        workspace: &str,
    ) {
        let (snapshots, order) = {
            let g = lock_unpoison(turn);
            if g.file_snapshots.is_empty() {
                (Vec::new(), Vec::new())
            } else {
                let mut items: Vec<(String, Option<String>)> = g
                    .file_snapshots
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                items.sort_by_key(|(p, _)| {
                    g.edited_file_order
                        .iter()
                        .position(|o| o == p)
                        .unwrap_or(usize::MAX)
                });
                (items, g.edited_file_order.clone())
            }
        };
        if snapshots.is_empty() {
            let mut g = lock_unpoison(turn);
            g.file_changes.clear();
            return;
        }
        let ws_diff = workspace.to_string();
        let computed = tokio::task::spawn_blocking(move || {
            let mut entries = Vec::new();
            for (p_str, before) in snapshots {
                let p = Path::new(&p_str);
                let after = read_text_snapshot(p, DIFF_SNAPSHOT_MAX_BYTES);
                if before.is_some() && after.is_none() && p.is_file() {
                    // Existing file larger than DIFF_SNAPSHOT_MAX_BYTES: skip rather than misreporting as deleted.
                    continue;
                }
                if let Some(d) =
                    build_file_diff_entry(p, &ws_diff, before.as_deref(), after.as_deref())
                {
                    entries.push(d);
                }
            }
            entries.sort_by_key(|f| {
                let fp = f["path"].as_str().unwrap_or("");
                order.iter().position(|p| p == fp).unwrap_or(usize::MAX)
            });
            entries
        })
        .await
        .unwrap_or_default();

        let mut g = lock_unpoison(turn);
        g.file_changes = computed;
    }

    /// Merge a finished subagent's file snapshots into the parent turn's
    /// diff set (ordered by the child's edit order).
    pub(in crate::agent) async fn merge_subagent_file_changes(
        &self,
        parent_cid: &str,
        child_snapshots: HashMap<String, Option<String>>,
        child_order: Vec<String>,
    ) {
        if parent_cid.is_empty() || child_snapshots.is_empty() {
            return;
        }
        let Some(parent_turn) = lock_unpoison(&self.turns).get(parent_cid).cloned() else {
            return;
        };
        let parent_ws = self
            .db
            .get_conversation(parent_cid)
            .and_then(|c| c["workspace"].as_str().map(str::to_string))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(crate::config::get_default_workspace);
        let mut ordered = Vec::with_capacity(child_snapshots.len());
        let mut remaining = child_snapshots;
        for p in child_order {
            if let Some(snap) = remaining.remove(&p) {
                ordered.push((p, snap));
            }
        }
        for (p, snap) in remaining {
            ordered.push((p, snap));
        }
        self.record_changed_paths_into_turn(&parent_turn, &parent_ws, ordered)
            .await;
    }
}
