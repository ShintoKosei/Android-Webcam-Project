// vc_linux.rs — Pure virtual camera sink for Linux (v4l2loopback)
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use v4l::video::Output;
use v4l::{Device, Format, FourCC};
use zune_jpeg::JpegDecoder;

static CAM_RUNNING: AtomicBool = AtomicBool::new(false);
/// The user wants a virtual camera. Separate from `CAM_RUNNING`, which only
/// becomes true once the v4l2 device was actually opened.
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
static CAM_CREATE_ERROR: Mutex<Option<String>> = Mutex::new(None);

#[derive(serde::Serialize)]
pub struct CamStatus {
    running: bool,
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
        connected: CAM_RUNNING.load(Ordering::Acquire),
        width: config.map_or(0, |c| c.width),
        height: config.map_or(0, |c| c.height),
        rotation: config.map_or(0, |c| c.rotation),
        fps: config.map_or(0.0, |c| c.fps_tenths as f32 / 10.0),
        error: CAM_CREATE_ERROR.lock().unwrap().clone(),
    }
}

/// Keep dimensions even, which is what every v4l2 consumer expects.
fn align4(value: u32) -> u32 {
    (value.clamp(4, 16384) / 4) * 4
}

/// Frames pushed directly from sender.rs. Both variants carry the size the
/// phone actually produced, since the virtual camera can be a different
/// (including portrait) resolution.
pub enum IncomingFrame {
    Jpeg(Vec<u8>),
    RawBgr {
        data: Vec<u8>,
        width: u32,
        height: u32,
    },
}

static LATEST_FRAME: Mutex<Option<IncomingFrame>> = Mutex::new(None);
static LATEST_FRAME_CV: Condvar = Condvar::new();

pub fn is_cam_running() -> bool {
    CAM_RUNNING.load(Ordering::Relaxed)
}

#[tauri::command]
pub fn cam_client_connected() -> bool {
    CAM_RUNNING.load(Ordering::Relaxed)
}

#[tauri::command]
pub fn set_cam_active(active: bool) {
    CAM_ACTIVE.store(active, Ordering::Relaxed);
}

pub fn is_cam_active() -> bool {
    CAM_ACTIVE.load(Ordering::Relaxed)
}

/// Overwrites LATEST_FRAME with the latest payload sent by sender.rs
pub fn push_frame(frame: IncomingFrame) {
    *LATEST_FRAME.lock().unwrap() = Some(frame);
    LATEST_FRAME_CV.notify_one();
}

/// Decodes a JPEG into BGR, returning the buffer and the phone's real size.
/// Decodes a JPEG into `out` as BGR, growing it when the phone's size changes,
/// and returns the decoded size. The buffer is caller-owned so MJPEG mode does
/// not allocate a full frame per picture.
fn decode_to_bgr(jpeg_bytes: &[u8], out: &mut Vec<u8>) -> Option<(u32, u32)> {
    let mut decoder = JpegDecoder::new(jpeg_bytes);
    decoder.decode_headers().ok()?;
    let (dec_w, dec_h) = decoder.dimensions()?;
    if dec_w == 0 || dec_h == 0 {
        return None;
    }
    let needed = decoder.output_buffer_size()?;
    if needed != dec_w * dec_h * 3 {
        return None;
    }
    if out.len() != needed {
        out.resize(needed, 0);
    }
    decoder.decode_into(out).ok()?;
    for chunk in out.chunks_exact_mut(3) {
        chunk.swap(0, 2);
    }
    Some((dec_w as u32, dec_h as u32))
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
    let width = align4(width);
    let height = align4(height);
    let desired = CamConfig {
        width,
        height,
        rotation,
        fps_tenths: (frame_rate * 10.0).round() as u32,
    };
    println!(
        "Cam Init {} (linux, {}x{} @ {:.1} fps, rot {})",
        on, width, height, frame_rate, rotation
    );
    if on {
        if CAM_WANTED.load(Ordering::Acquire)
            && *ACTIVE_CAM_CONFIG.lock().unwrap() == Some(desired)
        {
            return;
        }
        CAM_WANTED.store(false, Ordering::Release);
        LATEST_FRAME_CV.notify_all();
        if let Some(handle) = CAM_THREAD.lock().unwrap().take() {
            let _ = handle.join();
        }
        *ACTIVE_CAM_CONFIG.lock().unwrap() = Some(desired);
        CAM_WANTED.store(true, Ordering::Release);
        let handle = thread::spawn(move || {
            start_cam(height, width, rotation);
        });
        *CAM_THREAD.lock().unwrap() = Some(handle);
    } else {
        CAM_WANTED.store(false, Ordering::Release);
        LATEST_FRAME_CV.notify_all();
        if let Some(handle) = CAM_THREAD.lock().unwrap().take() {
            let _ = handle.join();
        }
        *ACTIVE_CAM_CONFIG.lock().unwrap() = None;
        *CAM_CREATE_ERROR.lock().unwrap() = None;
    }
}

