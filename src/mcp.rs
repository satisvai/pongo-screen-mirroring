use crate::adb;
use crate::ui_automator::{
    self, DeviceRunState, FleetDeviceInfo, FleetScript, SavedScriptsStore, ScriptParam, ScriptStep,
};
use serde_json::{json, Value};
use std::io::{self, BufRead, Write};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::thread;

const SERVER_INSTRUCTIONS: &str = "Pongo Screen Mirroring MCP server for controlling a multi-device Android phone farm. \
Use `list_devices` first to see connected serials. Most action tools accept `serial: \"all\"` to run in parallel across every connected phone, or a specific device serial. \
Use `screenshot` (returns a real PNG image) or `get_ui_tree` to visually inspect screens and verify actions before reporting success. \
Use `save_macro` and `run_macro` to persist reusable parameterized scripts directly into Pongo's Macros tab.";

pub fn run_stdio_server() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());

    for line in stdin.lock().lines() {
        let Ok(raw) = line else {
            break;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(req) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if let Some(resp) = handle_jsonrpc(&req) {
            if let Ok(body) = serde_json::to_string(&resp) {
                let _ = writeln!(out, "{body}");
                let _ = out.flush();
            }
        }
    }
}

pub fn handle_jsonrpc(req: &Value) -> Option<Value> {
    let method = req["method"].as_str().unwrap_or("");
    let id = req.get("id").cloned();

    if method.starts_with("notifications/") || id.is_none() {
        return None;
    }
    let id = id.unwrap();

    let result = match method {
        "initialize" => {
            let client_ver = req["params"]["protocolVersion"]
                .as_str()
                .unwrap_or("2024-11-05");
            Ok(json!({
                "protocolVersion": client_ver,
                "capabilities": {
                    "tools": { "listChanged": false }
                },
                "serverInfo": {
                    "name": "pongo-mirror",
                    "version": env!("CARGO_PKG_VERSION")
                },
                "instructions": SERVER_INSTRUCTIONS
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tool_definitions() })),
        "tools/call" => {
            let name = req["params"]["name"].as_str().unwrap_or("");
            let args = req["params"].get("arguments").cloned().unwrap_or_else(|| json!({}));
            Ok(dispatch_tool(name, &args))
        }
        _ => Err((-32601, format!("Method not found: {method}"))),
    };

    Some(match result {
        Ok(res) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": res
        }),
        Err((code, msg)) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": msg }
        }),
    })
}

