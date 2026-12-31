use crate::adb::{self, AdbDevice};
use crate::device::{DeviceSession, SessionStatus};
use crate::metrics;
use crate::net_relay::{NetRelayHandle, ProxyConfig};
use crate::renderer::{make_nv12_paint_callback, FrameSlot, Nv12Renderer};
use crate::ui_automator::{
    self, DeviceRunProgress, DeviceRunState, FleetDeviceInfo, FleetScript, MacroRunEvent,
    SavedScriptsStore, ScriptParam, ScriptStep,
};
use crate::scrcpy::{
    ControlMsg, StreamProfile, AKEYCODE_APP_SWITCH, AKEYCODE_BACK, AKEYCODE_DEL, AKEYCODE_ENTER,
    AKEYCODE_HOME, AKEYCODE_POWER, AKEY_EVENT_ACTION_DOWN, AKEY_EVENT_ACTION_UP,
    AMOTION_EVENT_ACTION_DOWN, AMOTION_EVENT_ACTION_MOVE, AMOTION_EVENT_ACTION_UP,
    SC_POINTER_ID_GENERIC_FINGER,
};
use crate::theme::{
    self, icon_button_close, icon_button_expand, icon_button_rail, paint_status_dot,
    semibold_family, Palette, ThemeMode,
};
use eframe::egui::{self, Color32, FontFamily, FontId, Key, RichText, Sense, Stroke, Vec2};
use eframe::glow;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeviceFilter {
    All,
    Selected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MacroTab {
    Macros,
    Mcp,
}

struct ScriptEditDraft {
    idx: usize,
    name: String,
    description: String,
    params: Vec<ScriptParam>,
    steps_json: String,
    error: Option<String>,
}

struct FocusMacroRecorder {
    serial: String,
    name: String,
    steps: Vec<ScriptStep>,
    last_action_at: Option<Instant>,
    touch_down: Option<(f32, f32, Instant)>,
}

impl FocusMacroRecorder {
    fn new(serial: String, name: String) -> Self {
        Self {
            serial,
            name,
            steps: Vec::new(),
            last_action_at: None,
            touch_down: None,
        }
    }

    fn push_step(&mut self, step: ScriptStep) {
        let now = Instant::now();
        if let Some(prev) = self.last_action_at {
            let gap_ms = prev.elapsed().as_millis() as u64;
            if gap_ms >= 700 {
                let rounded = ((gap_ms.min(5000) + 50) / 100) * 100;
                self.steps.push(ScriptStep::Sleep { ms: rounded });
            }
        }
        self.steps.push(step);
        self.last_action_at = Some(now);
    }

    fn record_touch(&mut self, action: u8, nx: f32, ny: f32) {
        if action == AMOTION_EVENT_ACTION_DOWN {
            self.touch_down = Some((nx, ny, Instant::now()));
        } else if action == AMOTION_EVENT_ACTION_UP {
            if let Some((x1, y1, started)) = self.touch_down.take() {
                let dx = (nx - x1).abs();
                let dy = (ny - y1).abs();
                if dx < 0.03 && dy < 0.03 {
                    self.push_step(ScriptStep::TapPct { x: nx, y: ny });
                } else {
                    let dur = (started.elapsed().as_millis() as u32).clamp(150, 1500);
                    self.push_step(ScriptStep::SwipePct {
                        x1,
                        y1,
                        x2: nx,
                        y2: ny,
                        duration_ms: dur,
                    });
                }
            }
        }
    }
}

struct FocusState {
    serial: String,
    boosted: bool,
    input_text: String,
    proxy_input: String,
}

#[derive(Clone)]
struct ActivePointer {
    surface_id: egui::Id,
    serial: String,
    last_nx: f32,
    last_ny: f32,
}

enum VideoEvent {
    BackOrWake { serial: String },
    Touch {
        serial: String,
        action: u8,
        nx: f32,
        ny: f32,
        pressure: f32,
    },
    Scroll {
        serial: String,
        nx: f32,
        ny: f32,
        vscroll: f32,
    },
}

pub struct PongoApp {
    theme_mode: ThemeMode,
    palette: Palette,
    logo_texture: Option<egui::TextureHandle>,
    rail_open: bool,
    filter: DeviceFilter,
    search_query: String,
    discovered: Vec<AdbDevice>,
    adb_tx: Sender<Result<Vec<AdbDevice>, String>>,
    adb_rx: Receiver<Result<Vec<AdbDevice>, String>>,
    sessions: HashMap<String, DeviceSession>,
    session_order: Vec<String>,
    selected: HashSet<String>,
    manually_disconnected: HashSet<String>,
    auto_connect_usb: bool,
    profile: StreamProfile,
    prefer_hw: bool,
    sync_control: bool,
    tile_width: f32,
    tcp_input: String,
    status_note: String,
    visible_serials: HashSet<String>,
    net_relays: HashMap<String, NetRelayHandle>,
    device_proxies: HashMap<String, String>,
    default_proxy_input: String,
    net_tx: Sender<(String, Result<String, String>)>,
    net_rx: Receiver<(String, Result<String, String>)>,
    macro_panel_open: bool,
    macro_tab: MacroTab,
    saved_scripts: SavedScriptsStore,
    scripts_mtime: Option<SystemTime>,
    macro_reload_notice: Option<(String, bool, Instant)>,
    script_editor: Option<ScriptEditDraft>,
    focus_recorder: Option<FocusMacroRecorder>,
    macro_target_serial: Option<String>,
    macro_stop: Arc<AtomicBool>,
    macro_running: bool,
    macro_running_name: String,
    macro_progress: Vec<DeviceRunProgress>,
    macro_event_tx: Sender<MacroRunEvent>,
    macro_event_rx: Receiver<MacroRunEvent>,
    focus: Option<FocusState>,
    ram_mb: f64,
    last_metrics_poll: Instant,
    active_pointer: Option<ActivePointer>,
    gl: Option<Arc<glow::Context>>,
    nv12_renderer: Option<Arc<Mutex<Nv12Renderer>>>,
}

impl PongoApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let theme_mode = ThemeMode::Dark;
        let palette = theme::apply_theme(&cc.egui_ctx, theme_mode);
        let logo_texture = theme::load_logo_texture(&cc.egui_ctx);

        let gl = cc.gl.clone();
        let nv12_renderer = gl
            .as_ref()
            .map(|ctx| Arc::new(Mutex::new(Nv12Renderer::new(ctx))));

        let (adb_tx, adb_rx) = mpsc::channel();
        let bg_adb_tx = adb_tx.clone();
        let poll_ctx = cc.egui_ctx.clone();
        thread::spawn(move || {
            let mut last: Option<Vec<AdbDevice>> = None;
            loop {
                let res = adb::list_devices();
                let changed = match (&res, &last) {
                    (Ok(cur), Some(prev)) => cur != prev,
                    (Ok(_), None) => true,
                    (Err(_), _) => true,
                };
                if changed {
                    if let Ok(cur) = &res {
                        last = Some(cur.clone());
                    }
                    if bg_adb_tx.send(res).is_err() {
                        break;
                    }
                    poll_ctx.request_repaint();
                }
                thread::sleep(Duration::from_millis(5000));
            }
        });

        let (net_tx, net_rx) = mpsc::channel();
        let (macro_event_tx, macro_event_rx) = mpsc::channel();
        let saved_scripts = SavedScriptsStore::load();
        let scripts_mtime = SavedScriptsStore::file_mtime();

        Self {
            theme_mode,
            palette,
            logo_texture,
            rail_open: true,
            filter: DeviceFilter::All,
            search_query: String::new(),
            discovered: Vec::new(),
            adb_tx,
            adb_rx,
            sessions: HashMap::new(),
            session_order: Vec::new(),
            selected: HashSet::new(),
            manually_disconnected: HashSet::new(),
            auto_connect_usb: true,
            profile: StreamProfile::default(),
            prefer_hw: true,
            sync_control: false,
            tile_width: 196.0,
            tcp_input: String::new(),
            status_note: String::from("Scanning ADB devices..."),
            visible_serials: HashSet::new(),
            net_relays: HashMap::new(),
            device_proxies: HashMap::new(),
            default_proxy_input: String::new(),
            net_tx,
            net_rx,
            macro_panel_open: false,
            macro_tab: MacroTab::Macros,
            saved_scripts,
            scripts_mtime,
            macro_reload_notice: None,
            script_editor: None,
            focus_recorder: None,
            macro_target_serial: None,
            macro_stop: Arc::new(AtomicBool::new(false)),
            macro_running: false,
            macro_running_name: String::new(),
            macro_progress: Vec::new(),
            macro_event_tx,
            macro_event_rx,
            focus: None,
            ram_mb: metrics::process_memory_mb(),
            last_metrics_poll: Instant::now(),
            active_pointer: None,
            gl,
            nv12_renderer,
        }
    }

    fn toggle_theme(&mut self, ctx: &egui::Context) {
        self.theme_mode = match self.theme_mode {
            ThemeMode::Light => ThemeMode::Dark,
            ThemeMode::Dark => ThemeMode::Light,
        };
        self.palette = theme::apply_theme(ctx, self.theme_mode);
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        let wants_kb = ctx.wants_keyboard_input();
        ctx.input(|i| {
            if i.key_pressed(Key::Escape) && self.focus.is_some() {
                if let Some(focus) = self.focus.take() {
                    if focus.boosted {
                        self.reconnect_session(&focus.serial, self.profile, ctx);
                    }
                }
            }
            if !wants_kb && i.modifiers.command && i.key_pressed(Key::B) {
                self.rail_open = !self.rail_open;
            }
            if !wants_kb && i.modifiers.command && i.key_pressed(Key::S) {
                self.sync_control = !self.sync_control;
            }
            if !wants_kb && i.modifiers.command && i.key_pressed(Key::A) && !self.sessions.is_empty()
            {
                self.selected = self.filtered_serials().into_iter().collect();
            }
        });
    }

    fn process_adb_updates(&mut self, ctx: &egui::Context) {
        while let Ok(res) = self.adb_rx.try_recv() {
            match res {
                Ok(list) => {
                    let present: HashSet<String> =
                        list.iter().map(|d| d.serial.clone()).collect();
                    self.manually_disconnected.retain(|s| present.contains(s));

                    let count = list.len();
                    self.discovered = list;
                    self.status_note = format!("ADB: {count} device(s) detected.");

                    if self.auto_connect_usb {
                        self.connect_eligible_adb(ctx);
                    }
                }
                Err(err) => {
                    self.status_note = err;
                }
            }
        }

        while let Ok((serial, res)) = self.net_rx.try_recv() {
            match res {
                Ok(msg) => self.status_note = format!("{serial}: {msg}"),
                Err(err) => {
                    if let Some(relay) = self.net_relays.remove(&serial) {
                        relay.shutdown();
                    }
                    self.status_note = format!("{serial} USB Net error: {err}");
                }
            }
        }

        while let Ok(ev) = self.macro_event_rx.try_recv() {
            match ev {
                MacroRunEvent::Progress(prog) => {
                    if let Some(existing) = self
                        .macro_progress
                        .iter_mut()
                        .find(|p| p.serial == prog.serial)
                    {
                        *existing = prog;
                    } else {
                        self.macro_progress.push(prog);
                    }
                }
                MacroRunEvent::Done => {
                    self.macro_running = false;
                    let ok = self
                        .macro_progress
                        .iter()
                        .filter(|p| p.state == DeviceRunState::Done)
                        .count();
                    let total = self.macro_progress.len();
                    self.status_note = format!(
                        "Macro '{}' finished ({ok}/{total} ok).",
                        self.macro_running_name
                    );
                }
            }
        }
    }

    fn reload_scripts_if_changed(&mut self) {
        if self.script_editor.is_some() {
            return;
        }
        let mtime = SavedScriptsStore::file_mtime();
        if mtime != self.scripts_mtime {
            if let Ok(store) = SavedScriptsStore::try_load() {
                self.scripts_mtime = mtime;
                self.saved_scripts = store;
            }
        }
    }

    fn force_reload_scripts(&mut self, ctx: &egui::Context) {
        self.script_editor = None;
        match SavedScriptsStore::try_load() {
            Ok(store) => {
                let count = store.scripts.len();
                self.saved_scripts = store;
                self.scripts_mtime = SavedScriptsStore::file_mtime();
                let msg = format!("Reloaded {count} macro(s) from disk.");
                self.status_note = msg.clone();
                self.macro_reload_notice = Some((msg, false, Instant::now()));
            }
            Err(err) => {
                let msg = format!("Reload failed: {err}");
                self.status_note = msg.clone();
                self.macro_reload_notice = Some((msg, true, Instant::now()));
            }
        }
        ctx.request_repaint();
    }

    fn collect_macro_targets(&self) -> (Vec<FleetDeviceInfo>, String) {
        let serials: Vec<String> = if let Some(ref single) = self.macro_target_serial {
            if self.sessions.contains_key(single) {
                vec![single.clone()]
            } else {
                Vec::new()
            }
        } else {
            self.target_serials_for_batch()
        };

        let mut list = Vec::with_capacity(serials.len());
        for ser in serials {
            if let Some(sess) = self.sessions.get(&ser) {
                list.push(FleetDeviceInfo {
                    serial: ser,
                    label: sess.label.clone(),
                    width: 0,
                    height: 0,
                });
            }
        }

        let label = match &self.macro_target_serial {
            Some(ser) => self
                .sessions
                .get(ser)
                .map(|s| s.label.clone())
                .unwrap_or_else(|| ser.clone()),
            None => {
                if self.selected.is_empty() {
                    format!("All ({})", list.len())
                } else {
                    format!("Selected ({})", list.len())
                }
            }
        };
        (list, label)
    }

    fn run_macro_script(&mut self, script: FleetScript, ctx: &egui::Context) {
        let (devices, _) = self.collect_macro_targets();
        if devices.is_empty() && !script.has_host_steps() {
            self.status_note = "No connected devices to run macro on.".to_string();
            return;
        }

        self.macro_stop.store(true, Ordering::Relaxed);
        let stop = Arc::new(AtomicBool::new(false));
        self.macro_stop = Arc::clone(&stop);
        self.macro_running = true;
        self.macro_running_name = script.name.clone();
        self.macro_progress.clear();
        self.status_note = format!("Running macro '{}'...", script.name);

        let tx = self.macro_event_tx.clone();
        let repaint = ctx.clone();
        thread::spawn(move || {
            ui_automator::execute_macro_async(script, devices, stop, move |ev| {
                let _ = tx.send(ev);
                repaint.request_repaint();
            });
        });
    }

    fn stop_macro_runner(&mut self) {
        self.macro_stop.store(true, Ordering::Relaxed);
        self.macro_running = false;
        self.status_note = "Stopping macro...".to_string();
    }

    fn start_usb_net_for(&mut self, serial: &str, ctx: &egui::Context) {
        if self.net_relays.contains_key(serial) {
            return;
        }
        let raw_proxy = self
            .device_proxies
            .get(serial)
            .map(|s| s.as_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(self.default_proxy_input.as_str());
        let proxy_cfg = match ProxyConfig::parse(raw_proxy) {
            Ok(cfg) => cfg,
            Err(err) => {
                self.status_note = format!("Proxy error ({serial}): {err}");
                return;
            }
        };
        let relay = match NetRelayHandle::start(proxy_cfg) {
            Ok(r) => r,
            Err(err) => {
                self.status_note = err;
                return;
            }
        };
        let port = relay.port;
        self.net_relays.insert(serial.to_string(), relay);

        let serial_owned = serial.to_string();
        let tx = self.net_tx.clone();
        let repaint_ctx = ctx.clone();
        thread::spawn(move || {
            let res = adb::start_usb_internet(&serial_owned, port)
                .map(|()| "USB Internet active (tap OK on phone if VPN prompt appears)".to_string());
            let _ = tx.send((serial_owned, res));
            repaint_ctx.request_repaint();
        });
    }

    fn stop_usb_net_for(&mut self, serial: &str) {
        if let Some(relay) = self.net_relays.remove(serial) {
            relay.shutdown();
            let s = serial.to_string();
            thread::spawn(move || {
                adb::stop_usb_internet(&s);
            });
        }
    }

    fn target_serials_for_batch(&self) -> Vec<String> {
        if !self.selected.is_empty() {
            self.selected.iter().cloned().collect()
        } else {
            self.session_order.clone()
        }
    }

    fn apply_default_proxy(&mut self) {
        match ProxyConfig::parse(&self.default_proxy_input) {
            Ok(cfg) => {
                for (serial, relay) in &self.net_relays {
                    if self
                        .device_proxies
                        .get(serial)
                        .map(|s| s.trim().is_empty())
                        .unwrap_or(true)
                    {
                        relay.set_proxy(cfg.clone());
                    }
                }
                self.status_note = if cfg.is_proxy() {
                    format!("Default SOCKS5 proxy set: {}", self.default_proxy_input.trim())
                } else {
                    "USB Internet routing set to Direct (laptop connection).".to_string()
                };
            }
            Err(err) => self.status_note = err,
        }
    }

    fn refresh_adb(&mut self, ctx: &egui::Context) {
        self.status_note = "Scanning ADB devices...".to_string();
        let tx = self.adb_tx.clone();
        let repaint = ctx.clone();
        thread::spawn(move || {
            let res = adb::list_devices();
            let _ = tx.send(res);
            repaint.request_repaint();
        });
    }

    fn restart_adb_async(&mut self, ctx: &egui::Context) {
        self.status_note = "Restarting ADB daemon...".to_string();
        let adb_tx = self.adb_tx.clone();
        let net_tx = self.net_tx.clone();
        let repaint = ctx.clone();
        thread::spawn(move || {
            let msg = adb::restart_adb_server();
            let _ = net_tx.send(("ADB".to_string(), msg));
            let res = adb::list_devices();
            let _ = adb_tx.send(res);
            repaint.request_repaint();
        });
    }

    fn connect_tcpip_async(&mut self, addr: String, ctx: &egui::Context) {
        self.status_note = format!("Connecting to {addr}...");
        let adb_tx = self.adb_tx.clone();
        let net_tx = self.net_tx.clone();
        let repaint = ctx.clone();
        thread::spawn(move || {
            let res = adb::connect_tcpip(&addr);
            let _ = net_tx.send(("TCP".to_string(), res));
            let scan = adb::list_devices();
            let _ = adb_tx.send(scan);
            repaint.request_repaint();
        });
    }

    fn connect_single_adb(&mut self, serial: String, model: String, ctx: &egui::Context) {
        self.manually_disconnected.remove(&serial);
        if self.sessions.contains_key(&serial) {
            return;
        }
        let session = DeviceSession::start_adb(
            serial.clone(),
            model,
            self.profile,
            self.prefer_hw,
            ctx.clone(),
        );
        self.session_order.push(serial.clone());
        self.sessions.insert(serial, session);
        self.status_note = format!("Active sessions: {}", self.sessions.len());
    }

    fn connect_eligible_adb(&mut self, ctx: &egui::Context) {
        let to_connect: Vec<(String, String)> = self
            .discovered
            .iter()
            .filter(|d| {
                d.state == "device"
                    && !self.sessions.contains_key(&d.serial)
                    && !self.manually_disconnected.contains(&d.serial)
            })
            .map(|d| (d.serial.clone(), d.model.clone()))
            .collect();

        for (serial, model) in to_connect {
            self.connect_single_adb(serial, model, ctx);
        }
    }

    fn connect_all_adb(&mut self, ctx: &egui::Context) {
        self.manually_disconnected.clear();
        let errored: Vec<String> = self
            .sessions
            .iter()
            .filter_map(|(serial, sess)| {
                let is_err = sess
                    .stats
                    .lock()
                    .map(|s| matches!(s.status, SessionStatus::Error(_)))
                    .unwrap_or(false);
                if is_err { Some(serial.clone()) } else { None }
            })
            .collect();
        for serial in errored {
            self.reconnect_session(&serial, self.profile, ctx);
        }
        self.connect_eligible_adb(ctx);
        self.refresh_adb(ctx);
    }

    fn reconnect_session(&mut self, serial: &str, profile: StreamProfile, ctx: &egui::Context) {
        let Some(existing) = self.sessions.remove(serial) else {
            return;
        };
        let label = existing.label.clone();
        existing.shutdown();
        let replacement = DeviceSession::start_adb(
            serial.to_string(),
            label,
            profile,
            self.prefer_hw,
            ctx.clone(),
        );
        self.sessions.insert(serial.to_string(), replacement);
    }

    fn apply_profile_all(&mut self, ctx: &egui::Context) {
        let serials = self.session_order.clone();
        for serial in &serials {
            self.reconnect_session(serial, self.profile, ctx);
        }
        self.status_note = format!(
            "Applied {}p @ {}fps ({}K) to {} live stream(s).",
            self.profile.max_size,
            self.profile.max_fps,
            self.profile.bit_rate / 1000,
            serials.len()
        );
    }

    fn disconnect_device(&mut self, serial: &str, manual: bool) {
        self.stop_usb_net_for(serial);
        if let Some(session) = self.sessions.remove(serial) {
            if manual {
                self.manually_disconnected.insert(serial.to_string());
            }
            session.shutdown();
        }
        self.session_order.retain(|s| s != serial);
        self.selected.remove(serial);
        if self.focus.as_ref().map(|f| f.serial.as_str()) == Some(serial) {
            self.focus = None;
        }
    }

    fn disconnect_all(&mut self) {
        let net_serials: Vec<String> = self.net_relays.keys().cloned().collect();
        for s in net_serials {
            self.stop_usb_net_for(&s);
        }
        for (serial, session) in self.sessions.drain() {
            self.manually_disconnected.insert(serial);
            session.shutdown();
        }
        self.session_order.clear();
        self.selected.clear();
        self.focus = None;
        self.status_note = "Disconnected all streams.".to_string();
    }

    fn prune_gpu_textures(&self) {
        let (Some(gl), Some(renderer)) = (&self.gl, &self.nv12_renderer) else {
            return;
        };
        if let Ok(mut r) = renderer.lock() {
            r.prune_unused(gl, &self.visible_serials);
        }
    }

    fn filtered_serials(&self) -> Vec<String> {
        let q = self.search_query.trim().to_lowercase();
        self.session_order
            .iter()
            .filter(|serial| {
                let Some(session) = self.sessions.get(*serial) else {
                    return false;
                };
                let filter_ok = match self.filter {
                    DeviceFilter::All => true,
                    DeviceFilter::Selected => self.selected.contains(*serial),
                };
                if !filter_ok {
                    return false;
                }
                if q.is_empty() {
                    return true;
                }
                serial.to_lowercase().contains(&q) || session.label.to_lowercase().contains(&q)
            })
            .cloned()
            .collect()
    }

    fn send_batch_msg(&self, msg: ControlMsg) {
        let targets: Vec<&str> = if !self.selected.is_empty() {
            self.selected.iter().map(|s| s.as_str()).collect()
        } else {
            self.sessions.keys().map(|s| s.as_str()).collect()
        };
        for serial in targets {
            if let Some(session) = self.sessions.get(serial) {
                session.send_control(msg.clone());
            }
        }
    }

    fn send_batch_key(&self, keycode: u32) {
        for msg in ControlMsg::key_tap(keycode) {
            self.send_batch_msg(msg);
        }
    }

    fn sync_targets(&self, source_serial: &str) -> Vec<String> {
        if !self.sync_control {
            return vec![source_serial.to_string()];
        }
        if self.selected.is_empty() {
            return self.sessions.keys().cloned().collect();
        }
        let mut targets: Vec<String> = self.selected.iter().cloned().collect();
        if !self.selected.contains(source_serial) {
            targets.push(source_serial.to_string());
        }
        targets
    }

    fn send_normalized_touch(
        &self,
        source_serial: &str,
        action: u8,
        norm_x: f32,
        norm_y: f32,
        pressure: f32,
    ) {
        for serial in self.sync_targets(source_serial) {
            let Some(session) = self.sessions.get(&serial) else {
                continue;
            };
            let (w, h) = session
                .stats
                .lock()
                .map(|s| (s.width, s.height))
                .unwrap_or((0, 0));
            if w == 0 || h == 0 {
                continue;
            }
            let x = (norm_x.clamp(0.0, 1.0) * (w.saturating_sub(1) as f32)).round() as i32;
            let y = (norm_y.clamp(0.0, 1.0) * (h.saturating_sub(1) as f32)).round() as i32;
            session.send_control(ControlMsg::InjectTouch {
                action,
                pointer_id: SC_POINTER_ID_GENERIC_FINGER,
                x,
                y,
                width: w.min(u16::MAX as u32) as u16,
                height: h.min(u16::MAX as u32) as u16,
                pressure,
                action_button: 0,
                buttons: 0,
            });
        }
    }

    fn send_normalized_scroll(&self, source_serial: &str, norm_x: f32, norm_y: f32, vscroll: f32) {
        for serial in self.sync_targets(source_serial) {
            let Some(session) = self.sessions.get(&serial) else {
                continue;
            };
            let (w, h) = session
                .stats
                .lock()
                .map(|s| (s.width, s.height))
                .unwrap_or((0, 0));
            if w == 0 || h == 0 {
                continue;
            }
            let x = (norm_x.clamp(0.0, 1.0) * (w.saturating_sub(1) as f32)).round() as i32;
            let y = (norm_y.clamp(0.0, 1.0) * (h.saturating_sub(1) as f32)).round() as i32;
            session.send_control(ControlMsg::InjectScroll {
                x,
                y,
                width: w.min(u16::MAX as u32) as u16,
                height: h.min(u16::MAX as u32) as u16,
                hscroll: 0.0,
                vscroll: vscroll.clamp(-16.0, 16.0),
                buttons: 0,
            });
        }
    }

    fn compute_telemetry(&self) -> (usize, usize, usize, usize) {
        let mut active = 0usize;
        let mut hw_count = 0usize;
        let mut cpu_count = 0usize;

        for session in self.sessions.values() {
            if let Ok(s) = session.stats.lock() {
                if matches!(s.status, SessionStatus::Streaming) {
                    active += 1;
                    if s.hw_decode {
                        hw_count += 1;
                    } else {
                        cpu_count += 1;
                    }
                }
            }
        }
        (active, self.sessions.len(), hw_count, cpu_count)
    }

    fn render_top_bar(&mut self, ctx: &egui::Context) {
        let p = self.palette;
        let (active, total, hw_count, cpu_count) = self.compute_telemetry();

        let frame = egui::Frame::new()
            .fill(p.surface)
            .inner_margin(egui::Margin::symmetric(12, 7))
            .stroke(Stroke::new(1.0, p.divider));

        egui::TopBottomPanel::top("top_bar")
            .frame(frame)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    if icon_button_rail(ui, &p, self.rail_open).clicked() {
                        self.rail_open = !self.rail_open;
                    }

                    ui.label(
                        RichText::new("PONGO")
                            .font(FontId::new(15.0, semibold_family()))
                            .color(p.text_primary),
                    );

                    ui.separator();

                    let hw_tag = if hw_count > 0 || cpu_count > 0 {
                        format!("  |  HW {hw_count} / SW {cpu_count}")
                    } else {
                        String::new()
                    };
                    ui.label(
                        RichText::new(format!(
                            "{:.1} MB  |  {active}/{total} live{hw_tag}",
                            self.ram_mb
                        ))
                        .font(FontId::new(11.5, FontFamily::Monospace))
                        .color(p.text_secondary),
                    );

                    ui.separator();

                    ui.add(
                        egui::TextEdit::singleline(&mut self.search_query)
                            .hint_text("Filter device or serial...")
                            .desired_width(155.0),
                    );

                    for (tab, label) in [
                        (DeviceFilter::All, "All"),
                        (DeviceFilter::Selected, "Selected"),
                    ] {
                        let is_cur = self.filter == tab;
                        let btn = egui::Button::new(
                            RichText::new(label)
                                .size(11.5)
                                .color(if is_cur { p.accent_fg } else { p.text_primary }),
                        )
                        .fill(if is_cur { p.accent_bg } else { p.elevated })
                        .stroke(Stroke::new(1.0, if is_cur { p.accent_bg } else { p.border }));
                        if ui.add(btn).clicked() {
                            self.filter = tab;
                        }
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let sync_label = if self.sync_control {
                            if self.selected.is_empty() {
                                format!("Sync Touch: ON (All {total})")
                            } else {
                                format!("Sync Touch: ON ({} sel)", self.selected.len())
                            }
                        } else {
                            "Sync Touch: OFF".to_string()
                        };
                        let sync_btn = egui::Button::new(
                            RichText::new(sync_label)
                                .font(FontId::new(12.5, semibold_family()))
                                .color(if self.sync_control {
                                    p.accent_fg
                                } else {
                                    p.text_primary
                                }),
                        )
                        .fill(if self.sync_control {
                            p.accent_bg
                        } else {
                            p.elevated
                        })
                        .stroke(Stroke::new(
                            1.5,
                            if self.sync_control {
                                p.accent_bg
                            } else {
                                p.border
                            },
                        ));
                        if ui
                            .add(sync_btn)
                            .on_hover_text("Broadcast touch, swipe, and keys (Ctrl+S)")
                            .clicked()
                        {
                            self.sync_control = !self.sync_control;
                        }

                        let macro_btn = egui::Button::new(
                            RichText::new(if self.macro_running {
                                "Macro: Running"
                            } else {
                                "Macros & MCP"
                            })
                            .font(FontId::new(12.0, semibold_family()))
                            .color(if self.macro_panel_open || self.macro_running {
                                p.accent_fg
                            } else {
                                p.text_primary
                            }),
                        )
                        .fill(if self.macro_panel_open || self.macro_running {
                            p.accent_bg
                        } else {
                            p.elevated
                        })
                        .stroke(Stroke::new(
                            1.0,
                            if self.macro_panel_open || self.macro_running {
                                p.accent_bg
                            } else {
                                p.border
                            },
                        ));
                        if ui
                            .add(macro_btn)
                            .on_hover_text("Open Macros library and MCP Server setup")
                            .clicked()
                        {
                            self.macro_panel_open = !self.macro_panel_open;
                        }

                        let mode_label = match self.theme_mode {
                            ThemeMode::Light => "Dark",
                            ThemeMode::Dark => "Light",
                        };
                        if ui
                            .button(mode_label)
                            .on_hover_text("Switch light and dark palette")
                            .clicked()
                        {
                            self.toggle_theme(ctx);
                        }

                        ui.add(
                            egui::Slider::new(&mut self.tile_width, 140.0..=340.0)
                                .show_value(false)
                                .fixed_decimals(0),
                        )
                        .on_hover_text(format!("Tile width: {:.0}px", self.tile_width));
                    });
                });
            });
    }

    fn render_left_rail(&mut self, ctx: &egui::Context) {
        if !self.rail_open {
            return;
        }
        let p = self.palette;
        let frame = egui::Frame::new()
            .fill(p.surface)
            .inner_margin(egui::Margin::symmetric(12, 12))
            .stroke(Stroke::new(1.0, p.divider));

        egui::SidePanel::left("control_rail")
            .exact_width(236.0)
            .resizable(false)
            .frame(frame)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    section_label(ui, "Connections", &p);
                    ui.add_space(4.0);

                    ui.checkbox(&mut self.auto_connect_usb, "Auto-connect USB");
                    ui.add_space(4.0);

                    ui.horizontal(|ui| {
                        if ui.button("Connect USB").clicked() {
                            self.connect_all_adb(ctx);
                        }
                        if ui.button("Refresh").clicked() {
                            self.refresh_adb(ctx);
                        }
                    });
                    ui.add_space(2.0);
                    ui.horizontal(|ui| {
                        if ui
                            .button("Restart ADB")
                            .on_hover_text("Reset stuck ADB daemon without freezing UI")
                            .clicked()
                        {
                            self.restart_adb_async(ctx);
                        }
                        if !self.sessions.is_empty() && ui.button("Disconnect All").clicked() {
                            self.disconnect_all();
                        }
                    });

                    ui.add_space(8.0);
                    ui.label(RichText::new("ADB over TCP/IP").small().color(p.text_secondary));
                    let tcp_resp = ui.add(
                        egui::TextEdit::singleline(&mut self.tcp_input)
                            .hint_text("192.168.1.50:5555")
                            .font(FontId::new(12.0, FontFamily::Monospace))
                            .desired_width(f32::INFINITY),
                    );
                    let submit_tcp = (tcp_resp.lost_focus()
                        && ui.input(|i| i.key_pressed(Key::Enter)))
                        || ui.button("Connect TCP").clicked();
                    if submit_tcp && !self.tcp_input.trim().is_empty() {
                        let addr = self.tcp_input.trim().to_string();
                        self.connect_tcpip_async(addr, ctx);
                    }

                    ui.add_space(12.0);
                    ui.separator();
                    ui.add_space(8.0);

                    section_label(ui, "Stream Profile", &p);
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        if preset_btn(ui, "360p", self.profile.max_size == 360, &p).clicked() {
                            self.profile = StreamProfile::default();
                        }
                        if preset_btn(ui, "480p", self.profile.max_size == 480, &p).clicked() {
                            self.profile = StreamProfile {
                                max_size: 480,
                                max_fps: 15,
                                bit_rate: 800_000,
                                baseline_profile: false,
                            };
                        }
                        if preset_btn(ui, "720p", self.profile.max_size == 720, &p).clicked() {
                            self.profile = StreamProfile::focus();
                        }
                    });

                    ui.add_space(6.0);
                    egui::Grid::new("profile_grid")
                        .num_columns(2)
                        .spacing([8.0, 6.0])
                        .show(ui, |ui| {
                            ui.label(RichText::new("Resolution").small().color(p.text_secondary));
                            egui::ComboBox::from_id_salt("res_combo")
                                .selected_text(format!("{}p", self.profile.max_size))
                                .width(110.0)
                                .show_ui(ui, |ui| {
                                    for sz in [240u32, 360, 480, 720] {
                                        ui.selectable_value(
                                            &mut self.profile.max_size,
                                            sz,
                                            format!("{sz}p"),
                                        );
                                    }
                                });
                            ui.end_row();

                            ui.label(RichText::new("Frame rate").small().color(p.text_secondary));
                            egui::ComboBox::from_id_salt("fps_combo")
                                .selected_text(format!("{} fps", self.profile.max_fps))
                                .width(110.0)
                                .show_ui(ui, |ui| {
                                    for fps in [5u32, 10, 15, 30] {
                                        ui.selectable_value(
                                            &mut self.profile.max_fps,
                                            fps,
                                            format!("{fps} fps"),
                                        );
                                    }
                                });
                            ui.end_row();

                            ui.label(RichText::new("Bitrate").small().color(p.text_secondary));
                            egui::ComboBox::from_id_salt("br_combo")
                                .selected_text(format!("{} Kbps", self.profile.bit_rate / 1000))
                                .width(110.0)
                                .show_ui(ui, |ui| {
                                    for br in [250_000u32, 400_000, 800_000, 2_000_000] {
                                        ui.selectable_value(
                                            &mut self.profile.bit_rate,
                                            br,
                                            format!("{} Kbps", br / 1000),
                                        );
                                    }
                                });
                            ui.end_row();
                        });

                    ui.add_space(4.0);
                    #[cfg(windows)]
                    let hw_label = "Hardware decode (DXVA)";
                    #[cfg(not(windows))]
                    let hw_label = "Hardware decode (VA-API / NVDEC)";
                    ui.checkbox(&mut self.prefer_hw, hw_label);
                    ui.add_space(4.0);
                    if ui.button("Apply to Live USB").clicked() {
                        self.apply_profile_all(ctx);
                    }

                    ui.add_space(12.0);
                    ui.separator();
                    ui.add_space(8.0);

                    section_label(ui, "USB Internet", &p);
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        if ui.button("Share Net").clicked() {
                            let targets = self.target_serials_for_batch();
                            for s in targets {
                                self.start_usb_net_for(&s, ctx);
                            }
                            self.status_note = "Starting USB Internet on target phone(s)...".to_string();
                        }
                        if !self.net_relays.is_empty() && ui.button("Stop Net").clicked() {
                            let targets = self.target_serials_for_batch();
                            for s in targets {
                                self.stop_usb_net_for(&s);
                            }
                            self.status_note = "Stopped USB Internet on target phone(s).".to_string();
                        }
                    });
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new("Default SOCKS5 (empty = Direct)")
                            .small()
                            .color(p.text_secondary),
                    );
                    let proxy_resp = ui.add(
                        egui::TextEdit::singleline(&mut self.default_proxy_input)
                            .hint_text("socks5://user:pass@ip:port")
                            .font(FontId::new(11.5, FontFamily::Monospace))
                            .desired_width(f32::INFINITY),
                    );
                    if (proxy_resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)))
                        || ui.button("Apply Proxy").clicked()
                    {
                        self.apply_default_proxy();
                    }

                    ui.add_space(16.0);
                    ui.separator();
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new("Shortcuts: Ctrl+B rail, Ctrl+S sync, Ctrl+A select, Esc close focus")
                            .small()
                            .color(p.text_secondary),
                    );
                });
            });
    }

    fn render_macro_mcp_panel(&mut self, ctx: &egui::Context) {
        if !self.macro_panel_open {
            return;
        }
        let p = self.palette;
        let frame = egui::Frame::new()
            .fill(p.surface)
            .inner_margin(egui::Margin::symmetric(12, 10))
            .stroke(Stroke::new(1.0, p.divider));

        let mut run_macro_req: Option<FleetScript> = None;
        let mut delete_idx: Option<usize> = None;

        egui::SidePanel::right("macro_mcp_panel")
            .default_width(360.0)
            .min_width(310.0)
            .max_width(540.0)
            .resizable(true)
            .frame(frame)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Macros & MCP")
                            .font(FontId::new(14.0, semibold_family()))
                            .color(p.text_primary),
                    );
                    ui.add_space(6.0);
                    let macro_lbl = if self.saved_scripts.scripts.is_empty() {
                        "Macros".to_string()
                    } else {
                        format!("Macros ({})", self.saved_scripts.scripts.len())
                    };
                    if preset_btn(ui, &macro_lbl, self.macro_tab == MacroTab::Macros, &p).clicked()
                    {
                        self.macro_tab = MacroTab::Macros;
                    }
                    if preset_btn(ui, "MCP Server", self.macro_tab == MacroTab::Mcp, &p).clicked() {
                        self.macro_tab = MacroTab::Mcp;
                    }
                });
                ui.add_space(6.0);
                ui.separator();
                ui.add_space(8.0);

                match self.macro_tab {
                    MacroTab::Macros => {
                        self.render_macros_tab(ui, &p, ctx, &mut run_macro_req, &mut delete_idx);
                    }
                    MacroTab::Mcp => self.render_mcp_tab(ui, &p, ctx),
                }
            });

        if let Some(idx) = delete_idx {
            self.script_editor = None;
            self.saved_scripts.remove(idx);
            self.scripts_mtime = SavedScriptsStore::file_mtime();
        }
        if let Some(script) = run_macro_req {
            self.run_macro_script(script, ctx);
        }
    }

    fn render_macros_tab(
        &mut self,
        ui: &mut egui::Ui,
        p: &Palette,
        ctx: &egui::Context,
        run_macro_req: &mut Option<FleetScript>,
        delete_idx: &mut Option<usize>,
    ) {
        let (targets, target_lbl) = self.collect_macro_targets();
        let target_count = targets.len();

        ui.horizontal(|ui| {
            egui::ComboBox::from_id_salt("macro_target_combo")
                .selected_text(RichText::new(target_lbl).size(11.5))
                .width(126.0)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.macro_target_serial, None, "All / Selected");
                    for ser in &self.session_order {
                        if let Some(s) = self.sessions.get(ser) {
                            ui.selectable_value(
                                &mut self.macro_target_serial,
                                Some(ser.clone()),
                                format!("{} ({ser})", s.label),
                            );
                        }
                    }
                });

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let new_btn = egui::Button::new(
                    RichText::new("+ New")
                        .font(FontId::new(11.0, semibold_family()))
                        .color(p.accent_fg),
                )
                .fill(p.accent_bg);
                if ui.add(new_btn).clicked() {
                    let blank = FleetScript {
                        name: format!("Macro {}", self.saved_scripts.scripts.len() + 1),
                        description: "Open a URL on all devices".to_string(),
                        params: vec![ScriptParam {
                            key: "url".to_string(),
                            label: "Target URL".to_string(),
                            value: "https://example.com".to_string(),
                        }],
                        steps: vec![ScriptStep::OpenUrl {
                            url: "{{url}}".to_string(),
                        }],
                    };
                    let steps_json =
                        serde_json::to_string_pretty(&blank.steps).unwrap_or_else(|_| "[]".into());
                    self.saved_scripts.scripts.insert(0, blank.clone());
                    self.saved_scripts.save();
                    self.scripts_mtime = SavedScriptsStore::file_mtime();
                    self.script_editor = Some(ScriptEditDraft {
                        idx: 0,
                        name: blank.name,
                        description: blank.description,
                        params: blank.params,
                        steps_json,
                        error: None,
                    });
                }
                if ui
                    .small_button("Reload")
                    .on_hover_text("Reload macros from ai_scripts.json (syncs MCP changes)")
                    .clicked()
                {
                    self.force_reload_scripts(ctx);
                }
            });
        });

        if let Some((msg, is_err, at)) = self.macro_reload_notice.clone() {
            let ttl = if is_err {
                Duration::from_secs(8)
            } else {
                Duration::from_secs(4)
            };
            if at.elapsed() < ttl {
                ui.add_space(4.0);
                ui.add(
                    egui::Label::new(
                        RichText::new(msg)
                            .font(FontId::new(11.0, FontFamily::Monospace))
                            .color(if is_err { p.status_error } else { p.status_live }),
                    )
                    .wrap(),
                );
                ctx.request_repaint_after(ttl.saturating_sub(at.elapsed()));
            } else {
                self.macro_reload_notice = None;
            }
        }

        if self.macro_running || !self.macro_progress.is_empty() {
            ui.add_space(6.0);
            egui::Frame::new()
                .fill(p.elevated)
                .corner_radius(6.0)
                .stroke(Stroke::new(1.0, p.divider))
                .inner_margin(egui::Margin::same(8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    let total = self.macro_progress.len();
                    let ok_n = self
                        .macro_progress
                        .iter()
                        .filter(|d| d.state == DeviceRunState::Done)
                        .count();
                    let fail_n = self
                        .macro_progress
                        .iter()
                        .filter(|d| d.state == DeviceRunState::Failed)
                        .count();

                    ui.horizontal(|ui| {
                        let status_txt = if self.macro_running {
                            format!("Running '{}' ({ok_n}/{total})", self.macro_running_name)
                        } else if fail_n > 0 {
                            format!("'{}': {ok_n}/{total} ok, {fail_n} failed", self.macro_running_name)
                        } else {
                            format!("'{}': {ok_n}/{total} done", self.macro_running_name)
                        };
                        ui.label(
                            RichText::new(status_txt)
                                .font(FontId::new(11.0, FontFamily::Monospace))
                                .color(if fail_n > 0 {
                                    p.status_error
                                } else if self.macro_running {
                                    p.status_warn
                                } else {
                                    p.status_live
                                }),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if self.macro_running {
                                if ui.small_button("Stop").clicked() {
                                    self.stop_macro_runner();
                                }
                            } else if ui.small_button("Clear").clicked() {
                                self.macro_progress.clear();
                            }
                        });
                    });

                    for dev in &self.macro_progress {
                        let col = match dev.state {
                            DeviceRunState::Done => p.status_live,
                            DeviceRunState::Failed => p.status_error,
                            DeviceRunState::Running => p.status_warn,
                            DeviceRunState::Queued => p.text_secondary,
                        };
                        ui.horizontal(|ui| {
                            paint_status_dot(ui, col, true);
                            ui.label(
                                RichText::new(&dev.label)
                                    .font(FontId::new(11.0, semibold_family()))
                                    .color(p.text_primary),
                            );
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&dev.detail)
                                        .font(FontId::new(10.5, FontFamily::Monospace))
                                        .color(p.text_secondary),
                                )
                                .truncate(),
                            );
                        });
                    }
                });
        }

        ui.add_space(8.0);
        if self.saved_scripts.scripts.is_empty() {
            ui.add_space(16.0);
            ui.label(
                RichText::new("No macros yet")
                    .font(FontId::new(15.0, semibold_family()))
                    .color(p.text_primary),
            );
            ui.add_space(4.0);
            ui.add(
                egui::Label::new(
                    RichText::new(
                        "Open Focus on any phone and click Rec Macro, click + New, or let Antigravity / OpenBot / Claude save macros via MCP.",
                    )
                    .small()
                    .color(p.text_secondary),
                )
                .wrap(),
            );
            return;
        }

        let mut params_dirty = false;
        let mut start_edit_idx: Option<usize> = None;
        let mut commit_edit = false;
        let mut cancel_edit = false;

        egui::ScrollArea::vertical()
            .id_salt("macros_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for idx in 0..self.saved_scripts.scripts.len() {
                    let is_editing = self
                        .script_editor
                        .as_ref()
                        .map(|e| e.idx == idx)
                        .unwrap_or(false);

                    egui::Frame::new()
                        .fill(p.elevated)
                        .corner_radius(8.0)
                        .stroke(Stroke::new(
                            1.0,
                            if is_editing { p.selected_border } else { p.divider },
                        ))
                        .inner_margin(egui::Margin::same(10))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());

                            if is_editing {
                                if let Some(ed) = self.script_editor.as_mut() {
                                    ui.label(RichText::new("Macro Name").small().color(p.text_secondary));
                                    ui.add(
                                        egui::TextEdit::singleline(&mut ed.name)
                                            .desired_width(f32::INFINITY),
                                    );
                                    ui.add_space(4.0);
                                    ui.label(RichText::new("Description").small().color(p.text_secondary));
                                    ui.add(
                                        egui::TextEdit::singleline(&mut ed.description)
                                            .desired_width(f32::INFINITY),
                                    );
                                    ui.add_space(6.0);
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new("Parameters ({{key}})")
                                                .small()
                                                .color(p.text_secondary),
                                        );
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                if ui.small_button("+ Param").clicked() {
                                                    ed.params.push(ScriptParam {
                                                        key: format!("var{}", ed.params.len() + 1),
                                                        label: "Label".to_string(),
                                                        value: String::new(),
                                                    });
                                                }
                                            },
                                        );
                                    });
                                    let mut remove_param = None;
                                    for (p_idx, prm) in ed.params.iter_mut().enumerate() {
                                        ui.horizontal(|ui| {
                                            ui.add(
                                                egui::TextEdit::singleline(&mut prm.key)
                                                    .hint_text("key")
                                                    .font(FontId::new(10.5, FontFamily::Monospace))
                                                    .desired_width(64.0),
                                            );
                                            ui.add(
                                                egui::TextEdit::singleline(&mut prm.label)
                                                    .hint_text("Label")
                                                    .desired_width(76.0),
                                            );
                                            ui.add(
                                                egui::TextEdit::singleline(&mut prm.value)
                                                    .hint_text("default value")
                                                    .font(FontId::new(10.5, FontFamily::Monospace))
                                                    .desired_width(ui.available_width() - 28.0),
                                            );
                                            if ui.small_button("x").clicked() {
                                                remove_param = Some(p_idx);
                                            }
                                        });
                                    }
                                    if let Some(ri) = remove_param {
                                        ed.params.remove(ri);
                                    }

                                    ui.add_space(6.0);
                                    ui.label(RichText::new("Steps (JSON)").small().color(p.text_secondary));
                                    ui.add(
                                        egui::TextEdit::multiline(&mut ed.steps_json)
                                            .font(FontId::new(10.5, FontFamily::Monospace))
                                            .desired_rows(8)
                                            .desired_width(f32::INFINITY),
                                    );
                                    if let Some(err) = &ed.error {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(err).small().color(p.status_error),
                                            )
                                            .wrap(),
                                        );
                                    }
                                    ui.add_space(6.0);
                                    ui.horizontal(|ui| {
                                        let save_btn = egui::Button::new(
                                            RichText::new("Save Changes")
                                                .font(FontId::new(11.5, semibold_family()))
                                                .color(p.accent_fg),
                                        )
                                        .fill(p.accent_bg);
                                        if ui.add(save_btn).clicked() {
                                            commit_edit = true;
                                        }
                                        if ui.button("Cancel").clicked() {
                                            cancel_edit = true;
                                        }
                                    });
                                }
                            } else {
                                let script = &mut self.saved_scripts.scripts[idx];
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(&script.name)
                                            .font(FontId::new(13.0, semibold_family()))
                                            .color(p.text_primary),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui.small_button("Delete").clicked() {
                                                *delete_idx = Some(idx);
                                            }
                                            if ui.small_button("Edit").clicked() {
                                                start_edit_idx = Some(idx);
                                            }
                                            let can_run = !self.macro_running
                                                && (target_count > 0 || script.has_host_steps());
                                            let run_label =
                                                if script.has_host_steps() && target_count == 0 {
                                                    "Run (Host)".to_string()
                                                } else {
                                                    format!("Run ({target_count})")
                                                };
                                            let run_btn = egui::Button::new(
                                                RichText::new(run_label)
                                                    .font(FontId::new(11.5, semibold_family()))
                                                    .color(p.accent_fg),
                                            )
                                            .fill(p.accent_bg);
                                            if ui.add_enabled(can_run, run_btn).clicked() {
                                                *run_macro_req = Some(script.clone());
                                            }
                                        },
                                    );
                                });
                                if !script.description.is_empty() {
                                    ui.label(
                                        RichText::new(&script.description)
                                            .small()
                                            .color(p.text_secondary),
                                    );
                                }
                                if !script.params.is_empty() {
                                    ui.add_space(6.0);
                                    for prm in &mut script.params {
                                        let lbl = if prm.label.trim().is_empty() {
                                            prm.key.as_str()
                                        } else {
                                            prm.label.as_str()
                                        };
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                RichText::new(format!("{lbl}:"))
                                                    .small()
                                                    .color(p.text_secondary),
                                            );
                                            let resp = ui.add(
                                                egui::TextEdit::singleline(&mut prm.value)
                                                    .font(FontId::new(11.0, FontFamily::Monospace))
                                                    .desired_width(f32::INFINITY),
                                            );
                                            if resp.changed() {
                                                params_dirty = true;
                                            }
                                        });
                                    }
                                }
                                ui.add_space(4.0);
                                egui::CollapsingHeader::new(
                                    RichText::new(format!("Steps ({})", script.total_leaf_steps()))
                                        .font(FontId::new(11.0, FontFamily::Monospace))
                                        .color(p.text_secondary),
                                )
                                .id_salt(("saved_macro_steps", idx))
                                .show(ui, |ui| {
                                    for line in script.format_readable() {
                                        ui.label(
                                            RichText::new(line)
                                                .font(FontId::new(10.5, FontFamily::Monospace))
                                                .color(p.text_primary),
                                        );
                                    }
                                });
                            }
                        });
                    ui.add_space(8.0);
                }
            });

        if params_dirty {
            self.saved_scripts.save();
            self.scripts_mtime = SavedScriptsStore::file_mtime();
        }
        if cancel_edit {
            self.script_editor = None;
        }
        if let Some(idx) = start_edit_idx {
            if let Some(sc) = self.saved_scripts.scripts.get(idx) {
                let steps_json =
                    serde_json::to_string_pretty(&sc.steps).unwrap_or_else(|_| "[]".into());
                self.script_editor = Some(ScriptEditDraft {
                    idx,
                    name: sc.name.clone(),
                    description: sc.description.clone(),
                    params: sc.params.clone(),
                    steps_json,
                    error: None,
                });
            }
        }
        if commit_edit {
            if let Some(mut ed) = self.script_editor.take() {
                match serde_json::from_str::<Vec<ScriptStep>>(&ed.steps_json) {
                    Ok(steps) => {
                        if let Some(sc) = self.saved_scripts.scripts.get_mut(ed.idx) {
                            sc.name = if ed.name.trim().is_empty() {
                                "Untitled Macro".to_string()
                            } else {
                                ed.name.trim().to_string()
                            };
                            sc.description = ed.description.trim().to_string();
                            sc.params = ed
                                .params
                                .into_iter()
                                .filter(|p| !p.key.trim().is_empty())
                                .collect();
                            sc.steps = steps;
                            let saved_name = sc.name.clone();
                            self.saved_scripts.save();
                            self.scripts_mtime = SavedScriptsStore::file_mtime();
                            self.status_note = format!("Updated macro '{saved_name}'.");
                        }
                    }
                    Err(e) => {
                        ed.error = Some(format!("Invalid steps JSON: {e}"));
                        self.script_editor = Some(ed);
                    }
                }
            }
        }
    }

    fn render_mcp_tab(&mut self, ui: &mut egui::Ui, p: &Palette, ctx: &egui::Context) {
        let mcp_bin = if cfg!(windows) {
            "pongo-mcp.exe"
        } else {
            "pongo-mcp"
        };
        let exe_path = std::env::current_exe()
            .ok()
            .and_then(|pb| pb.parent().map(|d| d.join(mcp_bin)))
            .map(|pb| pb.to_string_lossy().into_owned())
            .unwrap_or_else(|| mcp_bin.to_string());
        let escaped_exe = exe_path.replace('\\', "\\\\");
        let mcp_json = format!(
            "{{\n  \"mcpServers\": {{\n    \"pongo\": {{\n      \"command\": \"{escaped_exe}\"\n    }}\n  }}\n}}"
        );

        egui::ScrollArea::vertical()
            .id_salt("mcp_tab_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                section_label(ui, "Connect Any AI Harness via MCP", p);
                ui.add_space(4.0);
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "Plug Pongo into Antigravity, OpenBot, Claude Code, Codex, or Cursor. The agent gets live PNG vision, UI trees, parallel fleet control, and shared access to your Macros tab.",
                        )
                        .small()
                        .color(p.text_secondary),
                    )
                    .wrap(),
                );
                ui.add_space(10.0);

                egui::Frame::new()
                    .fill(p.elevated)
                    .corner_radius(8.0)
                    .stroke(Stroke::new(1.0, p.divider))
                    .inner_margin(egui::Margin::same(10))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(
                            RichText::new("MCP Config (JSON)")
                                .font(FontId::new(11.5, semibold_family()))
                                .color(p.text_primary),
                        );
                        ui.add_space(4.0);
                        ui.add(
                            egui::Label::new(
                                RichText::new(&mcp_json)
                                    .font(FontId::new(10.5, FontFamily::Monospace))
                                    .color(p.text_primary),
                            )
                            .wrap(),
                        );
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            let copy_btn = egui::Button::new(
                                RichText::new("Copy MCP JSON")
                                    .font(FontId::new(11.5, semibold_family()))
                                    .color(p.accent_fg),
                            )
                            .fill(p.accent_bg);
                            if ui.add(copy_btn).clicked() {
                                ctx.copy_text(mcp_json.clone());
                                self.status_note = "Copied Pongo MCP JSON config to clipboard.".to_string();
                            }
                            if ui.button("Copy Command").clicked() {
                                ctx.copy_text(format!("\"{exe_path}\""));
                                self.status_note = "Copied pongo-mcp path to clipboard.".to_string();
                            }
                        });
                    });

                ui.add_space(12.0);
                section_label(ui, "Exposed MCP Tools (21)", p);
                ui.add_space(6.0);
                for (group, tools) in [
                    ("Eyes & Inspection", "list_devices, screenshot (PNG), get_ui_tree"),
                    ("Touch & Input", "tap, tap_text, tap_id, swipe, type_text, press_key"),
                    ("Navigation & Verify", "open_app, open_url, wait_text"),
                    ("ADB & Files", "adb_shell, adb_install, adb_push, adb_pull, adb_connect_tcp"),
                    ("Shared Macros", "list_macros, save_macro, run_macro, delete_macro"),
                ] {
                    ui.label(
                        RichText::new(group)
                            .font(FontId::new(11.5, semibold_family()))
                            .color(p.text_primary),
                    );
                    ui.add(
                        egui::Label::new(
                            RichText::new(tools)
                                .font(FontId::new(10.5, FontFamily::Monospace))
                                .color(p.text_secondary),
                        )
                        .wrap(),
                    );
                    ui.add_space(5.0);
                }
            });
    }

    fn render_bottom_bar(&mut self, ctx: &egui::Context) {
        if self.sessions.is_empty() {
            return;
        }
        let p = self.palette;
        let frame = egui::Frame::new()
            .fill(p.surface)
            .inner_margin(egui::Margin::symmetric(12, 6))
            .stroke(Stroke::new(1.0, p.divider));

        egui::TopBottomPanel::bottom("batch_bar")
            .frame(frame)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    if ui.button("Select All").clicked() {
                        self.selected = self.filtered_serials().into_iter().collect();
                    }
                    if !self.selected.is_empty() && ui.button("Clear").clicked() {
                        self.selected.clear();
                    }

                    let sel_text = if self.selected.is_empty() {
                        format!("Target: all ({})", self.sessions.len())
                    } else {
                        format!("Target: {} selected", self.selected.len())
                    };
                    ui.label(
                        RichText::new(sel_text)
                            .font(FontId::new(11.5, FontFamily::Monospace))
                            .color(p.text_secondary),
                    );

                    ui.separator();

                    if ui.button("Home").clicked() {
                        self.send_batch_key(AKEYCODE_HOME);
                    }
                    if ui.button("Back").clicked() {
                        self.send_batch_key(AKEYCODE_BACK);
                    }
                    if ui.button("Screen Off").clicked() {
                        self.send_batch_msg(ControlMsg::SetDisplayPower(false));
                    }
                    if ui.button("Screen On").clicked() {
                        self.send_batch_msg(ControlMsg::SetDisplayPower(true));
                    }
                    if ui.button("Rotate").clicked() {
                        self.send_batch_msg(ControlMsg::RotateDevice);
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(&self.status_note)
                                    .small()
                                    .color(p.text_secondary),
                            )
                            .truncate(),
                        );
                    });
                });
            });
    }

    fn render_grid(&mut self, ctx: &egui::Context) {
        let p = self.palette;
        let central_frame = egui::Frame::new()
            .fill(p.canvas)
            .inner_margin(egui::Margin::same(12));

        egui::CentralPanel::default()
            .frame(central_frame)
            .show(ctx, |ui| {
                if self.session_order.is_empty() {
                    self.render_empty_state(ui, ctx);
                    return;
                }

                let filtered = self.filtered_serials();
                if filtered.is_empty() {
                    ui.vertical_centered(|ui| {
                        ui.add_space(72.0);
                        ui.label(
                            RichText::new("No devices match this filter")
                                .font(FontId::new(16.0, semibold_family()))
                                .color(p.text_primary),
                        );
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new("Adjust the search query or switch back to All.")
                                .color(p.text_secondary),
                        );
                        ui.add_space(12.0);
                        if ui.button("Reset Filter").clicked() {
                            self.filter = DeviceFilter::All;
                            self.search_query.clear();
                        }
                    });
                    return;
                }

                let spacing = 10.0;
                let avail_w = ui.available_width().max(self.tile_width);
                let cols = ((avail_w + spacing) / (self.tile_width + spacing))
                    .floor()
                    .max(1.0) as usize;
                let card_w = self.tile_width;
                let header_h = 28.0;
                let fixed_video_h = ((card_w - 10.0) * (16.0 / 9.0)).round();
                let card_h = fixed_video_h + header_h + 14.0;
                let row_stride = card_h + spacing;
                let total_rows = filtered.len().div_ceil(cols);

                let mut to_disconnect = None;
                let mut to_focus = None;
                let mut to_retry = None;
                let mut events = Vec::new();
                let mut active_ptr = self.active_pointer.clone();
                let mut visible_now = HashSet::new();

                if let Some(focus) = &self.focus {
                    visible_now.insert(focus.serial.clone());
                }

                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .drag_to_scroll(false)
                    .show_rows(ui, row_stride, total_rows, |ui, row_range| {
                        for row_idx in row_range {
                            let start = row_idx * cols;
                            let end = (start + cols).min(filtered.len());
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing = Vec2::new(spacing, spacing);
                                for serial in &filtered[start..end] {
                                    let Some(session) = self.sessions.get(serial) else {
                                        continue;
                                    };
                                    visible_now.insert(serial.clone());
                                    let stats = session.stats.lock().ok().map(|s| s.clone());
                                    let is_selected = self.selected.contains(serial);

                                    let (card_rect, _) = ui.allocate_exact_size(
                                        Vec2::new(card_w, card_h),
                                        Sense::empty(),
                                    );

                                    let bg = if is_selected {
                                        p.selected_bg
                                    } else {
                                        p.surface
                                    };
                                    let border = if is_selected {
                                        Stroke::new(2.0, p.selected_border)
                                    } else {
                                        Stroke::new(1.0, p.divider)
                                    };
                                    ui.painter().rect(
                                        card_rect,
                                        6.0,
                                        bg,
                                        border,
                                        egui::StrokeKind::Inside,
                                    );

                                    let header_rect = egui::Rect::from_min_size(
                                        card_rect.min + Vec2::new(5.0, 4.0),
                                        Vec2::new(card_w - 10.0, header_h),
                                    );
                                    let mut header_ui =
                                        ui.new_child(egui::UiBuilder::new().max_rect(header_rect));
                                    header_ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 5.0;
                                        let mut checked = is_selected;
                                        if ui.checkbox(&mut checked, "").changed() {
                                            if checked {
                                                self.selected.insert(serial.clone());
                                            } else {
                                                self.selected.remove(serial);
                                            }
                                        }

                                        let (dot_color, dot_filled, badge) =
                                            match stats.as_ref().map(|s| &s.status) {
                                                Some(SessionStatus::Streaming) => {
                                                    let s = stats.as_ref().unwrap();
                                                    let mode = if s.hw_decode { "HW" } else { "SW" };
                                                    (p.status_live, true, format!("{:.0}f {mode}", s.fps))
                                                }
                                                Some(SessionStatus::Connecting) => {
                                                    (p.status_warn, true, "init".to_string())
                                                }
                                                Some(SessionStatus::Error(_)) => {
                                                    (p.status_error, true, "err".to_string())
                                                }
                                                _ => (p.text_secondary, false, "idle".to_string()),
                                            };
                                        paint_status_dot(ui, dot_color, dot_filled);

                                        let title = stats
                                            .as_ref()
                                            .map(|s| s.device_name.as_str())
                                            .unwrap_or(&session.label);
                                        let has_net = self.net_relays.contains_key(serial);
                                        let right_reserved = if has_net { 112.0 } else { 84.0 };
                                        let title_w =
                                            (ui.available_width() - right_reserved).max(28.0);
                                        ui.add_sized(
                                            Vec2::new(title_w, 18.0),
                                            egui::Label::new(
                                                RichText::new(title)
                                                    .font(FontId::new(11.5, semibold_family()))
                                                    .color(p.text_primary),
                                            )
                                            .truncate(),
                                        );

                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                ui.spacing_mut().item_spacing.x = 2.0;
                                                if icon_button_close(ui, &p, "Disconnect").clicked()
                                                {
                                                    to_disconnect = Some(serial.clone());
                                                }
                                                if icon_button_expand(ui, &p, "Open Focus view")
                                                    .clicked()
                                                {
                                                    to_focus = Some(serial.clone());
                                                }
                                                ui.label(
                                                    RichText::new(badge)
                                                        .font(FontId::new(
                                                            10.5,
                                                            FontFamily::Monospace,
                                                        ))
                                                        .color(p.text_secondary),
                                                );
                                                if let Some(relay) = self.net_relays.get(serial) {
                                                    let connected = relay
                                                        .stats
                                                        .lock()
                                                        .map(|s| s.tunnel_connected)
                                                        .unwrap_or(false);
                                                    let (net_txt, net_col) = if connected {
                                                        ("NET", p.status_live)
                                                    } else {
                                                        ("NET?", p.status_warn)
                                                    };
                                                    ui.label(
                                                        RichText::new(net_txt)
                                                            .font(FontId::new(
                                                                10.0,
                                                                FontFamily::Monospace,
                                                            ))
                                                            .color(net_col),
                                                    );
                                                }
                                            },
                                        );
                                    });

                                    let (w_px, h_px) = stats
                                        .as_ref()
                                        .map(|s| (s.width, s.height))
                                        .unwrap_or((0, 0));
                                    let max_w = card_w - 10.0;
                                    let max_h = fixed_video_h;
                                    let (draw_w, draw_h) = if w_px > 0 && h_px > 0 {
                                        let aspect = h_px as f32 / w_px as f32;
                                        let mut dw = max_w;
                                        let mut dh = dw * aspect;
                                        if dh > max_h {
                                            dh = max_h;
                                            dw = dh / aspect;
                                        }
                                        (dw, dh)
                                    } else {
                                        (max_w, max_h)
                                    };
                                    let video_origin = card_rect.min
                                        + Vec2::new(
                                            5.0 + (max_w - draw_w) * 0.5,
                                            header_h + 7.0 + (max_h - draw_h) * 0.5,
                                        );
                                    let video_rect = egui::Rect::from_min_size(
                                        video_origin,
                                        Vec2::new(draw_w, draw_h),
                                    );

                                    let retry_clicked = paint_video_surface(
                                        ui,
                                        "grid",
                                        serial,
                                        &session.frame,
                                        video_rect,
                                        &stats,
                                        &p,
                                        &self.nv12_renderer,
                                        &mut active_ptr,
                                        &mut events,
                                    );
                                    if retry_clicked {
                                        to_retry = Some(serial.clone());
                                    }
                                }
                            });
                            ui.add_space(spacing);
                        }
                    });

                for (serial, session) in &self.sessions {
                    session.set_paused(!visible_now.contains(serial));
                }
                self.visible_serials = visible_now;

                self.active_pointer = active_ptr;
                self.dispatch_video_events(events);

                if let Some(serial) = to_retry {
                    self.reconnect_session(&serial, self.profile, ctx);
                }
                if let Some(serial) = to_disconnect {
                    self.disconnect_device(&serial, true);
                }
                if let Some(serial) = to_focus {
                    let proxy_input = self
                        .device_proxies
                        .get(&serial)
                        .cloned()
                        .unwrap_or_default();
                    self.focus = Some(FocusState {
                        serial,
                        boosted: false,
                        input_text: String::new(),
                        proxy_input,
                    });
                }
            });
    }

    fn render_empty_state(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let p = self.palette;
        ui.vertical_centered(|ui| {
            ui.add_space(56.0);
            if let Some(logo) = &self.logo_texture {
                ui.add(egui::Image::new(logo).fit_to_exact_size(Vec2::splat(68.0)));
                ui.add_space(12.0);
            }
            ui.label(
                RichText::new("No phones connected yet")
                    .font(FontId::new(20.0, semibold_family()))
                    .color(p.text_primary),
            );
            ui.add_space(6.0);
            ui.label(
                RichText::new(
                    "Plug in an Android device with USB debugging enabled, or connect over TCP/IP from the left rail.",
                )
                .color(p.text_secondary),
            );
            ui.add_space(16.0);

            ui.horizontal(|ui| {
                let total_w = 270.0;
                let pad = ((ui.available_width() - total_w) * 0.5).max(0.0);
                ui.add_space(pad);

                let primary_btn = egui::Button::new(
                    RichText::new("Scan & Connect USB")
                        .font(FontId::new(13.0, semibold_family()))
                        .color(p.accent_fg),
                )
                .fill(p.accent_bg)
                .stroke(Stroke::new(1.0, p.accent_bg));
                if ui.add(primary_btn).clicked() {
                    self.connect_all_adb(ctx);
                }

                if ui.button("Restart ADB").clicked() {
                    self.restart_adb_async(ctx);
                }
            });

            if !self.status_note.is_empty() {
                ui.add_space(10.0);
                ui.label(
                    RichText::new(&self.status_note)
                        .font(FontId::new(11.5, FontFamily::Monospace))
                        .color(p.text_secondary),
                );
            }

            if !self.discovered.is_empty() {
                ui.add_space(24.0);
                let mut to_mirror = None;
                egui::Frame::new()
                    .fill(p.surface)
                    .corner_radius(6.0)
                    .stroke(Stroke::new(1.0, p.divider))
                    .inner_margin(egui::Margin::same(12))
                    .show(ui, |ui| {
                        ui.set_max_width(420.0);
                        section_label(ui, "Detected ADB Devices", &p);
                        ui.add_space(6.0);
                        for dev in &self.discovered {
                            ui.horizontal(|ui| {
                                let ready = dev.state == "device";
                                paint_status_dot(
                                    ui,
                                    if ready { p.status_live } else { p.status_warn },
                                    true,
                                );
                                ui.label(
                                    RichText::new(&dev.model)
                                        .font(FontId::new(13.0, semibold_family())),
                                );
                                ui.label(
                                    RichText::new(format!("{} [{}]", dev.serial, dev.state))
                                        .font(FontId::new(11.5, FontFamily::Monospace))
                                        .color(p.text_secondary),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ready && ui.button("Mirror").clicked() {
                                            to_mirror =
                                                Some((dev.serial.clone(), dev.model.clone()));
                                        }
                                    },
                                );
                            });
                        }
                    });
                if let Some((serial, model)) = to_mirror {
                    self.connect_single_adb(serial, model, ctx);
                }
            }
        });
    }

    fn dispatch_video_events(&self, events: Vec<VideoEvent>) {
        for ev in events {
            match ev {
                VideoEvent::BackOrWake { serial } => {
                    for target in self.sync_targets(&serial) {
                        if let Some(dev) = self.sessions.get(&target) {
                            dev.send_control(ControlMsg::BackOrScreenOn {
                                action: AKEY_EVENT_ACTION_DOWN,
                            });
                            dev.send_control(ControlMsg::BackOrScreenOn {
                                action: AKEY_EVENT_ACTION_UP,
                            });
                        }
                    }
                }
                VideoEvent::Touch {
                    serial,
                    action,
                    nx,
                    ny,
                    pressure,
                } => {
                    self.send_normalized_touch(&serial, action, nx, ny, pressure);
                }
                VideoEvent::Scroll {
                    serial,
                    nx,
                    ny,
                    vscroll,
                } => {
                    self.send_normalized_scroll(&serial, nx, ny, vscroll);
                }
            }
        }
    }

    fn render_focus_modal(&mut self, ctx: &egui::Context) {
        let Some(focus) = self.focus.as_ref() else {
            return;
        };
        let p = self.palette;
        let serial = focus.serial.clone();
        let mut boosted = focus.boosted;
        let mut input_text = focus.input_text.clone();
        let mut proxy_input = focus.proxy_input.clone();
        let mut open = true;
        let mut toggle_boost = false;
        let mut toggle_usb_net = false;
        let mut save_proxy = false;
        let net_active = self.net_relays.contains_key(&serial);
        let net_stats = self
            .net_relays
            .get(&serial)
            .and_then(|r| r.stats.lock().ok().map(|s| s.clone()));

        let Some(device_title) = self.sessions.get(&serial).map(|s| {
            s.stats
                .lock()
                .ok()
                .map(|st| st.device_name.clone())
                .unwrap_or_else(|| s.label.clone())
        }) else {
            self.focus = None;
            return;
        };

        let mut focus_events = Vec::new();
        let mut active_ptr = self.active_pointer.clone();
        let mut retry_clicked = false;
        let mut rec_action: Option<&'static str> = None;
        let mut recorded_keys: Vec<&'static str> = Vec::new();
        let mut recorded_texts: Vec<String> = Vec::new();

        let is_recording_this = self
            .focus_recorder
            .as_ref()
            .map(|r| r.serial == serial)
            .unwrap_or(false);
        let rec_step_count = self
            .focus_recorder
            .as_ref()
            .filter(|r| r.serial == serial)
            .map(|r| r.steps.len())
            .unwrap_or(0);

        egui::Window::new(format!("Focus: {device_title}"))
            .open(&mut open)
            .resizable(true)
            .default_size([460.0, 740.0])
            .show(ctx, |ui| {
                let avail = ui.available_size();
                let side_w = 108.0;
                let text_bar_h = 34.0;
                let video_area_w = (avail.x - side_w - 12.0).max(160.0);
                let video_area_h = (avail.y - text_bar_h - 10.0).max(200.0);

                ui.horizontal_top(|ui| {
                    if let Some(session) = self.sessions.get(&serial) {
                        session.set_paused(false);
                        let stats = session.stats.lock().ok().map(|s| s.clone());
                        let (w_px, h_px) = stats
                            .as_ref()
                            .map(|s| (s.width, s.height))
                            .unwrap_or((0, 0));
                        let aspect = if w_px > 0 && h_px > 0 {
                            h_px as f32 / w_px as f32
                        } else {
                            16.0 / 9.0
                        };
                        let mut draw_w = video_area_w;
                        let mut draw_h = draw_w * aspect;
                        if draw_h > video_area_h {
                            draw_h = video_area_h;
                            draw_w = draw_h / aspect;
                        }
                        let (rect, _) =
                            ui.allocate_exact_size(Vec2::new(draw_w, draw_h), Sense::empty());
                        retry_clicked = paint_video_surface(
                            ui,
                            "focus",
                            &serial,
                            &session.frame,
                            rect,
                            &stats,
                            &p,
                            &self.nv12_renderer,
                            &mut active_ptr,
                            &mut focus_events,
                        );
                    }

                    ui.vertical(|ui| {
                        ui.set_width(side_w);
                        let label = if boosted {
                            "Grid Profile"
                        } else {
                            "Boost 720p"
                        };
                        let boost_btn = egui::Button::new(
                            RichText::new(label)
                                .font(FontId::new(12.0, semibold_family()))
                                .color(if boosted { p.accent_fg } else { p.text_primary }),
                        )
                        .fill(if boosted { p.accent_bg } else { p.elevated })
                        .min_size(Vec2::new(side_w, 28.0));
                        if ui.add(boost_btn).clicked() {
                            toggle_boost = true;
                        }
                        ui.add_space(6.0);

                        if is_recording_this {
                            let stop_btn = egui::Button::new(
                                RichText::new(format!("Save Macro ({rec_step_count})"))
                                    .font(FontId::new(11.0, semibold_family()))
                                    .color(p.accent_fg),
                            )
                            .fill(p.status_error)
                            .min_size(Vec2::new(side_w, 26.0));
                            if ui.add(stop_btn).clicked() {
                                rec_action = Some("save");
                            }
                            if ui
                                .add_sized(Vec2::new(side_w, 22.0), egui::Button::new("Cancel Rec"))
                                .clicked()
                            {
                                rec_action = Some("cancel");
                            }
                        } else {
                            let rec_btn = egui::Button::new(
                                RichText::new("Rec Macro")
                                    .font(FontId::new(11.5, semibold_family()))
                                    .color(p.text_primary),
                            )
                            .fill(p.elevated)
                            .stroke(Stroke::new(1.0, p.border))
                            .min_size(Vec2::new(side_w, 26.0));
                            if ui
                                .add(rec_btn)
                                .on_hover_text("Record taps, swipes, keys, and text into Scripts")
                                .clicked()
                            {
                                rec_action = Some("start");
                            }
                        }
                        ui.add_space(6.0);

                        for (label, keycode, key_name) in [
                            ("Home", AKEYCODE_HOME, "HOME"),
                            ("Back", AKEYCODE_BACK, "BACK"),
                            ("Recents", AKEYCODE_APP_SWITCH, "RECENTS"),
                            ("Power", AKEYCODE_POWER, "POWER"),
                            ("Enter", AKEYCODE_ENTER, "ENTER"),
                            ("Delete", AKEYCODE_DEL, "DEL"),
                        ] {
                            if ui
                                .add_sized(Vec2::new(side_w, 26.0), egui::Button::new(label))
                                .clicked()
                            {
                                if is_recording_this {
                                    recorded_keys.push(key_name);
                                }
                                for t in self.sync_targets(&serial) {
                                    if let Some(s) = self.sessions.get(&t) {
                                        for msg in ControlMsg::key_tap(keycode) {
                                            s.send_control(msg);
                                        }
                                    }
                                }
                            }
                        }

                        ui.add_space(4.0);
                        if ui
                            .add_sized(Vec2::new(side_w, 26.0), egui::Button::new("Rotate"))
                            .clicked()
                        {
                            for t in self.sync_targets(&serial) {
                                if let Some(s) = self.sessions.get(&t) {
                                    s.send_control(ControlMsg::RotateDevice);
                                }
                            }
                        }
                        if ui
                            .add_sized(Vec2::new(side_w, 26.0), egui::Button::new("Screen Off"))
                            .clicked()
                        {
                            for t in self.sync_targets(&serial) {
                                if let Some(s) = self.sessions.get(&t) {
                                    s.send_control(ControlMsg::SetDisplayPower(false));
                                }
                            }
                        }
                        if ui
                            .add_sized(Vec2::new(side_w, 26.0), egui::Button::new("Screen On"))
                            .clicked()
                        {
                            for t in self.sync_targets(&serial) {
                                if let Some(s) = self.sessions.get(&t) {
                                    s.send_control(ControlMsg::SetDisplayPower(true));
                                }
                            }
                        }

                        ui.add_space(8.0);
                        ui.separator();
                        ui.add_space(4.0);
                        let net_label = if net_active { "USB Net: ON" } else { "USB Net: OFF" };
                        let net_btn = egui::Button::new(
                            RichText::new(net_label)
                                .font(FontId::new(11.5, semibold_family()))
                                .color(if net_active { p.accent_fg } else { p.text_primary }),
                        )
                        .fill(if net_active { p.accent_bg } else { p.elevated })
                        .min_size(Vec2::new(side_w, 26.0));
                        if ui.add(net_btn).clicked() {
                            toggle_usb_net = true;
                        }
                        if let Some(ns) = &net_stats {
                            let state_txt = if ns.tunnel_connected { "Live" } else { "Tap OK" };
                            ui.label(
                                RichText::new(format!(
                                    "{state_txt}\nTX {} / RX {}",
                                    format_bytes(ns.tx_bytes),
                                    format_bytes(ns.rx_bytes)
                                ))
                                .font(FontId::new(10.0, FontFamily::Monospace))
                                .color(p.text_secondary),
                            );
                        }
                        ui.add(
                            egui::TextEdit::singleline(&mut proxy_input)
                                .hint_text("SOCKS5 (Direct)")
                                .font(FontId::new(10.5, FontFamily::Monospace))
                                .desired_width(side_w),
                        );
                        if ui
                            .add_sized(Vec2::new(side_w, 22.0), egui::Button::new("Set Proxy"))
                            .clicked()
                        {
                            save_proxy = true;
                        }

                        ui.add_space(8.0);
                        ui.label(
                            RichText::new("Press Esc to close")
                                .small()
                                .color(p.text_secondary),
                        );
                    });
                });

                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut input_text)
                            .hint_text("Type text and press Enter to inject...")
                            .desired_width(ui.available_width() - 68.0),
                    );
                    let submit = (resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)))
                        || ui.button("Send").clicked();
                    if submit && !input_text.is_empty() {
                        if is_recording_this {
                            recorded_texts.push(input_text.clone());
                        }
                        for t in self.sync_targets(&serial) {
                            if let Some(s) = self.sessions.get(&t) {
                                s.send_control(ControlMsg::InjectText(input_text.clone()));
                            }
                        }
                        input_text.clear();
                        resp.request_focus();
                    }
                });
            });

        self.active_pointer = active_ptr;
        if let Some(rec) = self.focus_recorder.as_mut() {
            if rec.serial == serial {
                for ev in &focus_events {
                    match ev {
                        VideoEvent::Touch {
                            serial: ev_ser,
                            action,
                            nx,
                            ny,
                            ..
                        } if ev_ser == &serial => {
                            rec.record_touch(*action, *nx, *ny);
                        }
                        VideoEvent::BackOrWake { serial: ev_ser } if ev_ser == &serial => {
                            rec.push_step(ScriptStep::Key {
                                key: "BACK".to_string(),
                            });
                        }
                        _ => {}
                    }
                }
                for k in recorded_keys {
                    rec.push_step(ScriptStep::Key { key: k.to_string() });
                }
                for txt in recorded_texts {
                    rec.push_step(ScriptStep::Type { text: txt });
                }
            }
        }
        self.dispatch_video_events(focus_events);

        match rec_action {
            Some("start") => {
                let name = format!("Recorded Macro {}", self.saved_scripts.scripts.len() + 1);
                self.focus_recorder = Some(FocusMacroRecorder::new(serial.clone(), name));
                self.status_note =
                    format!("Recording macro on {device_title}... Tap, swipe, or type now.");
            }
            Some("cancel") => {
                self.focus_recorder = None;
                self.status_note = "Macro recording cancelled.".to_string();
            }
            Some("save") => {
                if let Some(rec) = self.focus_recorder.take() {
                    if rec.steps.is_empty() {
                        self.status_note = "No actions recorded; macro not saved.".to_string();
                    } else {
                        let count = rec.steps.len();
                        let saved_name = rec.name.clone();
                        let script = FleetScript {
                            name: rec.name,
                            description: format!("Recorded from {device_title} ({count} steps)"),
                            params: Vec::new(),
                            steps: rec.steps,
                        };
                        self.saved_scripts.upsert(script);
                        self.scripts_mtime = SavedScriptsStore::file_mtime();
                        self.macro_panel_open = true;
                        self.macro_tab = MacroTab::Macros;
                        self.status_note = format!(
                            "Saved '{saved_name}' ({count} steps) to Macros tab."
                        );
                    }
                }
            }
            _ => {}
        }

        if retry_clicked {
            self.reconnect_session(&serial, self.profile, ctx);
        }

        if toggle_boost {
            boosted = !boosted;
            let target_profile = if boosted {
                StreamProfile::focus()
            } else {
                self.profile
            };
            self.reconnect_session(&serial, target_profile, ctx);
        }

        if toggle_usb_net {
            if net_active {
                self.stop_usb_net_for(&serial);
                self.status_note = format!("{serial}: USB Internet stopped.");
            } else {
                self.start_usb_net_for(&serial, ctx);
                self.status_note = format!("{serial}: Starting USB Internet...");
            }
        }

        if save_proxy {
            match ProxyConfig::parse(&proxy_input) {
                Ok(cfg) => {
                    if proxy_input.trim().is_empty() {
                        self.device_proxies.remove(&serial);
                    } else {
                        self.device_proxies
                            .insert(serial.clone(), proxy_input.trim().to_string());
                    }
                    if let Some(relay) = self.net_relays.get(&serial) {
                        relay.set_proxy(cfg);
                    }
                    self.status_note = format!("{serial}: Proxy updated.");
                }
                Err(err) => self.status_note = format!("{serial}: {err}"),
            }
        }

        if open {
            self.focus = Some(FocusState {
                serial,
                boosted,
                input_text,
                proxy_input,
            });
        } else {
            if boosted {
                self.reconnect_session(&serial, self.profile, ctx);
            }
            self.focus = None;
        }
    }
}

