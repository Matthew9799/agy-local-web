const MAX_WOL_BROADCASTS: usize = 16;
use super::urls::{probe_clear, strata_base_url};
use std::net::{SocketAddr, UdpSocket};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::Duration;
use anyhow::Result;
use regex::Regex;
use serde_json::{json, Value};
use crate::cache::{cache_delete, cache_get, cache_set};
fn validate_wol_mac(mac: &str) -> Result<([u8; 6], String)> {
    if !mac.bytes().all(|b| {
        b.is_ascii_hexdigit() || matches!(b, b':' | b'.' | b'-') || b.is_ascii_whitespace()
    }) {
        anyhow::bail!("Invalid characters in MAC address: {:?}", mac);
    }
    let clean: String = mac.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    if clean.len() != 12 {
        anyhow::bail!("Invalid MAC address: {:?}", mac);
    }
    let bytes_vec = hex::decode(&clean)?;
    let mut mac_bytes = [0u8; 6];
    mac_bytes.copy_from_slice(&bytes_vec);
    let canonical_mac = format!(
        "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        mac_bytes[0], mac_bytes[1], mac_bytes[2], mac_bytes[3], mac_bytes[4], mac_bytes[5]
    );
    Ok((mac_bytes, canonical_mac))
}

fn send_wol_udp_only(mac_bytes: &[u8; 6], broadcasts: &[String]) -> (Vec<String>, Vec<String>) {
    let mut pkt = vec![0xffu8; 6];
    for _ in 0..16 {
        pkt.extend_from_slice(mac_bytes);
    }
    let mut sent_to = Vec::new();
    let mut errors = Vec::new();
    match UdpSocket::bind("0.0.0.0:0") {
        Ok(sock) => {
            if let Err(e) = sock.set_broadcast(true) {
                errors.push(format!("set_broadcast: {e}"));
            }
            if broadcasts.len() > MAX_WOL_BROADCASTS {
                errors.push(format!(
                    "broadcast list capped at {MAX_WOL_BROADCASTS} entries"
                ));
            }
            for target in broadcasts.iter().take(MAX_WOL_BROADCASTS) {
                let t = target.trim();
                if t.is_empty() {
                    continue;
                }
                let sa: SocketAddr = match t.parse::<SocketAddr>() {
                    Ok(s) => s,
                    Err(_) => match t.parse::<std::net::IpAddr>() {
                        Ok(ip) => SocketAddr::new(ip, 9),
                        Err(e) => {
                            errors.push(format!("{target}: invalid target ({e})"));
                            continue;
                        }
                    },
                };
                let allowed_ip = match sa.ip() {
                    std::net::IpAddr::V4(v4) => v4.is_private() || v4.is_broadcast(),
                    std::net::IpAddr::V6(_) => false,
                };
                if !allowed_ip || (sa.port() != 7 && sa.port() != 9) {
                    errors.push(format!(
                        "{target}: target must be IPv4 private or broadcast on port 7 or 9"
                    ));
                    continue;
                }
                match sock.send_to(&pkt, sa) {
                    Ok(_) => sent_to.push(sa.to_string()),
                    Err(e) => errors.push(format!("{target}: {e}")),
                }
            }
        }
        Err(e) => errors.push(format!("udp_bind: {e}")),
    }
    (sent_to, errors)
}

pub fn send_wol_sync(mac: &str, broadcasts: &[String]) -> Result<Value> {
    let (mac_bytes, canonical_mac) = validate_wol_mac(mac)?;
    let (mut sent_to, mut errors) = send_wol_udp_only(&mac_bytes, broadcasts);
    if sent_to.is_empty() {
        match Command::new("wakeonlan")
            .arg(&canonical_mac)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(mut child) => {
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                loop {
                    match child.try_wait() {
                        Ok(Some(st)) if st.success() => {
                            sent_to.push("wakeonlan-cli".to_string());
                            break;
                        }
                        Ok(Some(st)) => {
                            errors.push(format!("wakeonlan exited with {st}"));
                            break;
                        }
                        Ok(None) => {
                            if std::time::Instant::now() >= deadline {
                                let _ = child.kill();
                                let _ = child.wait();
                                errors.push("wakeonlan timed out after 10s".to_string());
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(50));
                        }
                        Err(e) => {
                            let _ = child.kill();
                            let _ = child.wait();
                            errors.push(format!("wakeonlan: {e}"));
                            break;
                        }
                    }
                }
            }
            Err(e) => errors.push(format!("wakeonlan: {e}")),
        }
    }
    Ok(json!({
        "ok": !sent_to.is_empty(),
        "mac": canonical_mac,
        "sent_to": sent_to,
        "errors": errors,
    }))
}

pub async fn send_wol(cfg: &Value) -> Result<Value> {
    probe_clear();
    let mac = cfg["desktop"]["mac"].as_str().unwrap_or("").to_string();
    let broadcasts: Vec<String> = cfg["desktop"]["wol_broadcasts"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .take(MAX_WOL_BROADCASTS)
                .collect()
        })
        .filter(|v: &Vec<String>| !v.is_empty())
        .unwrap_or_else(|| vec!["255.255.255.255".to_string()]);
    let (mac_bytes, canonical_mac) = validate_wol_mac(&mac)?;
    let (mut sent_to, mut errors) =
        tokio::task::spawn_blocking(move || send_wol_udp_only(&mac_bytes, &broadcasts)).await?;
    if sent_to.is_empty() {
        let mut cmd = tokio::process::Command::new("wakeonlan");
        cmd.arg(&canonical_mac)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        match tokio::time::timeout(Duration::from_secs(10), cmd.status()).await {
            Ok(Ok(st)) if st.success() => sent_to.push("wakeonlan-cli".to_string()),
            Ok(Ok(st)) => errors.push(format!("wakeonlan exited with {st}")),
            Ok(Err(e)) => errors.push(format!("wakeonlan: {e}")),
            Err(_) => errors.push("wakeonlan timed out after 10s".to_string()),
        }
    }
    Ok(json!({
        "ok": !sent_to.is_empty(),
        "mac": canonical_mac,
        "sent_to": sent_to,
        "errors": errors,
    }))
}

pub(crate) fn empty_reasoning_caps() -> Value {
    json!({"reasoning_levels": [], "default_reasoning_level": "", "native_reasoning_effort": false})
}