pub fn tool_definitions() -> Value {
    json!([
        {
            "name": "list_devices",
            "description": "List all connected Android devices via ADB with serial, model, state, screen resolution, and foreground app.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "include_details": {
                        "type": "boolean",
                        "description": "When true (default), also fetch screen size and foreground activity for each device."
                    }
                }
            }
        },
        {
            "name": "screenshot",
            "description": "Capture a live PNG screenshot of a connected Android device and return it as a native image so you can visually inspect the screen.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string", "description": "Device serial (omit to use first connected device)." }
                }
            }
        },
        {
            "name": "get_ui_tree",
            "description": "Dump the current Android UI Automator hierarchy of a device, returning clickable/scrollable/text elements with exact center (x, y) coordinates.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string", "description": "Device serial (omit to use first connected device)." }
                }
            }
        },
        {
            "name": "tap",
            "description": "Tap coordinates on one device or all devices in parallel. Coordinates <= 1.0 are treated as normalized screen percentages (0.0-1.0); > 1.0 as raw pixels.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string", "description": "Device serial or 'all' (default 'all')." },
                    "x": { "type": "number" },
                    "y": { "type": "number" }
                },
                "required": ["x", "y"]
            }
        },
        {
            "name": "tap_text",
            "description": "Find a UI element matching visible text or content-desc and tap its center on one or all devices in parallel.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string", "description": "Device serial or 'all' (default 'all')." },
                    "text": { "type": "string" },
                    "exact": { "type": "boolean" },
                    "timeout_ms": { "type": "integer", "description": "Max wait in ms (default 4000)." }
                },
                "required": ["text"]
            }
        },
        {
            "name": "tap_id",
            "description": "Find a UI element by Android resource-id (or suffix) and tap its center on one or all devices in parallel.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string", "description": "Device serial or 'all' (default 'all')." },
                    "resource_id": { "type": "string" },
                    "timeout_ms": { "type": "integer" }
                },
                "required": ["resource_id"]
            }
        },
        {
            "name": "swipe",
            "description": "Swipe from (x1, y1) to (x2, y2) on one or all devices in parallel. Values in 0.0-1.0 are normalized percentages; > 1.0 are raw pixels.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string", "description": "Device serial or 'all' (default 'all')." },
                    "x1": { "type": "number" },
                    "y1": { "type": "number" },
                    "x2": { "type": "number" },
                    "y2": { "type": "number" },
                    "duration_ms": { "type": "integer", "description": "Swipe duration in ms (default 300)." }
                },
                "required": ["x1", "y1", "x2", "y2"]
            }
        },
        {
            "name": "type_text",
            "description": "Type text into the currently focused field on one or all devices in parallel.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string", "description": "Device serial or 'all' (default 'all')." },
                    "text": { "type": "string" }
                },
                "required": ["text"]
            }
        },
        {
            "name": "press_key",
            "description": "Send a hardware key event (HOME, BACK, ENTER, RECENTS, POWER, WAKEUP, SLEEP, DEL, VOLUME_UP, VOLUME_DOWN) to one or all devices.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string", "description": "Device serial or 'all' (default 'all')." },
                    "key": { "type": "string" }
                },
                "required": ["key"]
            }
        },
        {
            "name": "open_app",
            "description": "Launch an Android app by package name on one or all devices in parallel.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string", "description": "Device serial or 'all' (default 'all')." },
                    "package": { "type": "string" }
                },
                "required": ["package"]
            }
        },
        {
            "name": "open_url",
            "description": "Open a URL or Android deep-link directly via VIEW intent on one or all devices in parallel.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string", "description": "Device serial or 'all' (default 'all')." },
                    "url": { "type": "string" }
                },
                "required": ["url"]
            }
        },
        {
            "name": "wait_text",
            "description": "Wait/assert until specific text appears on screen (useful to verify page load before typing).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string", "description": "Device serial or 'all' (default 'all')." },
                    "text": { "type": "string" },
                    "timeout_ms": { "type": "integer", "description": "Timeout in ms (default 6000)." }
                },
                "required": ["text"]
            }
        },
        {
            "name": "adb_shell",
            "description": "Execute an ADB shell command on one or all connected devices in parallel and return per-device stdout.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string", "description": "Device serial or 'all' (default 'all')." },
                    "command": { "type": "string" }
                },
                "required": ["command"]
            }
        },
        {
            "name": "adb_install",
            "description": "Install a local APK file onto one or all connected devices in parallel.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string", "description": "Device serial or 'all' (default 'all')." },
                    "apk_path": { "type": "string" }
                },
                "required": ["apk_path"]
            }
        },
        {
            "name": "adb_push",
            "description": "Push a local file to one or all connected devices in parallel.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string", "description": "Device serial or 'all' (default 'all')." },
                    "local_path": { "type": "string" },
                    "remote_path": { "type": "string" }
                },
                "required": ["local_path", "remote_path"]
            }
        },
        {
            "name": "adb_pull",
            "description": "Pull a remote file from one or all devices into per-serial folders on the host machine.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string", "description": "Device serial or 'all' (default 'all')." },
                    "remote_path": { "type": "string" },
                    "local_dir": { "type": "string", "description": "Optional host directory (defaults to Pongo workspace/pulled)." }
                },
                "required": ["remote_path"]
            }
        },
        {
            "name": "adb_connect_tcp",
            "description": "Connect to an Android device over ADB TCP/IP (e.g. 192.168.1.50:5555).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "address": { "type": "string" }
                },
                "required": ["address"]
            }
        },
        {
            "name": "list_macros",
            "description": "List all saved Pongo macros/scripts stored in Pongo's Macros tab (including recorded macros).",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "save_macro",
            "description": "Create or update a reusable, parameterized macro directly in Pongo's Macros tab so the user can edit params and run it anytime with 1 click.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "description": { "type": "string" },
                    "params": {
                        "type": "array",
                        "description": "Editable parameters referenced as {{key}} inside steps.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "key": { "type": "string" },
                                "label": { "type": "string" },
                                "value": { "type": "string" }
                            },
                            "required": ["key"]
                        }
                    },
                    "steps": {
                        "type": "array",
                        "description": "Array of Pongo ScriptStep objects (open_app, open_url, shell, tap_text, tap_id, wait_text, assert_text, tap_pct, swipe_pct, type, key, sleep, repeat, adb_install, adb_push, adb_pull, host_shell, host_script)."
                    }
                },
                "required": ["name", "steps"]
            }
        },
        {
            "name": "run_macro",
            "description": "Run a saved Pongo macro by name across one or all connected devices in parallel, with optional parameter overrides.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "serial": { "type": "string", "description": "Device serial or 'all' (default 'all')." },
                    "params": {
                        "type": "object",
                        "description": "Optional key->value overrides for macro parameters."
                    }
                },
                "required": ["name"]
            }
        },
        {
            "name": "delete_macro",
            "description": "Delete a saved macro from Pongo's Macros tab by name.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string" }
                },
                "required": ["name"]
            }
        }
    ])
}

