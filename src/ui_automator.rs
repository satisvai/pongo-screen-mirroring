use crate::adb;
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const MAX_ELEMENTS_IN_DUMP: usize = 120;
const HOST_CMD_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FleetDeviceInfo {
    pub serial: String,
    pub label: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiElement {
    pub id: usize,
    pub text: String,
    pub content_desc: String,
    pub resource_id: String,
    pub clickable: bool,
    pub scrollable: bool,
    pub center_x: i32,
    pub center_y: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScriptParam {
    pub key: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub value: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FleetScript {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub params: Vec<ScriptParam>,
    pub steps: Vec<ScriptStep>,
}

impl FleetScript {
    pub fn total_leaf_steps(&self) -> usize {
        count_steps(&self.steps)
    }

    pub fn has_host_steps(&self) -> bool {
        self.steps.iter().any(is_host_step)
    }

    pub fn format_readable(&self) -> Vec<String> {
        let mut lines = Vec::new();
        format_steps_recursive(&self.steps, 0, &mut lines);
        lines
    }
}

fn count_steps(steps: &[ScriptStep]) -> usize {
    steps
        .iter()
        .map(|s| match s {
            ScriptStep::Repeat { times, steps } => (*times).min(50) * count_steps(steps).max(1),
            _ => 1,
        })
        .sum()
}

fn format_steps_recursive(steps: &[ScriptStep], indent: usize, out: &mut Vec<String>) {
    let pad = "  ".repeat(indent);
    for (idx, step) in steps.iter().enumerate() {
        let num = idx + 1;
        match step {
            ScriptStep::HostShell { cmd, .. } => out.push(format!("{pad}{num}. [HOST] `{cmd}`")),
            ScriptStep::HostScript { filename, run, .. } => {
                let act = if *run { "write & run" } else { "write" };
                out.push(format!("{pad}{num}. [HOST] {act} `{filename}`"));
            }
            ScriptStep::AdbInstall { apk_path } => {
                out.push(format!("{pad}{num}. adb_install `{apk_path}`"));
            }
            ScriptStep::AdbPush {
                local_path,
                remote_path,
            } => out.push(format!("{pad}{num}. adb_push `{local_path}` -> `{remote_path}`")),
            ScriptStep::AdbPull {
                remote_path,
                local_dir,
            } => out.push(format!("{pad}{num}. adb_pull `{remote_path}` -> `{local_dir}`")),
            ScriptStep::OpenApp { package } => out.push(format!("{pad}{num}. open_app {package}")),
            ScriptStep::OpenUrl { url } => out.push(format!("{pad}{num}. open_url {url}")),
            ScriptStep::Shell { cmd } => out.push(format!("{pad}{num}. shell `{cmd}`")),
            ScriptStep::TapText {
                text, optional, ..
            } => {
                let opt = if *optional { " (optional)" } else { "" };
                out.push(format!("{pad}{num}. tap_text \"{text}\"{opt}"));
            }
            ScriptStep::TapId {
                resource_id,
                optional,
                ..
            } => {
                let opt = if *optional { " (optional)" } else { "" };
                out.push(format!("{pad}{num}. tap_id #{resource_id}{opt}"));
            }
            ScriptStep::WaitText {
                text,
                timeout_ms,
                optional,
            } => {
                let opt = if *optional { " (optional)" } else { "" };
                out.push(format!("{pad}{num}. wait_text \"{text}\" ({timeout_ms}ms){opt}"));
            }
            ScriptStep::AssertText { text, timeout_ms } => {
                out.push(format!("{pad}{num}. assert_text \"{text}\" ({timeout_ms}ms)"));
            }
            ScriptStep::TapPct { x, y } => {
                out.push(format!("{pad}{num}. tap ({:.0}%, {:.0}%)", x * 100.0, y * 100.0));
            }
            ScriptStep::SwipePct {
                x1,
                y1,
                x2,
                y2,
                duration_ms,
            } => {
                out.push(format!(
                    "{pad}{num}. swipe ({:.0}%,{:.0}%) -> ({:.0}%,{:.0}%) [{duration_ms}ms]",
                    x1 * 100.0,
                    y1 * 100.0,
                    x2 * 100.0,
                    y2 * 100.0
                ));
            }
            ScriptStep::Type { text } => out.push(format!("{pad}{num}. type \"{text}\"")),
            ScriptStep::Key { key } => out.push(format!("{pad}{num}. key {key}")),
            ScriptStep::Sleep { ms } => out.push(format!("{pad}{num}. sleep {ms}ms")),
            ScriptStep::Repeat { times, steps } => {
                out.push(format!("{pad}{num}. repeat {times}x:"));
                format_steps_recursive(steps, indent + 1, out);
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ScriptStep {
    HostShell {
        cmd: String,
        #[serde(default)]
        cwd: String,
    },
    HostScript {
        filename: String,
        content: String,
        #[serde(default = "default_true")]
        run: bool,
    },
    AdbInstall {
        apk_path: String,
    },
    AdbPush {
        local_path: String,
        remote_path: String,
    },
    AdbPull {
        remote_path: String,
        local_dir: String,
    },
    OpenApp {
        package: String,
    },
    OpenUrl {
        url: String,
    },
    Shell {
        cmd: String,
    },
    TapText {
        text: String,
        #[serde(default)]
        exact: bool,
        #[serde(default = "default_find_timeout_ms")]
        timeout_ms: u64,
        #[serde(default)]
        optional: bool,
    },
    TapId {
        resource_id: String,
        #[serde(default = "default_find_timeout_ms")]
        timeout_ms: u64,
        #[serde(default)]
        optional: bool,
    },
    WaitText {
        text: String,
        #[serde(default = "default_wait_text_ms")]
        timeout_ms: u64,
        #[serde(default)]
        optional: bool,
    },
    AssertText {
        text: String,
        #[serde(default = "default_wait_text_ms")]
        timeout_ms: u64,
    },
    TapPct {
        x: f32,
        y: f32,
    },
    SwipePct {
        x1: f32,
        y1: f32,
        x2: f32,
        y2: f32,
        #[serde(default = "default_swipe_ms")]
        duration_ms: u32,
    },
    Type {
        text: String,
    },
    Key {
        key: String,
    },
    Sleep {
        #[serde(default = "default_sleep_ms")]
        ms: u64,
    },
    Repeat {
        times: usize,
        steps: Vec<ScriptStep>,
    },
}

fn default_true() -> bool {
    true
}

fn default_find_timeout_ms() -> u64 {
    4000
}

fn default_wait_text_ms() -> u64 {
    6000
}

fn default_swipe_ms() -> u32 {
    300
}

fn default_sleep_ms() -> u64 {
    1000
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeviceRunState {
    Queued,
    Running,
    Done,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceRunProgress {
    pub serial: String,
    pub label: String,
    pub state: DeviceRunState,
    pub step_done: usize,
    pub step_total: usize,
    pub detail: String,
    #[serde(default)]
    pub output: String,
}

#[derive(Debug, Clone)]
pub enum MacroRunEvent {
    Progress(DeviceRunProgress),
    Done,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SavedScriptsStore {
    pub scripts: Vec<FleetScript>,
}

impl SavedScriptsStore {
    pub fn store_path() -> Option<PathBuf> {
        #[cfg(windows)]
        let base = std::env::var_os("APPDATA").map(PathBuf::from)?;
        #[cfg(not(windows))]
        let base = std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config"))?;
        Some(base.join("pongo-mirror").join("ai_scripts.json"))
    }

    pub fn file_mtime() -> Option<SystemTime> {
        let path = Self::store_path()?;
        std::fs::metadata(path).ok()?.modified().ok()
    }

    pub fn try_load() -> Result<Self, String> {
        let path = Self::store_path().ok_or_else(|| "Cannot resolve macro store path".to_string())?;
        match std::fs::read_to_string(&path) {
            Ok(raw) => {
                if raw.trim().is_empty() {
                    return Ok(Self::default());
                }
                serde_json::from_str(&raw).map_err(|e| format!("Invalid JSON in {}: {e}", path.display()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(format!("Cannot read {}: {e}", path.display())),
        }
    }

    pub fn load() -> Self {
        Self::try_load().unwrap_or_default()
    }

    pub fn save(&self) {
        let Some(path) = Self::store_path() else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(body) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(path, body);
        }
    }

    pub fn upsert(&mut self, script: FleetScript) {
        if let Some(existing) = self
            .scripts
            .iter_mut()
            .find(|s| s.name.eq_ignore_ascii_case(&script.name))
        {
            *existing = script;
        } else {
            self.scripts.insert(0, script);
            if self.scripts.len() > 60 {
                self.scripts.truncate(60);
            }
        }
        self.save();
    }

    pub fn remove(&mut self, idx: usize) {
        if idx < self.scripts.len() {
            self.scripts.remove(idx);
            self.save();
        }
    }

    pub fn remove_by_name(&mut self, name: &str) -> bool {
        let before = self.scripts.len();
        self.scripts.retain(|s| !s.name.eq_ignore_ascii_case(name));
        let changed = self.scripts.len() != before;
        if changed {
            self.save();
        }
        changed
    }
}

pub fn is_host_step(step: &ScriptStep) -> bool {
    matches!(
        step,
        ScriptStep::HostShell { .. } | ScriptStep::HostScript { .. }
    )
}

pub fn execute_macro_async<F>(
    script: FleetScript,
    devices: Vec<FleetDeviceInfo>,
    stop: Arc<AtomicBool>,
    on_event: F,
) where
    F: Fn(MacroRunEvent) + Send + Sync + 'static,
{
    let cb: Arc<dyn Fn(MacroRunEvent) + Send + Sync> = Arc::new(on_event);
    let _ = execute_fleet_script_sync(&script, devices, stop, Some(Arc::clone(&cb)));
    cb(MacroRunEvent::Done);
}

pub fn execute_fleet_script_sync(
    script: &FleetScript,
    devices: Vec<FleetDeviceInfo>,
    stop: Arc<AtomicBool>,
    notify: Option<Arc<dyn Fn(MacroRunEvent) + Send + Sync>>,
) -> Vec<DeviceRunProgress> {
    let mut final_results = Vec::new();
    let host_steps: Vec<ScriptStep> = script
        .steps
        .iter()
        .filter(|s| is_host_step(s))
        .cloned()
        .collect();
    let device_steps: Vec<ScriptStep> = script
        .steps
        .iter()
        .filter(|s| !is_host_step(s))
        .cloned()
        .collect();

    if !host_steps.is_empty() {
        let host_res = run_host_steps(
            &script.params,
            &host_steps,
            &devices,
            &stop,
            notify.as_deref(),
        );
        let host_failed = host_res.state == DeviceRunState::Failed;
        final_results.push(host_res);
        if host_failed || stop.load(Ordering::Relaxed) {
            return final_results;
        }
    }

    if !device_steps.is_empty() && !devices.is_empty() {
        let dev_script = FleetScript {
            name: script.name.clone(),
            description: script.description.clone(),
            params: script.params.clone(),
            steps: device_steps,
        };
        let total_steps = dev_script.total_leaf_steps().max(1);

        if let Some(cb) = &notify {
            for dev in &devices {
                cb(MacroRunEvent::Progress(DeviceRunProgress {
                    serial: dev.serial.clone(),
                    label: dev.label.clone(),
                    state: DeviceRunState::Queued,
                    step_done: 0,
                    step_total: total_steps,
                    detail: "Queued".to_string(),
                    output: String::new(),
                }));
            }
        }

        let mut handles = Vec::with_capacity(devices.len());
        for (idx, dev) in devices.into_iter().enumerate() {
            let sc = dev_script.clone();
            let st = Arc::clone(&stop);
            let n = notify.clone();
            handles.push(thread::spawn(move || {
                run_script_on_device(idx + 1, dev, &sc, total_steps, st, n)
            }));
        }

        for h in handles {
            if let Ok(res) = h.join() {
                final_results.push(res);
            }
        }
    }

    final_results
}

fn run_host_steps(
    params: &[ScriptParam],
    steps: &[ScriptStep],
    devices: &[FleetDeviceInfo],
    stop: &Arc<AtomicBool>,
    notify: Option<&(dyn Fn(MacroRunEvent) + Send + Sync)>,
) -> DeviceRunProgress {
    let started = Instant::now();
    let total = steps.len().max(1);
    let serials_csv = devices
        .iter()
        .map(|d| d.serial.as_str())
        .collect::<Vec<_>>()
        .join(",");
    let dev_count = devices.len().to_string();

    let report = |state: DeviceRunState, step_done: usize, detail: String, output: String| {
        let prog = DeviceRunProgress {
            serial: "__HOST__".to_string(),
            label: host_machine_label().to_string(),
            state,
            step_done,
            step_total: total,
            detail,
            output,
        };
        if let Some(cb) = notify {
            cb(MacroRunEvent::Progress(prog.clone()));
        }
        prog
    };

    let mut collected = String::new();
    for (idx, step) in steps.iter().enumerate() {
        if stop.load(Ordering::Relaxed) {
            return report(
                DeviceRunState::Failed,
                idx,
                "Stopped by user".to_string(),
                collected,
            );
        }
        let desc = describe_step(step);
        let _ = report(DeviceRunState::Running, idx, desc, String::new());

        let expand = |s: &str| {
            let mut res = s
                .replace("{{devices}}", &serials_csv)
                .replace("{{device_count}}", &dev_count);
            for p in params {
                res = res.replace(&format!("{{{{{}}}}}", p.key), &p.value);
            }
            res
        };

        let res = match step {
            ScriptStep::HostShell { cmd, cwd } => {
                let expanded = expand(cmd);
                let dir = if cwd.trim().is_empty() {
                    None
                } else {
                    Some(PathBuf::from(cwd.trim()))
                };
                run_host_shell(&expanded, dir.as_deref(), stop)
            }
            ScriptStep::HostScript {
                filename,
                content,
                run,
            } => run_host_script_file(filename, &expand(content), *run, stop),
            _ => Ok(String::new()),
        };

        match res {
            Ok(out) => {
                if !out.trim().is_empty() {
                    if !collected.is_empty() {
                        collected.push('\n');
                    }
                    collected.push_str(out.trim());
                }
            }
            Err(err) => {
                return report(DeviceRunState::Failed, idx, err, collected);
            }
        }
    }

    let secs = started.elapsed().as_secs_f32();
    report(
        DeviceRunState::Done,
        total,
        format!("Done in {secs:.1}s"),
        collected,
    )
}

fn host_machine_label() -> &'static str {
    #[cfg(windows)]
    {
        "Host PC (PowerShell)"
    }
    #[cfg(not(windows))]
    {
        "Host Machine (bash)"
    }
}

pub fn host_workspace_dir() -> PathBuf {
    #[cfg(windows)]
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    #[cfg(not(windows))]
    let base = std::env::var_os("HOME")
        .map(|h| PathBuf::from(h).join(".config"))
        .unwrap_or_else(|| PathBuf::from("."));
    let dir = base.join("pongo-mirror").join("workspace");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn run_host_script_file(
    filename: &str,
    content: &str,
    run: bool,
    stop: &Arc<AtomicBool>,
) -> Result<String, String> {
    let safe_name: String = filename
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        .collect();
    let final_name = if safe_name.is_empty() {
        #[cfg(windows)]
        {
            "pongo_task.ps1".to_string()
        }
        #[cfg(not(windows))]
        {
            "pongo_task.sh".to_string()
        }
    } else {
        safe_name
    };

    let ws = host_workspace_dir();
    let script_path = ws.join(&final_name);
    std::fs::write(&script_path, content)
        .map_err(|e| format!("Failed writing script {}: {e}", script_path.display()))?;

    if !run {
        return Ok(format!("Saved script to {}", script_path.display()));
    }

    let ext = script_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    let path_str = script_path.to_string_lossy().into_owned();

    let cmd_str = match ext.as_str() {
        "py" => format!("python \"{path_str}\""),
        "js" | "mjs" => format!("node \"{path_str}\""),
        "bat" | "cmd" => format!("cmd /C \"{path_str}\""),
        "ps1" => format!("& '{path_str}'"),
        "sh" => format!("bash \"{path_str}\""),
        _ => {
            #[cfg(windows)]
            {
                format!("& '{path_str}'")
            }
            #[cfg(not(windows))]
            {
                format!("bash \"{path_str}\"")
            }
        }
    };

    run_host_shell(&cmd_str, Some(&ws), stop)
}

fn run_host_shell(
    command: &str,
    cwd: Option<&std::path::Path>,
    stop: &Arc<AtomicBool>,
) -> Result<String, String> {
    #[cfg(windows)]
    let mut cmd = {
        let mut c = Command::new("powershell.exe");
        c.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", command]);
        c.creation_flags(CREATE_NO_WINDOW);
        c
    };
    #[cfg(not(windows))]
    let mut cmd = {
        let mut c = Command::new("bash");
        c.args(["-lc", command]);
        c
    };

    if let Some(dir) = cwd {
        if dir.is_dir() {
            cmd.current_dir(dir);
        }
    }

    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed starting host terminal: {e}"))?;

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let out_h = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut p) = stdout_pipe {
            let _ = p.read_to_end(&mut buf);
        }
        buf
    });
    let err_h = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut p) = stderr_pipe {
            let _ = p.read_to_end(&mut buf);
        }
        buf
    });

    let started = Instant::now();
    let status = loop {
        if stop.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            return Err("Stopped by user".to_string());
        }
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if started.elapsed() >= HOST_CMD_TIMEOUT {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "Host command timed out after {}s",
                        HOST_CMD_TIMEOUT.as_secs()
                    ));
                }
                thread::sleep(Duration::from_millis(30));
            }
            Err(e) => return Err(format!("Host command wait error: {e}")),
        }
    };

    let stdout = String::from_utf8_lossy(&out_h.join().unwrap_or_default()).into_owned();
    let stderr = String::from_utf8_lossy(&err_h.join().unwrap_or_default()).into_owned();

    if !status.success() {
        let msg = if !stderr.trim().is_empty() {
            stderr.trim()
        } else {
            stdout.trim()
        };
        return Err(format!("Host exit error: {}", preview(msg, 180)));
    }

    if !stderr.trim().is_empty() && stdout.trim().is_empty() {
        Ok(stderr)
    } else if !stderr.trim().is_empty() {
        Ok(format!("{}\n[stderr]\n{}", stdout.trim(), stderr.trim()))
    } else {
        Ok(stdout)
    }
}

fn run_script_on_device(
    device_index: usize,
    dev: FleetDeviceInfo,
    script: &FleetScript,
    total_steps: usize,
    stop: Arc<AtomicBool>,
    notify: Option<Arc<dyn Fn(MacroRunEvent) + Send + Sync>>,
) -> DeviceRunProgress {
    let started = Instant::now();
    let (w, h) = resolve_device_size(&dev);
    let mut done_count = 0usize;
    let mut collected_out = String::new();

    let report = |state: DeviceRunState, step_done: usize, detail: String, output: String| {
        let prog = DeviceRunProgress {
            serial: dev.serial.clone(),
            label: dev.label.clone(),
            state,
            step_done,
            step_total: total_steps,
            detail,
            output,
        };
        if let Some(cb) = &notify {
            cb(MacroRunEvent::Progress(prog.clone()));
        }
        prog
    };

    report(
        DeviceRunState::Running,
        0,
        "Starting...".to_string(),
        String::new(),
    );

    match run_steps_recursive(
        &dev,
        device_index,
        w,
        h,
        &script.params,
        &script.steps,
        &mut done_count,
        total_steps,
        &mut collected_out,
        &stop,
        &|st, done, det| {
            let _ = report(st, done, det, String::new());
        },
    ) {
        Ok(()) => {
            let secs = started.elapsed().as_secs_f32();
            report(
                DeviceRunState::Done,
                total_steps,
                format!("Done in {secs:.1}s"),
                collected_out,
            )
        }
        Err(err) => report(DeviceRunState::Failed, done_count, err, collected_out),
    }
}

#[allow(clippy::too_many_arguments)]
fn run_steps_recursive<F>(
    dev: &FleetDeviceInfo,
    device_index: usize,
    w: u32,
    h: u32,
    params: &[ScriptParam],
    steps: &[ScriptStep],
    done_count: &mut usize,
    total_steps: usize,
    collected_out: &mut String,
    stop: &Arc<AtomicBool>,
    report: &F,
) -> Result<(), String>
where
    F: Fn(DeviceRunState, usize, String),
{
    for step in steps {
        if stop.load(Ordering::Relaxed) {
            return Err("Stopped by user".to_string());
        }
        match step {
            ScriptStep::Repeat { times, steps: sub } => {
                let n = (*times).min(50);
                for iter in 0..n {
                    if stop.load(Ordering::Relaxed) {
                        return Err("Stopped by user".to_string());
                    }
                    report(
                        DeviceRunState::Running,
                        *done_count,
                        format!("Loop {}/{n}", iter + 1),
                    );
                    run_steps_recursive(
                        dev,
                        device_index,
                        w,
                        h,
                        params,
                        sub,
                        done_count,
                        total_steps,
                        collected_out,
                        stop,
                        report,
                    )?;
                }
            }
            other => {
                let desc = describe_step(other);
                report(DeviceRunState::Running, *done_count, desc);
                if let Some(out) = execute_single_step(dev, device_index, w, h, params, other, stop)?
                {
                    if !out.trim().is_empty() {
                        if !collected_out.is_empty() {
                            collected_out.push('\n');
                        }
                        collected_out.push_str(out.trim());
                    }
                }
                *done_count = (*done_count + 1).min(total_steps);
            }
        }
    }
    Ok(())
}

fn describe_step(step: &ScriptStep) -> String {
    match step {
        ScriptStep::HostShell { cmd, .. } => format!("Host: {}", preview(cmd, 34)),
        ScriptStep::HostScript { filename, .. } => format!("Host script: {filename}"),
        ScriptStep::AdbInstall { apk_path } => format!("Install {}", preview(apk_path, 28)),
        ScriptStep::AdbPush { remote_path, .. } => format!("Push -> {}", preview(remote_path, 24)),
        ScriptStep::AdbPull { remote_path, .. } => format!("Pull {}", preview(remote_path, 28)),
        ScriptStep::OpenApp { package } => format!("Open {package}"),
        ScriptStep::OpenUrl { url } => format!("Open URL {}", preview(url, 32)),
        ScriptStep::Shell { cmd } => format!("Shell: {}", preview(cmd, 32)),
        ScriptStep::TapText { text, .. } => format!("Tap \"{text}\""),
        ScriptStep::TapId { resource_id, .. } => format!("Tap #{resource_id}"),
        ScriptStep::WaitText { text, .. } => format!("Wait \"{text}\""),
        ScriptStep::AssertText { text, .. } => format!("Verify \"{text}\""),
        ScriptStep::TapPct { x, y } => format!("Tap ({:.0}%,{:.0}%)", x * 100.0, y * 100.0),
        ScriptStep::SwipePct { .. } => "Swipe".to_string(),
        ScriptStep::Type { text } => format!("Type \"{}\"", preview(text, 24)),
        ScriptStep::Key { key } => format!("Key {key}"),
        ScriptStep::Sleep { ms } => format!("Wait {ms}ms"),
        ScriptStep::Repeat { times, .. } => format!("Repeat {times}x"),
    }
}

pub fn execute_single_step(
    dev: &FleetDeviceInfo,
    device_index: usize,
    w: u32,
    h: u32,
    params: &[ScriptParam],
    step: &ScriptStep,
    stop: &Arc<AtomicBool>,
) -> Result<Option<String>, String> {
    let serial = &dev.serial;
    let expand = |s: &str| {
        let mut res = s
            .replace("{{serial}}", serial)
            .replace("{{label}}", &dev.label)
            .replace("{{index}}", &device_index.to_string());
        for p in params {
            res = res.replace(&format!("{{{{{}}}}}", p.key), &p.value);
        }
        res
    };

    match step {
        ScriptStep::HostShell { .. } | ScriptStep::HostScript { .. } => Ok(None),
        ScriptStep::AdbInstall { apk_path } => {
            let path = expand(apk_path.trim());
            let out = adb::adb_command()
                .args(["-s", serial, "install", "-r", &path])
                .output()
                .map_err(|e| format!("adb install failed: {e}"))?;
            if !out.status.success() {
                let err = String::from_utf8_lossy(&out.stderr);
                let std = String::from_utf8_lossy(&out.stdout);
                return Err(format!(
                    "install failed: {}",
                    preview(if err.trim().is_empty() { std.trim() } else { err.trim() }, 90)
                ));
            }
            Ok(Some(String::from_utf8_lossy(&out.stdout).into_owned()))
        }
        ScriptStep::AdbPush {
            local_path,
            remote_path,
        } => {
            let lp = expand(local_path.trim());
            let rp = expand(remote_path.trim());
            let out = adb::adb_command()
                .args(["-s", serial, "push", &lp, &rp])
                .output()
                .map_err(|e| format!("adb push failed: {e}"))?;
            if !out.status.success() {
                let err = String::from_utf8_lossy(&out.stderr);
                return Err(format!("push failed: {}", preview(err.trim(), 90)));
            }
            Ok(Some(String::from_utf8_lossy(&out.stdout).into_owned()))
        }
        ScriptStep::AdbPull {
            remote_path,
            local_dir,
        } => {
            let rp = expand(remote_path.trim());
            let base_dir = if local_dir.trim().is_empty() {
                host_workspace_dir().join("pulled")
            } else {
                PathBuf::from(expand(local_dir.trim()))
            };
            let target_dir = base_dir.join(serial);
            let _ = std::fs::create_dir_all(&target_dir);
            let out = adb::adb_command()
                .args(["-s", serial, "pull", &rp, &target_dir.to_string_lossy()])
                .output()
                .map_err(|e| format!("adb pull failed: {e}"))?;
            if !out.status.success() {
                let err = String::from_utf8_lossy(&out.stderr);
                return Err(format!("pull failed: {}", preview(err.trim(), 90)));
            }
            Ok(Some(format!("Pulled to {}", target_dir.display())))
        }
        ScriptStep::OpenApp { package } => {
            let pkg = expand(package.trim());
            run_adb_shell(
                serial,
                &format!("monkey -p {pkg} -c android.intent.category.LAUNCHER 1 >/dev/null 2>&1"),
            )?;
            Ok(None)
        }
        ScriptStep::OpenUrl { url } => {
            let target = expand(url.trim()).replace('\'', "");
            run_adb_shell(
                serial,
                &format!("am start -a android.intent.action.VIEW -d '{target}' >/dev/null 2>&1"),
            )?;
            Ok(None)
        }
        ScriptStep::Shell { cmd } => {
            let expanded = expand(cmd.trim());
            let stdout = run_adb_shell(serial, &expanded)?;
            Ok(Some(stdout))
        }
        ScriptStep::TapText {
            text,
            exact,
            timeout_ms,
            optional,
        } => {
            let query = expand(text);
            match find_element_with_timeout(serial, &query, false, *exact, *timeout_ms, stop) {
                Ok(el) => {
                    run_adb_shell(serial, &format!("input tap {} {}", el.center_x, el.center_y))?;
                    Ok(Some(format!("Tapped '{}' at ({},{})", query, el.center_x, el.center_y)))
                }
                Err(_) if *optional => Ok(None),
                Err(err) => Err(err),
            }
        }
        ScriptStep::TapId {
            resource_id,
            timeout_ms,
            optional,
        } => {
            let query = expand(resource_id);
            match find_element_with_timeout(serial, &query, true, false, *timeout_ms, stop) {
                Ok(el) => {
                    run_adb_shell(serial, &format!("input tap {} {}", el.center_x, el.center_y))?;
                    Ok(Some(format!("Tapped #{} at ({},{})", query, el.center_x, el.center_y)))
                }
                Err(_) if *optional => Ok(None),
                Err(err) => Err(err),
            }
        }
        ScriptStep::WaitText {
            text,
            timeout_ms,
            optional,
        } => {
            let query = expand(text);
            match find_element_with_timeout(serial, &query, false, false, *timeout_ms, stop) {
                Ok(_) => Ok(Some(format!("Found '{query}'"))),
                Err(_) if *optional => Ok(None),
                Err(err) => Err(err),
            }
        }
        ScriptStep::AssertText { text, timeout_ms } => {
            let query = expand(text);
            find_element_with_timeout(serial, &query, false, false, *timeout_ms, stop)?;
            Ok(Some(format!("Verified '{query}' visible on screen")))
        }
        ScriptStep::TapPct { x, y } => {
            let px = (x.clamp(0.0, 1.0) * w as f32).round() as i32;
            let py = (y.clamp(0.0, 1.0) * h as f32).round() as i32;
            run_adb_shell(serial, &format!("input tap {px} {py}"))?;
            Ok(None)
        }
        ScriptStep::SwipePct {
            x1,
            y1,
            x2,
            y2,
            duration_ms,
        } => {
            let px1 = (x1.clamp(0.0, 1.0) * w as f32).round() as i32;
            let py1 = (y1.clamp(0.0, 1.0) * h as f32).round() as i32;
            let px2 = (x2.clamp(0.0, 1.0) * w as f32).round() as i32;
            let py2 = (y2.clamp(0.0, 1.0) * h as f32).round() as i32;
            run_adb_shell(
                serial,
                &format!("input swipe {px1} {py1} {px2} {py2} {duration_ms}"),
            )?;
            Ok(None)
        }
        ScriptStep::Type { text } => {
            let expanded = expand(text);
            let escaped = escape_adb_input_text(&expanded);
            run_adb_shell(serial, &format!("input text {escaped}"))?;
            Ok(None)
        }
        ScriptStep::Key { key } => {
            let code = map_keycode(key);
            run_adb_shell(serial, &format!("input keyevent {code}"))?;
            Ok(None)
        }
        ScriptStep::Sleep { ms } => {
            let target = (*ms).min(15_000);
            let start = Instant::now();
            while start.elapsed() < Duration::from_millis(target) {
                if stop.load(Ordering::Relaxed) {
                    return Err("Stopped by user".to_string());
                }
                thread::sleep(Duration::from_millis(80));
            }
            Ok(None)
        }
        ScriptStep::Repeat { .. } => Ok(None),
    }
}

fn find_element_with_timeout(
    serial: &str,
    query: &str,
    by_id: bool,
    exact: bool,
    timeout_ms: u64,
    stop: &Arc<AtomicBool>,
) -> Result<UiElement, String> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms.clamp(500, 15_000));
    let needle = query.trim().to_lowercase();
    loop {
        if stop.load(Ordering::Relaxed) {
            return Err("Stopped by user".to_string());
        }
        if let Ok(elements) = dump_ui_elements(serial) {
            if let Some(found) = elements.into_iter().find(|el| {
                if by_id {
                    el.resource_id.to_lowercase().contains(&needle)
                } else if exact {
                    el.text.to_lowercase() == needle || el.content_desc.to_lowercase() == needle
                } else {
                    el.text.to_lowercase().contains(&needle)
                        || el.content_desc.to_lowercase().contains(&needle)
                }
            }) {
                return Ok(found);
            }
        }
        if Instant::now() >= deadline {
            let kind = if by_id { "resource_id" } else { "text" };
            return Err(format!("Could not find {kind} '{query}' within {timeout_ms}ms"));
        }
        thread::sleep(Duration::from_millis(500));
    }
}

