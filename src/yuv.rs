//! YUV to BGRA conversion.
//!
//! FFmpeg hands back planar YUV frames. Win32 wants 32-bit BGRA, and `swscale`
//! is not shipped in the scrcpy bundle, so the conversion is done here with the
//! BT.601 limited-range matrix.
//!
//! The loops walk two luma samples at a time so each chroma pair is fetched
//! once. This path runs for every decoded frame, so it is written to stay
//! branch-light and bounds-check-light.

pub struct Plane<'a> {
    pub data: &'a [u8],
    pub stride: usize,
}

#[inline]
fn clamp(value: i32) -> u8 {
    value.clamp(0, 255) as u8
}

/// Convert one luma sample with an already-decoded chroma offset.
#[inline]
fn pixel(y: u8, d: i32, e: i32, out: &mut [u8]) {
    let c = i32::from(y) - 16;

    let r = (298 * c + 409 * e + 128) >> 8;
    let g = (298 * c - 100 * d - 208 * e + 128) >> 8;
    let b = (298 * c + 516 * d + 128) >> 8;

    out[0] = clamp(b);
    out[1] = clamp(g);
    out[2] = clamp(r);
    out[3] = 255;
}

/// Convert a planar YUV420P frame to BGRA (alpha 255).
#[allow(dead_code)] // allocating convenience wrapper, used by tests/benches
pub fn yuv420p_to_bgra(
    width: usize,
    height: usize,
    y: Plane<'_>,
    u: Plane<'_>,
    v: Plane<'_>,
) -> Vec<u8> {
    let mut out = Vec::new();
    yuv420p_to_bgra_into(width, height, y, u, v, &mut out);
    out
}

/// [`yuv420p_to_bgra`] into a caller-owned buffer, so the per-frame path can
/// reuse one allocation instead of allocating (and zeroing) a fresh frame
/// buffer 60 times a second. Every output byte is overwritten.
pub fn yuv420p_to_bgra_into(
    width: usize,
    height: usize,
    y: Plane<'_>,
    u: Plane<'_>,
    v: Plane<'_>,
    out: &mut Vec<u8>,
) {
    resize_uninit(out, width * height * 4);
    let pairs = width / 2;

    for row in 0..height {
        let y_row = &y.data[row * y.stride..row * y.stride + width];
        let chroma_row = row / 2;
        let u_row = &u.data[chroma_row * u.stride..];
        let v_row = &v.data[chroma_row * v.stride..];
        let out_row = &mut out[row * width * 4..(row + 1) * width * 4];

        for index in 0..pairs {
            let d = i32::from(u_row[index]) - 128;
            let e = i32::from(v_row[index]) - 128;
            let offset = index * 8;

            pixel(y_row[index * 2], d, e, &mut out_row[offset..offset + 4]);
            pixel(
                y_row[index * 2 + 1],
                d,
                e,
                &mut out_row[offset + 4..offset + 8],
            );
        }

        if width % 2 == 1 {
            let last = width - 1;
            let d = i32::from(u_row[pairs]) - 128;
            let e = i32::from(v_row[pairs]) - 128;
            pixel(y_row[last], d, e, &mut out_row[last * 4..]);
        }
    }
}

/// Convert an NV12 frame (full-size Y plane + interleaved UV plane) to BGRA.
#[allow(dead_code)] // allocating convenience wrapper, used by tests/benches
pub fn nv12_to_bgra(width: usize, height: usize, y: Plane<'_>, uv: Plane<'_>) -> Vec<u8> {
    let mut out = Vec::new();
    nv12_to_bgra_into(width, height, y, uv, &mut out);
    out
}

/// [`nv12_to_bgra`] into a caller-owned, reusable buffer.
pub fn nv12_to_bgra_into(
    width: usize,
    height: usize,
    y: Plane<'_>,
    uv: Plane<'_>,
    out: &mut Vec<u8>,
) {
    resize_uninit(out, width * height * 4);
    let pairs = width / 2;

    for row in 0..height {
        let y_row = &y.data[row * y.stride..row * y.stride + width];
        let uv_row = &uv.data[(row / 2) * uv.stride..];
        let out_row = &mut out[row * width * 4..(row + 1) * width * 4];

        for index in 0..pairs {
            let d = i32::from(uv_row[index * 2]) - 128;
            let e = i32::from(uv_row[index * 2 + 1]) - 128;
            let offset = index * 8;

            pixel(y_row[index * 2], d, e, &mut out_row[offset..offset + 4]);
            pixel(
                y_row[index * 2 + 1],
                d,
                e,
                &mut out_row[offset + 4..offset + 8],
            );
        }

        if width % 2 == 1 {
            let last = width - 1;
            let d = i32::from(uv_row[pairs * 2]) - 128;
            let e = i32::from(uv_row[pairs * 2 + 1]) - 128;
            pixel(y_row[last], d, e, &mut out_row[last * 4..]);
        }
    }
}

