//! The MCP server's tools: a strict allowlist over `commands`, as the Remote Dashboard's
//! `remote::dispatch` is. Each goes through the same checks the UI's own calls get.
//!
//! Never here: cookies (reveal, copy, export, import, add by cookie), the vault's password, unlock,
//! mode and recovery codes, backups, removing accounts, the data folder, the Remote Dashboard's
//! pairing and settings, and this server's own settings.

use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tauri::{AppHandle, Manager};

use crate::App;
use crate::commands;
use crate::instances::window::Show;
use crate::model::{
    AccountPatch, BulkRequest, FavouriteInput, GroupInput, InstanceState, LaunchTarget, Limits, ParsedInput, SameServer, ServerOrder, SettingsPatch,
};

pub const INSTRUCTIONS: &str = "RoALT is a Windows multi-account launcher for Roblox. These tools control the RoALT app running on this PC.\n\
- Accounts, groups, favourites and clients (running Roblox instances) are named by the ids the list_* tools return.\n\
- A launch target is either a string (a roblox.com game, server, private-server or share link, a place id, or @username to follow a user) \
or an object such as {\"kind\":\"place\",\"placeId\":123}, {\"kind\":\"server\",\"placeId\":123,\"jobId\":\"...\"}, \
{\"kind\":\"privateLink\",\"placeId\":123,\"linkCode\":\"...\"}, {\"kind\":\"universe\",\"universeId\":1}, {\"kind\":\"followUser\",\"userId\":1}.\n\
- Roblox client settings (FPS cap, low graphics, lighter rendering, render flags, custom FFlags) are app settings: read them with get_settings and change them with update_settings; \
per-account values (fpsCap, fullQuality, customFlags, launchArgs, profile) with update_account.\n\
- When the vault is locked (master-password mode), launches and favourites fail with 'The vault is locked': ask the user to unlock RoALT; this server can't.\n\
- Closing clients, kill-all and scheduled shutdowns affect the user's running games: confirm with the user first.";