pub fn resolve_device_size(dev: &FleetDeviceInfo) -> (u32, u32) {
    if let Ok(out) = adb::adb_command()
        .args(["-s", &dev.serial, "shell", "wm size"])
        .output()
    {
        let txt = String::from_utf8_lossy(&out.stdout);
        for line in txt.lines().rev() {
            if let Some((_, dims)) = line.rsplit_once(':') {
                if let Some((ws, hs)) = dims.trim().split_once('x') {
                    if let (Ok(w), Ok(h)) = (ws.trim().parse::<u32>(), hs.trim().parse::<u32>()) {
                        if w > 0 && h > 0 {
                            return (w, h);
                        }
                    }
                }
            }
        }
    }
    if dev.width > 0 && dev.height > 0 {
        return (dev.width, dev.height);
    }
    (1080, 2400)
}

pub fn get_foreground_focus(serial: &str) -> Option<String> {
    let out = adb::adb_command()
        .args([
            "-s",
            serial,
            "shell",
            "dumpsys window | grep -E 'mCurrentFocus|mFocusedApp' | head -n 1",
        ])
        .output()
        .ok()?;
    let line = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if line.is_empty() {
        None
    } else {
        Some(preview(&line, 90))
    }
}

pub fn capture_screenshot_png(serial: &str) -> Result<Vec<u8>, String> {
    let out = adb::adb_command()
        .args(["-s", serial, "exec-out", "screencap", "-p"])
        .output()
        .map_err(|e| format!("adb screencap failed: {e}"))?;
    if !out.status.success() || out.stdout.len() < 64 {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("screencap failed: {}", err.trim()));
    }
    Ok(out.stdout)
}

