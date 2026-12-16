//! Tiny uncompressed BMP writer, used for diagnostics only.
//!
//! Dumping a frame at native resolution is the quickest way to tell a decoding
//! bug from a presentation (scaling) bug: BMP is trivial to emit and every
//! image viewer understands it.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

use anyhow::{Context, Result};

/// Write 32-bit BGRA pixels as a top-down BMP (`biHeight` negative).
pub fn write_bgra(path: &Path, width: u32, height: u32, pixels: &[u8]) -> Result<()> {
    let expected = width as usize * height as usize * 4;
    anyhow::ensure!(
        pixels.len() == expected,
        "expected {expected} bytes for {width}x{height}, got {}",
        pixels.len()
    );

    let image_size = expected as u32;
    let file_size = 14 + 40 + image_size;

    let file = File::create(path)
        .with_context(|| format!("could not create {}", path.display()))?;
    let mut out = BufWriter::new(file);

    // BITMAPFILEHEADER
    out.write_all(b"BM")?;
    out.write_all(&file_size.to_le_bytes())?;
    out.write_all(&0u16.to_le_bytes())?;
    out.write_all(&0u16.to_le_bytes())?;
    out.write_all(&54u32.to_le_bytes())?;

    // BITMAPINFOHEADER
    out.write_all(&40u32.to_le_bytes())?;
    out.write_all(&(width as i32).to_le_bytes())?;
    out.write_all(&(-(height as i32)).to_le_bytes())?;
    out.write_all(&1u16.to_le_bytes())?;
    out.write_all(&32u16.to_le_bytes())?;
    out.write_all(&0u32.to_le_bytes())?; // BI_RGB
    out.write_all(&image_size.to_le_bytes())?;
    out.write_all(&[0u8; 16])?; // resolution + palette fields
    out.write_all(pixels)?;
    out.flush()?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_size_mismatch() {
        let path = std::env::temp_dir().join("rustdroid-bmp-test.bmp");
        let err = write_bgra(&path, 2, 2, &[0, 0, 0, 255]).unwrap_err();
        assert!(err.to_string().contains("expected 16 bytes"));
    }

    #[test]
    fn writes_a_header_and_pixels() {
        let path = std::env::temp_dir().join("rustdroid-bmp-ok.bmp");
        let pixels = vec![10u8, 20, 30, 255].repeat(4);
        write_bgra(&path, 2, 2, &pixels).unwrap();

        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(&bytes[..2], b"BM");
        assert_eq!(bytes.len(), 54 + 16);
        assert_eq!(bytes[54..58], pixels[..4]);
        let _ = std::fs::remove_file(&path);
    }
}