/// name, description, JSON schema of the arguments, read-only, destructive.
type Def = (&'static str, &'static str, &'static str, bool, bool);

const NONE: &str = r#"{"type":"object","properties":{}}"#;
const TARGET: &str = r#"{"description":"Where to go: a link/place id/@username string, or a LaunchTarget object (see the server instructions)."}"#;

const TOOLS: &[Def] = &[
    // ---- reading ----
    ("get_status", "Overview of RoALT: version, vault locked or not, account/client counts, multi-instance state, the bulk launch in progress, scheduled shutdown, Roblox client version.", NONE, true, false),
    ("list_accounts", "Stored Roblox accounts (id, user id, username, alias, groups, status, per-account overrides). Never includes cookies or notes.", NONE, true, false),
    ("get_account_info", "One account's Roblox profile: Robux, friends, presence, ban state... (asks Roblox; cached).", r#"{"type":"object","properties":{"accountId":{"type":"integer"},"refresh":{"type":"boolean","default":false}},"required":["accountId"]}"#, true, false),
    ("list_groups", "Account groups and the defaults each gives its accounts.", NONE, true, false),
    ("list_favourites", "Saved favourites (name, launch target, accounts, groups, same-server mode, FPS cap, hotkey). Needs the vault unlocked.", NONE, true, false),
    ("list_instances", "Roblox clients RoALT started or follows: id, account, state (starting/joining/inGame/disconnected/exited), place, job id, limits, anti-AFK, notes.", NONE, true, false),
    ("get_metrics", "CPU, memory, GPU and I/O of each running client, and of the whole PC.", NONE, true, false),
    ("get_settings", "All RoALT settings, including the Roblox client ones (fpsCap, lowGraphics, lighterRendering, renderFlags, customFlags, customFlagsScope), auto-rejoin/restart, limits, anti-AFK, window layout and Discord events.", NONE, true, false),
    ("get_roalt_log", "The end of RoALT's own log (logs/roalt.log), with secrets, ids and user folders masked.", r#"{"type":"object","properties":{"lines":{"type":"integer","minimum":1,"maximum":2000,"default":200}}}"#, true, false),
    ("get_client_log", "The end of one Roblox client's log, by client (instance) id or by crash id, with secrets, ids and user folders masked.", r#"{"type":"object","properties":{"instanceId":{"type":"string"},"crashId":{"type":"integer"},"lines":{"type":"integer","minimum":1,"maximum":2000,"default":200}}}"#, true, false),
    ("list_crashes", "Clients that crashed, were disconnected or hung (newest first): reason, kind, place, uptime, autopsy verdict.", r#"{"type":"object","properties":{"limit":{"type":"integer","minimum":1,"maximum":200,"default":40}}}"#, true, false),
    ("get_diagnostics", "RoALT's diagnostics report (versions, performance settings, ends of logs), already redacted.", NONE, true, false),
    ("parse_target", "What RoALT makes of a pasted link, id or @username.", r#"{"type":"object","properties":{"input":{"type":"string"}},"required":["input"]}"#, true, false),
    ("get_game_info", "A game's name, creator, players and more, by place id.", r#"{"type":"object","properties":{"placeId":{"type":"integer"}},"required":["placeId"]}"#, true, false),
    ("list_servers", "One page of a place's public servers. order: occupancyDesc, occupancyAsc, recommended or bestLatency (the last two need accountId).", r#"{"type":"object","properties":{"placeId":{"type":"integer"},"order":{"type":"string","enum":["occupancyDesc","occupancyAsc","recommended","bestLatency"],"default":"occupancyAsc"},"excludeFull":{"type":"boolean","default":true},"limit":{"type":"integer","enum":[10,25,50,100],"default":25},"cursor":{"type":"string"},"accountId":{"type":"integer"}},"required":["placeId"]}"#, true, false),
    ("get_server_history", "The servers one account was in lately.", r#"{"type":"object","properties":{"accountId":{"type":"integer"}},"required":["accountId"]}"#, true, false),
    ("get_playtime", "Play time per account and game.", NONE, true, false),
    ("list_mods", "Imported client mods and which are on.", NONE, true, false),
    // ---- launching and clients ----
    ("launch", "Launch one account into a target.", r#"{"type":"object","properties":{"accountId":{"type":"integer"},"target":TARGET,"fpsCap":{"type":"integer","minimum":5,"maximum":360}},"required":["accountId","target"]}"#, false, false),
    ("bulk_launch", "Launch several accounts one after another. sameServer: off, pickFirst, followFirst (all in one server) or ownPrivate, randomPublic, closest, mostFull, mostEmpty (each in a different server).", r#"{"type":"object","properties":{"accountIds":{"type":"array","items":{"type":"integer"},"minItems":1},"target":TARGET,"sameServer":{"type":"string","enum":["off","pickFirst","followFirst","ownPrivate","randomPublic","closest","mostFull","mostEmpty"],"default":"off"},"delayMs":{"type":"integer","minimum":2000,"maximum":60000},"fpsCap":{"type":"integer","minimum":5,"maximum":360}},"required":["accountIds","target"]}"#, false, false),
    ("bulk_cancel", "Stop the bulk launch in progress (clients already started stay).", r#"{"type":"object","properties":{"batchId":{"type":"string"}},"required":["batchId"]}"#, false, false),
    ("launch_favourite", "Launch a favourite with its own accounts and options, or with the accounts given.", r#"{"type":"object","properties":{"favouriteId":{"type":"integer"},"accountIds":{"type":"array","items":{"type":"integer"}},"fpsCap":{"type":"integer","minimum":5,"maximum":360}},"required":["favouriteId"]}"#, false, false),
    ("close_instance", "Close one client (force: terminate at once).", r#"{"type":"object","properties":{"instanceId":{"type":"string"},"force":{"type":"boolean","default":false}},"required":["instanceId"]}"#, false, true),
    ("close_all_instances", "Close every client RoALT runs.", NONE, false, true),
    ("restart_instance", "Restart (rejoin) a client into the same target; an ended one is launched again.", r#"{"type":"object","properties":{"instanceId":{"type":"string"}},"required":["instanceId"]}"#, false, true),
    ("move_instance", "Send a running client's account to another target (the client is replaced).", r#"{"type":"object","properties":{"instanceId":{"type":"string"},"target":TARGET,"fpsCap":{"type":"integer","minimum":5,"maximum":360}},"required":["instanceId","target"]}"#, false, true),
    ("stop_relaunch", "Stop RoALT from auto-rejoining/restarting one client.", r#"{"type":"object","properties":{"instanceId":{"type":"string"}},"required":["instanceId"]}"#, false, false),
    ("retry_relaunches", "Retry the auto-rejoins that are waiting.", NONE, false, false),
    ("clear_ended_instances", "Forget the clients that ended.", NONE, false, false),
    ("set_instance_limits", "Set one client's CPU cap (1-100 % of the PC), efficiency mode, trim interval and core affinity bitmask.", r#"{"type":"object","properties":{"instanceId":{"type":"string"},"limits":{"type":"object","properties":{"cpuCap":{"type":["integer","null"],"minimum":1,"maximum":100},"eco":{"type":"boolean"},"trimEveryMin":{"type":["integer","null"]},"affinity":{"type":["integer","null"]}}}},"required":["instanceId","limits"]}"#, false, false),
    ("apply_limits_to_all", "Set the same limits on every running client.", r#"{"type":"object","properties":{"limits":{"type":"object","properties":{"cpuCap":{"type":["integer","null"]},"eco":{"type":"boolean"},"trimEveryMin":{"type":["integer","null"]},"affinity":{"type":["integer","null"]}}}},"required":["limits"]}"#, false, false),
    ("set_instance_anti_afk", "Turn anti-AFK key presses on or off for one client.", r#"{"type":"object","properties":{"instanceId":{"type":"string"},"enabled":{"type":"boolean"}},"required":["instanceId","enabled"]}"#, false, false),
    ("trim_instance", "Trim one client's memory now.", r#"{"type":"object","properties":{"instanceId":{"type":"string"}},"required":["instanceId"]}"#, false, false),
    ("show_instance", "Focus, minimize or restore one client's window, or all of them (omit instanceId).", r#"{"type":"object","properties":{"instanceId":{"type":"string"},"action":{"type":"string","enum":["focus","minimize","restore"]}},"required":["action"]}"#, false, false),
    ("tiny_instance", "Make one client's window tiny, or back to normal size.", r#"{"type":"object","properties":{"instanceId":{"type":"string"},"on":{"type":"boolean"}},"required":["instanceId","on"]}"#, false, false),
    ("tile_instances", "Tile all client windows (micro: tiny tiles).", r#"{"type":"object","properties":{"micro":{"type":"boolean","default":false}}}"#, false, false),
    ("kill_all", "Panic kill: terminate every Roblox process at once. Needs confirm: true.", r#"{"type":"object","properties":{"confirm":{"type":"boolean"}},"required":["confirm"]}"#, false, true),
    ("schedule_shutdown", "Shut the PC down in inSecs seconds (closeClients: close Roblox first). Needs confirm: true.", r#"{"type":"object","properties":{"inSecs":{"type":"integer","minimum":60},"closeClients":{"type":"boolean","default":true},"confirm":{"type":"boolean"}},"required":["inSecs","confirm"]}"#, false, true),
    ("cancel_shutdown", "Cancel the scheduled PC shutdown.", NONE, false, false),
    // ---- configuration ----
    ("update_settings", "Change RoALT settings: pass only the fields to change, with the names and shapes get_settings shows (e.g. {\"fpsCap\":60,\"lowGraphics\":true,\"autoRejoin\":true,\"customFlags\":{\"FIntDebugTextureManagerSkipMips\":\"2\"}}). The vault, remote dashboard, MCP and purchase-lock settings can't be changed here.", r#"{"type":"object","properties":{"patch":{"type":"object"}},"required":["patch"]}"#, false, false),
    ("set_multi_instance", "Turn Roblox multi-instance on or off.", r#"{"type":"object","properties":{"enabled":{"type":"boolean"}},"required":["enabled"]}"#, false, false),
    ("update_account", "Change one account: alias, notes, color, favourite, groupIds, allowDisconnect, launchArgs, discordMuted, fpsCap (0: default), fullQuality, main, customFlags, clearClientLimits, profile. Pass only what changes.", r#"{"type":"object","properties":{"accountId":{"type":"integer"},"patch":{"type":"object"}},"required":["accountId","patch"]}"#, false, false),
    ("check_accounts", "Check the sign-in of some or all accounts with Roblox.", r#"{"type":"object","properties":{"accountIds":{"type":"array","items":{"type":"integer"}}}}"#, false, false),
    ("save_favourite", "Create a favourite (no id) or replace one (with id). options: {sameServer, fpsCap, groupIds, hotkey}; left out on an edit, they stay.", r#"{"type":"object","properties":{"id":{"type":"integer"},"name":{"type":"string"},"target":TARGET,"accountIds":{"type":"array","items":{"type":"integer"}},"inTray":{"type":"boolean","default":false},"options":{"type":"object","properties":{"sameServer":{"type":["string","null"]},"fpsCap":{"type":["integer","null"]},"groupIds":{"type":"array","items":{"type":"integer"}},"hotkey":{"type":"string"}}}},"required":["name","target"]}"#, false, false),
    ("delete_favourite", "Delete a favourite.", r#"{"type":"object","properties":{"favouriteId":{"type":"integer"}},"required":["favouriteId"]}"#, false, true),
    ("reorder_favourites", "Put the favourites in this order (all their ids).", r#"{"type":"object","properties":{"ids":{"type":"array","items":{"type":"integer"}}},"required":["ids"]}"#, false, false),
    ("save_group", "Create a group (no id) or rename/recolour one, optionally with its defaults.", r#"{"type":"object","properties":{"id":{"type":"integer"},"name":{"type":"string"},"color":{"type":"string"},"defaults":{"type":"object"}},"required":["name"]}"#, false, false),
    ("delete_group", "Delete a group (its accounts stay).", r#"{"type":"object","properties":{"groupId":{"type":"integer"}},"required":["groupId"]}"#, false, true),
    ("set_mod", "Turn an imported mod on or off.", r#"{"type":"object","properties":{"modId":{"type":"string"},"on":{"type":"boolean"}},"required":["modId","on"]}"#, false, false),
    ("clean_roblox_logs", "Delete Roblox client logs over a day old or 50 MB (never a running client's).", NONE, false, false),
];

/// Settings this server never changes: the vault's, the remote dashboard's, its own, and the
/// purchase lock.
const LOCKED_SETTINGS: [&str; 6] = ["remote", "mcp", "autoLockMinutes", "lockOnSessionLock", "clipboardClearSeconds", "lockPurchases"];

pub fn exists(name: &str) -> bool {
    TOOLS.iter().any(|t| t.0 == name)
}

pub fn list() -> Vec<Value> {
    TOOLS
        .iter()
        .map(|(name, description, schema, read_only, destructive)| {
            let schema: Value = serde_json::from_str(&schema.replace("TARGET", TARGET)).unwrap_or_else(|e| {
                log::error!("mcp: schema of {name}: {e}");
                json!({ "type": "object" })
            });
            json!({
                "name": name,
                "description": description,
                "inputSchema": schema,
                "annotations": { "readOnlyHint": read_only, "destructiveHint": destructive, "openWorldHint": false },
            })
        })
        .collect()
}

type Out = std::result::Result<Value, String>;

fn arg<T: DeserializeOwned>(args: &Value, key: &str) -> std::result::Result<T, String> {
    let v = args.get(key).cloned().unwrap_or(Value::Null);
    serde_json::from_value(v).map_err(|e| format!("Argument {key}: {e}"))
}

fn opt<T: DeserializeOwned>(args: &Value, key: &str) -> std::result::Result<Option<T>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(_) => arg(args, key).map(Some),
    }
}

fn to_json<T: serde::Serialize>(v: T) -> Out {
    serde_json::to_value(v).map_err(|e| e.to_string())
}

fn ok() -> Out {
    Ok(json!({ "ok": true }))
}

/// Runs `f` on the main thread, as the UI's sync commands are (global hotkeys are registered there).
async fn on_main<T: Send + 'static>(app: &AppHandle, f: impl FnOnce(&AppHandle) -> crate::error::Result<T> + Send + 'static) -> std::result::Result<T, String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let h = app.clone();
    app.run_on_main_thread(move || _ = tx.send(f(&h))).map_err(|e| e.to_string())?;
    Ok(rx.await.map_err(|e| e.to_string())??)
}

/// A target from a string (link, id, @name) or a `LaunchTarget` object.
async fn target(app: &AppHandle, args: &Value, key: &str) -> std::result::Result<LaunchTarget, String> {
    let v = args.get(key).ok_or_else(|| format!("Argument {key} is missing."))?;
    let text = match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => return serde_json::from_value(v.clone()).map_err(|e| format!("Argument {key}: {e}")),
    };
    match commands::target_parse(text) {
        ParsedInput::Target { target } => Ok(target),
        ParsedInput::Username { name } => {
            let user = commands::user_lookup(app.state::<App>(), name).await?;
            Ok(LaunchTarget::FollowUser { user_id: user.user_id })
        }
        ParsedInput::JobIdOnly { job_id } => {
            Err(format!("That is a server (job) id alone: pass {{\"kind\":\"server\",\"placeId\":<place>,\"jobId\":\"{job_id}\"}}."))
        }
        ParsedInput::Invalid { reason } | ParsedInput::Unsupported { reason } => Err(reason),
    }
}

fn show(action: &str) -> std::result::Result<Show, String> {
    match action {
        "focus" => Ok(Show::Focus),
        "minimize" => Ok(Show::Minimize),
        "restore" => Ok(Show::Restore),
        _ => Err("action must be focus, minimize or restore.".into()),
    }
}

/// The last `lines` lines of a log, each through `diagnostics::redact` (lines with secrets go).
async fn log_tail(path: std::path::PathBuf, lines: usize) -> Out {
    let all = tauri::async_runtime::spawn_blocking(move || commands::tail(&path, lines)).await.map_err(|e| e.to_string())??;
    let kept: Vec<String> = all.iter().filter_map(|l| crate::diagnostics::redact(l)).collect();
    Ok(json!({ "lines": kept, "hidden": all.len() - kept.len() }))
}

fn lines_arg(args: &Value) -> std::result::Result<usize, String> {
    Ok(opt::<u32>(args, "lines")?.unwrap_or(200).clamp(1, 2000) as usize)
}

pub async fn call(app: &AppHandle, name: &str, args: &Value) -> Out {
    let s = app.state::<App>();
    let a = app.clone();
    match name {
        "get_status" => {
            let instances = s.tracker.list();
            let running = instances.iter().filter(|i| i.state != InstanceState::Exited).count();
            let in_game = instances.iter().filter(|i| i.state == InstanceState::InGame).count();
            let multi = commands::multi_instance_status(a.clone()).await.ok();
            Ok(json!({
                "appVersion": env!("CARGO_PKG_VERSION"),
                "vaultLocked": s.vault.is_locked(),
                "windowsLocked": crate::session::locked(),
                "accounts": s.db.accounts().map(|v| v.len()).unwrap_or(0),
                "clientsRunning": running,
                "clientsInGame": in_game,
                "multiInstance": multi,
                "bulkLaunch": commands::bulk_current(s.clone()),
                "shutdownAt": commands::shutdown_status(s.clone()),
                "robloxClient": commands::roblox_client(a.clone()),
                "network": commands::network_status(s.clone()),
            }))
        }
        "list_accounts" => {
            let mut v = to_json(commands::accounts_list(s)?)?;
            if let Some(list) = v.as_array_mut() {
                for acc in list.iter_mut().filter_map(Value::as_object_mut) {
                    acc.remove("notes");
                }
            }
            Ok(v)
        }
        "get_account_info" => to_json(commands::account_info(a.clone(), s, arg(args, "accountId")?, opt(args, "refresh")?.unwrap_or(false)).await?),
        "list_groups" => to_json(commands::groups_list(s)?),
        "list_favourites" => to_json(commands::favourites_list(s)?),
        "list_instances" => to_json(commands::instances_list(s)),
        "get_metrics" => Ok(json!({
            "clients": commands::instances_metrics(a.clone()).await?,
            "system": commands::system_usage(a.clone()).await?,
        })),
        "get_settings" => to_json(commands::settings_get(s)?),
        "get_roalt_log" => log_tail(s.data_dir.join("logs").join("roalt.log"), lines_arg(args)?).await,
        "get_client_log" => {
            let path = if let Some(id) = opt::<String>(args, "instanceId")? {
                s.tracker.get(&id).ok_or("No client has that id.")?;
                s.tracker.log_of(&id).ok_or("That client's log hasn't been found (yet).")?
            } else if let Some(id) = opt::<i64>(args, "crashId")? {
                std::path::PathBuf::from(s.db.crash_log(id)?)
            } else {
                return Err("Give instanceId or crashId.".into());
            };
            log_tail(path, lines_arg(args)?).await
        }
        "list_crashes" => {
            let limit = opt::<usize>(args, "limit")?.unwrap_or(40).clamp(1, 200);
            to_json(commands::crashes_list(s)?.into_iter().take(limit).collect::<Vec<_>>())
        }
        "get_diagnostics" => Ok(Value::String(commands::diagnostics_text(s).await?)),
        "parse_target" => to_json(commands::target_parse(arg(args, "input")?)),
        "get_game_info" => to_json(commands::game_info(s, arg(args, "placeId")?).await?),
        "list_servers" => {
            let order = opt::<ServerOrder>(args, "order")?.unwrap_or(ServerOrder::OccupancyAsc);
            let limit = opt::<u8>(args, "limit")?.unwrap_or(25);
            if ![10, 25, 50, 100].contains(&limit) {
                return Err("limit must be 10, 25, 50 or 100.".into());
            }
            let page = commands::servers_list(
                a.clone(),
                s,
                arg(args, "placeId")?,
                order,
                opt(args, "excludeFull")?.unwrap_or(true),
                limit,
                opt(args, "cursor")?,
                opt(args, "accountId")?,
            )
            .await?;
            to_json(page)
        }
        "get_server_history" => to_json(commands::server_history(s, arg(args, "accountId")?)?),
        "get_playtime" => to_json(commands::playtime_list(s)?),
        "list_mods" => to_json(commands::mods_list(s)?),

        "launch" => {
            let t = target(app, args, "target").await?;
            to_json(commands::launch(a.clone(), s, arg(args, "accountId")?, t, opt(args, "fpsCap")?).await?)
        }
        "bulk_launch" => {
            let t = target(app, args, "target").await?;
            let request = BulkRequest {
                account_ids: arg(args, "accountIds")?,
                target: t,
                delay_ms: match opt(args, "delayMs")? {
                    Some(d) => d,
                    None => s.db.settings()?.launch_delay_ms,
                },
                same_server: opt::<SameServer>(args, "sameServer")?.unwrap_or_default(),
                fps_cap: opt(args, "fpsCap")?,
            };
            Ok(json!({ "batchId": commands::bulk_launch(a.clone(), request)? }))
        }
        "bulk_cancel" => {
            commands::bulk_cancel(s, arg(args, "batchId")?)?;
            ok()
        }
        "launch_favourite" => {
            let ids = opt::<Vec<i64>>(args, "accountIds")?.unwrap_or_default();
            crate::remote::dispatch::launch_favourite(app, arg(args, "favouriteId")?, ids, opt(args, "fpsCap")?).await.map_err(String::from)
        }
        "close_instance" => {
            commands::instance_close(s, arg(args, "instanceId")?, opt(args, "force")?.unwrap_or(false)).await?;
            ok()
        }
        "close_all_instances" => {
            commands::instances_close_all(s).await?;
            ok()
        }
        "restart_instance" => {
            let id: String = arg(args, "instanceId")?;
            let inst = s.tracker.get(&id).ok_or("No client has that id.")?;
            let info = if inst.state == InstanceState::Exited {
                commands::launch(a.clone(), s, inst.account_id, inst.target, inst.fps_cap).await?
            } else {
                commands::instance_move(a.clone(), s, id, inst.target, None).await?
            };
            to_json(info)
        }
        "move_instance" => {
            let t = target(app, args, "target").await?;
            to_json(commands::instance_move(a.clone(), s, arg(args, "instanceId")?, t, opt(args, "fpsCap")?).await?)
        }
        "stop_relaunch" => {
            commands::instance_stop_relaunch(a.clone(), s, arg(args, "instanceId")?);
            ok()
        }
        "retry_relaunches" => {
            commands::instances_retry_relaunch();
            ok()
        }
        "clear_ended_instances" => {
            commands::instances_clear_ended(a.clone(), s);
            ok()
        }
        "set_instance_limits" => {
            commands::instance_set_limits(a.clone(), s, arg(args, "instanceId")?, arg::<Limits>(args, "limits")?).await?;
            ok()
        }
        "apply_limits_to_all" => Ok(json!({ "clients": commands::instances_apply_limits(a.clone(), s, arg::<Limits>(args, "limits")?).await? })),
        "set_instance_anti_afk" => {
            commands::instance_set_anti_afk(a.clone(), s, arg(args, "instanceId")?, arg(args, "enabled")?)?;
            ok()
        }
        "trim_instance" => {
            let (before, after) = commands::instance_trim(a.clone(), s, arg(args, "instanceId")?).await?;
            Ok(json!({ "beforeMb": before, "afterMb": after }))
        }
        "show_instance" => {
            let what = show(&arg::<String>(args, "action")?)?;
            match opt::<String>(args, "instanceId")? {
                Some(id) => commands::instance_show(s, id, what).await?,
                None => commands::instances_show_all(s, what).await?,
            }
            ok()
        }
        "tiny_instance" => {
            let (w, h) = commands::instance_micro(a.clone(), s, arg(args, "instanceId")?, arg(args, "on")?, None).await?;
            Ok(json!({ "width": w, "height": h }))
        }
        "tile_instances" => Ok(json!({ "tiled": commands::instances_tile(a.clone(), s, opt(args, "micro")?.unwrap_or(false)).await? })),
        "kill_all" => {
            if opt::<bool>(args, "confirm")? != Some(true) {
                return Err("Kill all needs confirm: true (ask the user first).".into());
            }
            log::warn!("mcp: panic kill");
            to_json(commands::panic_kill(s).await?)
        }
        "schedule_shutdown" => {
            if opt::<bool>(args, "confirm")? != Some(true) {
                return Err("A PC shutdown needs confirm: true (ask the user first).".into());
            }
            let secs: u32 = arg(args, "inSecs")?;
            log::warn!("mcp: PC shutdown in {secs} s");
            Ok(json!({ "shutdownAt": commands::shutdown_schedule(a.clone(), s, None, Some(secs), opt(args, "closeClients")?.unwrap_or(true))? }))
        }
        "cancel_shutdown" => {
            commands::shutdown_cancel(s)?;
            ok()
        }

        "update_settings" => {
            let patch: Value = arg(args, "patch")?;
            let obj = patch.as_object().ok_or("patch must be an object.")?;
            if let Some(k) = LOCKED_SETTINGS.iter().find(|k| obj.contains_key(**k)) {
                return Err(format!("{k} can only be changed in RoALT itself."));
            }
            let patch: SettingsPatch = serde_json::from_value(patch).map_err(|e| format!("patch: {e}"))?;
            to_json(on_main(app, move |h| commands::settings_set(h.clone(), h.state::<App>(), patch)).await?)
        }
        "set_multi_instance" => to_json(commands::multi_instance_set(a.clone(), arg(args, "enabled")?).await?),
        "update_account" => {
            let (id, patch): (i64, AccountPatch) = (arg(args, "accountId")?, arg(args, "patch")?);
            let mut v = to_json(on_main(app, move |h| commands::account_update(h.clone(), h.state::<App>(), id, patch)).await?)?;
            if let Some(o) = v.as_object_mut() {
                o.remove("notes");
            }
            Ok(v)
        }
        "check_accounts" => {
            let mut v = to_json(commands::accounts_validate(a.clone(), s, opt(args, "accountIds")?).await?)?;
            if let Some(list) = v.as_array_mut() {
                for acc in list.iter_mut().filter_map(Value::as_object_mut) {
                    acc.remove("notes");
                }
            }
            Ok(v)
        }
        "save_favourite" => {
            let t = target(app, args, "target").await?;
            let input = FavouriteInput {
                id: opt(args, "id")?,
                name: arg(args, "name")?,
                target: t,
                account_ids: opt(args, "accountIds")?.unwrap_or_default(),
                in_tray: opt(args, "inTray")?.unwrap_or(false),
                options: opt(args, "options")?,
            };
            to_json(on_main(app, move |h| commands::favourite_save(h.clone(), h.state::<App>(), input)).await?)
        }
        "delete_favourite" => {
            let id: i64 = arg(args, "favouriteId")?;
            on_main(app, move |h| commands::favourite_remove(h.clone(), h.state::<App>(), id)).await?;
            ok()
        }
        "reorder_favourites" => {
            let ids: Vec<i64> = arg(args, "ids")?;
            on_main(app, move |h| commands::favourites_reorder(h.clone(), h.state::<App>(), ids)).await?;
            ok()
        }
        "save_group" => {
            let input = GroupInput { id: opt(args, "id")?, name: arg(args, "name")?, color: opt(args, "color")?, defaults: opt(args, "defaults")? };
            to_json(on_main(app, move |h| commands::group_save(h.clone(), h.state::<App>(), input)).await?)
        }
        "delete_group" => {
            let id: i64 = arg(args, "groupId")?;
            on_main(app, move |h| commands::group_remove(h.clone(), h.state::<App>(), id)).await?;
            ok()
        }
        "set_mod" => {
            commands::mods_set_on(s, arg(args, "modId")?, arg(args, "on")?)?;
            ok()
        }
        "clean_roblox_logs" => to_json(commands::logs_clean(s).await?),
        _ => Err(format!("Unknown tool: {name}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_schema_is_valid_json_and_names_are_unique() {
        let tools = list();
        assert_eq!(tools.len(), TOOLS.len());
        for t in &tools {
            assert_eq!(t["inputSchema"]["type"], "object", "{}", t["name"]);
        }
        let mut names: Vec<_> = TOOLS.iter().map(|t| t.0).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), TOOLS.len());
    }

    #[test]
    fn no_tool_touches_secrets() {
        for (name, ..) in TOOLS {
            for word in ["cookie", "vault", "password", "recovery", "backup", "remove_account", "export"] {
                assert!(!name.contains(word), "{name}");
            }
        }
    }
}
