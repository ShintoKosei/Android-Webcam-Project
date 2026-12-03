// virtual - cam file
use std::os::raw::c_void;
use std::sync::{Condvar, Mutex};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use zune_jpeg::JpegDecoder;

static CAM_RUNNING: AtomicBool = AtomicBool::new(false);
/// The user wants a virtual camera. Separate from `CAM_RUNNING`, which only
/// becomes true once softcam actually handed us a camera object: conflating the
/// two is what let the UI report "started" while `scCreateCamera` was failing.
static CAM_WANTED: AtomicBool = AtomicBool::new(false);
static CAM_ACTIVE: AtomicBool = AtomicBool::new(false);
static CAM_THREAD: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);
#[derive(Clone, Copy, PartialEq)]
struct CamConfig {
    width: u32,
    height: u32,
    rotation: u32,
    fps_tenths: u32,
}
static ACTIVE_CAM_CONFIG: Mutex<Option<CamConfig>> = Mutex::new(None);
static CAM_LIFECYCLE: Mutex<()> = Mutex::new(());
/// Why the last `scCreateCamera` failed, if it did. Surfaced through
/// `cam_status` so the failure is visible instead of silent.
static CAM_CREATE_ERROR: Mutex<Option<String>> = Mutex::new(None);

/// Toggleable instant wakeup (Condvar) vs legacy 5 ms polling, for A/B measurement.
static VC_CONDVAR_WAKEUP: AtomicBool = AtomicBool::new(true);
static VC_HANDOFF_MS_BITS: AtomicU32 = AtomicU32::new(0);
static VC_DROPPED_OVERWRITES: AtomicU64 = AtomicU64::new(0);

/// How long a real frame keeps being re-sent when the phone feed goes quiet,
/// before the "no phone feed" card takes over.
const REAL_FRAME_STALE_AFTER: Duration = Duration::from_secs(2);
/// A real frame is only re-sent once the feed is this late (normal 30 fps
/// arrives every ~33 ms, so this never fires on a healthy stream).
const REPEAT_REAL_FRAME_AFTER: Duration = Duration::from_millis(100);
/// How often the idle card is re-sent while there is no feed at all.
const IDLE_CARD_INTERVAL: Duration = Duration::from_millis(33);
/// How long to keep retrying `scCreateCamera` before reporting failure.
const CAM_CREATE_TIMEOUT: Duration = Duration::from_secs(6);
const CAM_CREATE_RETRY: Duration = Duration::from_millis(120);
/// How long a consumer stays "attached" after softcam last saw it.
///
/// softcam derives `connected()` from a receiver heartbeat that the DirectShow
/// filter bumps every 20 ms, judged dead after 500 ms of silence
/// (`FrameBuffer::WATCHDOG_TIMEOUT`). A receiver whose graph is paused, or that
/// is re-enumerating the device, goes silent for longer than that, so the raw
/// signal flickers on a sub-second rhythm. Believing every flicker means
/// dropping frames — and telling the client to stop pulling from the phone —
/// while somebody is in fact watching. Hold the last sighting instead.
const CONSUMER_HOLD: Duration = Duration::from_secs(3);
/// How long a brand new instance reports a consumer it cannot possibly see yet.
///
/// A receiver that was attached to the previous instance is still holding the
/// *old* shared memory section: softcam names that section with a fixed string,
/// so recreating the camera orphans every existing receiver, and it stays
/// orphaned until the consuming application reopens the device. Nothing in the
/// new section reveals it, so assume one is there for a moment and keep the
/// feed alive while it reopens.
const CONSUMER_REOPEN_GRACE: Duration = Duration::from_secs(6);

/// softcam rejects any dimension that is not a multiple of four, and so does
/// every DirectShow consumer downstream of it.
fn align4(value: u32) -> u32 {
    (value.clamp(4, 16384) / 4) * 4
}

#[derive(serde::Serialize)]
pub struct CamStatus {
    /// A softcam instance exists and the frame loop is running.
    running: bool,
    /// A camera application currently has the device open.
    connected: bool,
    width: u32,
    height: u32,
    rotation: u32,
    fps: f32,
    error: Option<String>,
}

