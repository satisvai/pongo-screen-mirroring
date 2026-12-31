use crate::adb;
use crate::decoder::H264Decoder;
use crate::renderer::FrameSlot;
use crate::scrcpy::{ControlMsg, StreamProfile, VideoHandshake, VideoPacket};
use eframe::egui;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

static SCID_COUNTER: AtomicU32 = AtomicU32::new(1);

const MAX_CONCURRENT_HANDSHAKES: usize = 1;

struct HandshakePermit;

fn handshake_gate() -> &'static (Mutex<usize>, Condvar) {
    static GATE: OnceLock<(Mutex<usize>, Condvar)> = OnceLock::new();
    GATE.get_or_init(|| (Mutex::new(0), Condvar::new()))
}

fn acquire_handshake_permit(stop: &AtomicBool) -> Option<HandshakePermit> {
    let (lock, cvar) = handshake_gate();
    let mut active = lock.lock().ok()?;
    while *active >= MAX_CONCURRENT_HANDSHAKES {
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        let (guard, _) = cvar.wait_timeout(active, Duration::from_millis(120)).ok()?;
        active = guard;
    }
    if stop.load(Ordering::Relaxed) {
        return None;
    }
    *active += 1;
    Some(HandshakePermit)
}

impl Drop for HandshakePermit {
    fn drop(&mut self) {
        let (lock, cvar) = handshake_gate();
        if let Ok(mut active) = lock.lock() {
            *active = active.saturating_sub(1);
            cvar.notify_one();
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionStatus {
    Connecting,
    Streaming,
    Paused,
    Error(String),
    Disconnected,
}

#[derive(Debug, Clone)]
pub struct SessionStats {
    pub status: SessionStatus,
    pub fps: f32,
    pub width: u32,
    pub height: u32,
    pub hw_decode: bool,
    pub device_name: String,
}

impl SessionStats {
    fn new(status: SessionStatus, device_name: String) -> Self {
        Self {
            status,
            fps: 0.0,
            width: 0,
            height: 0,
            hw_decode: false,
            device_name,
        }
    }
}

pub struct DeviceSession {
    pub label: String,
    pub frame: Arc<Mutex<FrameSlot>>,
    pub stats: Arc<Mutex<SessionStats>>,
    paused: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    control_tx: Sender<ControlMsg>,
}

impl DeviceSession {
    pub fn start_adb(
        serial: String,
        label: String,
        profile: StreamProfile,
        prefer_hw: bool,
        ctx: egui::Context,
    ) -> Self {
        let frame = Arc::new(Mutex::new(FrameSlot::empty()));
        let stats = Arc::new(Mutex::new(SessionStats::new(
            SessionStatus::Connecting,
            label.clone(),
        )));
        let paused = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let (control_tx, control_rx) = mpsc::channel();

        let thread_serial = serial.clone();
        let thread_frame = Arc::clone(&frame);
        let thread_stats = Arc::clone(&stats);
        let thread_paused = Arc::clone(&paused);
        let thread_stop = Arc::clone(&stop);
        let thread_tx = control_tx.clone();

        thread::spawn(move || {
            run_adb_session(
                thread_serial,
                profile,
                prefer_hw,
                thread_frame,
                thread_stats,
                thread_paused,
                thread_stop,
                thread_tx,
                control_rx,
                ctx,
            );
        });

        Self {
            label,
            frame,
            stats,
            paused,
            stop,
            control_tx,
        }
    }

    pub fn set_paused(&self, is_paused: bool) {
        self.paused.store(is_paused, Ordering::Relaxed);
    }

    pub fn send_control(&self, msg: ControlMsg) {
        let _ = self.control_tx.send(msg);
    }

    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl Drop for DeviceSession {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn allocate_local_port() -> Result<u16, String> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .map_err(|e| format!("Failed allocating local port: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("Failed reading local port: {e}"))?
        .port();
    Ok(port)
}

// adb forward accepts TCP connections before app_process binds localabstract:scrcpy_<scid>,
// so retry connecting until the server writes its 1-byte dummy handshake.
fn connect_video_with_dummy(
    port: u16,
    stop: &AtomicBool,
    timeout: Duration,
) -> Result<TcpStream, String> {
    let deadline = Instant::now() + timeout;
    let addr = format!("127.0.0.1:{port}");
    loop {
        if stop.load(Ordering::Relaxed) {
            return Err("Cancelled".to_string());
        }
        if let Ok(mut stream) = TcpStream::connect(&addr) {
            let _ = stream.set_nodelay(true);
            let _ = stream.set_read_timeout(Some(Duration::from_millis(400)));
            let mut dummy = [0u8; 1];
            if stream.read_exact(&mut dummy).is_ok() {
                return Ok(stream);
            }
        }
        if Instant::now() >= deadline {
            return Err("Timed out waiting for scrcpy-server handshake".to_string());
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn connect_control_socket(
    port: u16,
    stop: &AtomicBool,
    timeout: Duration,
) -> Result<TcpStream, String> {
    let deadline = Instant::now() + timeout;
    let addr = format!("127.0.0.1:{port}");
    loop {
        if stop.load(Ordering::Relaxed) {
            return Err("Cancelled".to_string());
        }
        if let Ok(stream) = TcpStream::connect(&addr) {
            let _ = stream.set_nodelay(true);
            return Ok(stream);
        }
        if Instant::now() >= deadline {
            return Err("Timed out connecting control socket".to_string());
        }
        thread::sleep(Duration::from_millis(100));
    }
}

#[allow(clippy::too_many_arguments)]
fn run_adb_session(
    serial: String,
    profile: StreamProfile,
    prefer_hw: bool,
    frame: Arc<Mutex<FrameSlot>>,
    stats: Arc<Mutex<SessionStats>>,
    paused: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    control_tx: Sender<ControlMsg>,
    control_rx: Receiver<ControlMsg>,
    ctx: egui::Context,
) {
    let shared_rx = Arc::new(Mutex::new(control_rx));
    let mut attempt: u32 = 0;

    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        if let Ok(mut s) = stats.lock() {
            s.status = SessionStatus::Connecting;
            s.fps = 0.0;
        }
        ctx.request_repaint();

        let permit = match acquire_handshake_permit(&stop) {
            Some(p) => p,
            None => break,
        };

        let port = match allocate_local_port() {
            Ok(p) => p,
            Err(err) => {
                set_error(&stats, err);
                ctx.request_repaint();
                return;
            }
        };

        let scid = (SCID_COUNTER.fetch_add(1, Ordering::Relaxed) & 0x7FFF_FFFF).max(1);
        let result = match adb::launch_scrcpy_server(&serial, port, scid, &profile) {
            Ok(mut server_child) => {
                let res = stream_loop(
                    port,
                    prefer_hw,
                    permit,
                    &frame,
                    &stats,
                    &paused,
                    &stop,
                    &control_tx,
                    Arc::clone(&shared_rx),
                    &ctx,
                );
                let _ = server_child.kill();
                let _ = server_child.wait();
                adb::cleanup_forward(&serial, port);
                res
            }
            Err(err) => {
                drop(permit);
                adb::cleanup_forward(&serial, port);
                Err(err)
            }
        };

        if stop.load(Ordering::Relaxed) {
            break;
        }

        match result {
            Ok(()) => break,
            Err(err) => {
                let was_live = stats
                    .lock()
                    .map(|s| matches!(s.status, SessionStatus::Streaming | SessionStatus::Paused))
                    .unwrap_or(false);
                if was_live {
                    attempt = 0;
                }
                attempt += 1;
                if attempt > 5 {
                    set_error(&stats, err);
                    ctx.request_repaint();
                    return;
                }
                let backoff_ms = match attempt {
                    1 => 1500,
                    2 => 3000,
                    3 => 5000,
                    4 => 7000,
                    _ => 9000,
                };
                if let Ok(mut s) = stats.lock() {
                    s.status = SessionStatus::Connecting;
                    s.fps = 0.0;
                }
                ctx.request_repaint();
                let start_wait = Instant::now();
                while start_wait.elapsed() < Duration::from_millis(backoff_ms) {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(100));
                }
            }
        }
    }

    if let Ok(mut s) = stats.lock() {
        s.status = SessionStatus::Disconnected;
        s.fps = 0.0;
    }
    ctx.request_repaint();
}

#[allow(clippy::too_many_arguments)]
fn stream_loop(
    port: u16,
    prefer_hw: bool,
    permit: HandshakePermit,
    frame: &Arc<Mutex<FrameSlot>>,
    stats: &Arc<Mutex<SessionStats>>,
    paused: &AtomicBool,
    stop: &AtomicBool,
    control_tx: &Sender<ControlMsg>,
    control_rx: Arc<Mutex<Receiver<ControlMsg>>>,
    ctx: &egui::Context,
) -> Result<(), String> {
    let mut video_stream = connect_video_with_dummy(port, stop, Duration::from_secs(18))?;
    let mut control_stream = connect_control_socket(port, stop, Duration::from_secs(5))?;
    drop(permit);

    video_stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .ok();
    let handshake = VideoHandshake::read_after_dummy(&mut video_stream)?;
    handshake.verify_h264()?;

    let (init_w, init_h) = match read_first_session(&mut video_stream, stop)? {
        Some((w, h)) => (w, h),
        None => return Ok(()),
    };

    let mut hw_enabled = prefer_hw;
    let mut decoder = create_decoder(init_w, init_h, &mut hw_enabled)?;
    let mut cur_w = init_w;
    let mut cur_h = init_h;

    if let Ok(mut s) = stats.lock() {
        s.status = SessionStatus::Streaming;
        s.width = cur_w;
        s.height = cur_h;
        s.hw_decode = decoder.is_hw_active();
        if !handshake.device_name.is_empty() {
            s.device_name = handshake.device_name;
        }
    }
    ctx.request_repaint();

    let ctrl_stop = Arc::new(AtomicBool::new(false));
    let ctrl_stop_thread = Arc::clone(&ctrl_stop);
    let ctrl_handle = thread::spawn(move || {
        while !ctrl_stop_thread.load(Ordering::Relaxed) {
            let recv_res = match control_rx.lock() {
                Ok(rx) => rx.recv_timeout(Duration::from_millis(150)),
                Err(_) => break,
            };
            match recv_res {
                Ok(msg) => {
                    let bytes = msg.serialize();
                    if control_stream.write_all(&bytes).is_err() {
                        break;
                    }
                    let _ = control_stream.flush();
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    });

    let mut packet_buf = Vec::with_capacity(64 * 1024);
    let mut y_scratch = Vec::new();
    let mut uv_scratch = Vec::new();
    let mut last_paused = false;
    let mut frame_counter = 0u32;
    let mut fps_timer = Instant::now();
    let mut saved_config = Vec::new();

    video_stream
        .set_read_timeout(Some(Duration::from_millis(500)))
        .ok();

    let loop_res = (|| -> Result<(), String> {
        while !stop.load(Ordering::Relaxed) {
            let packet = match read_packet_poll(&mut video_stream, stop) {
                Ok(Some(p)) => p,
                Ok(None) => continue,
                Err(e) => return Err(e),
            };

            match packet {
                VideoPacket::Session { width, height, .. } => {
                    if width > 0 && height > 0 {
                        cur_w = width;
                        cur_h = height;
                        decoder = create_decoder(cur_w, cur_h, &mut hw_enabled)?;
                        saved_config.clear();
                        if let Ok(mut s) = stats.lock() {
                            s.width = cur_w;
                            s.height = cur_h;
                            s.hw_decode = decoder.is_hw_active();
                        }
                        ctx.request_repaint();
                    }
                }
                VideoPacket::Media {
                    pts,
                    is_config,
                    size,
                    ..
                } => {
                    if size > 16 * 1024 * 1024 {
                        return Err(format!("Invalid packet size: {size}"));
                    }
                    packet_buf.resize(size as usize, 0);
                    video_stream
                        .read_exact(&mut packet_buf)
                        .map_err(|e| format!("Failed reading video packet payload: {e}"))?;

                    if is_config {
                        saved_config.clear();
                        saved_config.extend_from_slice(&packet_buf);
                    }

                    let is_paused = paused.load(Ordering::Relaxed);
                    if is_paused {
                        if !last_paused {
                            last_paused = true;
                            if let Ok(mut s) = stats.lock() {
                                s.status = SessionStatus::Paused;
                                s.fps = 0.0;
                            }
                        }
                        continue;
                    }

                    if last_paused {
                        last_paused = false;
                        if let Ok(mut s) = stats.lock() {
                            s.status = SessionStatus::Streaming;
                        }
                        if !saved_config.is_empty() {
                            let _ = decoder.decode(
                                &saved_config,
                                0,
                                true,
                                &mut y_scratch,
                                &mut uv_scratch,
                            );
                        }
                        let _ = control_tx.send(ControlMsg::ResetVideo);
                    }

                    let decoded = match decoder.decode(
                        &packet_buf,
                        pts,
                        is_config,
                        &mut y_scratch,
                        &mut uv_scratch,
                    ) {
                        Ok(res) => res,
                        Err(_) if decoder.is_hw_active() => {
                            hw_enabled = false;
                            decoder = H264Decoder::new(cur_w, cur_h, false)?;
                            if let Ok(mut s) = stats.lock() {
                                s.hw_decode = false;
                            }
                            if !saved_config.is_empty() {
                                let _ = decoder.decode(
                                    &saved_config,
                                    0,
                                    true,
                                    &mut y_scratch,
                                    &mut uv_scratch,
                                );
                            }
                            let _ = control_tx.send(ControlMsg::ResetVideo);
                            None
                        }
                        Err(e) => return Err(e),
                    };

                    if let Some((w, h)) = decoded {
                        {
                            let mut slot = frame.lock().unwrap();
                            slot.width = w;
                            slot.height = h;
                            std::mem::swap(&mut slot.y_plane, &mut y_scratch);
                            std::mem::swap(&mut slot.uv_plane, &mut uv_scratch);
                            slot.generation = slot.generation.wrapping_add(1);
                        }
                        frame_counter += 1;
                        let elapsed = fps_timer.elapsed();
                        if elapsed >= Duration::from_millis(750) {
                            let fps = frame_counter as f32 / elapsed.as_secs_f32();
                            if let Ok(mut s) = stats.lock() {
                                s.fps = fps;
                                s.status = SessionStatus::Streaming;
                            }
                            frame_counter = 0;
                            fps_timer = Instant::now();
                        }
                        ctx.request_repaint();
                    }
                }
            }
        }
        Ok(())
    })();

    ctrl_stop.store(true, Ordering::Relaxed);
    let _ = ctrl_handle.join();
    loop_res
}

fn create_decoder(w: u32, h: u32, hw_enabled: &mut bool) -> Result<H264Decoder, String> {
    if *hw_enabled {
        if let Ok(dec) = H264Decoder::new(w, h, true) {
            return Ok(dec);
        }
        *hw_enabled = false;
    }
    H264Decoder::new(w, h, false)
}

fn read_first_session(
    stream: &mut TcpStream,
    stop: &AtomicBool,
) -> Result<Option<(u32, u32)>, String> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match read_packet_poll(stream, stop)? {
            Some(VideoPacket::Session { width, height, .. }) if width > 0 && height > 0 => {
                return Ok(Some((width, height)));
            }
            Some(VideoPacket::Session { .. }) => {
                return Err("Invalid session video dimensions (0x0)".to_string());
            }
            Some(VideoPacket::Media { .. }) => {
                return Err("Expected initial v5.2 session packet header".to_string());
            }
            None => {
                if stop.load(Ordering::Relaxed) {
                    return Ok(None);
                }
                if Instant::now() >= deadline {
                    return Err("Timed out waiting for initial session header".to_string());
                }
            }
        }
    }
}

fn read_packet_poll(
    stream: &mut TcpStream,
    stop: &AtomicBool,
) -> Result<Option<VideoPacket>, String> {
    let mut header_buf = [0u8; 12];
    let mut read = 0usize;
    while read < 12 {
        if stop.load(Ordering::Relaxed) {
            return Ok(None);
        }
        match stream.read(&mut header_buf[read..]) {
            Ok(0) => return Err("Device closed video stream".to_string()),
            Ok(n) => read += n,
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                if read == 0 {
                    return Ok(None);
                }
            }
            Err(e) => return Err(format!("Video stream read error: {e}")),
        }
    }
    Ok(Some(VideoPacket::parse(&header_buf)))
}

fn set_error(stats: &Arc<Mutex<SessionStats>>, err: String) {
    if let Ok(mut s) = stats.lock() {
        s.status = SessionStatus::Error(err);
        s.fps = 0.0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore]
    fn test_live_adb_decode() {
        let devices = adb::list_devices().expect("adb devices failed");
        let dev = devices
            .into_iter()
            .find(|d| d.state == "device")
            .expect("no authorized ADB device attached");
        println!("Testing live decode on {} ({})", dev.model, dev.serial);

        let ctx = egui::Context::default();
        let session = DeviceSession::start_adb(
            dev.serial.clone(),
            dev.model.clone(),
            StreamProfile::default(),
            true,
            ctx,
        );

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut nudged = false;
        let mut got_frame = None;
        while Instant::now() < deadline {
            if let Ok(f) = session.frame.lock() {
                if f.width > 0 && f.height > 0 && !f.y_plane.is_empty() {
                    got_frame = Some((f.width, f.height, f.y_plane.len(), f.uv_plane.len()));
                    break;
                }
            }
            if let Ok(s) = session.stats.lock() {
                if let SessionStatus::Error(err) = &s.status {
                    panic!("Live session error: {err}");
                }
                if matches!(s.status, SessionStatus::Streaming) && !nudged {
                    session.send_control(ControlMsg::SetDisplayPower(true));
                    session.send_control(ControlMsg::ResetVideo);
                    nudged = true;
                }
            }
            thread::sleep(Duration::from_millis(150));
        }

        let stats = session.stats.lock().unwrap().clone();
        session.shutdown();
        let (w, h, y_len, uv_len) = got_frame.unwrap_or_else(|| {
            panic!("Timed out waiting for decoded frame (status={:?})", stats.status)
        });
        println!(
            "DECODED OK: {}x{} (Y={}B UV={}B) hw_decode={} device='{}'",
            w, h, y_len, uv_len, stats.hw_decode, stats.device_name
        );
        assert!(w > 0 && h > 0 && y_len > 0 && uv_len > 0);
    }
}
