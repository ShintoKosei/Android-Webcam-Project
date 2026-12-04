// sender.rs — middleman between the phone stream and vc.rs / UI preview.

use crate::mjpeg::{self, MjpegEnd};
use crate::vc::{cam_client_connected, is_cam_active, is_cam_running, push_frame, IncomingFrame};
use ffmpeg_next as ff;
use ffmpeg_sys_next as ffi;
// `Packet::as_mut_ptr` lives in the `Mut` trait; without it there is no way to
// hand the packet to `av_packet_unref`, which ffmpeg 8 no longer does for us.
use ff::packet::Mut as _;
use serde::{Deserialize, Serialize};
use std::ffi::{c_int, c_void, CString};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::Mutex;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use std::time::{SystemTime, UNIX_EPOCH};
use tauri::ipc::{Channel, InvokeResponseBody};
use zune_jpeg::JpegDecoder;

static SENDER_RUNNING: AtomicBool = AtomicBool::new(false);
static SENDER_STOPPING: AtomicBool = AtomicBool::new(false);
static SENDER_THREAD: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);
// Allow 2 frames in flight so Rust encoding and WebView decoding overlap
// instead of running in strict lockstep (which capped 60 fps feeds to ~30 fps).
const MAX_PREVIEW_IN_FLIGHT: u32 = 2;
// How many packets in a row may fail to decode before the RTSP session is torn
// down and rebuilt. One corrupt packet is routine; a long run means the stream
// is broken and a fresh handshake is the only way out.
const MAX_BAD_PACKETS: u32 = 30;
/// Frames to measure before judging whether the GPU decoder is actually faster
/// than the software one. At 60 fps this is about two seconds.
const HW_PROBE_FRAMES: u32 = 120;
/// If a hardware-decoded frame costs more than this, the readback is losing to
/// a plain software decode and the session drops to software.
const HW_MAX_FRAME_MS: f32 = 11.0;
// Which preview frame ids have been sent but not acknowledged. Tracking the ids
// (rather than a bare counter) means a duplicated or replayed acknowledgement
// cannot drive the count below the real number of frames in flight.
static PREVIEW_OUTSTANDING: Mutex<[u32; MAX_PREVIEW_IN_FLIGHT as usize]> =
    Mutex::new([0; MAX_PREVIEW_IN_FLIGHT as usize]);
static PREVIEW_LAST_SENT_MS: AtomicU64 = AtomicU64::new(0);
static PREVIEW_MIN_VALID_ID: AtomicU32 = AtomicU32::new(1);
static NEXT_PREVIEW_FRAME_ID: AtomicU32 = AtomicU32::new(1);
static PREVIEW_ENABLED: AtomicBool = AtomicBool::new(false);
static LAST_SENDER_END_REASON: Mutex<String> = Mutex::new(String::new());
static STREAM_WIDTH: AtomicU32 = AtomicU32::new(0);
static STREAM_HEIGHT: AtomicU32 = AtomicU32::new(0);
// Per-operation deadline (epoch ms) checked by FFmpeg's AVIOInterruptCB so
// stalled RTSP handshakes or half-open WiFi sockets never wedge stop_sender().
static RTSP_IO_DEADLINE_MS: AtomicU64 = AtomicU64::new(0);
const DECODER_NONE: u8 = 0;
const DECODER_STARTING: u8 = 1;
const DECODER_HARDWARE: u8 = 2;
const DECODER_SOFTWARE: u8 = 3;
static DECODER_MODE: AtomicU8 = AtomicU8::new(DECODER_NONE);

static HW_DECODE_FAILED_THIS_SESSION: AtomicBool = AtomicBool::new(false);
/// What the user asked for, as opposed to what this session ended up doing.
/// 0 = auto (prefer the GPU, drop to software when it loses), 1 = hardware
/// only, 2 = software only.
const DECODER_PREF_AUTO: u8 = 0;
const DECODER_PREF_HARDWARE: u8 = 1;
const DECODER_PREF_SOFTWARE: u8 = 2;
static DECODER_PREF: AtomicU8 = AtomicU8::new(DECODER_PREF_AUTO);

static CLIENT_FRAMES: AtomicU64 = AtomicU64::new(0);
static CLIENT_BYTES_RECEIVED: AtomicU64 = AtomicU64::new(0);
/// Time spent inside `avcodec_receive_frame`, summed over frames.
static DECODE_NS: AtomicU64 = AtomicU64::new(0);
/// Time spent converting, pushing to the virtual camera and handing the frame
/// to the preview encoder, summed over the same frames.
static PROCESS_NS: AtomicU64 = AtomicU64::new(0);
static TIMED_FRAMES: AtomicU64 = AtomicU64::new(0);
/// Milliseconds of delay between a frame's position in the stream and the
/// moment it reaches the preview, in microseconds, summed over frames.
static LATENCY_US: AtomicU64 = AtomicU64::new(0);
/// Frames that contributed to `LATENCY_US`. Kept separate from `TIMED_FRAMES`
/// because a stream without usable timestamps still times decode and process
/// but cannot contribute a latency sample.
static LATENCY_FRAMES: AtomicU64 = AtomicU64::new(0);

/// Upper bound for frames handed to the virtual camera and the preview, in
/// frames per second. 0 means "follow the phone" (no limiting).
static TARGET_FPS: AtomicU32 = AtomicU32::new(0);

#[tauri::command]
pub fn set_target_fps(fps: u32) {
    TARGET_FPS.store(fps.min(240), Ordering::Relaxed);
}

#[tauri::command]
pub fn target_fps() -> u32 {
    TARGET_FPS.load(Ordering::Relaxed)
}

// ---------------------------------------------------------------------------
// Low latency mode and transport selection
// ---------------------------------------------------------------------------

/// When on (the default) the RTSP demuxer gets a minimal probe, `max_delay=0`
/// and the decoder is told not to reorder, and frames that arrive in a burst
/// are drained to the newest one instead of being played out late. When off,
/// every frame is kept — steadier picture, more delay.
static LOW_LATENCY_MODE: AtomicBool = AtomicBool::new(true);

/// 0 = auto (UDP unless the URL is loopback), 1 = force TCP, 2 = force UDP.
/// UDP is the lower-latency choice on Wi-Fi; TCP is required over adb forward
/// and is the safer choice on a lossy link.
static RTSP_TRANSPORT_PREF: AtomicU8 = AtomicU8::new(0);

static LAT_RTSP_OPEN_MS_BITS: AtomicU32 = AtomicU32::new(0);
static LAT_FIRST_FRAME_MS_BITS: AtomicU32 = AtomicU32::new(0);
static LAT_DECODE_MS_BITS: AtomicU32 = AtomicU32::new(0);
static LAT_CONVERT_MS_BITS: AtomicU32 = AtomicU32::new(0);
static LAT_INTER_FRAME_MS_BITS: AtomicU32 = AtomicU32::new(0);
static LAT_JITTER_MS_BITS: AtomicU32 = AtomicU32::new(0);
static LAT_DROPPED_FRAMES: AtomicU64 = AtomicU64::new(0);
static LAT_ACTIVE_TRANSPORT: Mutex<String> = Mutex::new(String::new());

#[derive(Serialize, Clone)]
pub struct LatencyStats {
    pub low_latency_mode: bool,
    pub transport: String,
    pub rtsp_open_ms: f32,
    pub first_frame_ms: f32,
    pub decode_ms: f32,
    pub convert_ms: f32,
    pub vc_handoff_ms: f32,
    pub pipeline_ms: f32,
    pub inter_frame_ms: f32,
    pub jitter_ms: f32,
    pub dropped_frames: u64,
}

#[tauri::command]
pub fn set_low_latency_mode(enabled: bool) {
    LOW_LATENCY_MODE.store(enabled, Ordering::Release);
    set_vc_condvar_wakeup(enabled);
}

/// The instant-wakeup handoff only exists on the Windows virtual camera; on
/// other platforms the frame is picked up by the capture thread's own timer.
#[cfg(windows)]
fn set_vc_condvar_wakeup(enabled: bool) {
    crate::vc::set_condvar_wakeup(enabled);
}
#[cfg(not(windows))]
fn set_vc_condvar_wakeup(_enabled: bool) {}

#[cfg(windows)]
fn vc_handoff_ms() -> f32 {
    crate::vc::vc_handoff_ms()
}
#[cfg(not(windows))]
fn vc_handoff_ms() -> f32 {
    0.0
}

#[cfg(windows)]
fn vc_dropped_overwrites() -> u64 {
    crate::vc::vc_dropped_overwrites()
}
#[cfg(not(windows))]
fn vc_dropped_overwrites() -> u64 {
    0
}

#[tauri::command]
pub fn set_rtsp_transport(mode: String) {
    let code = match mode.to_ascii_lowercase().as_str() {
        "tcp" => 1,
        "udp" => 2,
        _ => 0, // auto
    };
    RTSP_TRANSPORT_PREF.store(code, Ordering::Release);
}

#[tauri::command]
pub fn sender_latency_stats() -> LatencyStats {
    let decode_ms = f32::from_bits(LAT_DECODE_MS_BITS.load(Ordering::Relaxed));
    let convert_ms = f32::from_bits(LAT_CONVERT_MS_BITS.load(Ordering::Relaxed));
    let handoff_ms = vc_handoff_ms();
    LatencyStats {
        low_latency_mode: LOW_LATENCY_MODE.load(Ordering::Acquire),
        transport: LAT_ACTIVE_TRANSPORT.lock().unwrap().clone(),
        rtsp_open_ms: f32::from_bits(LAT_RTSP_OPEN_MS_BITS.load(Ordering::Relaxed)),
        first_frame_ms: f32::from_bits(LAT_FIRST_FRAME_MS_BITS.load(Ordering::Relaxed)),
        decode_ms,
        convert_ms,
        vc_handoff_ms: handoff_ms,
        pipeline_ms: decode_ms + convert_ms + handoff_ms,
        inter_frame_ms: f32::from_bits(LAT_INTER_FRAME_MS_BITS.load(Ordering::Relaxed)),
        jitter_ms: f32::from_bits(LAT_JITTER_MS_BITS.load(Ordering::Relaxed)),
        dropped_frames: LAT_DROPPED_FRAMES.load(Ordering::Relaxed)
            + vc_dropped_overwrites(),
    }
}

