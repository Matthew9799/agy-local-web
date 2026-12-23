//! Bounded line reading from async buffered readers.
//! Extracted from `mcp/client/stdio.rs` and `server/workspace/logs.rs` (v5.23.0).
//! The two callers differ only in overflow behaviour: MCP bails on overflow;
//! log streaming truncates. Both share the `fill_buf` loop.

use anyhow::Result;
use tokio::io::AsyncBufReadExt;

/// Read one line (up to `max_bytes` including the newline) from `reader`,
/// bailing with an error when the line exceeds `max_bytes`. Returns `Ok(None)`
/// only at EOF with no pending bytes; a trailing partial line at EOF is
/// returned as `Some`.
pub async fn read_bounded_line<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
    err_label: &str,
) -> Result<Option<String>> {
    let mut buf = Vec::new();
    let mut total = 0usize;
    loop {
        let avail = reader.fill_buf().await?;
        if avail.is_empty() {
            return if buf.is_empty() {
                Ok(None)
            } else {
                Ok(Some(String::from_utf8_lossy(&buf).into_owned()))
            };
        }
        if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            total = total.saturating_add(take);
            if total > max_bytes {
                reader.consume(take);
                anyhow::bail!("{err_label} line exceeded {} bytes", max_bytes);
            }
            buf.extend_from_slice(&avail[..pos]);
            reader.consume(take);
            if buf.last() == Some(&b'\r') {
                buf.pop();
            }
            return Ok(Some(String::from_utf8_lossy(&buf).into_owned()));
        }
        let len = avail.len();
        total = total.saturating_add(len);
        if total > max_bytes {
            reader.consume(len);
            anyhow::bail!("{err_label} line exceeded {} bytes", max_bytes);
        }
        buf.extend_from_slice(avail);
        reader.consume(len);
    }
}

/// Read one line, truncating at `max_bytes` (keeping the first bytes) instead
/// of erroring. Returns `None` only at EOF with no pending bytes.
pub async fn read_bounded_line_truncating<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> Option<String> {
    let mut out = Vec::new();
    let mut truncated = false;
    loop {
        let buf = reader.fill_buf().await.ok()?;
        if buf.is_empty() {
            if out.is_empty() {
                return None;
            }
            break;
        }
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            if !truncated {
                let take = pos.min(max_bytes.saturating_sub(out.len()));
                out.extend_from_slice(&buf[..take]);
            }
            reader.consume(pos + 1);
            break;
        }
        let avail = buf.len();
        if !truncated {
            let rem = max_bytes.saturating_sub(out.len());
            if rem == 0 {
                truncated = true;
            } else {
                let take = avail.min(rem);
                out.extend_from_slice(&buf[..take]);
                if take < avail {
                    truncated = true;
                }
            }
        }
        reader.consume(avail);
    }
    if out.last() == Some(&b'\r') {
        out.pop();
    }
    Some(String::from_utf8_lossy(&out).into_owned())
}