fn start_cam(height: u32, width: u32, rotation: u32) {
    println!(
        "Cam loop started (linux, {}x{}, rotation {rotation})",
        width, height
    );

    let mut dev = match Device::with_path("/dev/video0") {
        Ok(dev) => dev,
        Err(error) => {
            let message = format!("无法打开 /dev/video0：{error}（先加载 v4l2loopback 模块）");
            eprintln!("vcam: {message}");
            *CAM_CREATE_ERROR.lock().unwrap() = Some(message);
            *ACTIVE_CAM_CONFIG.lock().unwrap() = None;
            return;
        }
    };

    // Use Output::format and Output::set_format explicitly to target V4L2_BUF_TYPE_VIDEO_OUTPUT.
    // This allows exclusive_caps=1 mode on v4l2loopback without returning EINVAL.
    let mut fmt =
        Output::format(&dev).unwrap_or_else(|_| Format::new(width, height, FourCC::new(b"RGB3")));
    fmt.width = width;
    fmt.height = height;
    fmt.fourcc = FourCC::new(b"RGB3");

    let fmt = match Output::set_format(&dev, &fmt) {
        Ok(fmt) => fmt,
        Err(error) => {
            let message = format!("v4l2loopback 拒绝 {width}×{height} RGB3：{error}");
            eprintln!("vcam: {message}");
            *CAM_CREATE_ERROR.lock().unwrap() = Some(message);
            *ACTIVE_CAM_CONFIG.lock().unwrap() = None;
            return;
        }
    };
    println!("Linux vcam format in use:\n{}", fmt);
    *CAM_CREATE_ERROR.lock().unwrap() = None;
    CAM_RUNNING.store(true, Ordering::Release);

    let mut rgb_frame = vec![0u8; (width * height * 3) as usize];
    let mut bgr_frame = vec![0u8; (width * height * 3) as usize];
    // Reused JPEG decode target, so MJPEG mode does not allocate per frame.
    let mut decode_buf: Vec<u8> = Vec::new();

    while CAM_WANTED.load(Ordering::Acquire) {
        let frame = {
            let mut guard = LATEST_FRAME.lock().unwrap();
            if guard.is_none() && CAM_WANTED.load(Ordering::Acquire) {
                let (g, _) = LATEST_FRAME_CV
                    .wait_timeout(guard, Duration::from_millis(20))
                    .unwrap();
                guard = g;
            }
            guard.take()
        };
        let Some(frame) = frame else {
            continue;
        };

        let fitted = match frame {
            IncomingFrame::Jpeg(jpeg_bytes) => {
                let decoded = decode_to_bgr(&jpeg_bytes, &mut decode_buf);
                decoded.is_some_and(|(src_w, src_h)| {
                    crate::fit::transform_bgr(
                        &decode_buf,
                        src_w as usize,
                        src_h as usize,
                        &mut bgr_frame,
                        width as usize,
                        height as usize,
                        rotation,
                    )
                })
            }
            IncomingFrame::RawBgr {
                data,
                width: src_w,
                height: src_h,
            } => crate::fit::transform_bgr(
                &data,
                src_w as usize,
                src_h as usize,
                &mut bgr_frame,
                width as usize,
                height as usize,
                rotation,
            ),
        };
        if !fitted {
            continue;
        }

        crate::flip::flip_in_place(&mut bgr_frame, width as usize, height as usize);

        // Convert BGR (from FFmpeg / the JPEG decoder) to RGB for v4l2loopback RGB3
        for (src, dst) in bgr_frame.chunks_exact(3).zip(rgb_frame.chunks_exact_mut(3)) {
            dst[0] = src[2];
            dst[1] = src[1];
            dst[2] = src[0];
        }

        if let Err(e) = dev.write_all(&rgb_frame) {
            eprintln!("Failed writing frame to v4l2loopback: {:?}", e);
        }
    }

    CAM_RUNNING.store(false, Ordering::Release);
}