#[tauri::command]
pub fn cam_status() -> CamStatus {
    let config = *ACTIVE_CAM_CONFIG.lock().unwrap();
    CamStatus {
        running: CAM_RUNNING.load(Ordering::Acquire),
        // The raw observation, not the smoothed one: this field is shown to the
        // user as "an application has it open", which should not be padded.
        connected: CAM_CLIENT_RAW.load(Ordering::Relaxed),
        width: config.map_or(0, |c| c.width),
        height: config.map_or(0, |c| c.height),
        rotation: config.map_or(0, |c| c.rotation),
        fps: config.map_or(0.0, |c| c.fps_tenths as f32 / 10.0),
        error: CAM_CREATE_ERROR.lock().unwrap().clone(),
    }
}

/// What sender.rs hands off, depending on which source it read from.
/// MJPEG frames arrive already-encoded and still need a JPEG decode here.
/// RTSP frames arrive already-decoded (by ffmpeg) and go straight to softcam.
/// Both carry their real size, because the phone's stream and the virtual
/// camera's resolution are now allowed to differ (portrait camera, or a camera
/// smaller than the stream).
pub enum IncomingFrame {
    Jpeg(Vec<u8>),
    RawBgr {
        data: Vec<u8>,
        width: u32,
        height: u32,
    },
}

struct StampedFrame {
    frame: IncomingFrame,
    pushed_at: Instant,
}

static LATEST_FRAME: Mutex<Option<StampedFrame>> = Mutex::new(None);
static FRAME_READY_CV: Condvar = Condvar::new();

pub fn set_condvar_wakeup(enabled: bool) {
    VC_CONDVAR_WAKEUP.store(enabled, Ordering::Release);
    FRAME_READY_CV.notify_one();
}

pub fn vc_handoff_ms() -> f32 {
    f32::from_bits(VC_HANDOFF_MS_BITS.load(Ordering::Relaxed))
}

pub fn vc_dropped_overwrites() -> u64 {
    VC_DROPPED_OVERWRITES.load(Ordering::Relaxed)
}

pub fn reset_vc_latency_stats() {
    VC_HANDOFF_MS_BITS.store(0.0_f32.to_bits(), Ordering::Relaxed);
    VC_DROPPED_OVERWRITES.store(0, Ordering::Relaxed);
}

pub fn is_cam_running() -> bool {
    CAM_RUNNING.load(Ordering::Relaxed)
}

#[tauri::command]
pub fn cam_client_connected() -> bool {
    if !CAM_RUNNING.load(Ordering::Relaxed) {
        return false;
    }
    // Softcam reports client presence from the camera handle; the loop owns
    // that handle, so publish its latest observation atomically. This is the
    // smoothed value — see `CONSUMER_HOLD` — because the caller uses it to
    // decide whether to keep the phone streaming at all.
    CAM_CLIENT_CONNECTED.load(Ordering::Relaxed)
}

#[tauri::command]
pub fn set_cam_active(active: bool) {
    CAM_ACTIVE.store(active, Ordering::Relaxed);
}

pub fn is_cam_active() -> bool {
    CAM_ACTIVE.load(Ordering::Relaxed)
}

static CAM_CLIENT_CONNECTED: AtomicBool = AtomicBool::new(false);
/// The last raw `scIsConnected` answer, without the hold window applied.
static CAM_CLIENT_RAW: AtomicBool = AtomicBool::new(false);

#[link(name = "softcam")]
unsafe extern "system" {
    fn scCreateCamera(width: i32, height: i32, frame_rate: f32) -> *mut c_void;
    fn scIsConnected(camera: *mut c_void) -> bool;
    fn scWaitForConnection(camera: *mut c_void, timeout_sec: f32) -> bool;
    fn scSendFrame(camera: *mut c_void, image_data: *const u8);
    fn scDeleteCamera(camera: *mut c_void) -> bool;
}

/// Called by sender.rs whenever it has a new frame ready, in whichever
/// form its source naturally produces. Overwrites rather than queues.
pub fn push_frame(frame: IncomingFrame) {
    let mut guard = LATEST_FRAME.lock().unwrap();
    if guard.is_some() {
        VC_DROPPED_OVERWRITES.fetch_add(1, Ordering::Relaxed);
    }
    *guard = Some(StampedFrame {
        frame,
        pushed_at: Instant::now(),
    });
    if VC_CONDVAR_WAKEUP.load(Ordering::Relaxed) {
        FRAME_READY_CV.notify_one();
    }
}

