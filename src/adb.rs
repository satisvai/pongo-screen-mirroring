use crate::scrcpy::{StreamProfile, SCRCPY_VERSION};
use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const SCRCPY_SERVER_BYTES: &[u8] = include_bytes!("../assets/scrcpy-server-v5.2");
const TEMP_SERVER_NAME: &str = "pongo-scrcpy-server-v5.2.jar";
const SERVER_REMOTE_PATH: &str = "/data/local/tmp/scrcpy-server.jar";

const GNIREHTET_APK_BYTES: &[u8] = include_bytes!("../assets/gnirehtet.apk");
const TEMP_GNIREHTET_APK: &str = "pongo-gnirehtet-v2.5.1.apk";
const GNIREHTET_PKG: &str = "com.genymobile.gnirehtet";
const GNIREHTET_ACTIVITY: &str = "com.genymobile.gnirehtet/.GnirehtetActivity";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdbDevice {
    pub serial: String,
    pub state: String,
    pub model: String,
}

fn hidden_command(program: &str) -> Command {
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

pub fn adb_command() -> Command {
    hidden_command("adb")
}

struct CmdOutput {
    success: bool,
    stdout: String,
    stderr: String,
}

fn run_adb_timeout(args: &[&str], timeout: Duration) -> Result<CmdOutput, String> {
    let mut cmd = adb_command();
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    wait_child_timeout(cmd, timeout, "adb")
}

fn run_adb_timeout_os(cmd: Command, timeout: Duration) -> Result<CmdOutput, String> {
    wait_child_timeout(cmd, timeout, "adb")
}

fn wait_child_timeout(mut cmd: Command, timeout: Duration, label: &str) -> Result<CmdOutput, String> {
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed launching {label}: {e}"))?;

    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();

    let out_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut p) = out_pipe {
            let _ = p.read_to_end(&mut buf);
        }
        buf
    });
    let err_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut p) = err_pipe {
            let _ = p.read_to_end(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "{label} timed out after {}s (ADB daemon may be stuck, click Restart ADB)",
                        timeout.as_secs()
                    ));
                }
                thread::sleep(Duration::from_millis(30));
            }
            Err(e) => {
                let _ = child.kill();
                return Err(format!("{label} wait failed: {e}"));
            }
        }
    };

    let stdout_bytes = out_thread.join().unwrap_or_default();
    let stderr_bytes = err_thread.join().unwrap_or_default();

    Ok(CmdOutput {
        success: status.success(),
        stdout: String::from_utf8_lossy(&stdout_bytes).into_owned(),
        stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
    })
}

pub fn list_devices() -> Result<Vec<AdbDevice>, String> {
    let output = run_adb_timeout(&["devices", "-l"], Duration::from_secs(4))?;

    if !output.success {
        return Err(format!("adb devices failed: {}", output.stderr.trim()));
    }

    let mut devices = Vec::new();
    for line in output.stdout.lines().skip(1) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(serial) = parts.next() else {
            continue;
        };
        let Some(state) = parts.next() else {
            continue;
        };
        let model = parts
            .find_map(|p| p.strip_prefix("model:"))
            .unwrap_or("Android")
            .replace('_', " ");

        devices.push(AdbDevice {
            serial: serial.to_string(),
            state: state.to_string(),
            model,
        });
    }

    Ok(devices)
}