fn dispatch_tool(name: &str, args: &Value) -> Value {
    match name {
        "list_devices" => tool_list_devices(args),
        "screenshot" => tool_screenshot(args),
        "get_ui_tree" => tool_get_ui_tree(args),
        "tap" => tool_tap(args),
        "tap_text" => tool_fleet_step(args, |a| {
            Ok(ScriptStep::TapText {
                text: req_str(a, "text")?,
                exact: a["exact"].as_bool().unwrap_or(false),
                timeout_ms: a["timeout_ms"].as_u64().unwrap_or(4000),
                optional: false,
            })
        }),
        "tap_id" => tool_fleet_step(args, |a| {
            Ok(ScriptStep::TapId {
                resource_id: req_str(a, "resource_id")?,
                timeout_ms: a["timeout_ms"].as_u64().unwrap_or(4000),
                optional: false,
            })
        }),
        "swipe" => tool_swipe(args),
        "type_text" => tool_fleet_step(args, |a| {
            Ok(ScriptStep::Type {
                text: req_str(a, "text")?,
            })
        }),
        "press_key" => tool_fleet_step(args, |a| {
            Ok(ScriptStep::Key {
                key: req_str(a, "key")?,
            })
        }),
        "open_app" => tool_fleet_step(args, |a| {
            Ok(ScriptStep::OpenApp {
                package: req_str(a, "package")?,
            })
        }),
        "open_url" => tool_fleet_step(args, |a| {
            Ok(ScriptStep::OpenUrl {
                url: req_str(a, "url")?,
            })
        }),
        "wait_text" => tool_fleet_step(args, |a| {
            Ok(ScriptStep::AssertText {
                text: req_str(a, "text")?,
                timeout_ms: a["timeout_ms"].as_u64().unwrap_or(6000),
            })
        }),
        "adb_shell" => tool_fleet_step(args, |a| {
            Ok(ScriptStep::Shell {
                cmd: req_str(a, "command")?,
            })
        }),
        "adb_install" => tool_fleet_step(args, |a| {
            Ok(ScriptStep::AdbInstall {
                apk_path: req_str(a, "apk_path")?,
            })
        }),
        "adb_push" => tool_fleet_step(args, |a| {
            Ok(ScriptStep::AdbPush {
                local_path: req_str(a, "local_path")?,
                remote_path: req_str(a, "remote_path")?,
            })
        }),
        "adb_pull" => tool_fleet_step(args, |a| {
            Ok(ScriptStep::AdbPull {
                remote_path: req_str(a, "remote_path")?,
                local_dir: a["local_dir"].as_str().unwrap_or("").to_string(),
            })
        }),
        "adb_connect_tcp" => match req_str(args, "address").and_then(|addr| adb::connect_tcpip(&addr))
        {
            Ok(msg) => ok_text(msg),
            Err(err) => err_text(err),
        },
        "list_macros" => {
            let store = SavedScriptsStore::load();
            ok_json(&store.scripts)
        }
        "save_macro" => tool_save_macro(args),
        "run_macro" => tool_run_macro(args),
        "delete_macro" => match req_str(args, "name") {
            Ok(name) => {
                let mut store = SavedScriptsStore::load();
                if store.remove_by_name(&name) {
                    ok_text(format!("Deleted macro '{name}'."))
                } else {
                    err_text(format!("Macro '{name}' not found."))
                }
            }
            Err(err) => err_text(err),
        },
        other => err_text(format!("Unknown tool: {other}")),
    }
}

