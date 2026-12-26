# Agent debugging notes (esp32-ws-driver-mirui)

## Use the mirui-debug MCP for device debugging

Debug the board through the `mirui-debug` MCP server (`tools/mcp-debug/server.py`,
registered in `.omp/mcp.json`): `debug_status`, `debug_logs`, `debug_cmd`,
`debug_memdump`, `debug_screenshot`, `debug_tap`, `debug_drag`,
`debug_logfile_search`, `debug_restart`. Do not fall back to COM3 serial
probing for token capture — opening the native-USB COM3 does not reset this
board, so the one-time boot token line is missed.

## Private connection config

- Hosts + token live in `tools/mcp-debug/mcp.local.json` (gitignored — never
  commit it, never print the token). Load it privately; env
  `MIRUI_DEBUG_HOSTS` / `MIRUI_DEBUG_TOKEN` override it when set.
- Current STA host: `192.168.1.4` (DHCP lease — may change across boots;
  rediscover by device MAC `98:a3:16:d8:0d:f8` in the host ARP table).
- `http://192.168.4.1` is only the SoftAP (`MIRUI-WIFI`) fallback and works
  solely when the host is joined to the device AP.
- After editing `mcp.local.json`, run `o2ctl mcp reconnect mirui-debug`
  so the mounted server reloads it.

## Captures

- `debug_memdump` captures internal SRAM to SD `MEMDUMP.BIN` and downloads
  into `tools/mcp-debug/.cache/` (private, never commit). Trigger once;
  on timeout inspect the run's log markers before any re-trigger.
- `debug_status` before/after every capture; keep workload unchanged
  (no taps/MP3/UI ops) and prefer MP3 idle for memdump.