/// Decodes a JPEG into `out` as BGR, growing `out` when the phone's size
/// changes, and returns the decoded size. The size is the phone's, which is not
/// necessarily the camera's: the caller fits it into the camera buffer
/// afterwards.
///
/// The buffer is owned by the caller because allocating a 1080p BGR frame per
/// picture (6 MB, plus zune's own output) costs ~700 MB/s of allocation at
/// 60 fps. `decode_into` writes straight into the reused buffer.
fn decode_jpeg_to_bgr(jpeg_bytes: &[u8], out: &mut Vec<u8>) -> Option<(u32, u32)> {
    let mut decoder = JpegDecoder::new(jpeg_bytes);
    decoder.decode_headers().ok()?;
    let (dec_w, dec_h) = decoder.dimensions()?;
    if dec_w == 0 || dec_h == 0 {
        return None;
    }
    // Grayscale or CMYK JPEGs would not be three bytes per pixel; the BGR swap
    // below would silently smear the channels, so refuse them.
    let needed = decoder.output_buffer_size()?;
    if needed != dec_w * dec_h * 3 {
        return None;
    }
    if out.len() != needed {
        out.resize(needed, 0);
    }
    decoder.decode_into(out).ok()?;

    // zune writes RGB; softcam wants BGR. Swapping in place avoids a second
    // full-frame pass over a separate buffer.
    for chunk in out.chunks_exact_mut(3) {
        chunk.swap(0, 2);
    }

    Some((dec_w as u32, dec_h as u32))
}

// Small embedded 5x7 font keeps the idle card self-contained and available
// even when the phone is disconnected or the stream has failed.
fn glyph(c: u8) -> [u8; 7] {
    match c {
        b'A' => [14, 17, 17, 31, 17, 17, 17],
        b'B' => [30, 17, 17, 30, 17, 17, 30],
        b'C' => [14, 17, 16, 16, 16, 17, 14],
        b'D' => [30, 17, 17, 17, 17, 17, 30],
        b'E' => [31, 16, 16, 30, 16, 16, 31],
        b'F' => [31, 16, 16, 30, 16, 16, 16],
        b'G' => [14, 17, 16, 23, 17, 17, 15],
        b'H' => [17, 17, 17, 31, 17, 17, 17],
        b'I' => [14, 4, 4, 4, 4, 4, 14],
        b'J' => [7, 2, 2, 2, 18, 18, 12],
        b'K' => [17, 18, 20, 24, 20, 18, 17],
        b'L' => [16, 16, 16, 16, 16, 16, 31],
        b'M' => [17, 27, 21, 21, 17, 17, 17],
        b'N' => [17, 25, 21, 19, 17, 17, 17],
        b'O' => [14, 17, 17, 17, 17, 17, 14],
        b'P' => [30, 17, 17, 30, 16, 16, 16],
        b'Q' => [14, 17, 17, 17, 21, 18, 13],
        b'R' => [30, 17, 17, 30, 20, 18, 17],
        b'S' => [15, 16, 16, 14, 1, 1, 30],
        b'T' => [31, 4, 4, 4, 4, 4, 4],
        b'U' => [17, 17, 17, 17, 17, 17, 14],
        b'V' => [17, 17, 17, 17, 17, 10, 4],
        b'W' => [17, 17, 17, 21, 21, 21, 10],
        b'X' => [17, 17, 10, 4, 10, 17, 17],
        b'Y' => [17, 17, 10, 4, 4, 4, 4],
        b'Z' => [31, 1, 2, 4, 8, 16, 31],
        b'0' => [14, 17, 19, 21, 25, 17, 14],
        b'1' => [4, 12, 4, 4, 4, 4, 14],
        b'2' => [14, 17, 1, 2, 4, 8, 31],
        b'3' => [30, 1, 1, 14, 1, 1, 30],
        b'4' => [2, 6, 10, 18, 31, 2, 2],
        b'5' => [31, 16, 16, 30, 1, 1, 30],
        b'6' => [14, 16, 16, 30, 17, 17, 14],
        b'7' => [31, 1, 2, 4, 8, 8, 8],
        b'8' => [14, 17, 17, 14, 17, 17, 14],
        b'9' => [14, 17, 17, 15, 1, 1, 14],
        b'-' => [0, 0, 0, 31, 0, 0, 0],
        b':' => [0, 4, 4, 0, 4, 4, 0],
        b'.' => [0, 0, 0, 0, 0, 12, 12],
        _ => [0; 7],
    }
}