fn reset_latency_stats() {
    for slot in [
        &LAT_RTSP_OPEN_MS_BITS,
        &LAT_FIRST_FRAME_MS_BITS,
        &LAT_DECODE_MS_BITS,
        &LAT_CONVERT_MS_BITS,
        &LAT_INTER_FRAME_MS_BITS,
        &LAT_JITTER_MS_BITS,
    ] {
        slot.store(0.0_f32.to_bits(), Ordering::Relaxed);
    }
    LAT_DROPPED_FRAMES.store(0, Ordering::Relaxed);
    *LAT_ACTIVE_TRANSPORT.lock().unwrap() = String::new();
    reset_vc_latency_stats();
}

#[cfg(windows)]
fn reset_vc_latency_stats() {
    crate::vc::reset_vc_latency_stats();
}
#[cfg(not(windows))]
fn reset_vc_latency_stats() {}

/// Exponentially weighted store, so a single slow frame does not make the
/// overlay jump around. The weight is tuned for a ~1 s window at 60 fps.
fn ema_store(slot: &AtomicU32, sample: f32) {
    let previous = f32::from_bits(slot.load(Ordering::Relaxed));
    let next = if previous.is_finite() && previous > 0.0 {
        previous * 0.94 + sample * 0.06
    } else {
        sample
    };
    slot.store(next.to_bits(), Ordering::Relaxed);
}

/// How the RTSP connection should be opened for this URL.
#[derive(Clone, Copy)]
struct RtspLatencyOptions {
    transport: &'static str,
    ffmpeg_low_latency: bool,
    decoder_low_latency: bool,
}

impl RtspLatencyOptions {
    fn from_globals(url: &str) -> Self {
        let low_lat = LOW_LATENCY_MODE.load(Ordering::Acquire);
        let is_loopback = url.contains("127.0.0.1") || url.contains("localhost");
        let pref = RTSP_TRANSPORT_PREF.load(Ordering::Acquire);
        let transport = if is_loopback {
            // adb forward only supports TCP.
            "tcp"
        } else {
            match pref {
                1 => "tcp",
                2 => "udp",
                _ => if low_lat { "udp" } else { "tcp" },
            }
        };
        Self {
            transport,
            ffmpeg_low_latency: low_lat,
            decoder_low_latency: low_lat,
        }
    }
}

/// Drops frames so the forwarded rate stays at or below the configured cap.
///
/// A plain "at least one interval since the last frame" test would quantise
/// hard: a 30 fps source capped at 25 fps would settle on every second frame
/// (15 fps) because 33 ms never reaches 40 ms. Instead the deadline advances
/// by exactly one interval, so short and long gaps average out to the cap.
struct FpsGate {
    /// Frames the cap has allowed but that have not been used yet, in units of
    /// one frame. Refilled from elapsed time, spent one per frame.
    credit: f32,
    last: Instant,
    fps: u32,
    /// Rate to use while the user has not picked a cap (0 = unlimited).
    fallback_fps: u32,
}

impl FpsGate {
    fn new(fallback_fps: u32) -> Self {
        Self { credit: 1.0, last: Instant::now(), fps: 0, fallback_fps }
    }

    fn allow(&mut self) -> bool {
        let configured = TARGET_FPS.load(Ordering::Relaxed);
        let fps = if configured > 0 { configured } else { self.fallback_fps };
        let now = Instant::now();
        let elapsed = now.duration_since(self.last).as_secs_f32();
        self.last = now;
        // Changing the cap invalidates the credit built up under the old one.
        if fps != self.fps {
            self.fps = fps;
            self.credit = 1.0;
        }
        if fps == 0 {
            return true;
        }

        // Refill by elapsed time rather than tracking a "next allowed instant".
        // Frames do not arrive evenly - RTSP over TCP delivers them in clumps,
        // and a hardware decoder emits them in clumps - and a deadline makes
        // each clump pass exactly one frame, which quietly turns a 60 fps cap
        // into ~47. Credit lets a clump through as long as the average holds.
        //
        // The ceiling on stored credit matters after a stall: without it, a
        // paused window or a reconnect would release a flood of frames.
        let ceiling = fps as f32 * 0.25;
        self.credit = (self.credit + elapsed * fps as f32).min(ceiling);
        if self.credit >= 1.0 {
            self.credit -= 1.0;
            true
        } else {
            false
        }
    }
}

#[derive(Clone, Copy)]
struct CpuSnapshot {
    busy: u64,
    total: u64,
}

#[derive(Clone, Copy)]
struct MetricsSample {
    at: Instant,
    frames: u64,
    bytes: u64,
    decode_ns: u64,
    process_ns: u64,
    timed_frames: u64,
    latency_us: u64,
    latency_frames: u64,
}

static LAST_CPU_SNAPSHOT: Mutex<Option<CpuSnapshot>> = Mutex::new(None);
static LAST_METRICS_SAMPLE: Mutex<Option<MetricsSample>> = Mutex::new(None);

#[derive(Serialize)]
pub struct SenderStats {
    client_cpu_percent: Option<f32>,
    client_fps: Option<f32>,
    client_rx_mbps: Option<f32>,
    /// Milliseconds per frame inside the decoder.
    client_decode_ms: Option<f32>,
    /// Milliseconds per frame in colour conversion, the virtual camera push and
    /// the preview hand-off. The decoder and this run on the same thread, so
    /// their sum against 16.7 ms is what decides whether 60 fps is reachable.
    client_process_ms: Option<f32>,
    /// Milliseconds a frame spends between leaving the phone and reaching the
    /// preview: how far behind the live edge it already was when it left the
    /// decoder (the stream's own timestamps say this exactly, without any clock
    /// sync) plus the decode and conversion this machine adds on top.
    ///
    /// This is the part of the delay the client can see and fix. Camera
    /// exposure and the phone's encode are upstream of it and are not included.
    client_latency_ms: Option<f32>,
}

#[tauri::command]
pub fn sender_stats() -> SenderStats {
    let client_cpu_percent = current_cpu_snapshot().and_then(|current| {
        let mut previous = LAST_CPU_SNAPSHOT.lock().unwrap();
        let result = previous.and_then(|old| {
            let total_delta = current.total.saturating_sub(old.total);
            let busy_delta = current.busy.saturating_sub(old.busy);
            (total_delta > 0).then(|| (busy_delta as f32 / total_delta as f32 * 100.0).clamp(0.0, 100.0))
        });
        *previous = Some(current);
        result
    });

    let (client_fps, client_rx_mbps, client_decode_ms, client_process_ms, client_latency_ms) =
        if SENDER_RUNNING.load(Ordering::Acquire) {
            let now = Instant::now();
            let frames = CLIENT_FRAMES.load(Ordering::Relaxed);
            let bytes = CLIENT_BYTES_RECEIVED.load(Ordering::Relaxed);
            let decode_ns = DECODE_NS.load(Ordering::Relaxed);
            let process_ns = PROCESS_NS.load(Ordering::Relaxed);
            let timed = TIMED_FRAMES.load(Ordering::Relaxed);
            let latency_us = LATENCY_US.load(Ordering::Relaxed);
            let latency_frames = LATENCY_FRAMES.load(Ordering::Relaxed);
            let mut previous = LAST_METRICS_SAMPLE.lock().unwrap();
            let rates = previous.and_then(|old| {
                let seconds = now.duration_since(old.at).as_secs_f32();
                (seconds > 0.0).then(|| {
                    let timed_delta = timed.saturating_sub(old.timed_frames).max(1) as f32;
                    let latency_delta = latency_frames.saturating_sub(old.latency_frames);
                    (
                        frames.saturating_sub(old.frames) as f32 / seconds,
                        bytes.saturating_sub(old.bytes) as f32 * 8.0 / seconds / 1_000_000.0,
                        decode_ns.saturating_sub(old.decode_ns) as f32 / timed_delta / 1e6,
                        process_ns.saturating_sub(old.process_ns) as f32 / timed_delta / 1e6,
                        (latency_delta > 0).then(|| {
                            latency_us.saturating_sub(old.latency_us) as f32
                                / latency_delta as f32
                                / 1000.0
                        }),
                    )
                })
            });
            *previous = Some(MetricsSample {
                at: now,
                frames,
                bytes,
                decode_ns,
                process_ns,
                timed_frames: timed,
                latency_us,
                latency_frames,
            });
            rates.map_or((None, None, None, None, None), |(fps, mbps, dec, proc, lat)| {
                (Some(fps), Some(mbps), Some(dec), Some(proc), lat)
            })
        } else {
            *LAST_METRICS_SAMPLE.lock().unwrap() = None;
            (None, None, None, None, None)
        };

    SenderStats {
        client_cpu_percent,
        client_fps,
        client_rx_mbps,
        client_decode_ms,
        client_process_ms,
        client_latency_ms,
    }
}

#[cfg(windows)]
#[repr(C)]
struct FileTime {
    low: u32,
    high: u32,
}

