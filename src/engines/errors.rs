//! Auth-error message mapping. Split 1:1 from `engines.rs` (v5.23.0).

pub fn auth_error_message(code: u16, had_key: bool, engine: &str) -> String {
    if had_key {
        format!("{engine} rejected the API key (HTTP {code}); check the saved key in Settings")
    } else {
        format!("{engine} requires an API key (HTTP {code}); set one in Settings")
    }
}