fn tool_list_devices(args: &Value) -> Value {
    let include_details = args["include_details"].as_bool().unwrap_or(true);
    let devs = match adb::list_devices() {
        Ok(list) => list,
        Err(err) => return err_text(err),
    };

    if !include_details {
        let simple: Vec<Value> = devs
            .into_iter()
            .map(|d| json!({ "serial": d.serial, "model": d.model, "state": d.state }))
            .collect();
        return ok_json(&simple);
    }

    let mut handles = Vec::with_capacity(devs.len());
    for d in devs {
        handles.push(thread::spawn(move || {
            if d.state != "device" {
                return json!({
                    "serial": d.serial,
                    "model": d.model,
                    "state": d.state
                });
            }
            let info = FleetDeviceInfo {
                serial: d.serial.clone(),
                label: d.model.clone(),
                width: 0,
                height: 0,
            };
            let (w, h) = ui_automator::resolve_device_size(&info);
            let focus = ui_automator::get_foreground_focus(&d.serial).unwrap_or_default();
            json!({
                "serial": d.serial,
                "model": d.model,
                "state": d.state,
                "screen": format!("{w}x{h}"),
                "foreground": focus
            })
        }));
    }

    let out: Vec<Value> = handles.into_iter().filter_map(|h| h.join().ok()).collect();
    ok_json(&out)
}

fn tool_screenshot(args: &Value) -> Value {
    let target = match resolve_single_serial(args["serial"].as_str()) {
        Ok(s) => s,
        Err(err) => return err_text(err),
    };
    match ui_automator::capture_screenshot_png(&target) {
        Ok(png) => {
            let b64 = encode_base64(&png);
            json!({
                "content": [
                    {
                        "type": "image",
                        "data": b64,
                        "mimeType": "image/png"
                    },
                    {
                        "type": "text",
                        "text": format!("Captured live screenshot from {target} ({} KB).", png.len() / 1024)
                    }
                ]
            })
        }
        Err(err) => err_text(err),
    }
}

fn tool_get_ui_tree(args: &Value) -> Value {
    let target = match resolve_single_serial(args["serial"].as_str()) {
        Ok(s) => s,
        Err(err) => return err_text(err),
    };
    match ui_automator::dump_ui_elements(&target) {
        Ok(elements) => ok_json(&json!({
            "serial": target,
            "count": elements.len(),
            "elements": elements
        })),
        Err(err) => err_text(err),
    }
}

fn tool_tap(args: &Value) -> Value {
    let (Some(x), Some(y)) = (args["x"].as_f64(), args["y"].as_f64()) else {
        return err_text("Parameters 'x' and 'y' are required numbers.".to_string());
    };
    let devices = match resolve_target_devices(args["serial"].as_str()) {
        Ok(d) => d,
        Err(err) => return err_text(err),
    };
    let normalized = x <= 1.0 && y <= 1.0;
    run_parallel_on_devices(devices, move |dev| {
        let (px, py) = if normalized {
            let (w, h) = ui_automator::resolve_device_size(dev);
            (
                (x.clamp(0.0, 1.0) * w as f64).round() as i32,
                (y.clamp(0.0, 1.0) * h as f64).round() as i32,
            )
        } else {
            (x.round() as i32, y.round() as i32)
        };
        ui_automator::run_adb_shell(&dev.serial, &format!("input tap {px} {py}"))
            .map(|_| format!("Tapped ({px}, {py})"))
    })
}

