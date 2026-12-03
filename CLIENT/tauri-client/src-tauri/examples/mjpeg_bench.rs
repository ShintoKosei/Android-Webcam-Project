// Compares the two ways the preview could produce its JPEG.
//
// The `image` crate's encoder is pure Rust and measured 35 ms for 1280x720,
// which alone caps the preview near 28 fps. ffmpeg's mjpeg encoder is SIMD and
// needs RGB converted to YUV first, so this measures the pair.
//
// Run from src-tauri/ so the ffmpeg DLLs resolve:
//   cargo run --release --example mjpeg_bench

use ffmpeg_sys_next as ffi;
use std::ptr;
use std::time::Instant;

const W: i32 = 1280;
const H: i32 = 720;
const QSCALE: i32 = 5;
/// ffmpeg stores quality as global_quality / FF_QP2LAMBDA.
const FF_QP2LAMBDA: i32 = 118;

fn rgb_frame() -> Vec<u8> {
    let mut data = vec![0u8; (W * H * 3) as usize];
    let mut seed = 0x1234_5678u32;
    for y in 0..H as usize {
        for x in 0..W as usize {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let i = (y * W as usize + x) * 3;
            data[i] = (x * 255 / W as usize) as u8 ^ (seed >> 24) as u8;
            data[i + 1] = (y * 255 / H as usize) as u8 ^ (seed >> 16) as u8;
            data[i + 2] = (seed >> 8) as u8;
        }
    }
    data
}

unsafe fn run(iters: usize, threads: i32) -> (f64, f64, usize) {
    unsafe {
        let codec = ffi::avcodec_find_encoder_by_name(c"mjpeg".as_ptr());
        assert!(!codec.is_null(), "mjpeg encoder missing");

        let ctx = ffi::avcodec_alloc_context3(codec);
        (*ctx).width = W;
        (*ctx).height = H;
        (*ctx).pix_fmt = ffi::AVPixelFormat::AV_PIX_FMT_YUVJ420P;
        (*ctx).time_base = ffi::AVRational { num: 1, den: 30 };
        (*ctx).global_quality = QSCALE * FF_QP2LAMBDA;
        (*ctx).flags |= ffi::AV_CODEC_FLAG_QSCALE as i32;
        // mjpeg advertises AV_CODEC_CAP_SLICE_THREADS: the frame is cut into
        // horizontal slices that encode independently, so this is real
        // parallelism on one frame rather than a queue of frames.
        if threads > 1 {
            (*ctx).thread_count = threads;
            (*ctx).thread_type = ffi::FF_THREAD_SLICE as i32;
        }
        let ret = ffi::avcodec_open2(ctx, codec, ptr::null_mut());
        assert_eq!(ret, 0, "avcodec_open2 failed");

        let frame = ffi::av_frame_alloc();
        (*frame).format = ffi::AVPixelFormat::AV_PIX_FMT_YUVJ420P as i32;
        (*frame).width = W;
        (*frame).height = H;
        assert_eq!(ffi::av_frame_get_buffer(frame, 32), 0);

        let sws = ffi::sws_getContext(
            W,
            H,
            ffi::AVPixelFormat::AV_PIX_FMT_RGB24,
            W,
            H,
            ffi::AVPixelFormat::AV_PIX_FMT_YUVJ420P,
            // SWS_FAST_BILINEAR; ffmpeg-sys does not re-export the flag enum.
            1,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null(),
        );
        assert!(!sws.is_null(), "sws_getContext failed");

        let packet = ffi::av_packet_alloc();
        let rgb = rgb_frame();

        let mut conv_ms = 0.0f64;
        let mut enc_ms = 0.0f64;
        let mut bytes = 0usize;

        for i in 0..=iters {
            // Only the steady-state iterations are timed.
            let timed = i > 0;

            let src_data = [rgb.as_ptr(), ptr::null(), ptr::null(), ptr::null()];
            let src_stride = [(W * 3) as i32, 0, 0, 0];
            let t0 = Instant::now();
            ffi::sws_scale(
                sws,
                src_data.as_ptr(),
                src_stride.as_ptr(),
                0,
                H,
                (*frame).data.as_ptr(),
                (*frame).linesize.as_ptr(),
            );
            let t1 = Instant::now();

            assert_eq!(ffi::avcodec_send_frame(ctx, frame), 0);
            let mut got = 0usize;
            while ffi::avcodec_receive_packet(ctx, packet) == 0 {
                got = (*packet).size as usize;
                ffi::av_packet_unref(packet);
            }
            let t2 = Instant::now();

            if timed {
                conv_ms += t1.duration_since(t0).as_secs_f64() * 1000.0;
                enc_ms += t2.duration_since(t1).as_secs_f64() * 1000.0;
                bytes += got;
            }
        }

        ffi::sws_freeContext(sws);
        ffi::av_packet_free(&mut { packet });
        ffi::av_frame_free(&mut { frame });
        ffi::avcodec_free_context(&mut { ctx });

        (
            conv_ms / iters as f64,
            enc_ms / iters as f64,
            bytes / iters,
        )
    }
}

fn main() {
    unsafe {
        ffi::av_log_set_level(ffi::AV_LOG_ERROR as i32);
        for threads in [1, 2, 4, 6] {
            let (conv, enc, bytes) = run(40, threads);
            let total = conv + enc;
            println!(
                "threads={threads}  conv {conv:>5.2} ms  encode {enc:>5.2} ms  \
                 total {total:>5.2} ms -> {:>5.1} fps  ({} KB)",
                1000.0 / total,
                bytes / 1024
            );
        }
    }
}