#[cfg(windows)]
impl FileTime {
    fn value(&self) -> u64 {
        (u64::from(self.high) << 32) | u64::from(self.low)
    }
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetSystemTimes(idle: *mut FileTime, kernel: *mut FileTime, user: *mut FileTime) -> i32;
}

#[cfg(windows)]
fn current_cpu_snapshot() -> Option<CpuSnapshot> {
    let mut idle = FileTime { low: 0, high: 0 };
    let mut kernel = FileTime { low: 0, high: 0 };
    let mut user = FileTime { low: 0, high: 0 };
    if unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } == 0 {
        return None;
    }
    let total = kernel.value().saturating_add(user.value());
    Some(CpuSnapshot { busy: total.saturating_sub(idle.value()), total })
}

#[cfg(target_os = "linux")]
fn current_cpu_snapshot() -> Option<CpuSnapshot> {
    let stat = std::fs::read_to_string("/proc/stat").ok()?;
    let line = stat.lines().find(|line| line.starts_with("cpu "))?;
    let values: Vec<u64> = line.split_whitespace().skip(1).filter_map(|value| value.parse().ok()).collect();
    if values.len() < 4 { return None; }
    let total = values.iter().copied().sum::<u64>();
    let idle = values[3].saturating_add(values.get(4).copied().unwrap_or(0));
    Some(CpuSnapshot { busy: total.saturating_sub(idle), total })
}

#[cfg(not(any(windows, target_os = "linux")))]
fn current_cpu_snapshot() -> Option<CpuSnapshot> { None }

#[tauri::command]
pub fn sender_is_running() -> bool {
    SENDER_RUNNING.load(Ordering::Acquire)
}

#[tauri::command]
pub fn sender_is_stopping() -> bool {
    SENDER_STOPPING.load(Ordering::Acquire)
}

#[tauri::command]
pub fn sender_decoder_mode() -> String {
    match DECODER_MODE.load(Ordering::Acquire) {
        DECODER_STARTING => "starting",
        DECODER_HARDWARE => "hardware",
        DECODER_SOFTWARE => "software",
        _ => "none",
    }
    .to_string()
}

#[tauri::command]
pub fn sender_last_end_reason() -> String {
    LAST_SENDER_END_REASON.lock().unwrap().clone()
}

#[tauri::command]
pub fn sender_stream_size() -> Option<(u32, u32)> {
    let w = STREAM_WIDTH.load(Ordering::Relaxed);
    let h = STREAM_HEIGHT.load(Ordering::Relaxed);
    (w > 0 && h > 0).then_some((w, h))
}

fn set_sender_end_reason(reason: impl Into<String>) {
    *LAST_SENDER_END_REASON.lock().unwrap() = reason.into();
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Ensures sender state is always cleared even if a worker exits early or panics.
struct SenderRunGuard;

impl Drop for SenderRunGuard {
    fn drop(&mut self) {
        RTSP_IO_DEADLINE_MS.store(0, Ordering::Relaxed);
        STREAM_WIDTH.store(0, Ordering::Relaxed);
        STREAM_HEIGHT.store(0, Ordering::Relaxed);
        SENDER_RUNNING.store(false, Ordering::Release);
        DECODER_MODE.store(DECODER_NONE, Ordering::Release);
    }
}

static mut HW_PIX_FMT: ffi::AVPixelFormat = ffi::AVPixelFormat::AV_PIX_FMT_NONE;

struct UiFrame {
    rgb_data: Vec<u8>,
    width: u32,
    height: u32,
    /// Bytes per row in `rgb_data`. ffmpeg pads rows to a 32-byte boundary, so
    /// this is not always `width * 3`; assuming it is shears the picture.
    stride: u32,
}

/// Number of preview frames handed to the WebView that have not been
/// acknowledged yet, and the number of free slots.
fn preview_in_flight(slots: &[u32; MAX_PREVIEW_IN_FLIGHT as usize]) -> u32 {
    slots.iter().filter(|&&id| id != 0).count() as u32
}

fn preview_can_accept() -> bool {
    if !PREVIEW_ENABLED.load(Ordering::Acquire) {
        return false;
    }
    let mut slots = PREVIEW_OUTSTANDING.lock().unwrap();
    let in_flight = preview_in_flight(&slots);
    if in_flight > 0 {
        let last_sent = PREVIEW_LAST_SENT_MS.load(Ordering::Relaxed);
        if now_ms().saturating_sub(last_sent) > 1500 {
            // The WebView stopped acknowledging (window hidden, tab torn down).
            // Give up on the old ids rather than stalling the preview forever.
            slots.fill(0);
            return true;
        }
    }
    in_flight < MAX_PREVIEW_IN_FLIGHT
}

fn send_preview_frame(channel: &Channel<InvokeResponseBody>, jpeg: &[u8]) {
    // Also performs the stall recovery, so a WebView that stopped acknowledging
    // cannot freeze the preview for the rest of the session.
    if !preview_can_accept() {
        return;
    }
    let frame_id = NEXT_PREVIEW_FRAME_ID.fetch_add(1, Ordering::Relaxed).max(1);
    let accepted = {
        let mut slots = PREVIEW_OUTSTANDING.lock().unwrap();
        match slots.iter_mut().find(|id| **id == 0) {
            Some(slot) => {
                *slot = frame_id;
                true
            }
            None => false,
        }
    };
    if !accepted {
        // Both slots are taken: the WebView is behind, so drop this frame.
        return;
    }
    PREVIEW_LAST_SENT_MS.store(now_ms(), Ordering::Release);

    // Prefix the binary JPEG with a sequence id so an acknowledgement from an
    // older preview session cannot release a frame of the current one.
    let mut payload = Vec::with_capacity(4 + jpeg.len());
    payload.extend_from_slice(&frame_id.to_le_bytes());
    payload.extend_from_slice(jpeg);
    if channel.send(InvokeResponseBody::Raw(payload)).is_err() {
        // Nothing will ever acknowledge a frame that never left.
        release_preview_frame(frame_id);
    }
}

fn release_preview_frame(frame_id: u32) {
    let mut slots = PREVIEW_OUTSTANDING.lock().unwrap();
    if let Some(slot) = slots.iter_mut().find(|id| **id == frame_id) {
        *slot = 0;
    }
}

#[tauri::command]
pub fn preview_frame_ack(frame_id: u32) {
    if frame_id < PREVIEW_MIN_VALID_ID.load(Ordering::Acquire) {
        return;
    }
    // Only release an id that is actually outstanding, so a duplicated or
    // replayed acknowledgement cannot push the in-flight count below reality.
    release_preview_frame(frame_id);
}

#[tauri::command]
pub fn refresh_preview_channel() {
    PREVIEW_MIN_VALID_ID.store(
        NEXT_PREVIEW_FRAME_ID.load(Ordering::Acquire),
        Ordering::Release,
    );
    PREVIEW_OUTSTANDING.lock().unwrap().fill(0);
    PREVIEW_LAST_SENT_MS.store(0, Ordering::Release);
}

#[tauri::command]
pub fn set_preview_enabled(enabled: bool) {
    PREVIEW_ENABLED.store(enabled, Ordering::Release);
    refresh_preview_channel();
}

/// Quality for the preview JPEG on ffmpeg's 2..=31 qscale, lower is better.
/// 7 lands near the q75 the previous encoder used.
const PREVIEW_QSCALE: i32 = 7;
/// mjpeg advertises AV_CODEC_CAP_SLICE_THREADS: one frame is cut into
/// horizontal slices that encode in parallel. Measured on 1280x720, encode
/// time went 17 ms (1 thread) -> 7.9 ms (2) -> 4.4 ms (4) -> 3.2 ms (6).
const PREVIEW_ENCODER_THREADS: i32 = 4;
/// ffmpeg keeps quality as global_quality / FF_QP2LAMBDA.
const FF_QP2LAMBDA: i32 = 118;

/// JPEG encoder for the preview, backed by ffmpeg's mjpeg encoder.
///
/// The `image` crate's encoder is pure Rust and measured 35 ms for one
/// 1280x720 frame. Because the preview is only ever encoded on one thread, and
/// the whole preview (encode -> IPC -> decode -> draw) has to fit in 16.7 ms,
/// that alone capped the desktop preview at ~28 fps however fast the rest of
/// the pipeline was. ffmpeg's encoder is SIMD and slice-threaded, and does the
/// RGB->YUV conversion in swscale: 5.6 ms for the same frame.
struct PreviewEncoder {
    ctx: *mut ffi::AVCodecContext,
    frame: *mut ffi::AVFrame,
    sws: *mut ffi::SwsContext,
    packet: *mut ffi::AVPacket,
    width: i32,
    height: i32,
    out: Vec<u8>,
}

impl PreviewEncoder {
    fn new(width: u32, height: u32) -> Option<Self> {
        let (width, height) = (width as i32, height as i32);
        if width <= 0 || height <= 0 {
            return None;
        }
        // 4:2:0 subsamples both axes, so it needs even dimensions. Anything
        // else uses 4:4:4, which mjpeg also accepts and which keeps an odd
        // capture size from silently producing nothing.
        let pixel = if width % 2 == 0 && height % 2 == 0 {
            ffi::AVPixelFormat::AV_PIX_FMT_YUVJ420P
        } else {
            ffi::AVPixelFormat::AV_PIX_FMT_YUVJ444P
        };

        unsafe {
            let codec = ffi::avcodec_find_encoder_by_name(c"mjpeg".as_ptr());
            if codec.is_null() {
                return None;
            }
            let ctx = ffi::avcodec_alloc_context3(codec);
            if ctx.is_null() {
                return None;
            }
            (*ctx).width = width;
            (*ctx).height = height;
            (*ctx).pix_fmt = pixel;
            (*ctx).time_base = ffi::AVRational { num: 1, den: 30 };
            (*ctx).global_quality = PREVIEW_QSCALE * FF_QP2LAMBDA;
            (*ctx).flags |= ffi::AV_CODEC_FLAG_QSCALE as i32;
            (*ctx).thread_count = PREVIEW_ENCODER_THREADS;
            (*ctx).thread_type = ffi::FF_THREAD_SLICE as i32;
            if ffi::avcodec_open2(ctx, codec, ptr::null_mut()) < 0 {
                let mut ctx = ctx;
                ffi::avcodec_free_context(&mut ctx);
                return None;
            }

            let frame = ffi::av_frame_alloc();
            if frame.is_null() {
                let mut ctx = ctx;
                ffi::avcodec_free_context(&mut ctx);
                return None;
            }
            (*frame).format = pixel as i32;
            (*frame).width = width;
            (*frame).height = height;
            if ffi::av_frame_get_buffer(frame, 32) < 0 {
                let mut frame = frame;
                ffi::av_frame_free(&mut frame);
                let mut ctx = ctx;
                ffi::avcodec_free_context(&mut ctx);
                return None;
            }

            let sws = ffi::sws_getContext(
                width,
                height,
                ffi::AVPixelFormat::AV_PIX_FMT_RGB24,
                width,
                height,
                pixel,
                1, // SWS_FAST_BILINEAR; ffmpeg-sys does not export the flag enum
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null(),
            );
            if sws.is_null() {
                let mut frame = frame;
                ffi::av_frame_free(&mut frame);
                let mut ctx = ctx;
                ffi::avcodec_free_context(&mut ctx);
                return None;
            }

            let packet = ffi::av_packet_alloc();
            if packet.is_null() {
                ffi::sws_freeContext(sws);
                let mut frame = frame;
                ffi::av_frame_free(&mut frame);
                let mut ctx = ctx;
                ffi::avcodec_free_context(&mut ctx);
                return None;
            }

            Some(Self {
                ctx,
                frame,
                sws,
                packet,
                width,
                height,
                out: Vec::with_capacity(256 * 1024),
            })
        }
    }

    /// Encodes one RGB frame and returns the JPEG bytes. The buffer is reused,
    /// so the result is only valid until the next call.
    fn encode(&mut self, rgb: &[u8], stride: u32) -> Option<&[u8]> {
        // A frame smaller than one row per line cannot be converted; the caller
        // hands us whatever the sws context produced, which is well formed, but
        // a resolution change mid-session can race the rebuild.
        if stride as i32 <= 0 || rgb.len() < stride as usize * self.height as usize {
            return None;
        }
        unsafe {
            // The encoder keeps a reference to the frame while its slice
            // threads run, so the next conversion must not write into it.
            if ffi::av_frame_make_writable(self.frame) < 0 {
                return None;
            }
            let data = [rgb.as_ptr(), ptr::null(), ptr::null(), ptr::null()];
            let lines = [stride as i32, 0, 0, 0];
            ffi::sws_scale(
                self.sws,
                data.as_ptr(),
                lines.as_ptr(),
                0,
                self.height,
                (*self.frame).data.as_ptr(),
                (*self.frame).linesize.as_ptr(),
            );

            if ffi::avcodec_send_frame(self.ctx, self.frame) < 0 {
                return None;
            }
            self.out.clear();
            while ffi::avcodec_receive_packet(self.ctx, self.packet) == 0 {
                let size = (*self.packet).size as usize;
                if size > 0 {
                    self.out
                        .extend_from_slice(std::slice::from_raw_parts((*self.packet).data, size));
                }
                ffi::av_packet_unref(self.packet);
            }
            (!self.out.is_empty()).then_some(&self.out)
        }
    }
}

impl Drop for PreviewEncoder {
    fn drop(&mut self) {
        unsafe {
            if !self.packet.is_null() {
                ffi::av_packet_free(&mut self.packet);
            }
            if !self.sws.is_null() {
                ffi::sws_freeContext(self.sws);
            }
            if !self.frame.is_null() {
                ffi::av_frame_free(&mut self.frame);
            }
            if !self.ctx.is_null() {
                ffi::avcodec_free_context(&mut self.ctx);
            }
        }
    }
}

fn spawn_ui_encoder(channel: Channel<InvokeResponseBody>) -> SyncSender<UiFrame> {
    let (tx, rx) = sync_channel::<UiFrame>(1);

    thread::spawn(move || {
        // Rebuilt only when the capture size changes: an mjpeg context cannot
        // be resized, and switching resolution is rare.
        let mut encoder: Option<PreviewEncoder> = None;
        let mut encoder_size = (0u32, 0u32);

        while let Ok(frame) = rx.recv() {
            if !preview_can_accept() {
                continue;
            }

            if encoder_size != (frame.width, frame.height) {
                encoder = PreviewEncoder::new(frame.width, frame.height);
                encoder_size = (frame.width, frame.height);
                if encoder.is_none() {
                    println!(
                        "sender: no preview encoder for {}x{}",
                        frame.width, frame.height
                    );
                }
            }
            let Some(encoder) = encoder.as_mut() else {
                continue;
            };
            if let Some(jpeg) = encoder.encode(&frame.rgb_data, frame.stride) {
                send_preview_frame(&channel, jpeg);
            }
        }
    });

    tx
}

/// Picks how frames are decoded. `auto` prefers the GPU but drops to software
/// when a hardware frame turns out to cost more than a software one — the
/// readback to system memory is charged to the same loop, so on a 720p stream
/// the GPU can easily lose.
#[tauri::command]
pub fn set_decoder_mode(mode: String) {
    let pref = match mode.as_str() {
        "hardware" => DECODER_PREF_HARDWARE,
        "software" => DECODER_PREF_SOFTWARE,
        _ => DECODER_PREF_AUTO,
    };
    DECODER_PREF.store(pref, Ordering::Relaxed);
    // An explicit choice deserves a fresh attempt at the GPU, even if an
    // earlier session in this process gave up on it.
    HW_DECODE_FAILED_THIS_SESSION.store(false, Ordering::Relaxed);
    println!("sender: decoder mode = {mode}");
}

#[derive(Clone, Copy, PartialEq, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StreamSource {
    Mjpeg,
    Rtsp,
}