fn tool_swipe(args: &Value) -> Value {
    let (Some(x1), Some(y1), Some(x2), Some(y2)) = (
        args["x1"].as_f64(),
        args["y1"].as_f64(),
        args["x2"].as_f64(),
        args["y2"].as_f64(),
    ) else {
        return err_text("Parameters x1, y1, x2, y2 are required numbers.".to_string());
    };
    let dur = args["duration_ms"].as_u64().unwrap_or(300) as u32;
    let devices = match resolve_target_devices(args["serial"].as_str()) {
        Ok(d) => d,
        Err(err) => return err_text(err),
    };
    let normalized = x1 <= 1.0 && y1 <= 1.0 && x2 <= 1.0 && y2 <= 1.0;
    run_parallel_on_devices(devices, move |dev| {
        let (px1, py1, px2, py2) = if normalized {
            let (w, h) = ui_automator::resolve_device_size(dev);
            (
                (x1.clamp(0.0, 1.0) * w as f64).round() as i32,
                (y1.clamp(0.0, 1.0) * h as f64).round() as i32,
                (x2.clamp(0.0, 1.0) * w as f64).round() as i32,
                (y2.clamp(0.0, 1.0) * h as f64).round() as i32,
            )
        } else {
            (
                x1.round() as i32,
                y1.round() as i32,
                x2.round() as i32,
                y2.round() as i32,
            )
        };
        ui_automator::run_adb_shell(
            &dev.serial,
            &format!("input swipe {px1} {py1} {px2} {py2} {dur}"),
        )
        .map(|_| format!("Swiped ({px1},{py1}) -> ({px2},{py2})"))
    })
}

fn tool_fleet_step<F>(args: &Value, build: F) -> Value
where
    F: FnOnce(&Value) -> Result<ScriptStep, String>,
{
    let step = match build(args) {
        Ok(s) => s,
        Err(err) => return err_text(err),
    };
    let devices = match resolve_target_devices(args["serial"].as_str()) {
        Ok(d) => d,
        Err(err) => return err_text(err),
    };
    let stop = Arc::new(AtomicBool::new(false));
    run_parallel_on_devices(devices, move |dev| {
        let (w, h) = ui_automator::resolve_device_size(dev);
        ui_automator::execute_single_step(dev, 1, w, h, &[], &step, &stop)
            .map(|opt| opt.unwrap_or_else(|| "OK".to_string()))
    })
}

fn tool_save_macro(args: &Value) -> Value {
    let name = match req_str(args, "name") {
        Ok(n) => n,
        Err(err) => return err_text(err),
    };
    let description = args["description"].as_str().unwrap_or("").to_string();
    let params: Vec<ScriptParam> = args
        .get("params")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    let steps: Vec<ScriptStep> = match args
        .get("steps")
        .ok_or_else(|| "Missing 'steps' array".to_string())
        .and_then(|v| serde_json::from_value(v.clone()).map_err(|e| format!("Invalid steps: {e}")))
    {
        Ok(s) => s,
        Err(err) => return err_text(err),
    };

    let step_count = steps.len();
    let mut store = SavedScriptsStore::load();
    store.upsert(FleetScript {
        name: name.clone(),
        description,
        params,
        steps,
    });
    ok_text(format!(
        "Saved macro '{name}' ({step_count} steps) into Pongo's Macros tab."
    ))
}

fn tool_run_macro(args: &Value) -> Value {
    let name = match req_str(args, "name") {
        Ok(n) => n,
        Err(err) => return err_text(err),
    };
    let store = SavedScriptsStore::load();
    let Some(mut script) = store
        .scripts
        .into_iter()
        .find(|s| s.name.eq_ignore_ascii_case(&name))
    else {
        return err_text(format!("Macro '{name}' not found. Call list_macros to inspect saved macros."));
    };

    if let Some(overrides) = args.get("params").and_then(|v| v.as_object()) {
        for (k, v) in overrides {
            let val_str = v
                .as_str()
                .map(|s| s.to_string())
                .unwrap_or_else(|| v.to_string());
            if let Some(existing) = script.params.iter_mut().find(|p| p.key == *k) {
                existing.value = val_str;
            } else {
                script.params.push(ScriptParam {
                    key: k.clone(),
                    label: k.clone(),
                    value: val_str,
                });
            }
        }
    }

    let devices = if script.has_host_steps() && args["serial"].as_str() == Some("host") {
        Vec::new()
    } else {
        match resolve_target_devices(args["serial"].as_str()) {
            Ok(d) => d,
            Err(_) if script.has_host_steps() => Vec::new(),
            Err(err) => return err_text(err),
        }
    };

    let stop = Arc::new(AtomicBool::new(false));
    let results = ui_automator::execute_fleet_script_sync(&script, devices, stop, None);
    let summary: Vec<Value> = results
        .into_iter()
        .map(|r| {
            json!({
                "serial": r.serial,
                "label": r.label,
                "status": if r.state == DeviceRunState::Done { "ok" } else { "failed" },
                "detail": r.detail,
                "output": r.output
            })
        })
        .collect();
    ok_json(&summary)
}

