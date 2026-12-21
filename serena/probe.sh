#!/bin/sh
# Serena warm/cold probe, run INSIDE the agy-serena container (or from the host
# against http://127.0.0.1:9121/mcp) to measure navigation latency and memory.
# Usage: docker exec agy-serena sh /probe.sh   (or: SERENA_URL=http://127.0.0.1:9121/mcp sh serena/probe.sh)
set -u
URL="${SERENA_URL:-http://127.0.0.1:9121/mcp}"
H1="Content-Type: application/json"
H2="Accept: application/json, text/event-stream"
HDRS=$(mktemp)
curl -sS -m 15 -D "$HDRS" -H "$H1" -H "$H2" \
  -d '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"agy-probe","version":"0"}}}' "$URL" >/dev/null
SID=$(grep -i '^mcp-session-id:' "$HDRS" | tr -d '\r' | awk '{print $2}')
echo "session=$SID"
curl -sS -m 10 -H "$H1" -H "$H2" -H "Mcp-Session-Id: $SID" \
  -d '{"jsonrpc":"2.0","method":"notifications/initialized"}' "$URL" >/dev/null

call() { curl -sS -m "$1" -H "$H1" -H "$H2" -H "Mcp-Session-Id: $SID" -d "$2" "$URL"; }
mem() { awk '{printf "%.0fMiB", $1/1048576}' /sys/fs/cgroup/memory.current 2>/dev/null; }
timed() { # $1=label $2=timeout $3=payload
  T0=$(date +%s%3N); call "$2" "$3" > /tmp/out.json; T1=$(date +%s%3N)
  echo "[$1] $((T1-T0))ms mem=$(mem) bytes=$(wc -c < /tmp/out.json)"
  head -c 400 /tmp/out.json; echo
}

echo "=== activate_project ==="
timed "activate" 120 "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"activate_project\",\"arguments\":{\"project\":\"/proj\",\"session\":\"$SID\"}}}"
echo "=== find_symbol cold/warm (execute_sync_fs_tool, src/tools/fs.rs) ==="
timed "find_symbol_cold" 240 '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"find_symbol","arguments":{"name_path_pattern":"execute_sync_fs_tool","relative_path":"src/tools/fs.rs","include_body":false}}}'
timed "find_symbol_warm" 60 '{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"find_symbol","arguments":{"name_path_pattern":"execute_sync_fs_tool","relative_path":"src/tools/fs.rs","include_body":false}}}'
echo "=== find_referencing_symbols ==="
timed "refs" 240 '{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"find_referencing_symbols","arguments":{"name_path":"execute_sync_fs_tool","relative_path":"src/tools/fs.rs"}}}'
echo "=== get_symbols_overview / get_diagnostics_for_file ==="
timed "overview" 120 '{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"get_symbols_overview","arguments":{"relative_path":"src/tools/fs.rs"}}}'
timed "diag_rust" 240 '{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"get_diagnostics_for_file","arguments":{"relative_path":"src/tools/fs.rs"}}}'
echo "=== Python: find_symbol drop_schema (tests/e2e/db_helpers.py) ==="
timed "py_find_symbol" 240 '{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"find_symbol","arguments":{"name_path_pattern":"drop_schema","relative_path":"tests/e2e/db_helpers.py","include_body":false}}}'
timed "py_diag" 240 '{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"get_diagnostics_for_file","arguments":{"relative_path":"tests/e2e/db_helpers.py"}}}'
echo "=== memory ==="
echo "cgroup_current=$(mem) peak=$(awk '{printf "%.0fMiB", $1/1048576}' /sys/fs/cgroup/memory.peak 2>/dev/null)"