fn format_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1}M", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.0}K", bytes as f64 / 1024.0)
    } else {
        format!("{bytes}B")
    }
}

fn section_label(ui: &mut egui::Ui, text: &str, p: &Palette) {
    ui.label(
        RichText::new(text)
            .font(FontId::new(12.5, semibold_family()))
            .color(p.text_primary),
    );
}

fn preset_btn(ui: &mut egui::Ui, label: &str, active: bool, p: &Palette) -> egui::Response {
    let btn = egui::Button::new(
        RichText::new(label)
            .size(11.5)
            .color(if active { p.accent_fg } else { p.text_primary }),
    )
    .fill(if active { p.accent_bg } else { p.elevated })
    .stroke(Stroke::new(1.0, if active { p.accent_bg } else { p.border }));
    ui.add(btn)
}

#[allow(clippy::too_many_arguments)]
fn paint_video_surface(
    ui: &mut egui::Ui,
    surface_tag: &str,
    serial: &str,
    frame: &Arc<Mutex<FrameSlot>>,
    video_rect: egui::Rect,
    stats: &Option<crate::device::SessionStats>,
    p: &Palette,
    nv12_renderer: &Option<Arc<Mutex<Nv12Renderer>>>,
    active_pointer: &mut Option<ActivePointer>,
    events: &mut Vec<VideoEvent>,
) -> bool {
    ui.painter().rect_filled(video_rect, 4.0, p.video_bg);

    let has_frame = frame
        .lock()
        .map(|f| f.width >= 2 && f.height >= 2 && !f.y_plane.is_empty())
        .unwrap_or(false);

    let mut retry_clicked = false;

    let is_err_state = stats
        .as_ref()
        .map(|s| matches!(s.status, SessionStatus::Error(_)))
        .unwrap_or(false);

    if has_frame && !is_err_state {
        if let Some(renderer) = nv12_renderer {
            ui.painter().add(make_nv12_paint_callback(
                video_rect,
                serial.to_string(),
                Arc::clone(frame),
                Arc::clone(renderer),
            ));
        }
    } else if let Some(s) = stats {
        let is_err = matches!(s.status, SessionStatus::Error(_));
        let msg = match &s.status {
            SessionStatus::Error(err) => err.clone(),
            SessionStatus::Connecting => "Starting stream...".to_string(),
            SessionStatus::Paused => "Paused (off-screen)".to_string(),
            SessionStatus::Streaming if s.width > 0 && s.height > 0 => {
                format!("Connected ({}x{})\nWaiting for frame...", s.width, s.height)
            }
            _ => "Waiting for frame...".to_string(),
        };
        let text_rect = video_rect.shrink(10.0);
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(text_rect));
        child.vertical_centered(|ui| {
            ui.add_space((text_rect.height() * 0.35).max(8.0));
            ui.add(
                egui::Label::new(
                    RichText::new(msg).small().color(if is_err {
                        Color32::from_rgb(0xFC, 0xA5, 0xA5)
                    } else {
                        Color32::from_rgb(0xD8, 0xCF, 0xC8)
                    }),
                )
                .wrap(),
            );
            if is_err {
                ui.add_space(8.0);
                if ui.button("Retry").clicked() {
                    retry_clicked = true;
                }
            }
        });
    }

    let surface_id = ui.id().with(("video", surface_tag, serial));
    let response = ui.interact(video_rect, surface_id, Sense::click_and_drag());

    if response.secondary_clicked() {
        events.push(VideoEvent::BackOrWake {
            serial: serial.to_string(),
        });
    }

    let (primary_pressed, primary_down, latest_pos, scroll_y) = ui.input(|i| {
        (
            i.pointer.primary_pressed(),
            i.pointer.primary_down(),
            i.pointer.interact_pos().or_else(|| i.pointer.latest_pos()),
            i.smooth_scroll_delta.y,
        )
    });

    let norm_from = |pos: egui::Pos2| -> (f32, f32) {
        let nx = ((pos.x - video_rect.min.x) / video_rect.width().max(1.0)).clamp(0.0, 1.0);
        let ny = ((pos.y - video_rect.min.y) / video_rect.height().max(1.0)).clamp(0.0, 1.0);
        (nx, ny)
    };

    let is_active = active_pointer
        .as_ref()
        .map(|ptr| ptr.surface_id == surface_id)
        .unwrap_or(false);

    if active_pointer.is_none()
        && ((response.hovered() && primary_pressed)
            || response.drag_started_by(egui::PointerButton::Primary))
    {
        if let Some(pos) = latest_pos {
            let (nx, ny) = norm_from(pos);
            *active_pointer = Some(ActivePointer {
                surface_id,
                serial: serial.to_string(),
                last_nx: nx,
                last_ny: ny,
            });
            events.push(VideoEvent::Touch {
                serial: serial.to_string(),
                action: AMOTION_EVENT_ACTION_DOWN,
                nx,
                ny,
                pressure: 1.0,
            });
        }
    } else if is_active {
        if primary_down {
            if let Some(pos) = latest_pos {
                let (nx, ny) = norm_from(pos);
                if let Some(ptr) = active_pointer.as_mut() {
                    if (nx - ptr.last_nx).abs() > 0.001 || (ny - ptr.last_ny).abs() > 0.001 {
                        ptr.last_nx = nx;
                        ptr.last_ny = ny;
                        events.push(VideoEvent::Touch {
                            serial: serial.to_string(),
                            action: AMOTION_EVENT_ACTION_MOVE,
                            nx,
                            ny,
                            pressure: 1.0,
                        });
                    }
                }
            }
        } else if let Some(ptr) = active_pointer.take() {
            let (nx, ny) = latest_pos
                .map(norm_from)
                .unwrap_or((ptr.last_nx, ptr.last_ny));
            events.push(VideoEvent::Touch {
                serial: serial.to_string(),
                action: AMOTION_EVENT_ACTION_UP,
                nx,
                ny,
                pressure: 0.0,
            });
        }
    }

    if response.hovered() && scroll_y.abs() > 0.5 {
        if let Some(pos) = latest_pos {
            let (nx, ny) = norm_from(pos);
            events.push(VideoEvent::Scroll {
                serial: serial.to_string(),
                nx,
                ny,
                vscroll: (scroll_y / 30.0).clamp(-16.0, 16.0),
            });
        }
    }

    retry_clicked
}

impl eframe::App for PongoApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.handle_shortcuts(ctx);
        self.process_adb_updates(ctx);

        if self.last_metrics_poll.elapsed() >= Duration::from_secs(1) {
            self.ram_mb = metrics::process_memory_mb();
            self.last_metrics_poll = Instant::now();
            self.prune_gpu_textures();
            self.reload_scripts_if_changed();
        }

        self.render_top_bar(ctx);
        self.render_left_rail(ctx);
        self.render_macro_mcp_panel(ctx);
        self.render_bottom_bar(ctx);
        self.render_grid(ctx);
        self.render_focus_modal(ctx);

        if self.active_pointer.is_some() && !ctx.input(|i| i.pointer.primary_down()) {
            if let Some(ptr) = self.active_pointer.take() {
                self.send_normalized_touch(
                    &ptr.serial,
                    AMOTION_EVENT_ACTION_UP,
                    ptr.last_nx,
                    ptr.last_ny,
                    0.0,
                );
            }
        }
    }
}