pub fn dump_ui_elements(serial: &str) -> Result<Vec<UiElement>, String> {
    let dump = adb::adb_command()
        .args([
            "-s",
            serial,
            "shell",
            "uiautomator dump /sdcard/pongo_ui.xml >/dev/null 2>&1 && cat /sdcard/pongo_ui.xml",
        ])
        .output()
        .map_err(|e| format!("adb uiautomator failed: {e}"))?;

    let xml = String::from_utf8_lossy(&dump.stdout);
    if !xml.contains("<node") {
        let stderr = String::from_utf8_lossy(&dump.stderr);
        return Err(format!(
            "No UI nodes returned (screen may be locked). {}",
            stderr.trim()
        ));
    }

    Ok(parse_uiautomator_xml(&xml))
}

pub fn parse_uiautomator_xml(xml: &str) -> Vec<UiElement> {
    let mut results = Vec::new();
    let mut rest = xml;

    while let Some(pos) = rest.find("<node ") {
        rest = &rest[pos + 6..];
        let Some(end) = rest.find('>') else {
            break;
        };
        let tag = &rest[..end];
        rest = &rest[end + 1..];

        let text = extract_attr(tag, "text").unwrap_or_default();
        let content_desc = extract_attr(tag, "content-desc").unwrap_or_default();
        let raw_id = extract_attr(tag, "resource-id").unwrap_or_default();
        let resource_id = raw_id
            .rsplit_once('/')
            .map(|(_, short)| short.to_string())
            .unwrap_or(raw_id);
        let clickable = extract_attr(tag, "clickable").as_deref() == Some("true");
        let scrollable = extract_attr(tag, "scrollable").as_deref() == Some("true");

        if !clickable && !scrollable && text.is_empty() && content_desc.is_empty() {
            continue;
        }

        let Some((x1, y1, x2, y2)) = extract_attr(tag, "bounds").and_then(|b| parse_bounds(&b))
        else {
            continue;
        };
        if x2 <= x1 || y2 <= y1 {
            continue;
        }

        let id = results.len() + 1;
        results.push(UiElement {
            id,
            text,
            content_desc,
            resource_id,
            clickable,
            scrollable,
            center_x: (x1 + x2) / 2,
            center_y: (y1 + y2) / 2,
        });

        if results.len() >= MAX_ELEMENTS_IN_DUMP {
            break;
        }
    }

    results
}