#[tauri::command]
pub fn start_sender(
    source: StreamSource,
    url: String,
    on_frame: Channel<InvokeResponseBody>,
) -> bool {
    println!("sender: starting stream from {} at {}", source as u8, url);
    if SENDER_RUNNING.load(Ordering::Relaxed) || SENDER_STOPPING.load(Ordering::Acquire) {
        return false;
    }
    DECODER_MODE.store(
        if source == StreamSource::Rtsp { DECODER_STARTING } else { DECODER_NONE },
        Ordering::Release,
    );
    SENDER_RUNNING.store(true, Ordering::Relaxed);
    CLIENT_FRAMES.store(0, Ordering::Relaxed);
    CLIENT_BYTES_RECEIVED.store(0, Ordering::Relaxed);
    DECODE_NS.store(0, Ordering::Relaxed);
    PROCESS_NS.store(0, Ordering::Relaxed);
    TIMED_FRAMES.store(0, Ordering::Relaxed);
    LATENCY_US.store(0, Ordering::Relaxed);
    LATENCY_FRAMES.store(0, Ordering::Relaxed);
    reset_latency_stats();
    crate::audio::clear_stats();
    STREAM_WIDTH.store(0, Ordering::Relaxed);
    STREAM_HEIGHT.store(0, Ordering::Relaxed);
    *LAST_METRICS_SAMPLE.lock().unwrap() = None;
    set_sender_end_reason("running");
    refresh_preview_channel();
    HW_DECODE_FAILED_THIS_SESSION.store(false, Ordering::Relaxed);

    let handle = thread::spawn(move || match source {
        StreamSource::Mjpeg => run_mjpeg(on_frame, url),
        StreamSource::Rtsp => run_rtsp(on_frame, url),
    });
    *SENDER_THREAD.lock().unwrap() = Some(handle);
    true
}

#[tauri::command]
pub fn stop_sender() {
    SENDER_RUNNING.store(false, Ordering::Release);
    RTSP_IO_DEADLINE_MS.store(1, Ordering::Relaxed);
    DECODER_MODE.store(DECODER_NONE, Ordering::Release);
    set_sender_end_reason("stop requested by client");
    refresh_preview_channel();
    if SENDER_STOPPING.swap(true, Ordering::AcqRel) {
        return;
    }

    // FIX 1: Offload thread join to background worker so Tauri's main UI thread never blocks
    thread::spawn(|| {
        if let Some(handle) = SENDER_THREAD.lock().unwrap().take() {
            let _ = handle.join();
        }
        SENDER_STOPPING.store(false, Ordering::Release);
    });
}

// --- MJPEG path ---

