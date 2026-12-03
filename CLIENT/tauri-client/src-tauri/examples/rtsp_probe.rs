//! Reproducer for the desktop client's memory growth, isolated from Tauri.
//!
//! Mirrors `sender.rs::run_rtsp` step for step — same ffmpeg options, one
//! reused `Packet`, the same decoder drain, the same BGR conversion and
//! `to_vec()` handoff — so the growth can be measured without the GUI, and
//! bisected locally instead of round-tripping through the user.
//!
//! Usage: cargo run --release --example rtsp_probe -- rtsp://host:8554/video
//!
//! It prints, every 5 s: live Rust heap bytes (from the counting allocator,
//! which is blind to ffmpeg's own malloc traffic) and the packet/frame
//! counters. Compare the live-bytes line with the process's private bytes,
//! sampled externally: if private bytes climb while live bytes stay flat, the
//! retention is inside ffmpeg and not in our own allocations.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ffmpeg_next as ff;
use ffmpeg_sys_next as ffi;

use ff::packet::{Mut as _, Ref as _};

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static ALLOCS: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            LIVE.fetch_add(layout.size(), Ordering::Relaxed);
            ALLOCS.fetch_add(1, Ordering::Relaxed);
        }
        ptr
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let out = unsafe { System.realloc(ptr, layout, new_size) };
        if !out.is_null() {
            LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
            LIVE.fetch_add(new_size, Ordering::Relaxed);
        }
        out
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// `PROCESS_MEMORY_COUNTERS` from psapi.h. `PagefileUsage` is what Task
/// Manager calls "private bytes" — the number that grows when something is
/// retained.
#[repr(C)]
#[derive(Default)]
struct ProcessMemoryCounters {
    cb: u32,
    page_fault_count: u32,
    peak_working_set_size: usize,
    working_set_size: usize,
    quota_peak_paged_pool_usage: usize,
    quota_paged_pool_usage: usize,
    quota_peak_non_paged_pool_usage: usize,
    quota_non_paged_pool_usage: usize,
    pagefile_usage: usize,
    peak_pagefile_usage: usize,
}

unsafe extern "system" {
    fn GetCurrentProcess() -> *mut core::ffi::c_void;
    fn K32GetProcessMemoryInfo(
        process: *mut core::ffi::c_void,
        counters: *mut ProcessMemoryCounters,
        cb: u32,
    ) -> i32;
}

fn private_mb() -> f64 {
    let mut counters = ProcessMemoryCounters {
        cb: std::mem::size_of::<ProcessMemoryCounters>() as u32,
        ..Default::default()
    };
    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) };
    if ok == 0 {
        return 0.0;
    }
    counters.pagefile_usage as f64 / 1e6
}