fn draw_text(
    frame: &mut [u8],
    width: u32,
    height: u32,
    text: &str,
    scale: u32,
    y: u32,
    color: [u8; 3],
) {
    let char_w = 6 * scale;
    let text_w = text.len() as u32 * char_w - scale;
    let mut x = width.saturating_sub(text_w) / 2;
    for c in text.bytes() {
        for (gy, row) in glyph(c.to_ascii_uppercase()).iter().enumerate() {
            for gx in 0..5 {
                if row & (1 << (4 - gx)) != 0 {
                    for sy in 0..scale {
                        for sx in 0..scale {
                            let px = x + gx * scale + sx;
                            let py = y + gy as u32 * scale + sy;
                            if px < width && py < height {
                                let i = ((py * width + px) * 3) as usize;
                                frame[i..i + 3].copy_from_slice(&color);
                            }
                        }
                    }
                }
            }
        }
        x += char_w;
    }
}

fn idle_frame(width: u32, height: u32, active: bool) -> Vec<u8> {
    let mut frame = vec![0x18; (width * height * 3) as usize];
    for y in height / 2 - ((height / 5).min(70))..height / 2 + ((height / 5).min(70)) {
        for x in width / 10..width - width / 10 {
            let i = ((y * width + x) * 3) as usize;
            frame[i..i + 3].copy_from_slice(&[27, 31, 43]);
        }
    }
    let scale = (width.min(height) / 180).clamp(1, 5);
    let (title, subtitle) = if active {
        ("VIRTUAL CAM ACTIVE", "CONNECTING...")
    } else {
        ("VIRTUAL CAM IS TURNED OFF IN CLIENT", "CONNECT PHONE IN AWC")
    };
    draw_text(
        &mut frame,
        width,
        height,
        title,
        scale,
        height / 2 - 8 * scale,
        [220, 225, 238],
    );
    draw_text(
        &mut frame,
        width,
        height,
        subtitle,
        scale,
        height / 2 + 2 * scale,
        [130, 165, 230],
    );
    frame
}

#[tauri::command]
pub fn init_cam(
    on: bool,
    height: u32,
    width: u32,
    rotation: Option<u32>,
    fps: Option<f32>,
) {
    let _lifecycle = CAM_LIFECYCLE.lock().unwrap();
    let rotation = rotation.unwrap_or(0) % 360;
    let frame_rate = fps
        .filter(|f| f.is_finite() && *f > 0.0)
        .unwrap_or(60.0)
        .clamp(1.0, 240.0);
    // softcam refuses dimensions that are not a multiple of four, and would
    // simply hand back a null camera.
    let width = align4(width);
    let height = align4(height);
    let desired = CamConfig {
        width,
        height,
        rotation,
        fps_tenths: (frame_rate * 10.0).round() as u32,
    };
    println!(
        "Cam Init {} ({}x{} @ {:.1} fps, rot {})",
        on, width, height, frame_rate, rotation
    );

    if on {
        if CAM_WANTED.load(Ordering::Acquire)
            && *ACTIVE_CAM_CONFIG.lock().unwrap() == Some(desired)
        {
            return;
        }
        // Stop any running camera first so rapid shape/FPS changes cannot race.
        CAM_WANTED.store(false, Ordering::Release);
        FRAME_READY_CV.notify_all();
        if let Some(handle) = CAM_THREAD.lock().unwrap().take() {
            let _ = handle.join();
        }
        *ACTIVE_CAM_CONFIG.lock().unwrap() = Some(desired);
        CAM_WANTED.store(true, Ordering::Release);
        let handle = std::thread::spawn(move || {
            start_cam(height, width, rotation, frame_rate);
        });
        *CAM_THREAD.lock().unwrap() = Some(handle);
    } else {
        CAM_WANTED.store(false, Ordering::Release);
        FRAME_READY_CV.notify_all();
        if let Some(handle) = CAM_THREAD.lock().unwrap().take() {
            let _ = handle.join();
        }
        *ACTIVE_CAM_CONFIG.lock().unwrap() = None;
        *CAM_CREATE_ERROR.lock().unwrap() = None;
    }
}

