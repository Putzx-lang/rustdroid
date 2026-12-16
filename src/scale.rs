//! Area-average (box) downscale for single-byte planes.
//!
//! The video path scales *before* colour conversion: a 1080x2400 frame becomes
//! 272x601 in YUV space, so only ~163k pixels are converted instead of 2.6M.
//! GDI's `HALFTONE` stretch was both slow and unnecessary once frames arrive at
//! the exact client size, and `COLORONCOLOR` (nearest) turned chroma noise into
//! speckles.
//!
//! Each source pixel is visited at most once, so the cost tracks the source
//! size rather than the destination size.

use anyhow::Result;

/// Scale one plane of 8-bit samples. The output is tightly packed
/// (`dst_width` bytes per row).
#[allow(dead_code)] // allocating convenience wrapper, used by tests/benches
pub fn scale_plane(
    src: &[u8],
    src_stride: usize,
    src_width: usize,
    src_height: usize,
    dst_width: usize,
    dst_height: usize,
) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut columns = Vec::new();
    scale_plane_into(
        src,
        src_stride,
        src_width,
        src_height,
        dst_width,
        dst_height,
        &mut out,
        &mut columns,
    )?;
    Ok(out)
}

/// [`scale_plane`] into caller-owned buffers.
///
/// The video path scales three planes per frame; allocating the output and
/// the column-span table every time was pure allocator churn on the hot path.
/// Both buffers are reused here (the span table is only rebuilt, in place).
#[allow(clippy::too_many_arguments)]
pub fn scale_plane_into(
    src: &[u8],
    src_stride: usize,
    src_width: usize,
    src_height: usize,
    dst_width: usize,
    dst_height: usize,
    out: &mut Vec<u8>,
    columns: &mut Vec<(usize, usize)>,
) -> Result<()> {
    anyhow::ensure!(
        src_width > 0 && src_height > 0,
        "empty source plane ({src_width}x{src_height})"
    );
    anyhow::ensure!(
        dst_width > 0 && dst_height > 0,
        "empty destination plane ({dst_width}x{dst_height})"
    );
    anyhow::ensure!(
        src_stride >= src_width,
        "stride {src_stride} is smaller than the plane width {src_width}"
    );
    anyhow::ensure!(
        src.len() >= src_stride * (src_height - 1) + src_width,
        "source plane buffer is too small for {src_width}x{src_height} at stride {src_stride}"
    );

    crate::yuv::resize_uninit(out, dst_width * dst_height);

    if src_width == dst_width && src_height == dst_height {
        for row in 0..dst_height {
            let start = row * src_stride;
            out[row * dst_width..(row + 1) * dst_width]
                .copy_from_slice(&src[start..start + dst_width]);
        }
        return Ok(());
    }

    columns.clear();
    columns.extend((0..dst_width).map(|x| span(x, dst_width, src_width)));

    for dy in 0..dst_height {
        let (y0, y1) = span(dy, dst_height, src_height);
        let row_count = (y1 - y0) as u32;
        let out_row = &mut out[dy * dst_width..(dy + 1) * dst_width];

        for (dx, &(x0, x1)) in columns.iter().enumerate() {
            let mut sum = 0u32;
            for y in y0..y1 {
                let start = y * src_stride + x0;
                for &sample in &src[start..start + (x1 - x0)] {
                    sum += u32::from(sample);
                }
            }
            out_row[dx] = (sum / (row_count * (x1 - x0) as u32)) as u8;
        }
    }

    Ok(())
}

/// Source range `[start, end)` covered by destination index `index`.
///
/// Rounding up the end keeps every source sample covered when upscaling.
fn span(index: usize, dst_len: usize, src_len: usize) -> (usize, usize) {
    let start = index * src_len / dst_len;
    let end = ((index + 1) * src_len).div_ceil(dst_len).min(src_len);
    (start, end.max(start + 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn halves_the_resolution_without_losing_values() {
        // 4x2 plane, left half 0, right half 200 -> 2x1 result [0, 200].
        let src = [0u8, 0, 200, 200, 0, 0, 200, 200];
        let out = scale_plane(&src, 4, 4, 2, 2, 1).unwrap();
        assert_eq!(out, vec![0, 200]);
    }

    #[test]
    fn keeps_a_solid_plane_exact() {
        let src = [7u8; 8 * 8];
        let out = scale_plane(&src, 8, 8, 8, 3, 5).unwrap();
        assert_eq!(out.len(), 15);
        assert!(out.iter().all(|&value| value == 7));
    }

    #[test]
    fn skips_stride_padding() {
        // Two rows of width 2 with a 2-byte gap filled with 255.
        let src = [10u8, 10, 255, 255, 10, 10, 255, 255];
        let out = scale_plane(&src, 4, 2, 2, 1, 1).unwrap();
        assert_eq!(out, vec![10]);
    }

    #[test]
    fn identity_copies_the_visible_area() {
        let src = [1u8, 2, 3, 99, 4, 5, 6, 99];
        let out = scale_plane(&src, 4, 3, 2, 3, 2).unwrap();
        assert_eq!(out, vec![1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn into_variant_reuses_buffers() {
        let src = [7u8; 8 * 8];
        let mut out = vec![0u8; 3 * 5];
        let mut columns = Vec::with_capacity(3);
        let out_ptr = out.as_ptr();
        scale_plane_into(&src, 8, 8, 8, 3, 5, &mut out, &mut columns).unwrap();
        assert_eq!(out.as_ptr(), out_ptr);
        assert!(out.iter().all(|&value| value == 7));
        assert_eq!(columns.len(), 3);
    }

    #[test]
    fn rejects_a_short_buffer() {
        let err = scale_plane(&[0u8; 4], 4, 4, 4, 2, 2).unwrap_err();
        assert!(err.to_string().contains("too small"));
    }
}
