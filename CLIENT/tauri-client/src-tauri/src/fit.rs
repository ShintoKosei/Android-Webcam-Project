// fit.rs — put an incoming phone frame into the virtual camera's buffer.
//
// The phone always streams in the sensor's own orientation (landscape), and the
// resolution the user picked for the virtual camera does not have to match what
// the phone is sending: a 9:16 portrait camera (1080x1920) needs the landscape
// frame rotated, and a camera smaller than the stream (e.g. 1280x720 while the
// phone sends 1920x1080) needs it scaled down. Doing both here means
// `vc_windows`/`vc_linux` never have to reject a frame whose size differs from
// the camera, which is what used to leave the virtual camera stuck on its idle
// card whenever the two disagreed.

/// Copies `src` into `dst`, rotating it clockwise by `rotation` degrees
/// (multiples of 90) and scaling it to fit `dst` while preserving the aspect
/// ratio. Bars left over by a differing aspect ratio are filled with black.
///
/// Returns false when the buffers are too small for the declared dimensions.
pub fn transform_bgr(
    src: &[u8],
    sw: usize,
    sh: usize,
    dst: &mut [u8],
    dw: usize,
    dh: usize,
    rotation: u32,
) -> bool {
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 {
        return false;
    }
    if src.len() < sw * sh * 3 || dst.len() < dw * dh * 3 {
        return false;
    }

    let rot = rotation % 360;
    if rot == 0 && sw == dw && sh == dh {
        dst[..sw * sh * 3].copy_from_slice(&src[..sw * sh * 3]);
        return true;
    }

    // Dimensions after rotation, in the rotated image's own coordinate space.
    let (rw, rh) = if rot == 90 || rot == 270 {
        (sh, sw)
    } else {
        (sw, sh)
    };

    // Contain-fit: the whole frame stays visible, centred, no stretching.
    let scale = (dw as f32 / rw as f32).min(dh as f32 / rh as f32);
    let scaled_w = ((rw as f32 * scale) as usize).clamp(1, dw);
    let scaled_h = ((rh as f32 * scale) as usize).clamp(1, dh);
    let ox = (dw - scaled_w) / 2;
    let oy = (dh - scaled_h) / 2;

    // Only the letterbox bars need clearing. Wiping the whole buffer costs a
    // 6 MB memset per frame at 1080p, which is pure waste when the aspect
    // ratios already match and the copy below covers every pixel.
    if scaled_w != dw || scaled_h != dh {
        dst[..dw * dh * 3].fill(0);
    }

    // Source coordinates for every destination column/row. Precomputing them
    // keeps the inner loop free of divisions.
    let mut cols = vec![0usize; scaled_w];
    for (x, slot) in cols.iter_mut().enumerate() {
        *slot = ((x as f32 / scale) as usize).min(rw - 1);
    }
    let mut rows = vec![0usize; scaled_h];
    for (y, slot) in rows.iter_mut().enumerate() {
        *slot = ((y as f32 / scale) as usize).min(rh - 1);
    }

    // The rotation is resolved once per row instead of once per pixel: a branch
    // inside the inner loop stops the compiler from vectorising the copy and
    // cost ~10-20 ms per 1080p frame on its own.
    for (y, &ry) in rows.iter().enumerate() {
        let mut d = (oy + y) * dw * 3 + ox * 3;
        match rot {
            90 => {
                // Rotated (rx, ry) came from source (ry, sh-1-rx): walking the
                // destination to the right walks the source upwards.
                for &rx in cols.iter() {
                    let s = ((sh - 1 - rx) * sw + ry) * 3;
                    dst[d..d + 3].copy_from_slice(&src[s..s + 3]);
                    d += 3;
                }
            }
            180 => {
                // Rotated (rx, ry) came from source (sw-1-rx, sh-1-ry).
                let base = (sh - 1 - ry) * sw;
                for &rx in cols.iter() {
                    let s = (base + (sw - 1 - rx)) * 3;
                    dst[d..d + 3].copy_from_slice(&src[s..s + 3]);
                    d += 3;
                }
            }
            270 => {
                // Rotated (rx, ry) came from source (sw-1-ry, rx).
                let col = sw - 1 - ry;
                for &rx in cols.iter() {
                    let s = (rx * sw + col) * 3;
                    dst[d..d + 3].copy_from_slice(&src[s..s + 3]);
                    d += 3;
                }
            }
            _ => {
                let base = ry * sw;
                for &rx in cols.iter() {
                    let s = (base + rx) * 3;
                    dst[d..d + 3].copy_from_slice(&src[s..s + 3]);
                    d += 3;
                }
            }
        }
    }

    true
}