fn extract_attr(tag: &str, name: &str) -> Option<String> {
    let needle = format!("{name}=\"");
    let start = tag.find(&needle)? + needle.len();
    let tail = &tag[start..];
    let end = tail.find('"')?;
    Some(
        tail[..end]
            .replace("&amp;", "&")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\""),
    )
}

fn parse_bounds(raw: &str) -> Option<(i32, i32, i32, i32)> {
    let trimmed = raw.strip_prefix('[')?.strip_suffix(']')?;
    let (p1, p2) = trimmed.split_once("][")?;
    let (x1s, y1s) = p1.split_once(',')?;
    let (x2s, y2s) = p2.split_once(',')?;
    Some((
        x1s.parse().ok()?,
        y1s.parse().ok()?,
        x2s.parse().ok()?,
        y2s.parse().ok()?,
    ))
}

fn map_keycode(key: &str) -> &str {
    match key.trim().to_uppercase().as_str() {
        "HOME" => "3",
        "BACK" => "4",
        "VOLUME_UP" => "24",
        "VOLUME_DOWN" => "25",
        "POWER" => "26",
        "ENTER" => "66",
        "DEL" | "BACKSPACE" => "67",
        "RECENTS" | "APP_SWITCH" => "187",
        "WAKEUP" => "224",
        "SLEEP" => "223",
        _ => key.trim(),
    }
}

