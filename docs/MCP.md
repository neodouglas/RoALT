# MCP server (AI assistants)

RoALT can run a local [Model Context Protocol](https://modelcontextprotocol.io) server so an AI app
on the same PC, such as Claude Desktop or Claude Code, can see and control it: launch, close and
restart clients, read logs, change settings, Roblox client options and favourites.

Turn it on in **Settings › Remote › AI assistants (MCP)**. It is off by default.

## Security

- Listens on `127.0.0.1` only (default port 47811), never on the network.
- Every request needs `Authorization: Bearer <token>`. The token is 256 random bits, kept in RoALT's
  encrypted database, compared in constant time and shown only in Settings. **New token** replaces it.
- Requests with an `Origin` that isn't this PC are refused and there is no CORS, so web pages can't
  reach it (DNS rebinding included).
- Only the allowlisted tools below exist (`src-tauri/src/mcp/tools.rs`). Never exposed: cookies
  (reveal, copy, export, import, add by cookie), the vault's password, unlock, mode and recovery
  codes, backups, removing accounts, the data folder, Remote Dashboard pairing, and the
  `remote`, `mcp`, auto-lock, clipboard and purchase-lock settings. Account notes are left out of
  the lists. Logs go through the diagnostics redaction (`diagnostics::redact`).
- Locked vault (master-password mode): launches and favourites fail until the user unlocks RoALT.
- Backups don't carry the MCP settings or token.

## Connecting

**Claude Desktop** (stdio): click *Copy Claude Desktop config* and merge it into
`claude_desktop_config.json` (Settings › Developer › Edit Config), then restart Claude Desktop.
`RoALT.exe --mcp-stdio` is a small bridge: it opens no window and forwards each JSON-RPC line to
the running RoALT.

```json
{
  "mcpServers": {
    "roalt": {
      "command": "C:\\Users\\you\\AppData\\Local\\Programs\\RoALT\\RoALT.exe",
      "args": ["--mcp-stdio"],
      "env": { "ROALT_MCP_PORT": "47811", "ROALT_MCP_TOKEN": "<token>" }
    }
  }
}
```

**Claude Code** (Streamable HTTP): click *Copy Claude Code command*, or run

```sh
claude mcp add --transport http roalt http://127.0.0.1:47811/mcp --header "Authorization: Bearer <token>"
```

Any other MCP client that speaks Streamable HTTP (JSON responses, no SSE stream) or stdio works the
same way.

## Tools

| Area | Tools |
| --- | --- |
| Status and data | `get_status`, `list_accounts`, `get_account_info`, `list_groups`, `list_favourites`, `list_instances`, `get_metrics`, `get_settings`, `list_crashes`, `get_server_history`, `get_playtime`, `list_mods`, `get_game_info`, `list_servers`, `parse_target` |
| Logs | `get_roalt_log`, `get_client_log` (by client or crash id), `get_diagnostics`, `clean_roblox_logs` |
| Launching | `launch`, `bulk_launch`, `bulk_cancel`, `launch_favourite` |
| Clients | `close_instance`, `close_all_instances`, `restart_instance`, `move_instance`, `stop_relaunch`, `retry_relaunches`, `clear_ended_instances`, `set_instance_limits`, `apply_limits_to_all`, `set_instance_anti_afk`, `trim_instance`, `show_instance`, `tiny_instance`, `tile_instances` |
| Danger (need `confirm: true`) | `kill_all`, `schedule_shutdown` (and `cancel_shutdown`) |
| Configuration | `update_settings` (FPS cap, low graphics, lighter rendering, render flags, custom FFlags, auto-rejoin, limits, anti-AFK, layout, ...), `set_multi_instance`, `update_account`, `check_accounts`, `set_mod` |
| Favourites and groups | `save_favourite`, `delete_favourite`, `reorder_favourites`, `save_group`, `delete_group` |

A launch target is a string (a roblox.com game, server, private-server or share link, a place id, or
`@username`) or a `LaunchTarget` object such as `{"kind":"place","placeId":123}`.