fn run_mjpeg(on_frame: Channel<InvokeResponseBody>, url: String) {
    let _guard = SenderRunGuard;
    DECODER_MODE.store(DECODER_NONE, Ordering::Release);
    println!("sender: connecting to MJPEG at {url}");

    // The MJPEG response is a long-lived stream, so there is deliberately no
    // overall request timeout (it would cut the feed periodically). mjpeg.rs
    // bounds every individual wait instead: Stop is noticed within ~500 ms and
    // a feed that goes silent for several seconds ends with a reason, rather
    // than leaving this thread stuck in a read and wedging stop_sender().
    let mut gate = FpsGate::new(0);
    let mut frame_index: u64 = 0;

    let end = tauri::async_runtime::block_on(mjpeg::run_session(
        &url,
        || SENDER_RUNNING.load(Ordering::Relaxed),
        |jpeg| {
            // The phone keeps sending every frame it produces, so the byte
            // counter stays on real traffic while the frame counter reports
            // what was actually forwarded.
            CLIENT_BYTES_RECEIVED.fetch_add(jpeg.len() as u64, Ordering::Relaxed);
            if !gate.allow() {
                return;
            }
            CLIENT_FRAMES.fetch_add(1, Ordering::Relaxed);
            if frame_index % 30 == 0 || STREAM_WIDTH.load(Ordering::Relaxed) == 0 {
                let mut dec = JpegDecoder::new(&jpeg);
                if dec.decode_headers().is_ok() {
                    if let Some((w, h)) = dec.dimensions() {
                        STREAM_WIDTH.store(w as u32, Ordering::Relaxed);
                        STREAM_HEIGHT.store(h as u32, Ordering::Relaxed);
                    }
                }
            }
            frame_index = frame_index.wrapping_add(1);

            // Backpressure is controlled by MAX_PREVIEW_IN_FLIGHT + preview_frame_ack,
            // so no extra 60 fps gate is needed here (a second gate dropped jittery
            // frames from a 60 fps stream). The preview is encoded from the same
            // bytes, so hand it over first and then move the frame into the
            // virtual camera instead of cloning it.
            send_preview_frame(&on_frame, &jpeg);
            if is_cam_running() && is_cam_active() && cam_client_connected() {
                push_frame(IncomingFrame::Jpeg(jpeg));
            }
        },
    ));

    match end {
        MjpegEnd::Stopped => set_sender_end_reason("stop requested by client"),
        MjpegEnd::Ended => {
            println!("sender: MJPEG stream ended");
            set_sender_end_reason("MJPEG response ended");
        }
        MjpegEnd::Failed(reason) => {
            println!("sender: MJPEG stream failed: {reason}");
            set_sender_end_reason(reason);
        }
    }
}

// --- RTSP path ---

unsafe extern "C" fn get_hw_format(
    _ctx: *mut ffi::AVCodecContext,
    pix_fmts: *const ffi::AVPixelFormat,
) -> ffi::AVPixelFormat {
    let mut p = pix_fmts;
    unsafe {
        while *p != ffi::AVPixelFormat::AV_PIX_FMT_NONE {
            if *p == HW_PIX_FMT {
                return *p;
            }
            p = p.add(1);
        }
    }
    ffi::AVPixelFormat::AV_PIX_FMT_NONE
}

fn hwaccel_name(hwaccel_type: ffi::AVHWDeviceType) -> &'static str {
    match hwaccel_type {
        ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA => "NVIDIA NVDEC/CUDA",
        ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA => "D3D11VA",
        _ => "hardware",
    }
}

unsafe fn try_attach_hw(
    decoder: &mut ff::decoder::Video,
    decoder_codec: &ff::Codec,
    hwaccel_type: ffi::AVHWDeviceType,
) -> Result<(), String> {
    let mut i = 0;
    let mut matched_fmt: Option<ffi::AVPixelFormat> = None;
    loop {
        let config = ffi::avcodec_get_hw_config(decoder_codec.as_ptr(), i);
        if config.is_null() {
            break;
        }
        let cfg = *config;
        if (cfg.methods & ffi::AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX as i32) != 0
            && cfg.device_type == hwaccel_type
        {
            matched_fmt = Some(cfg.pix_fmt);
            break;
        }
        i += 1;
    }

    let Some(fmt) = matched_fmt else {
        return Err(format!(
            "{} is not available for this decoder",
            hwaccel_name(hwaccel_type)
        ));
    };

    let mut hw_device_ctx: *mut ffi::AVBufferRef = ptr::null_mut();
    let ret = ffi::av_hwdevice_ctx_create(
        &mut hw_device_ctx,
        hwaccel_type,
        ptr::null(),
        ptr::null_mut(),
        0,
    );
    if ret < 0 {
        return Err(format!(
            "{} device initialization failed (FFmpeg error {ret})",
            hwaccel_name(hwaccel_type)
        ));
    }

    let hw_device_ref = ffi::av_buffer_ref(hw_device_ctx);
    ffi::av_buffer_unref(&mut hw_device_ctx);
    if hw_device_ref.is_null() {
        return Err(format!(
            "{} device reference creation failed",
            hwaccel_name(hwaccel_type)
        ));
    }

    HW_PIX_FMT = fmt;
    let ctx_ptr = decoder.as_mut_ptr();
    (*ctx_ptr).hw_device_ctx = hw_device_ref;
    (*ctx_ptr).get_format = Some(get_hw_format);
    Ok(())
}

unsafe extern "C" fn rtsp_interrupt_cb(_opaque: *mut c_void) -> c_int {
    if !SENDER_RUNNING.load(Ordering::Relaxed) {
        return 1;
    }
    let deadline = RTSP_IO_DEADLINE_MS.load(Ordering::Relaxed);
    if deadline != 0 && now_ms() >= deadline {
        return 1;
    }
    0
}

fn open_rtsp_input_interruptible(
    url: &str,
    opts: ff::Dictionary,
) -> Result<ff::format::context::Input, ff::Error> {
    let c_url = CString::new(url).map_err(|_| ff::Error::InvalidData)?;
    unsafe {
        let mut ps = ffi::avformat_alloc_context();
        if ps.is_null() {
            return Err(ff::Error::Bug);
        }
        (*ps).interrupt_callback = ffi::AVIOInterruptCB {
            callback: Some(rtsp_interrupt_cb),
            opaque: ptr::null_mut(),
        };

        let mut opts_ptr = opts.disown();
        let open_ret = ffi::avformat_open_input(
            &mut ps,
            c_url.as_ptr(),
            ptr::null(),
            &mut opts_ptr,
        );
        // Reclaim any unconsumed options so they are freed cleanly.
        let _ = ff::Dictionary::own(opts_ptr);
        if open_ret < 0 {
            if !ps.is_null() {
                ffi::avformat_free_context(ps);
            }
            return Err(ff::Error::from(open_ret));
        }

        let info_ret = ffi::avformat_find_stream_info(ps, ptr::null_mut());
        if info_ret < 0 {
            ffi::avformat_close_input(&mut ps);
            return Err(ff::Error::from(info_ret));
        }

        Ok(ff::format::context::Input::wrap(ps))
    }
}

/// Opens the video decoder, choosing the threading model for the path we
/// expect to take.
///
/// `avcodec_alloc_context3` leaves `thread_count` at 1, so a software decode
/// runs on one core: 720p60 then costs about 18 ms a frame and the whole loop
/// tops out near 40 fps however fast everything downstream is. Hardware
/// decoders do the work on the GPU, so they get no frame threads - the
/// combination is rejected outright.
fn open_video_decoder(
    params: &ff::codec::parameters::Parameters,
    threaded: bool,
) -> Result<ff::decoder::Video, ff::Error> {
    let mut context = ff::codec::context::Context::from_parameters(params.clone())?;
    if threaded {
        // Frame threading delays output by one frame per thread, so more is not
        // simply better: at 60 fps eight threads would hold the picture back
        // by ~130 ms. Four is enough to turn an 18 ms single-core decode into
        // ~5 ms while keeping the delay near 50 ms.
        let mut threading = ff::codec::threading::Config::count(4);
        threading.kind = ff::codec::threading::Type::Frame;
        context.set_threading(threading);
    }
    context.decoder().video()
}

fn open_rtsp_stream(
    url: &str,
    use_hw: &mut bool,
    lat: RtspLatencyOptions,
) -> Result<
    (
        ff::format::context::Input,
        usize,
        ff::decoder::Video,
        Option<ffi::AVHWDeviceType>,
        // The stream's own time base, needed to turn packet timestamps into
        // milliseconds for the latency readout.
        ff::Rational,
        // Audio track, when the phone is sending one: index, decoder, time base.
        Option<(usize, ff::decoder::Audio, ff::Rational)>,
    ),
    ff::Error,