pub fn run_adb_shell(serial: &str, cmd: &str) -> Result<String, String> {
    let out = adb::adb_command()
        .args(["-s", serial, "shell", cmd])
        .output()
        .map_err(|e| format!("adb shell failed: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("shell failed: {}", preview(err.trim(), 80)));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn escape_adb_input_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 8);
    for ch in text.chars() {
        match ch {
            ' ' => out.push_str("%s"),
            '&' | '|' | ';' | '(' | ')' | '<' | '>' | '"' | '\'' | '\\' | '$' | '`' => {
                out.push('\\');
                out.push(ch);
            }
            c => out.push(c),
        }
    }
    out
}

fn preview(s: &str, max_chars: usize) -> String {
    let clean: String = s.chars().take(max_chars).collect();
    clean.replace('\n', " ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_android_uiautomator_xml() {
        let xml = r#"<?xml version="1.0"?><hierarchy>
            <node text="Settings" resource-id="com.android:id/title" content-desc="Settings" clickable="true" scrollable="false" bounds="[60,400][260,600]"/>
            <node text="" content-desc="" clickable="false" scrollable="false" bounds="[0,0][100,100]"/>
            <node text="Search" resource-id="com.app:id/search" content-desc="" clickable="true" scrollable="false" bounds="[100,100][900,200]"/>
        </hierarchy>"#;
        let nodes = parse_uiautomator_xml(xml);
        assert_eq!(nodes.len(), 2);
        assert_eq!(nodes[0].id, 1);
        assert_eq!(nodes[0].text, "Settings");
        assert_eq!(nodes[0].resource_id, "title");
        assert_eq!((nodes[0].center_x, nodes[0].center_y), (160, 500));
    }

    #[test]
    fn counts_and_formats_nested_macro_steps() {
        let sc = FleetScript {
            name: "Scroll Feed".to_string(),
            description: "Open and scroll".to_string(),
            params: vec![ScriptParam {
                key: "url".to_string(),
                label: "URL".to_string(),
                value: "https://example.com".to_string(),
            }],
            steps: vec![
                ScriptStep::OpenUrl {
                    url: "{{url}}".to_string(),
                },
                ScriptStep::Repeat {
                    times: 3,
                    steps: vec![
                        ScriptStep::SwipePct {
                            x1: 0.5,
                            y1: 0.8,
                            x2: 0.5,
                            y2: 0.2,
                            duration_ms: 250,
                        },
                        ScriptStep::Sleep { ms: 800 },
                    ],
                },
            ],
        };
        assert_eq!(sc.total_leaf_steps(), 7);
        assert!(sc.format_readable().len() >= 4);
    }
}