fn main() {
    let url = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "rtsp://192.168.31.204:8554/video".to_string());
    let seconds: u64 = std::env::args()
        .nth(2)
        .and_then(|s| s.parse().ok())
        .unwrap_or(60);
    // Which stages to run. Everything is on by default; listing a subset turns
    // the rest off, so one binary can bisect the pipeline without rebuilding.
    let stages: String = std::env::args()
        .nth(3)
        .unwrap_or_else(|| "nobuffer,lowdelay,decode,drain,sws".to_string());
    let has = |name: &str| stages.split(',').any(|s| s.trim() == name);

    ff::init().expect("ffmpeg init");

    let mut opts = ff::Dictionary::new();
    opts.set("rtsp_transport", "tcp");
    opts.set("timeout", "2000000");
    opts.set("rw_timeout", "2000000");
    if has("nobuffer") {
        opts.set("fflags", "nobuffer");
    }
    if has("lowdelay") {
        opts.set("flags", "low_delay");
    }
    println!("probe: stages = {stages}");
    println!("probe: opening {url}");
    let ictx = ff::format::input_with_dictionary(&url, opts).expect("open rtsp");
    let stream = ictx.streams().best(ff::media::Type::Video).expect("video stream");
    let video_index = stream.index();
    let params = stream.parameters();
    let decoder_codec = ff::decoder::find(params.id()).expect("decoder");
    println!("probe: decoder = {}", decoder_codec.name());
    let context = ff::codec::context::Context::from_parameters(params).expect("codec context");
    let mut decoder = context.decoder().video().expect("video decoder");

    let packets = Arc::new(AtomicUsize::new(0));
    let frames = Arc::new(AtomicUsize::new(0));
    let bytes = Arc::new(AtomicUsize::new(0));
    let pushes = Arc::new(AtomicUsize::new(0));

    let reporter = {
        let packets = Arc::clone(&packets);
        let frames = Arc::clone(&frames);
        let bytes = Arc::clone(&bytes);
        std::thread::spawn(move || {
            let start = Instant::now();
            let mut last_packets = 0usize;
            let mut last_frames = 0usize;
            let mut last_private = private_mb();
            loop {
                std::thread::sleep(Duration::from_secs(5));
                let p = packets.load(Ordering::Relaxed);
                let f = frames.load(Ordering::Relaxed);
                let live = LIVE.load(Ordering::Relaxed);
                let private = private_mb();
                println!(
                    "t={:>4}s  pkt={:>6} (+{:>4})  frame={:>6} (+{:>4})  rx={:>7.1} MB  private={:>8.1} MB ({:+.2})  liveRust={:>7.2} MB",
                    start.elapsed().as_secs(),
                    p,
                    p - last_packets,
                    f,
                    f - last_frames,
                    bytes.load(Ordering::Relaxed) as f64 / 1e6,
                    private,
                    private - last_private,
                    live as f64 / 1e6,
                );
                last_packets = p;
                last_frames = f;
                last_private = private;
            }
        })
    };

    let deadline = Instant::now() + Duration::from_secs(seconds);
    let mut packet = ff::Packet::empty();
    let mut ictx = ictx;
    let mut sws: Option<ff::software::scaling::Context> = None;
    let mut bgr: ff::util::frame::Video = ff::util::frame::Video::empty();

    while Instant::now() < deadline {
        if packet.read(&mut ictx).is_err() {
            println!("probe: read ended");
            break;
        }
        if packet.stream() != video_index {
            continue;
        }
        packets.fetch_add(1, Ordering::Relaxed);
        bytes.fetch_add(packet.size(), Ordering::Relaxed);
        if has("report-buf") && packets.load(Ordering::Relaxed) % 60 == 1 {
            // Does the demuxer hand back a packet that owns its buffer?
            let raw = unsafe { (*packet.as_ptr()).buf };
            println!(
                "  pkt#{:<6} size={:<7} buf={:p} data={:p}",
                packets.load(Ordering::Relaxed),
                packet.size(),
                raw,
                unsafe { (*packet.as_ptr()).data },
            );
        }
        if has("unref") && !has("decode") {
            unsafe { ffi::av_packet_unref(packet.as_mut_ptr()) };
            continue;
        }

        if has("decode") {
            if decoder.send_packet(&packet).is_ok() && has("drain") {
                let mut decoded = ff::util::frame::Video::empty();
                while decoder.receive_frame(&mut decoded).is_ok() {
                    frames.fetch_add(1, Ordering::Relaxed);
                    let (w, h) = (decoded.width(), decoded.height());
                    if w == 0 || h == 0 {
                        continue;
                    }
                    if !has("sws") {
                        continue;
                    }
                    if sws.is_none() {
                        sws = Some(
                            ff::software::scaling::Context::get(
                                decoded.format(),
                                w,
                                h,
                                ff::format::Pixel::BGR24,
                                w,
                                h,
                                ff::software::scaling::Flags::FAST_BILINEAR,
                            )
                            .expect("sws"),
                        );
                    }
                    if let Some(ctx) = sws.as_mut() {
                        if ctx.run(&decoded, &mut bgr).is_ok() {
                            // Exactly what the vcam handoff does.
                            let owned = bgr.data(0).to_vec();
                            pushes.fetch_add(1, Ordering::Relaxed);
                            std::hint::black_box(&owned);
                        }
                    }
                }
            }
        }

        if has("unref") {
            unsafe { ffi::av_packet_unref(packet.as_mut_ptr()) };
        }
    }

    let _ = pushes;
    let _ = reporter;
    println!("probe: done");
}