fn resolve_single_serial(serial_arg: Option<&str>) -> Result<String, String> {
    if let Some(s) = serial_arg.map(str::trim).filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("all")) {
        return Ok(s.to_string());
    }
    let devs = adb::list_devices()?;
    devs.into_iter()
        .find(|d| d.state == "device")
        .map(|d| d.serial)
        .ok_or_else(|| "No connected online Android devices found.".to_string())
}

fn resolve_target_devices(serial_arg: Option<&str>) -> Result<Vec<FleetDeviceInfo>, String> {
    let online: Vec<FleetDeviceInfo> = adb::list_devices()?
        .into_iter()
        .filter(|d| d.state == "device")
        .map(|d| FleetDeviceInfo {
            serial: d.serial,
            label: d.model,
            width: 0,
            height: 0,
        })
        .collect();

    if online.is_empty() {
        return Err("No connected online Android devices found.".to_string());
    }

    let Some(arg) = serial_arg.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(online);
    };
    if arg.eq_ignore_ascii_case("all") {
        return Ok(online);
    }

    let wanted: Vec<&str> = arg.split(',').map(str::trim).filter(|s| !s.is_empty()).collect();
    let matched: Vec<FleetDeviceInfo> = online
        .into_iter()
        .filter(|d| wanted.iter().any(|w| d.serial.eq_ignore_ascii_case(w)))
        .collect();
    if matched.is_empty() {
        Err(format!("Device '{arg}' is not connected or not online."))
    } else {
        Ok(matched)
    }
}

fn run_parallel_on_devices<F>(devices: Vec<FleetDeviceInfo>, f: F) -> Value
where
    F: Fn(&FleetDeviceInfo) -> Result<String, String> + Send + Sync + 'static,
{
    let func = Arc::new(f);
    let mut handles = Vec::with_capacity(devices.len());
    for dev in devices {
        let f_clone = Arc::clone(&func);
        handles.push(thread::spawn(move || match f_clone(&dev) {
            Ok(out) => json!({
                "serial": dev.serial,
                "label": dev.label,
                "status": "ok",
                "output": out.trim()
            }),
            Err(err) => json!({
                "serial": dev.serial,
                "label": dev.label,
                "status": "error",
                "error": err
            }),
        }));
    }
    let results: Vec<Value> = handles.into_iter().filter_map(|h| h.join().ok()).collect();
    ok_json(&results)
}

fn req_str(args: &Value, key: &str) -> Result<String, String> {
    args[key]
        .as_str()
        .map(|s| s.to_string())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| format!("Missing required string parameter '{key}'"))
}

fn ok_text(text: String) -> Value {
    json!({
        "content": [{ "type": "text", "text": text }]
    })
}

fn ok_json<T: serde::Serialize>(val: &T) -> Value {
    let text = serde_json::to_string_pretty(val).unwrap_or_else(|_| "{}".to_string());
    ok_text(text)
}

fn err_text(msg: String) -> Value {
    json!({
        "isError": true,
        "content": [{ "type": "text", "text": msg }]
    })
}

pub fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 63) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_base64_correctly() {
        assert_eq!(encode_base64(b""), "");
        assert_eq!(encode_base64(b"f"), "Zg==");
        assert_eq!(encode_base64(b"fo"), "Zm8=");
        assert_eq!(encode_base64(b"foo"), "Zm9v");
        assert_eq!(encode_base64(b"pongo"), "cG9uZ28=");
    }

    #[test]
    fn handles_mcp_initialize_and_tools_list() {
        let init_req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2024-11-05" }
        });
        let init_res = handle_jsonrpc(&init_req).unwrap();
        assert_eq!(init_res["result"]["serverInfo"]["name"], "pongo-mirror");

        let list_req = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list"
        });
        let list_res = handle_jsonrpc(&list_req).unwrap();
        let tools = list_res["result"]["tools"].as_array().unwrap();
        assert!(tools.len() >= 19);
        assert!(tools.iter().any(|t| t["name"] == "screenshot"));
        assert!(tools.iter().any(|t| t["name"] == "save_macro"));
    }
}