/// Creates the softcam instance, retrying while another handle to its shared
/// memory is still open.
///
/// softcam keeps a single instance per session behind one fixed named shared
/// memory section, and `CreateFileMapping` fails while *any* handle to it
/// remains open. Deleting our instance closes only our handle: a camera
/// application that has not yet noticed the sender went away still holds one,
/// and it only lets go after the sender watchdog times out. Because changing
/// the resolution or the orientation means delete-then-create, the create can
/// land inside that window and fail. Retrying for a few seconds recovers
/// instead of leaving the user with no camera and a UI that claims otherwise.
/// Which other programs currently have our `softcam.dll` mapped.
///
/// A DirectShow filter is loaded into the address space of every application
/// that opens the device, so this answers two questions at once: who is
/// watching our camera, and — when an install fails with "Error opening file
/// for writing" — who is holding the DLL. NVIDIA Broadcast is the usual
/// culprit: it enumerates capture devices at startup and keeps ours open.
///
/// `Get-Process` answers it without a Toolhelp dependency, but modules are
/// matched by name alone, so a different vendor's `softcam.dll` would be
/// blamed for our problem. Filtering on the install directory keeps the
/// accusation honest.
fn softcam_holders() -> Vec<String> {
    let Ok(own_dir) = std::env::current_exe() else {
        return Vec::new();
    };
    let Some(own_dir) = own_dir.parent() else {
        return Vec::new();
    };
    let own_exe = std::env::current_exe()
        .ok()
        .and_then(|path| path.file_stem().map(|n| n.to_string_lossy().to_lowercase()));

    // Ask PowerShell for the ones that really mapped *our* DLL. The quoting is
    // awkward but this is a failure path that runs at most once per attempt.
    // The pattern is deliberately loose: softcam is registered with a `\\?\`
    // verbatim prefix, so an exact prefix match would miss the real path.
    let tag = own_dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "AWC".to_string());
    let script = format!(
        "Get-Process -ErrorAction SilentlyContinue | ForEach-Object {{ \
           try {{ if ($_.Modules | Where-Object {{ $_.ModuleName -eq 'softcam.dll' -and \
           $_.FileName -like '*{tag}*' }}) {{ $_.ProcessName }} }} catch {{}} }} | \
         Sort-Object -Unique"
    );
    let output = {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        std::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
                &script,
            ])
            // A GUI process would otherwise flash a console window every time
            // the create fails.
            .creation_flags(CREATE_NO_WINDOW)
            .output()
    };
    let Ok(output) = output else {
        return Vec::new();
    };

    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        // Our own process has the DLL mapped by definition; naming it would be
        // absurd advice ("close AWC to let AWC create a camera").
        .filter(|name| own_exe.as_deref() != Some(&name.to_lowercase()))
        .map(|name| format!("{name}.exe"))
        .collect()
}

fn create_camera(width: u32, height: u32, frame_rate: f32) -> Option<*mut c_void> {
    let deadline = Instant::now() + CAM_CREATE_TIMEOUT;
    let mut attempts = 0u32;
    loop {
        let cam = unsafe { scCreateCamera(width as i32, height as i32, frame_rate) };
        if !cam.is_null() {
            *CAM_CREATE_ERROR.lock().unwrap() = None;
            return Some(cam);
        }
        attempts += 1;
        if !CAM_WANTED.load(Ordering::Acquire) {
            return None;
        }
        if Instant::now() >= deadline {
            // Naming the offender matters: "close the software that is using
            // it" is unactionable when the software is a tray app the user
            // forgot was running, and softcam's single-instance rule means one
            // such app blocks us forever, not for a moment.
            let holders = softcam_holders();
            let message = if holders.is_empty() {
                format!(
                    "softcam 拒绝了 {width}×{height}（重试 {attempts} 次）：另一个虚拟摄像头实例仍被占用，请关掉正在使用它的软件后重试"
                )
            } else {
                format!(
                    "softcam 拒绝了 {width}×{height}（重试 {attempts} 次）：{} 正占用虚拟摄像头，关掉它后重试",
                    holders.join("、")
                )
            };
            eprintln!("softcam: {message}");
            *CAM_CREATE_ERROR.lock().unwrap() = Some(message);
            return None;
        }
        std::thread::sleep(CAM_CREATE_RETRY);
    }
}

