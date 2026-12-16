//! YUV to BGRA conversion.
//!
//! FFmpeg hands back planar YUV frames. The Win32 blitter wants 32-bit BGRA,
//! and `swscale` is not shipped in the scrcpy bundle, so the conversion is
//! done here with the BT.601 limited-range matrix.

pub struct Plane<'a> {
    pub data: &'a [u8],
    pub stride: usize,
}

#[inline]
fn clamp(value: i32) -> u8 {
    value.clamp(0, 255) as u8
}

#[inline]
fn pixel(y: u8, u: u8, v: u8, out: &mut [u8]) {
    let c = i32::from(y) - 16;
    let d = i32::from(u) - 128;
    let e = i32::from(v) - 128;

    let r = (298 * c + 409 * e + 128) >> 8;
    let g = (298 * c - 100 * d - 208 * e + 128) >> 8;
    let b = (298 * c + 516 * d + 128) >> 8;

    out[0] = clamp(b);
    out[1] = clamp(g);
    out[2] = clamp(r);
    out[3] = 255;
}

/// Convert a planar YUV420P frame to BGRA (alpha 255).
pub fn yuv420p_to_bgra(
    width: usize,
    height: usize,
    y: Plane<'_>,
    u: Plane<'_>,
    v: Plane<'_>,
) -> Vec<u8> {
    let mut out = vec![0u8; width * height * 4];
    let chroma_width = width.div_ceil(2);

    for row in 0..height {
        let y_row = row * y.stride;
        let chroma_row = (row / 2) * u.stride;
        for col in 0..width {
            let y_value = y.data[y_row + col];
            let chroma_col = col / 2;
            let u_value = u.data[chroma_row + chroma_col];
            let v_value = v.data[chroma_row + chroma_col];
            let offset = (row * width + col) * 4;
            pixel(y_value, u_value, v_value, &mut out[offset..offset + 4]);
        }
        debug_assert!(chroma_width <= u.stride);
    }

    out
}

/// Convert an NV12 frame (full-size Y plane + interleaved UV plane) to BGRA.
pub fn nv12_to_bgra(width: usize, height: usize, y: Plane<'_>, uv: Plane<'_>) -> Vec<u8> {
    let mut out = vec![0u8; width * height * 4];

    for row in 0..height {
        let y_row = row * y.stride;
        let uv_row = (row / 2) * uv.stride;
        for col in 0..width {
            let y_value = y.data[y_row + col];
            let uv_col = (col / 2) * 2;
            let u_value = uv.data[uv_row + uv_col];
            let v_value = uv.data[uv_row + uv_col + 1];
            let offset = (row * width + col) * 4;
            pixel(y_value, u_value, v_value, &mut out[offset..offset + 4]);
        }
    }

    out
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
            Plane { data: &flat_plane(16, 4), stride: 2 },
            Plane { data: &flat_plane(128, 1), stride: 1 },
            Plane { data: &flat_plane(128, 1), stride: 1 },
        );
        assert_eq!(black.len(), width * height * 4);
        assert_eq!(&black[..4], &[0, 0, 0, 255]);

        let white = yuv420p_to_bgra(
            width,
            height,
            Plane { data: &flat_plane(235, 4), stride: 2 },
            Plane { data: &flat_plane(128, 1), stride: 1 },
            Plane { data: &flat_plane(128, 1), stride: 1 },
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
            Plane { data: &y, stride: 4 },
            Plane { data: &[128, 0], stride: 2 },
            Plane { data: &[128, 0], stride: 2 },
        );
        assert_eq!(&out[..4], &[0, 0, 0, 255]);
        assert_eq!(&out[8..12], &[0, 0, 0, 255]);
    }

    #[test]
    fn nv12_black() {
        let out = nv12_to_bgra(
            2,
            2,
            Plane { data: &[16, 16, 16, 16], stride: 2 },
            Plane { data: &[128, 128], stride: 2 },
        );
        assert_eq!(&out[..4], &[0, 0, 0, 255]);
    }

    #[test]
    fn produces_bt601_red() {
        // Y=81, U=90, V=240 is the classic BT.601 red triplet.
        let out = yuv420p_to_bgra(
            2,
            2,
            Plane { data: &[81, 81, 81, 81], stride: 2 },
            Plane { data: &[90], stride: 1 },
            Plane { data: &[240], stride: 1 },
        );
        let b = out[0];
        let g = out[1];
        let r = out[2];
        assert!(r > 200, "red channel {r}");
        assert!(g < 60, "green channel {g}");
        assert!(b < 60, "blue channel {b}");
    }
}