> {
    let mut opts = ff::Dictionary::new();

    opts.set("rtsp_transport", lat.transport);
    *LAT_ACTIVE_TRANSPORT.lock().unwrap() = lat.transport.to_string();

    // Bound the handshake and every later read, in microseconds, and back it
    // with AVIOInterruptCB so stop_sender() or a half-open WiFi restart never
    // leaves avformat_open_input / av_read_frame wedged.
    opts.set("timeout", "2000000");
    opts.set("rw_timeout", "2000000");
    opts.set("fflags", "nobuffer");
    opts.set("flags", "low_delay");
    if lat.ffmpeg_low_latency {
        // The default 5 s probe would make the handshake cost seconds, and a
        // demuxer-side delay would reintroduce the buffering we just removed.
        opts.set("analyzeduration", "500000");
        opts.set("probesize", "32768");
        opts.set("max_delay", "0");
        // Nagle would sit on the small RTSP interleaved packets — audio frames
        // and control messages — for up to 40 ms waiting for company. A live
        // feed has nothing to gain from coalescing them, and the video packets
        // are already far larger than any MSS.
        opts.set("tcp_nodelay", "1");
    }

    let open_started = Instant::now();
    RTSP_IO_DEADLINE_MS.store(now_ms() + 5000, Ordering::Relaxed);
    let ictx = open_rtsp_input_interruptible(url, opts);
    RTSP_IO_DEADLINE_MS.store(0, Ordering::Relaxed);
    let ictx = ictx?;
    LAT_RTSP_OPEN_MS_BITS.store(
        (open_started.elapsed().as_secs_f32() * 1000.0).to_bits(),
        Ordering::Relaxed,
    );

    let video_stream = ictx
        .streams()
        .best(ff::media::Type::Video)
        .ok_or(ff::Error::StreamNotFound)?;
    let video_stream_index = video_stream.index();
    let time_base = video_stream.time_base();
    let codec_params = video_stream.parameters();

    // Audio is optional: an older phone build sends video only, and the
    // stream must still work in that case.
    let audio_track = ictx.streams().best(ff::media::Type::Audio).and_then(|stream| {
        let index = stream.index();
        let tb = stream.time_base();
        match ff::codec::context::Context::from_parameters(stream.parameters())
            .and_then(|ctx| ctx.decoder().audio())
        {
            Ok(decoder) => Some((index, decoder, tb)),
            Err(error) => {
                println!("sender: audio track present but undecodable ({error}); video only");
                None
            }
        }
    });

    let decoder_codec =
        ff::decoder::find(codec_params.id()).ok_or(ff::Error::DecoderNotFound)?;

    let mut decoder = open_video_decoder(&codec_params, !*use_hw)?;

    let mut active_hwaccel = None;
    if *use_hw {
        // Prefer NVIDIA's dedicated decoder where FFmpeg was built with nvcodec.
        // Keep D3D11VA as a fallback for other GPUs and builds without NVDEC.
        for hwaccel_type in [
            ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA,
            ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA,
        ] {
            match unsafe { try_attach_hw(&mut decoder, &decoder_codec, hwaccel_type) } {
                Ok(()) => {
                    active_hwaccel = Some(hwaccel_type);
                    break;
                }
                Err(reason) => println!("sender: {reason}"),
            }
        }
        if active_hwaccel.is_none() {
            println!("sender: no supported hardware decoder found; using software this run");
            *use_hw = false;
            // Reopen: the software path wants frame threading, and the codec
            // was just opened for the hardware path without it.
            decoder = open_video_decoder(&codec_params, true)?;
        }
    }
    if lat.decoder_low_latency {
        // Only meaningful on the software path: with frame threading the
        // decoder queues a frame per thread, and this asks it not to add a
        // reorder buffer on top of that.
        unsafe {
            let ctx = decoder.as_mut_ptr();
            (*ctx).flags |= ffi::AV_CODEC_FLAG_LOW_DELAY as i32;
            (*ctx).flags2 |= ffi::AV_CODEC_FLAG2_FAST as i32;
        }
    }

    Ok((
        ictx,
        video_stream_index,
        decoder,
        active_hwaccel,
        time_base,
        audio_track,
    ))
}

struct SwsSlot {
    ctx: ff::software::scaling::Context,
    src_fmt: ff::format::Pixel,
    src_w: u32,
    src_h: u32,
    dst_fmt: ff::format::Pixel,
    dst_w: u32,
    dst_h: u32,
}

impl SwsSlot {
    fn ensure<'a>(
        slot: &'a mut Option<SwsSlot>,
        src_fmt: ff::format::Pixel,
        src_w: u32,
        src_h: u32,
        dst_fmt: ff::format::Pixel,
        dst_w: u32,
        dst_h: u32,
    ) -> Result<&'a mut ff::software::scaling::Context, ff::Error> {
        let needs_rebuild = match slot {
            Some(s) => {
                s.src_fmt != src_fmt
                    || s.src_w != src_w
                    || s.src_h != src_h
                    || s.dst_fmt != dst_fmt
                    || s.dst_w != dst_w
                    || s.dst_h != dst_h
            }
            None => true,
        };
        if needs_rebuild {
            let ctx = ff::software::scaling::Context::get(
                src_fmt,
                src_w,
                src_h,
                dst_fmt,
                dst_w,
                dst_h,
                ff::software::scaling::Flags::FAST_BILINEAR,
            )?;
            *slot = Some(SwsSlot {
                ctx,
                src_fmt,
                src_w,
                src_h,
                dst_fmt,
                dst_w,
                dst_h,
            });
        }
        Ok(&mut slot.as_mut().unwrap().ctx)
    }
}

/// Size the preview is scaled to before it is encoded for the WebView.
///
/// The canvas never shows more than ~1280x720 worth of pixels, so encoding more
/// than that is pure waste - and JPEG encoding is the single most expensive step
/// on this path. Both sides are rounded down to an even number because sws_scale
/// writes tightly packed BGR24 rows and the image buffer is indexed as w * h * 3.
fn preview_dimensions(width: u32, height: u32) -> (u32, u32) {
    const MAX_W: u32 = 1280;
    const MAX_H: u32 = 720;
    if width <= MAX_W && height <= MAX_H {
        return (width, height);
    }
    let scale = (MAX_W as f32 / width as f32).min(MAX_H as f32 / height as f32);
    let w = ((width as f32 * scale) as u32).max(2) & !1;
    let h = ((height as f32 * scale) as u32).max(2) & !1;
    (w, h)
}

/// Releases the packet's buffer.
///
/// FFmpeg 8.1's `av_read_frame` no longer unrefs the packet it is handed —
/// `read_frame_internal` goes straight to `ff_read_packet`, where older
/// releases began with `av_packet_unref(pkt)`. Reusing one `Packet` for the
/// whole session therefore retains every payload the demuxer ever returned:
/// at 720p60 that is the entire bitrate, ~1.8 MB/s, which grew the desktop
/// client to several gigabytes over an afternoon of streaming. The caller owns
/// the packet, so the caller has to release it.
fn unref_packet(packet: &mut ff::Packet) {
    unsafe { ffi::av_packet_unref(packet.as_mut_ptr()) };
}

fn pts_to_seconds(pts: Option<i64>, tb: ff::Rational) -> Option<f64> {
    let p = pts?;
    if p == ffi::AV_NOPTS_VALUE || tb.denominator() == 0 {
        return None;
    }
    Some(p as f64 * tb.numerator() as f64 / tb.denominator() as f64)
}