#[cfg(test)]
mod tests {
    use super::transform_bgr;

    fn pixel(buf: &[u8], w: usize, x: usize, y: usize) -> [u8; 3] {
        let i = (y * w + x) * 3;
        [buf[i], buf[i + 1], buf[i + 2]]
    }

    #[test]
    fn copies_when_sizes_match() {
        let src = vec![7u8; 4 * 4 * 3];
        let mut dst = vec![0u8; 4 * 4 * 3];
        assert!(transform_bgr(&src, 4, 4, &mut dst, 4, 4, 0));
        assert_eq!(dst, src);
    }

    #[test]
    fn rotates_90_clockwise() {
        // 2x1 source:  A B   ->   A
        //                          B
        let src = vec![1, 0, 0, 2, 0, 0];
        let mut dst = vec![0u8; 1 * 2 * 3];
        assert!(transform_bgr(&src, 2, 1, &mut dst, 1, 2, 90));
        assert_eq!(pixel(&dst, 1, 0, 0), [1, 0, 0]);
        assert_eq!(pixel(&dst, 1, 0, 1), [2, 0, 0]);
    }

    #[test]
    fn rotates_180() {
        // 2x2 source:  A B   ->   D C
        //              C D        B A
        let src = vec![1, 0, 0, 2, 0, 0, 3, 0, 0, 4, 0, 0];
        let mut dst = vec![0u8; 2 * 2 * 3];
        assert!(transform_bgr(&src, 2, 2, &mut dst, 2, 2, 180));
        assert_eq!(pixel(&dst, 2, 0, 0), [4, 0, 0]);
        assert_eq!(pixel(&dst, 2, 1, 0), [3, 0, 0]);
        assert_eq!(pixel(&dst, 2, 0, 1), [2, 0, 0]);
        assert_eq!(pixel(&dst, 2, 1, 1), [1, 0, 0]);
    }

    #[test]
    fn rotates_270_counter_clockwise() {
        // 2x1 source:  A B   ->   B
        //                          A
        let src = vec![1, 0, 0, 2, 0, 0];
        let mut dst = vec![0u8; 1 * 2 * 3];
        assert!(transform_bgr(&src, 2, 1, &mut dst, 1, 2, 270));
        assert_eq!(pixel(&dst, 1, 0, 0), [2, 0, 0]);
        assert_eq!(pixel(&dst, 1, 0, 1), [1, 0, 0]);
    }

    #[test]
    fn letterboxes_instead_of_stretching() {
        // 16:9 source into a 1:1 camera -> black bars top and bottom.
        let src = vec![255u8; 16 * 9 * 3];
        let mut dst = vec![9u8; 10 * 10 * 3];
        assert!(transform_bgr(&src, 16, 9, &mut dst, 10, 10, 0));
        assert_eq!(pixel(&dst, 10, 5, 0), [0, 0, 0]);
        assert_eq!(pixel(&dst, 10, 5, 5), [255, 255, 255]);
        assert_eq!(pixel(&dst, 10, 5, 9), [0, 0, 0]);
    }

    #[test]
    fn covers_every_pixel_when_aspect_matches() {
        // No letterbox, so the stale contents of `dst` must be fully replaced.
        let src = vec![1u8; 4 * 2 * 3];
        let mut dst = vec![0xAAu8; 8 * 4 * 3];
        assert!(transform_bgr(&src, 4, 2, &mut dst, 8, 4, 0));
        assert!(dst.iter().all(|&b| b == 1), "unwritten pixels remain");
    }

    #[test]
    fn portrait_rotation_keeps_every_pixel() {
        // 4x2 landscape into a 2x4 portrait camera: rotation only, no bars.
        let src: Vec<u8> = (0..4 * 2 * 3).map(|i| (i % 251) as u8).collect();
        let mut dst = vec![0xAAu8; 2 * 4 * 3];
        assert!(transform_bgr(&src, 4, 2, &mut dst, 2, 4, 90));
        assert!(dst.iter().all(|&b| b != 0xAA), "unwritten pixels remain");
    }
}
