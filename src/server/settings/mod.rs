//! LLM connection/profile settings, application configuration, Web Push, and MCP registry routes.

mod config;
mod connection;
mod mcp;
mod profiles;
mod push;
mod redact;
mod validate;

pub(super) fn routes() -> axum::Router<crate::AppState> {
    axum::Router::new()
        .route(
            "/api/settings/connection",
            axum::routing::get(connection::get_connection_handler)
                .put(connection::put_connection_handler),
        )
        .route(
            "/api/settings/connection/test",
            axum::routing::post(connection::test_connection_handler),
        )
        .route(
            "/api/settings/profiles",
            axum::routing::get(profiles::list_profiles_handler)
                .post(profiles::save_profile_handler),
        )
        .route(
            "/api/settings/profiles/:pid/activate",
            axum::routing::post(profiles::activate_profile_handler),
        )
        .route(
            "/api/settings/profiles/:pid",
            axum::routing::delete(profiles::delete_profile_handler),
        )
        .route(
            "/api/config",
            axum::routing::get(config::get_config_handler),
        )
        .route(
            "/api/llama-slots/status",
            axum::routing::get(config::llama_slots_status_handler),
        )
        .route(
            "/api/llama-slots/bake",
            axum::routing::post(config::llama_slots_bake_handler),
        )
        .route(
            "/api/llama-slots/ensure",
            axum::routing::post(config::llama_slots_ensure_handler),
        )
        .route(
            "/api/settings",
            axum::routing::get(config::get_settings_handler).patch(config::patch_settings_handler),
        )
        .route(
            "/api/settings/auto-resume",
            axum::routing::get(push::get_auto_resume_handler)
                .patch(push::patch_auto_resume_handler),
        )
        .route(
            "/api/push/vapid-public-key",
            axum::routing::get(push::push_vapid_key_handler),
        )
        .route(
            "/api/push/subscribe",
            axum::routing::post(push::push_subscribe_handler),
        )
        .route(
            "/api/push/unsubscribe",
            axum::routing::post(push::push_unsubscribe_handler),
        )
        .route(
            "/api/push/test",
            axum::routing::post(push::push_test_handler),
        )
        .route(
            "/api/mcp/servers",
            axum::routing::get(mcp::list_mcp_handler).post(mcp::add_mcp_handler),
        )
        .route(
            "/api/mcp/servers/:sid",
            axum::routing::patch(mcp::patch_mcp_handler).delete(mcp::delete_mcp_handler),
        )
        .route(
            "/api/mcp/import-json",
            axum::routing::post(mcp::import_mcp_handler),
        )
        .route(
            "/api/mcp/scan-dirs",
            axum::routing::put(mcp::set_mcp_scan_dirs_handler),
        )
        .route("/api/mcp/scan", axum::routing::post(mcp::scan_mcp_handler))
}

pub use redact::validate_mutable_settings_keys_for_test;

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::redact::{
        redact_connection_secrets, redact_profile, validate_mutable_settings_keys,
    };

    #[test]
    fn mutable_settings_allowlist_blocks_internal_keys() {
        let mut ok_map = serde_json::Map::new();
        ok_map.insert("idle_unload_minutes".into(), json!(15));
        assert!(validate_mutable_settings_keys(&ok_map).is_ok());

        let mut bad_map = serde_json::Map::new();
        bad_map.insert("auth_password_hash".into(), json!("evil"));
        assert!(validate_mutable_settings_keys(&bad_map).is_err());

        let mut bad_tx = serde_json::Map::new();
        bad_tx.insert("live_transcript:c1".into(), json!([]));
        assert!(validate_mutable_settings_keys(&bad_tx).is_err());
    }

    #[test]
    fn redacts_top_level_and_nested_profile_keys() {
        let redacted = redact_profile(json!({
            "id": "p1",
            "name": "Secret Profile",
            "api_key": "sk-top-secret",
            "connection": {"type": "openai", "api_key": "sk-nested-secret"}
        }));
        assert_eq!(redacted["api_key"], "••••");
        assert_eq!(redacted["connection"]["api_key"], "••••");
        assert_eq!(redacted["has_api_key"], true);
        assert_eq!(redacted["connection"]["has_api_key"], true);

        let mut empty_conn = json!({"type": "ollama"});
        redact_connection_secrets(&mut empty_conn);
        assert_eq!(empty_conn["has_api_key"], false);
        assert!(empty_conn.get("api_key").is_none());
    }
}