fn run_rtsp(on_frame: Channel<InvokeResponseBody>, url: String) {
    let _guard = SenderRunGuard;
    if let Err(err) = ff::init() {
        set_sender_end_reason(format!("ffmpeg init failed: {err}"));
        return;
    }
    let mut use_hw = match DECODER_PREF.load(Ordering::Relaxed) {
        DECODER_PREF_SOFTWARE => false,
        DECODER_PREF_HARDWARE => true,
        _ => !HW_DECODE_FAILED_THIS_SESSION.load(Ordering::Relaxed),
    };

    let mut gate = FpsGate::new(0);
    let ui_tx = spawn_ui_encoder(on_frame);

    'reconnect: while SENDER_RUNNING.load(Ordering::Relaxed) {
        // Fresh scalers on every reconnect so a resolution/format switch on
        // the phone never feeds mismatched frames into an old sws context.
        let mut sws_preview: Option<SwsSlot> = None;
        let mut sws_full: Option<SwsSlot> = None;

        // The phone starts the RTSP listener asynchronously after an activity
        // lease arrives. After a full camera release, it can take longer than
        // a few quick connection attempts to reopen, so keep trying until the
        // user no longer wants the feed.
        let lat = RtspLatencyOptions::from_globals(&url);
        let (mut ictx, video_stream_index, mut decoder, active_hwaccel, time_base, audio_track) = loop {
            if !SENDER_RUNNING.load(Ordering::Acquire) {
                break 'reconnect;
            }
            match open_rtsp_stream(&url, &mut use_hw, lat) {
                Ok(stream) => break stream,
                Err(error) => {
                    println!("sender: RTSP open failed; retrying: {error}");
                    set_sender_end_reason(format!("RTSP connect pending: {error}"));
                    // Check the stop flag in short intervals so user-initiated
                    // shutdown stays responsive while retrying.
                    for _ in 0..5 {
                        if !SENDER_RUNNING.load(Ordering::Acquire) {
                            break 'reconnect;
                        }
                        thread::sleep(Duration::from_millis(100));
                    }
                }
            }
        };
        let (audio_stream_index, mut audio_decoder, audio_time_base) = match audio_track {
            Some((index, decoder, tb)) => (Some(index), Some(decoder), Some(tb)),
            None => (None, None, None),
        };
        DECODER_MODE.store(
            if use_hw { DECODER_HARDWARE } else { DECODER_SOFTWARE },
            Ordering::Release,
        );

        println!(
            "sender: RTSP decode running ({})",
            active_hwaccel.map(hwaccel_name).unwrap_or("software")
        );

        let mut packet = ff::Packet::empty();
        // Consecutive undecodable packets in software mode. A single bad packet
        // is not worth a reconnect, but an endless run of them means the stream
        // itself is broken.
        let mut bad_packets = 0u32;
        // Kept alive across frames: `sws.run` reallocates the destination only
        // when its size or format changes, so a fresh `Video::empty()` per
        // frame costs a 2.7 MB allocation on each path, every frame.
        let mut bgr_frame = ff::util::frame::Video::empty();
        let mut rgb_frame = ff::util::frame::Video::empty();
        let mut hw_checked = false;
        let mut hw_ns = 0u64;
        let mut hw_frames = 0u32;
        // Highest timestamp handed to the decoder so far, in stream time units.
        // The gap between it and a frame's own timestamp is how much video the
        // pipeline is still holding — and because both numbers come from the
        // phone's clock, reading it needs no clock sync between the two
        // machines. Resets on every reconnect, which is what we want: the two
        // ends of the gap must come from the same session.
        let mut latest_pts: Option<i64> = None;

        // Telemetry timers, reset per connection so a reconnect does not show
        // the previous session's numbers.
        let connect_started = Instant::now();
        let mut first_frame_seen = false;
        let mut last_frame_at: Option<Instant> = None;
        let mut last_interval_ms: Option<f32> = None;

        // --- audio playback state -------------------------------------------
        // Rebuilt when the user picks another output device: `generation` is
        // bumped by audio.rs whenever that happens.
        let mut audio_player: Option<crate::audio::AudioPlayer> = None;
        let mut swr_ctx: Option<ff::software::resampling::Context> = None;
        let mut swr_in_spec: Option<(ff::format::Sample, ff::ChannelLayout, u32)> = None;
        let mut last_audio_open_fail: Option<Instant> = None;
        let mut pcm_scratch: Vec<f32> = Vec::new();
        // Newest decoded video timestamp plus when it arrived, so an audio
        // packet can be compared against "where video is right now".
        let mut latest_video_pts: Option<(f64, Instant)> = None;
        while SENDER_RUNNING.load(Ordering::Relaxed) {
            RTSP_IO_DEADLINE_MS.store(now_ms() + 4000, Ordering::Relaxed);
            let read_res = packet.read(&mut ictx);
            RTSP_IO_DEADLINE_MS.store(0, Ordering::Relaxed);
            if read_res.is_err() {
                break;
            }
            if !SENDER_RUNNING.load(Ordering::Relaxed) {
                break 'reconnect;
            }
            if Some(packet.stream()) == audio_stream_index {
                // Audio is optional and never fatal: if the output device will
                // not open, the video simply runs silently.
                if crate::audio::is_audio_enabled() {
                    if audio_player
                        .as_ref()
                        .is_some_and(|p| p.generation() != crate::audio::device_generation())
                    {
                        // The user picked another output device mid-stream.
                        audio_player = None;
                        swr_ctx = None;
                        swr_in_spec = None;
                        last_audio_open_fail = None;
                    }
                    if audio_player.is_none() {
                        let retry_ok = last_audio_open_fail
                            .map_or(true, |at| at.elapsed() >= Duration::from_secs(2));
                        if retry_ok {
                            match crate::audio::AudioPlayer::open() {
                                Ok(player) => {
                                    audio_player = Some(player);
                                    last_audio_open_fail = None;
                                }
                                Err(err) => {
                                    eprintln!("sender: audio output open failed: {err}");
                                    last_audio_open_fail = Some(Instant::now());
                                }
                            }
                        }
                    }
                    if let (Some(adec), Some(player), Some(a_tb)) = (
                        audio_decoder.as_mut(),
                        audio_player.as_mut(),
                        audio_time_base,
                    ) {
                        if adec.send_packet(&packet).is_ok() {
                            let mut decoded_audio = ff::util::frame::Audio::empty();
                            while adec.receive_frame(&mut decoded_audio).is_ok() {
                                let in_fmt = decoded_audio.format();
                                let in_rate = decoded_audio.rate();
                                let in_layout = if decoded_audio.channel_layout().is_empty() {
                                    ff::ChannelLayout::default(decoded_audio.channels() as i32)
                                } else {
                                    decoded_audio.channel_layout()
                                };
                                let spec = (in_fmt, in_layout, in_rate);

                                if swr_ctx.is_none() || swr_in_spec != Some(spec) {
                                    let out_layout =
                                        ff::ChannelLayout::default(player.channels() as i32);
                                    match ff::software::resampling::Context::get(
                                        in_fmt,
                                        in_layout,
                                        in_rate,
                                        ff::format::Sample::F32(
                                            ff::format::sample::Type::Packed,
                                        ),
                                        out_layout,
                                        player.sample_rate(),
                                    ) {
                                        Ok(ctx) => {
                                            swr_ctx = Some(ctx);
                                            swr_in_spec = Some(spec);
                                        }
                                        Err(err) => {
                                            eprintln!(
                                                "sender: failed to build resampler: {err}"
                                            );
                                            continue;
                                        }
                                    }
                                }

                                let mut resampled = ff::util::frame::Audio::empty();
                                if swr_ctx
                                    .as_mut()
                                    .unwrap()
                                    .run(&decoded_audio, &mut resampled)
                                    .is_ok()
                                {
                                    let sample_count = resampled.samples() * player.channels();
                                    let byte_len = sample_count * std::mem::size_of::<f32>();
                                    let raw = resampled.data(0);
                                    if raw.len() >= byte_len {
                                        pcm_scratch.clear();
                                        pcm_scratch.reserve(sample_count);
                                        for chunk in raw[..byte_len].chunks_exact(4) {
                                            pcm_scratch.push(f32::from_ne_bytes([
                                                chunk[0], chunk[1], chunk[2], chunk[3],
                                            ]));
                                        }
                                        // Where video is at this instant: the last
                                        // video frame's timestamp plus however long
                                        // ago it was decoded.
                                        let av_delta_ms = match (
                                            pts_to_seconds(
                                                decoded_audio.pts().or_else(|| packet.pts()),
                                                a_tb,
                                            ),
                                            latest_video_pts,
                                        ) {
                                            (Some(a_sec), Some((v_sec, v_at))) => {
                                                let est_v = v_sec + v_at.elapsed().as_secs_f64();
                                                Some(((a_sec - est_v) * 1000.0) as f32)
                                            }
                                            _ => None,
                                        };
                                        player.push_samples(&pcm_scratch, av_delta_ms);
                                    }
                                }
                            }
                        }
                    }
                }
                unref_packet(&mut packet);
                continue;
            }
            if packet.stream() != video_stream_index {
                unref_packet(&mut packet);
                continue;
            }
            CLIENT_BYTES_RECEIVED.fetch_add(packet.size() as u64, Ordering::Relaxed);
            if let Some(pts) = packet.pts() {
                latest_pts = Some(latest_pts.map_or(pts, |previous| previous.max(pts)));
            }

            let send_result = decoder.send_packet(&packet);
            // The decoder keeps its own reference, so ours can go right away.
            // This is the line that keeps the heap flat.
            unref_packet(&mut packet);
            if let Err(error) = send_result {
                // Frame threading makes EAGAIN possible: it means the decoder
                // is still holding frames, not that the packet is corrupt.
                if matches!(error, ff::Error::Other { errno } if errno == ff::util::error::EAGAIN) {
                    continue;
                }
                if use_hw {
                    // A hardware decoder that starts rejecting packets will not
                    // recover, so retrying it only produces a reconnect storm:
                    // the reconnect keeps `use_hw` set and fails the same way.
                    // Drop to software for the rest of the session.
                    println!(
                        "sender: {} rejected a video packet ({error}); falling back to software",
                        active_hwaccel.map(hwaccel_name).unwrap_or("hardware")
                    );
                    HW_DECODE_FAILED_THIS_SESSION.store(true, Ordering::Relaxed);
                    use_hw = false;
                    DECODER_MODE.store(DECODER_SOFTWARE, Ordering::Release);
                    continue 'reconnect;
                }
                bad_packets += 1;
                if bad_packets >= MAX_BAD_PACKETS {
                    println!("sender: {bad_packets} undecodable packets in a row; reconnecting");
                    continue 'reconnect;
                }
                println!("sender: dropping undecodable packet ({error})");
                continue;
            }
            bad_packets = 0;

            let mut decoded_frame = ff::util::frame::Video::empty();
            loop {
                // Split the loop's cost in two, because "the preview is slow"
                // and "the decoder is slow" need opposite fixes and the frame
                // rate alone cannot tell them apart.
                let decode_started = Instant::now();
                let received = decoder.receive_frame(&mut decoded_frame);
                let decode_ns = decode_started.elapsed().as_nanos() as u64;
                if received.is_err() {
                    break;
                }
                let frame_started = Instant::now();
                // The decoder must still consume every packet, but the colour
                // conversion, virtual camera push and preview encode below are
                // skipped for frames above the configured cap.
                if !gate.allow() {
                    continue;
                }
                CLIENT_FRAMES.fetch_add(1, Ordering::Relaxed);
                let mut sw_frame = ff::util::frame::Video::empty();
                let source_frame: &ff::util::frame::Video = if use_hw {
                    let transfer_result = unsafe {
                        ffi::av_hwframe_transfer_data(
                            sw_frame.as_mut_ptr(),
                            decoded_frame.as_ptr(),
                            0,
                        )
                    };
                    if transfer_result < 0 {
                        println!(
                            "sender: {} frame transfer failed (FFmpeg error {transfer_result}) — falling back to software",
                            active_hwaccel.map(hwaccel_name).unwrap_or("hardware"),
                        );
                        HW_DECODE_FAILED_THIS_SESSION.store(true, Ordering::Relaxed);
                        use_hw = false;
                        DECODER_MODE.store(DECODER_SOFTWARE, Ordering::Release);
                        continue 'reconnect;
                    }
                    &sw_frame
                } else {
                    &decoded_frame
                };

                let (width, height) = (source_frame.width(), source_frame.height());
                if width == 0 || height == 0 {
                    continue;
                }
                STREAM_WIDTH.store(width, Ordering::Relaxed);
                STREAM_HEIGHT.store(height, Ordering::Relaxed);
                let need_cam = is_cam_running() && is_cam_active() && cam_client_connected();

                if need_cam {
                    match SwsSlot::ensure(
                        &mut sws_full,
                        source_frame.format(),
                        width,
                        height,
                        ff::format::Pixel::BGR24,
                        width,
                        height,
                    ) {
                        Ok(sws) => {
                            if sws.run(source_frame, &mut bgr_frame).is_ok() {
                                push_frame(IncomingFrame::RawBgr {
                                    data: bgr_frame.data(0).to_vec(),
                                    width,
                                    height,
                                });
                            } else {
                                sws_full = None;
                            }
                        }
                        Err(err) => println!("sender: failed to build full sws context: {err}"),
                    }
                }

                if preview_can_accept() {
                    let (preview_w, preview_h) = preview_dimensions(width, height);
                    match SwsSlot::ensure(
                        &mut sws_preview,
                        source_frame.format(),
                        width,
                        height,
                        ff::format::Pixel::RGB24,
                        preview_w,
                        preview_h,
                    ) {
                        Ok(sws) => {
                            if sws.run(source_frame, &mut rgb_frame).is_ok() {
                                let _ = ui_tx.try_send(UiFrame {
                                    rgb_data: rgb_frame.data(0).to_vec(),
                                    width: preview_w,
                                    height: preview_h,
                                    stride: rgb_frame.stride(0) as u32,
                                });
                            } else {
                                sws_preview = None;
                            }
                        }
                        Err(err) => println!("sender: failed to build preview sws context: {err}"),
                    }
                }

                let process_ns = frame_started.elapsed().as_nanos() as u64;
                DECODE_NS.fetch_add(decode_ns, Ordering::Relaxed);
                PROCESS_NS.fetch_add(process_ns, Ordering::Relaxed);
                TIMED_FRAMES.fetch_add(1, Ordering::Relaxed);

                // Latency = how stale the frame already was when the decoder
                // produced it + what this machine adds before it can be shown.
                let backlog_us = match (decoded_frame.pts(), latest_pts) {
                    (Some(frame_pts), Some(newest)) if newest >= frame_pts => {
                        let units = (newest - frame_pts) as f64;
                        let seconds = units * f64::from(time_base.numerator())
                            / f64::from(time_base.denominator().max(1));
                        // Anything past five seconds is a timestamp reset or a
                        // corrupt packet, not a real delay.
                        (seconds <= 5.0).then(|| (seconds * 1e6) as u64)
                    }
                    _ => None,
                };
                if let Some(backlog_us) = backlog_us {
                    LATENCY_US.fetch_add(backlog_us + (decode_ns + process_ns) / 1000, Ordering::Relaxed);
                    LATENCY_FRAMES.fetch_add(1, Ordering::Relaxed);
                }

                // --- telemetry for the latency overlay ----------------------
                if let Some(secs) = pts_to_seconds(decoded_frame.pts(), time_base) {
                    latest_video_pts = Some((secs, Instant::now()));
                }
                if !first_frame_seen {
                    first_frame_seen = true;
                    LAT_FIRST_FRAME_MS_BITS.store(
                        (connect_started.elapsed().as_secs_f32() * 1000.0).to_bits(),
                        Ordering::Relaxed,
                    );
                }
                ema_store(&LAT_DECODE_MS_BITS, decode_ns as f32 / 1e6);
                ema_store(&LAT_CONVERT_MS_BITS, process_ns as f32 / 1e6);
                let now_at = Instant::now();
                if let Some(previous) = last_frame_at {
                    let interval_ms = now_at.duration_since(previous).as_secs_f32() * 1000.0;
                    ema_store(&LAT_INTER_FRAME_MS_BITS, interval_ms);
                    if let Some(previous_interval) = last_interval_ms {
                        // Jitter as the change between consecutive intervals:
                        // a steady 60 fps stream reads near zero even if the
                        // absolute interval is 16.7 ms.
                        ema_store(
                            &LAT_JITTER_MS_BITS,
                            (interval_ms - previous_interval).abs(),
                        );
                    }
                    last_interval_ms = Some(interval_ms);
                }
                last_frame_at = Some(now_at);

                // Hardware decode is not automatically the faster path. The
                // frame has to come back to system memory before swscale can
                // read it, and that readback is charged to `process_ns`, not to
                // the decoder — so only the sum of the two says whether the GPU
                // is winning. At 720p the answer is often no: the readback can
                // cost more than a software decode of the same frame, and the
                // ceiling then shows up as "41 fps while the phone sends 61".
                //
                // Check once, early, and only for sizes where software decode
                // is known to be viable. Above that the GPU is worth keeping
                // even when a frame is expensive.
                if use_hw
                    && !hw_checked
                    && (width * height) <= 1920 * 1088
                    && DECODER_PREF.load(Ordering::Relaxed) == DECODER_PREF_AUTO
                {
                    hw_ns += decode_ns + process_ns;
                    hw_frames += 1;
                    if hw_frames >= HW_PROBE_FRAMES {
                        hw_checked = true;
                        let avg_ms = hw_ns as f32 / hw_frames as f32 / 1e6;
                        if avg_ms > HW_MAX_FRAME_MS {
                            println!(
                                "sender: hardware decode costs {avg_ms:.1} ms/frame; \
                                 switching to software for this session"
                            );
                            HW_DECODE_FAILED_THIS_SESSION.store(true, Ordering::Relaxed);
                            use_hw = false;
                            DECODER_MODE.store(DECODER_SOFTWARE, Ordering::Release);
                            continue 'reconnect;
                        }
                        println!("sender: hardware decode costs {avg_ms:.1} ms/frame; keeping it");
                    }
                }
            }
        }
        if SENDER_RUNNING.load(Ordering::Acquire) {
            set_sender_end_reason("RTSP stream ended; reconnecting");
            for _ in 0..3 {
                if !SENDER_RUNNING.load(Ordering::Acquire) {
                    break 'reconnect;
                }
                thread::sleep(Duration::from_millis(80));
            }
        }
    }

    if SENDER_RUNNING.load(Ordering::Acquire) {
        set_sender_end_reason("RTSP stream ended unexpectedly");
    } else {
        set_sender_end_reason("stop requested by client");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rtsp_interrupt_aborts_when_stopped_or_past_deadline() {
        SENDER_RUNNING.store(false, Ordering::Relaxed);
        RTSP_IO_DEADLINE_MS.store(0, Ordering::Relaxed);
        assert_eq!(unsafe { rtsp_interrupt_cb(ptr::null_mut()) }, 1);

        SENDER_RUNNING.store(true, Ordering::Relaxed);
        RTSP_IO_DEADLINE_MS.store(now_ms() + 60_000, Ordering::Relaxed);
        assert_eq!(unsafe { rtsp_interrupt_cb(ptr::null_mut()) }, 0);

        RTSP_IO_DEADLINE_MS.store(1, Ordering::Relaxed);
        assert_eq!(unsafe { rtsp_interrupt_cb(ptr::null_mut()) }, 1);

        SENDER_RUNNING.store(false, Ordering::Relaxed);
        RTSP_IO_DEADLINE_MS.store(0, Ordering::Relaxed);
    }

    fn in_flight_count() -> u32 {
        let slots = PREVIEW_OUTSTANDING.lock().unwrap();
        preview_in_flight(&slots)
    }

    #[test]
    fn preview_in_flight_tracks_exact_ids() {
        // One test rather than several: these share process-wide statics, and
        // the harness runs test functions on parallel threads.
        NEXT_PREVIEW_FRAME_ID.store(10, Ordering::Relaxed);
        refresh_preview_channel(); // MIN_VALID_ID becomes 10
        PREVIEW_OUTSTANDING.lock().unwrap().copy_from_slice(&[10, 11]);

        // A stale id from before the refresh must not free a live slot.
        preview_frame_ack(9);
        assert_eq!(in_flight_count(), 2);

        preview_frame_ack(10);
        assert_eq!(in_flight_count(), 1);

        // Duplicates describe a frame that is no longer in flight.
        preview_frame_ack(10);
        preview_frame_ack(10);
        assert_eq!(in_flight_count(), 1);

        preview_frame_ack(11);
        assert_eq!(in_flight_count(), 0);

        refresh_preview_channel();
        assert_eq!(in_flight_count(), 0);
    }

    #[test]
    fn preview_encoder_emits_jpeg_and_honours_stride() {
        let (w, h) = (64u32, 48u32);
        let mut encoder = PreviewEncoder::new(w, h).expect("mjpeg encoder available");

        // Rows padded past width*3, the way ffmpeg hands them over. Passing the
        // padded buffer with a stride of width*3 would shear the picture, so
        // this is what guards the stride plumbing.
        let stride = w * 3 + 16;
        let mut padded = vec![200u8; (stride * h) as usize];
        for y in 0..h as usize {
            let row = y * stride as usize;
            for x in 0..w as usize {
                padded[row + x * 3] = (x * 4) as u8;
                padded[row + x * 3 + 1] = (y * 5) as u8;
                padded[row + x * 3 + 2] = 90;
            }
        }

        let jpeg = encoder.encode(&padded, stride).expect("frame encoded");
        assert_eq!(&jpeg[..2], &[0xFF, 0xD8], "JPEG SOI");
        assert_eq!(&jpeg[jpeg.len() - 2..], &[0xFF, 0xD9], "JPEG EOI");

        // A second frame has to reuse the context without tripping over the
        // encoder's reference to the previous one.
        assert!(encoder.encode(&padded, stride).is_some());

        // A buffer that cannot cover the frame is rejected rather than read
        // out of bounds.
        assert!(encoder.encode(&padded[..stride as usize], stride).is_none());
    }

    #[test]
    fn fps_gate_credits_bursts_and_still_caps() {
        TARGET_FPS.store(60, Ordering::Relaxed);

        // A clump of three every 50 ms is exactly 60 fps. The old deadline
        // gate passed one frame per clump - 20 fps - because all three arrived
        // at the same instant, which is how a 60 fps cap turned into 47.
        let mut gate = FpsGate::new(0);
        let mut passed = 0;
        for _ in 0..10 {
            for _ in 0..3 {
                if gate.allow() {
                    passed += 1;
                }
            }
            thread::sleep(Duration::from_millis(50));
        }
        assert!(
            passed >= 28,
            "bursty 60 fps stream passed only {passed} of 30 frames"
        );

        // Credit is bounded, so a burst far above the cap cannot all pass.
        let mut gate = FpsGate::new(0);
        let mut burst = 0;
        for _ in 0..200 {
            if gate.allow() {
                burst += 1;
            }
        }
        assert!(burst <= 20, "a single burst released {burst} frames");

        TARGET_FPS.store(0, Ordering::Relaxed);
    }
}