fn start_cam(height: u32, width: u32, rotation: u32, frame_rate: f32) {
    println!(
        "Cam loop started ({}x{} @ {:.1} fps, rotation {rotation})",
        width, height, frame_rate
    );

    let Some(cam) = create_camera(width, height, frame_rate) else {
        CAM_RUNNING.store(false, Ordering::Release);
        *ACTIVE_CAM_CONFIG.lock().unwrap() = None;
        return;
    };
    CAM_RUNNING.store(true, Ordering::Release);

    // Allocated once, reused for every frame regardless of which branch
    // below fills it — this is the "no per-frame alloc" rule from above.
    let mut bgr_scratch = vec![0u8; (width * height * 3) as usize];
    // Reused JPEG decode target, so MJPEG mode does not allocate per frame.
    let mut decode_buf: Vec<u8> = Vec::new();

    let inactive_frame = idle_frame(width, height, false);
    let active_frame = idle_frame(width, height, true);
    let mut last_frame_at = Instant::now();
    let mut last_real_frame_at: Option<Instant> = None;
    let mut connected = false;
    let created_at = Instant::now();
    let mut last_consumer_at: Option<Instant> = None;
    while CAM_WANTED.load(Ordering::Acquire) {
        let raw = unsafe { scIsConnected(cam) };
        if raw {
            last_consumer_at = Some(Instant::now());
        }
        // Keep feeding for a moment after the last sighting, and for a moment
        // after (re)creating the instance, because both gaps are expected and
        // neither means the user stopped watching.
        let now_connected = raw
            || last_consumer_at.is_some_and(|at| at.elapsed() < CONSUMER_HOLD)
            || created_at.elapsed() < CONSUMER_REOPEN_GRACE;
        CAM_CLIENT_RAW.store(raw, Ordering::Relaxed);
        let just_connected = now_connected && !connected;
        if just_connected {
            println!("softcam: client connected");
        }
        if !now_connected && connected {
            println!("softcam: client disconnected");
        }
        connected = now_connected;
        CAM_CLIENT_CONNECTED.store(now_connected, Ordering::Relaxed);
        if just_connected {
            // Make the first frame (idle card or last video frame) go out right away.
            last_frame_at = Instant::now()
                .checked_sub(REPEAT_REAL_FRAME_AFTER)
                .unwrap_or_else(Instant::now);
        }
        if !now_connected {
            let guard = LATEST_FRAME.lock().unwrap();
            let (mut guard, _) = FRAME_READY_CV
                .wait_timeout(guard, Duration::from_millis(20))
                .unwrap();
            guard.take();
            continue;
        }
        let stamped = if VC_CONDVAR_WAKEUP.load(Ordering::Relaxed) {
            let mut guard = LATEST_FRAME.lock().unwrap();
            if guard.is_none() {
                guard = FRAME_READY_CV
                    .wait_timeout(guard, Duration::from_millis(20))
                    .unwrap()
                    .0;
            }
            guard.take()
        } else {
            LATEST_FRAME.lock().unwrap().take()
        };
        let Some(stamped) = stamped else {
            // No new frame from the phone. `bgr_scratch` always holds the last
            // real frame (both branches below leave it that way), so a short
            // gap keeps showing video; only a long gap falls back to the card.
            let showing_real_frame =
                last_real_frame_at.is_some_and(|at| at.elapsed() < REAL_FRAME_STALE_AFTER);
            let repeat_after = if showing_real_frame {
                // Only repeat when the feed is genuinely late, not on normal
                // jitter, so a steady stream never gets duplicate frames.
                REPEAT_REAL_FRAME_AFTER
            } else {
                IDLE_CARD_INTERVAL
            };
            if last_frame_at.elapsed() >= repeat_after {
                let output = if showing_real_frame {
                    bgr_scratch.as_slice()
                } else if CAM_ACTIVE.load(Ordering::Relaxed) {
                    active_frame.as_slice()
                } else {
                    inactive_frame.as_slice()
                };
                unsafe { scSendFrame(cam, output.as_ptr()) };
                last_frame_at = Instant::now();
            }
            if !VC_CONDVAR_WAKEUP.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(5));
            }
            continue;
        };

        let handoff_ms = stamped.pushed_at.elapsed().as_secs_f32() * 1000.0;
        let prev_handoff = f32::from_bits(VC_HANDOFF_MS_BITS.load(Ordering::Relaxed));
        let smoothed = if prev_handoff == 0.0 {
            handoff_ms
        } else {
            prev_handoff * 0.85 + handoff_ms * 0.15
        };
        VC_HANDOFF_MS_BITS.store(smoothed.to_bits(), Ordering::Relaxed);

        match stamped.frame {
            IncomingFrame::Jpeg(jpeg_bytes) => {
                let Some((src_w, src_h)) = decode_jpeg_to_bgr(&jpeg_bytes, &mut decode_buf) else {
                    continue;
                };
                // The phone's JPEG is whatever size it captured; the camera may
                // have been started at a different (or portrait) resolution.
                if !crate::fit::transform_bgr(
                    &decode_buf,
                    src_w as usize,
                    src_h as usize,
                    &mut bgr_scratch,
                    width as usize,
                    height as usize,
                    rotation,
                ) {
                    continue;
                }
                crate::flip::flip_in_place(&mut bgr_scratch, width as usize, height as usize);
                unsafe { scSendFrame(cam, bgr_scratch.as_ptr()) };
                last_frame_at = Instant::now();
                last_real_frame_at = Some(last_frame_at);
            }
            IncomingFrame::RawBgr {
                data,
                width: src_w,
                height: src_h,
            } => {
                // Already decoded upstream (ffmpeg) — only the fit is left.
                if !crate::fit::transform_bgr(
                    &data,
                    src_w as usize,
                    src_h as usize,
                    &mut bgr_scratch,
                    width as usize,
                    height as usize,
                    rotation,
                ) {
                    continue;
                }
                crate::flip::flip_in_place(&mut bgr_scratch, width as usize, height as usize);
                unsafe { scSendFrame(cam, bgr_scratch.as_ptr()) };
                last_frame_at = Instant::now();
                last_real_frame_at = Some(last_frame_at);
            }
        }
    }

    unsafe { scDeleteCamera(cam) };
    CAM_CLIENT_CONNECTED.store(false, Ordering::Relaxed);
    CAM_CLIENT_RAW.store(false, Ordering::Relaxed);
    CAM_RUNNING.store(false, Ordering::Release);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bench_vc_handoff_polling_vs_condvar() {
        for (label, use_cv) in [("legacy_5ms_poll", false), ("condvar_wakeup", true)] {
            set_condvar_wakeup(use_cv);
            *LATEST_FRAME.lock().unwrap() = None;
            let running = std::sync::Arc::new(AtomicBool::new(true));
            let r2 = running.clone();
            let consumer = thread::spawn(move || {
                let mut latencies = Vec::with_capacity(30);
                while r2.load(Ordering::Relaxed) || LATEST_FRAME.lock().unwrap().is_some() {
                    let item = if use_cv {
                        let mut g = LATEST_FRAME.lock().unwrap();
                        if g.is_none() {
                            g = FRAME_READY_CV.wait_timeout(g, Duration::from_millis(20)).unwrap().0;
                        }
                        g.take()
                    } else {
                        let v = LATEST_FRAME.lock().unwrap().take();
                        if v.is_none() {
                            thread::sleep(Duration::from_millis(5));
                        }
                        v
                    };
                    if let Some(s) = item {
                        latencies.push(s.pushed_at.elapsed().as_secs_f32() * 1000.0);
                    }
                }
                latencies
            });

            for _ in 0..30 {
                thread::sleep(Duration::from_millis(16));
                push_frame(IncomingFrame::RawBgr {
                    data: Vec::new(),
                    width: 0,
                    height: 0,
                });
            }
            thread::sleep(Duration::from_millis(25));
            running.store(false, Ordering::Relaxed);
            FRAME_READY_CV.notify_one();
            let lats = consumer.join().unwrap();
            let avg = lats.iter().sum::<f32>() / lats.len().max(1) as f32;
            let max = lats.iter().copied().fold(0.0_f32, f32::max);
            println!("[vc_handoff {label}] n={} avg={avg:.2}ms max={max:.2}ms", lats.len());
            if use_cv {
                assert!(avg < 2.0, "condvar wakeup should be sub-2ms, got {avg:.2}ms");
            }
        }
        set_condvar_wakeup(true);
    }
}