pub fn restart_adb_server() -> Result<String, String> {
    let _ = run_adb_timeout(&["kill-server"], Duration::from_secs(3));
    #[cfg(windows)]
    {
        let _ = hidden_command("taskkill")
            .args(["/F", "/IM", "adb.exe"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = hidden_command("pkill")
            .args(["-9", "adb"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    thread::sleep(Duration::from_millis(400));
    let out = run_adb_timeout(&["start-server"], Duration::from_secs(8))?;
    if !out.success {
        return Err(format!("adb start-server failed: {}", out.stderr.trim()));
    }
    Ok("ADB server restarted.".to_string())
}

pub fn connect_tcpip(addr: &str) -> Result<String, String> {
    let target = addr.trim();
    if target.is_empty() {
        return Err("Address is empty".to_string());
    }
    let output = run_adb_timeout(&["connect", target], Duration::from_secs(6))?;
    let text = format!("{}{}", output.stdout, output.stderr)
        .trim()
        .to_string();
    if !output.success {
        return Err(text);
    }
    Ok(text)
}

pub fn ensure_server_jar() -> Result<PathBuf, String> {
    let target = std::env::temp_dir().join(TEMP_SERVER_NAME);
    let needs_write = std::fs::metadata(&target)
        .map(|m| m.len() != SCRCPY_SERVER_BYTES.len() as u64)
        .unwrap_or(true);

    if needs_write {
        std::fs::write(&target, SCRCPY_SERVER_BYTES)
            .map_err(|e| format!("Failed extracting embedded scrcpy-server: {e}"))?;
    }

    Ok(target)
}

pub fn launch_scrcpy_server(
    serial: &str,
    local_port: u16,
    scid: u32,
    profile: &StreamProfile,
) -> Result<Child, String> {
    let expected_size = SCRCPY_SERVER_BYTES.len().to_string();
    let check = run_adb_timeout(
        &[
            "-s",
            serial,
            "shell",
            &format!("wc -c < {SERVER_REMOTE_PATH} 2>/dev/null"),
        ],
        Duration::from_secs(4),
    );
    let already_pushed = check
        .map(|o| o.success && o.stdout.trim() == expected_size)
        .unwrap_or(false);

    if !already_pushed {
        let jar_path = ensure_server_jar()?;
        let mut push_cmd = adb_command();
        push_cmd
            .args(["-s", serial, "push"])
            .arg(&jar_path)
            .arg(SERVER_REMOTE_PATH)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let push_out = run_adb_timeout_os(push_cmd, Duration::from_secs(15))?;
        if !push_out.success {
            return Err(format!("adb push failed: {}", push_out.stderr.trim()));
        }
    }

    let local_spec = format!("tcp:{local_port}");
    let remote_spec = format!("localabstract:scrcpy_{scid:08x}");
    let fwd_out = run_adb_timeout(
        &["-s", serial, "forward", &local_spec, &remote_spec],
        Duration::from_secs(5),
    )?;
    if !fwd_out.success {
        return Err(format!("adb forward failed: {}", fwd_out.stderr.trim()));
    }

    let mut shell_cmd = format!(
        "CLASSPATH={SERVER_REMOTE_PATH} app_process / com.genymobile.scrcpy.Server {SCRCPY_VERSION} \
         scid={scid:08x} \
         tunnel_forward=true \
         audio=false \
         control=true \
         video_codec=h264 \
         max_size={} \
         max_fps={} \
         video_bit_rate={} \
         clipboard_autosync=false \
         send_device_meta=true \
         send_frame_meta=true \
         send_dummy_byte=true",
        profile.max_size, profile.max_fps, profile.bit_rate
    );

    if profile.baseline_profile {
        shell_cmd.push_str(" video_codec_options=profile=1");
    }

    adb_command()
        .args(["-s", serial, "shell", &shell_cmd])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("Failed launching scrcpy-server: {e}"))
}

pub fn cleanup_forward(serial: &str, local_port: u16) {
    let local_spec = format!("tcp:{local_port}");
    let _ = run_adb_timeout(
        &["-s", serial, "forward", "--remove", &local_spec],
        Duration::from_secs(3),
    );
}

fn ensure_gnirehtet_apk() -> Result<PathBuf, String> {
    let target = std::env::temp_dir().join(TEMP_GNIREHTET_APK);
    let needs_write = std::fs::metadata(&target)
        .map(|m| m.len() != GNIREHTET_APK_BYTES.len() as u64)
        .unwrap_or(true);
    if needs_write {
        std::fs::write(&target, GNIREHTET_APK_BYTES)
            .map_err(|e| format!("Failed extracting gnirehtet.apk: {e}"))?;
    }
    Ok(target)
}

pub fn start_usb_internet(serial: &str, relay_port: u16) -> Result<(), String> {
    let installed = run_adb_timeout(
        &["-s", serial, "shell", "pm", "path", GNIREHTET_PKG],
        Duration::from_secs(5),
    )
    .map(|o| o.success && !o.stdout.trim().is_empty())
    .unwrap_or(false);

    if !installed {
        let apk = ensure_gnirehtet_apk()?;
        let mut inst_cmd = adb_command();
        inst_cmd
            .args(["-s", serial, "install", "-r"])
            .arg(&apk)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let inst = run_adb_timeout_os(inst_cmd, Duration::from_secs(20))?;
        if !inst.success {
            let err = format!("{}{}", inst.stdout, inst.stderr);
            return Err(format!("APK install failed: {}", err.trim()));
        }
    }

    let port_spec = format!("tcp:{relay_port}");
    let rev = run_adb_timeout(
        &["-s", serial, "reverse", "localabstract:gnirehtet", &port_spec],
        Duration::from_secs(5),
    )?;
    if !rev.success {
        return Err(format!("adb reverse failed: {}", rev.stderr.trim()));
    }

    let start = run_adb_timeout(
        &[
            "-s",
            serial,
            "shell",
            "am",
            "start",
            "-a",
            "com.genymobile.gnirehtet.START",
            "-n",
            GNIREHTET_ACTIVITY,
            "--esa",
            "dnsServers",
            "8.8.8.8,1.1.1.1",
        ],
        Duration::from_secs(6),
    )?;
    if !start.success {
        return Err(format!("gnirehtet start failed: {}", start.stderr.trim()));
    }

    Ok(())
}

pub fn stop_usb_internet(serial: &str) {
    let _ = run_adb_timeout(
        &[
            "-s",
            serial,
            "shell",
            "am",
            "start",
            "-a",
            "com.genymobile.gnirehtet.STOP",
            "-n",
            GNIREHTET_ACTIVITY,
        ],
        Duration::from_secs(4),
    );
    let _ = run_adb_timeout(
        &["-s", serial, "reverse", "--remove", "localabstract:gnirehtet"],
        Duration::from_secs(3),
    );
}