/// Size `out` to `len` without zeroing bytes the caller is about to overwrite.
///
/// `Vec::resize` zero-fills the grown region; at frame sizes that is a wasted
/// memset per frame. When the buffer already has the right length (the steady
/// state) this is a no-op and the existing allocation is reused as-is.
pub(crate) fn resize_uninit(out: &mut Vec<u8>, len: usize) {
    if out.len() != len {
        out.clear();
        out.resize(len, 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat_plane(value: u8, len: usize) -> Vec<u8> {
        vec![value; len]
    }

    #[test]
    fn black_and_white_yuv420p() {
        let width = 2;
        let height = 2;

        let black = yuv420p_to_bgra(
            width,
            height,
            Plane {
                data: &flat_plane(16, 4),
                stride: 2,
            },
            Plane {
                data: &flat_plane(128, 1),
                stride: 1,
            },
            Plane {
                data: &flat_plane(128, 1),
                stride: 1,
            },
        );
        assert_eq!(black.len(), width * height * 4);
        assert_eq!(&black[..4], &[0, 0, 0, 255]);

        let white = yuv420p_to_bgra(
            width,
            height,
            Plane {
                data: &flat_plane(235, 4),
                stride: 2,
            },
            Plane {
                data: &flat_plane(128, 1),
                stride: 1,
            },
            Plane {
                data: &flat_plane(128, 1),
                stride: 1,
            },
        );
        assert_eq!(&white[..4], &[255, 255, 255, 255]);
    }

    #[test]
    fn respects_stride_padding() {
        let width = 2;
        let height = 2;
        // Stride 4 while the frame is 2 wide: padding bytes must be skipped.
        let y = [16u8, 16, 0, 0, 16, 16, 0, 0];
        let out = yuv420p_to_bgra(
            width,
            height,
            Plane {
                data: &y,
                stride: 4,
            },
            Plane {
                data: &[128, 0],
                stride: 2,
            },
            Plane {
                data: &[128, 0],
                stride: 2,
            },
        );
        assert_eq!(&out[..4], &[0, 0, 0, 255]);
        assert_eq!(&out[8..12], &[0, 0, 0, 255]);
    }

    #[test]
    fn nv12_black() {
        let out = nv12_to_bgra(
            2,
            2,
            Plane {
                data: &[16, 16, 16, 16],
                stride: 2,
            },
            Plane {
                data: &[128, 128],
                stride: 2,
            },
        );
        assert_eq!(&out[..4], &[0, 0, 0, 255]);
    }

    #[test]
    fn produces_bt601_red() {
        // Y=81, U=90, V=240 is the classic BT.601 red triplet.
        let out = yuv420p_to_bgra(
            2,
            2,
            Plane {
                data: &[81, 81, 81, 81],
                stride: 2,
            },
            Plane {
                data: &[90],
                stride: 1,
            },
            Plane {
                data: &[240],
                stride: 1,
            },
        );
        let b = out[0];
        let g = out[1];
        let r = out[2];
        assert!(r > 200, "red channel {r}");
        assert!(g < 60, "green channel {g}");
        assert!(b < 60, "blue channel {b}");
    }

    #[test]
    fn into_variant_reuses_the_buffer() {
        let mut out = vec![0xaa; 2 * 2 * 4];
        let capacity = out.capacity();
        let ptr = out.as_ptr();
        yuv420p_to_bgra_into(
            2,
            2,
            Plane {
                data: &[16; 4],
                stride: 2,
            },
            Plane {
                data: &[128],
                stride: 1,
            },
            Plane {
                data: &[128],
                stride: 1,
            },
            &mut out,
        );
        assert_eq!(out.capacity(), capacity);
        assert_eq!(out.as_ptr(), ptr);
        assert!(out.chunks_exact(4).all(|pixel| pixel == [0, 0, 0, 255]));
    }

    #[test]
    fn handles_odd_widths() {
        // 3x2 frame: the last column shares the chroma sample of column 2.
        let out = yuv420p_to_bgra(
            3,
            2,
            Plane {
                data: &[16u8; 6],
                stride: 3,
            },
            Plane {
                data: &[128, 128],
                stride: 2,
            },
            Plane {
                data: &[128, 128],
                stride: 2,
            },
        );
        assert_eq!(out.len(), 3 * 2 * 4);
        assert!(out.chunks_exact(4).all(|pixel| pixel == [0, 0, 0, 255]));
    }
}
