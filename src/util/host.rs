//! Host/authority parsing shared by auth (webauthn) and push.
//! Extracted 1:1 from `auth/webauthn.rs` and `push.rs` (v5.23.0).

/// Extract bare hostname from a `Host` or origin authority string (handling IPv4,
/// domain names, and `[IPv6]:port` literals without mistaking portless domains for localhost).
/// Empty input returns `"localhost"` (webauthn default); `push` callers check
/// emptiness via `is_loopback_host` before use.
pub fn extract_host_only(authority: &str) -> String {
    let trimmed = authority.trim();
    if trimmed.is_empty() {
        return "localhost".to_string();
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        if let Some((ip6, _)) = rest.split_once(']') {
            return ip6.trim().to_ascii_lowercase();
        }
    }
    if let Some((h, port)) = trimmed.rsplit_once(':') {
        if !h.contains(':') && port.chars().all(|c| c.is_ascii_digit()) {
            return h.trim().to_ascii_lowercase();
        }
    }
    trimmed.to_ascii_lowercase()
}

/// True when `host` (after host-only extraction) is empty or a loopback /
/// local address. Used by `push` to decide whether a VAPID subject host is usable.
pub fn is_loopback_host(host: &str) -> bool {
    let clean = extract_host_only(host);
    clean.is_empty()
        || clean == "localhost"
        || clean.ends_with(".localhost")
        || clean == "127.0.0.1"
        || clean == "::1"
        || clean == "0.0.0.0"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_host_only_handles_portless_domains_and_ipv6() {
        assert_eq!(extract_host_only("agy.example.com"), "agy.example.com");
        assert_eq!(extract_host_only("127.0.0.1:8090"), "127.0.0.1");
        assert_eq!(extract_host_only("[::1]:8090"), "::1");
        assert_eq!(extract_host_only(""), "localhost");
        assert!(!is_loopback_host("agy.example.com"));
        assert!(is_loopback_host("127.0.0.1:8090"));
        assert!(is_loopback_host("[::1]:8090"));
        assert!(is_loopback_host("localhost"));
    }
}
