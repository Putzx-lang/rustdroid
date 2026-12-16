//! Minimal runtime binding to the FFmpeg DLLs shipped with the scrcpy bundle.
//!
//! Only the decoder path is bound. Libraries are loaded at runtime with
//! `libloading`, so no import library or header is required.

#![allow(unsafe_code)]

use std::ffi::{c_char, c_int, c_void};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use libloading::Library;

use crate::scale;
use crate::yuv::{self, Plane};

const AV_CODEC_ID_H264: c_int = 27;
const AVERROR_EAGAIN: c_int = -11;

const AV_PIX_FMT_YUV420P: c_int = 0;
const AV_PIX_FMT_YUVJ420P: c_int = 12;
const AV_PIX_FMT_NV12: c_int = 23;

/// Leading fields of `AVFrame`, stable across FFmpeg 4â€“8.
#[repr(C)]
struct AvFramePrefix {
    data: [*mut u8; 8],
    linesize: [c_int; 8],
    extended_data: *mut *mut u8,
    width: c_int,
    height: c_int,
    nb_samples: c_int,
    format: c_int,
}

/// Leading fields of `AVPacket`.
#[repr(C)]
struct AvPacketPrefix {
    buf: *mut c_void,
    pts: i64,
    dts: i64,
    data: *mut u8,
    size: c_int,
    stream_index: c_int,
    flags: c_int,
}

type FindDecoder = unsafe extern "C" fn(c_int) -> *const c_void;
type AllocContext = unsafe extern "C" fn(*const c_void) -> *mut c_void;
type Open2 = unsafe extern "C" fn(*mut c_void, *const c_void, *mut *mut c_void) -> c_int;
type SendPacket = unsafe extern "C" fn(*mut c_void, *const c_void) -> c_int;
type ReceiveFrame = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int;
type FreeContext = unsafe extern "C" fn(*mut *mut c_void);
type FrameAlloc = unsafe extern "C" fn() -> *mut c_void;
type FrameFree = unsafe extern "C" fn(*mut *mut c_void);
type FrameUnref = unsafe extern "C" fn(*mut c_void);
type PacketAlloc = unsafe extern "C" fn() -> *mut c_void;
type PacketFree = unsafe extern "C" fn(*mut *mut c_void);
type NewPacket = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type StrError = unsafe extern "C" fn(c_int, *mut c_char, usize) -> c_int;

pub struct DecodedFrame {
    pub width: usize,
    pub height: usize,
    pub format: c_int,
    pub planes: Vec<Vec<u8>>,
    pub linesizes: Vec<usize>,
}

impl DecodedFrame {
    pub fn to_bgra(&self) -> Result<Vec<u8>> {
        let width = self.width;
        let height = self.height;
        match self.format {
            AV_PIX_FMT_YUV420P | AV_PIX_FMT_YUVJ420P => {
                if self.planes.len() < 3 {
                    bail!("luma/chroma planes missing");
                }
                Ok(yuv::yuv420p_to_bgra(
                    width,
                    height,
                    Plane { data: &self.planes[0], stride: self.linesizes[0] },
                    Plane { data: &self.planes[1], stride: self.linesizes[1] },
                    Plane { data: &self.planes[2], stride: self.linesizes[2] },
                ))
            }
            AV_PIX_FMT_NV12 => {
                if self.planes.len() < 2 {
                    bail!("NV12 planes missing");
                }
                Ok(yuv::nv12_to_bgra(
                    width,
                    height,
                    Plane { data: &self.planes[0], stride: self.linesizes[0] },
                    Plane { data: &self.planes[1], stride: self.linesizes[1] },
                ))
            }
            other => bail!("unsupported decoded pixel format {other}"),
        }
    }

    /// Scale to the window size in YUV space, then convert.
    ///
    /// Conversion is the expensive part (~19 ms for 1080x2400), so doing it at
    /// the destination size instead of the source size is what makes 60 fps
    /// possible.
    pub fn to_bgra_scaled(&self, dst_width: usize, dst_height: usize) -> Result<Vec<u8>> {
        if dst_width == self.width && dst_height == self.height {
            return self.to_bgra();
        }

        let chroma_width = self.width.div_ceil(2);
        let chroma_height = self.height.div_ceil(2);
        let dst_chroma_width = dst_width.div_ceil(2);
        let dst_chroma_height = dst_height.div_ceil(2);

        let luma = scale::scale_plane(
            &self.planes[0],
            self.linesizes[0],
            self.width,
            self.height,
            dst_width,
            dst_height,
        )?;

        let (u, v) = match self.format {
            AV_PIX_FMT_YUV420P | AV_PIX_FMT_YUVJ420P => {
                if self.planes.len() < 3 {
                    bail!("luma/chroma planes missing");
                }
                let u = scale::scale_plane(
                    &self.planes[1],
                    self.linesizes[1],
                    chroma_width,
                    chroma_height,
                    dst_chroma_width,
                    dst_chroma_height,
                )?;
                let v = scale::scale_plane(
                    &self.planes[2],
                    self.linesizes[2],
                    chroma_width,
                    chroma_height,
                    dst_chroma_width,
                    dst_chroma_height,
                )?;
                (u, v)
            }
            AV_PIX_FMT_NV12 => {
                if self.planes.len() < 2 {
                    bail!("NV12 planes missing");
                }

                // Interleaved UV: split first so the box filter never averages
                // a U sample with a V sample.
                let mut u_plane = Vec::with_capacity(chroma_width * chroma_height);
                let mut v_plane = Vec::with_capacity(chroma_width * chroma_height);
                for row in 0..chroma_height {
                    let start = row * self.linesizes[1];
                    let end = start + chroma_width * 2;
                    for pair in self.planes[1][start..end].chunks_exact(2) {
                        u_plane.push(pair[0]);
                        v_plane.push(pair[1]);
                    }
                }

                let u = scale::scale_plane(
                    &u_plane,
                    chroma_width,
                    chroma_width,
                    chroma_height,
                    dst_chroma_width,
                    dst_chroma_height,
                )?;
                let v = scale::scale_plane(
                    &v_plane,
                    chroma_width,
                    chroma_width,
                    chroma_height,
                    dst_chroma_width,
                    dst_chroma_height,
                )?;
                (u, v)
            }
            other => bail!("unsupported decoded pixel format {other}"),
        };

        Ok(yuv::yuv420p_to_bgra(
            dst_width,
            dst_height,
            Plane { data: &luma, stride: dst_width },
            Plane { data: &u, stride: dst_chroma_width },
            Plane { data: &v, stride: dst_chroma_width },
        ))
    }
}

struct Functions {
    send_packet: SendPacket,
    receive_frame: ReceiveFrame,
    free_context: FreeContext,
    frame_alloc: FrameAlloc,
    frame_free: FrameFree,
    frame_unref: FrameUnref,
    packet_alloc: PacketAlloc,
    packet_free: PacketFree,
    new_packet: NewPacket,
    strerror: StrError,
}

pub struct Decoder {
    _avcodec: Library,
    _avutil: Library,
    ctx: *mut c_void,
    frame: *mut c_void,
    functions: Functions,
}

impl Decoder {
    pub fn new() -> Result<Self> {
        let dir = locate_ffmpeg_dir()?;

        // avutil must be loaded first: avcodec resolves it as a dependency.
        let avutil = open_library(&dir, "avutil-61")?;
        let avcodec = open_library(&dir, "avcodec-63")?;

        unsafe {
            let find_decoder: FindDecoder = *avcodec
                .get(b"avcodec_find_decoder\0")
                .context("avcodec_find_decoder missing")?;
            let alloc_context: AllocContext = *avcodec
                .get(b"avcodec_alloc_context3\0")
                .context("avcodec_alloc_context3 missing")?;
            let open2: Open2 = *avcodec
                .get(b"avcodec_open2\0")
                .context("avcodec_open2 missing")?;
            let functions = Functions {
                send_packet: *avcodec
                    .get(b"avcodec_send_packet\0")
                    .context("avcodec_send_packet missing")?,
                receive_frame: *avcodec
                    .get(b"avcodec_receive_frame\0")
                    .context("avcodec_receive_frame missing")?,
                free_context: *avcodec
                    .get(b"avcodec_free_context\0")
                    .context("avcodec_free_context missing")?,
                frame_alloc: *avutil
                    .get(b"av_frame_alloc\0")
                    .context("av_frame_alloc missing")?,
                frame_free: *avutil
                    .get(b"av_frame_free\0")
                    .context("av_frame_free missing")?,
                frame_unref: *avutil
                    .get(b"av_frame_unref\0")
                    .context("av_frame_unref missing")?,
                packet_alloc: *avcodec
                    .get(b"av_packet_alloc\0")
                    .context("av_packet_alloc missing")?,
                packet_free: *avcodec
                    .get(b"av_packet_free\0")
                    .context("av_packet_free missing")?,
                new_packet: *avcodec
                    .get(b"av_new_packet\0")
                    .context("av_new_packet missing")?,
                strerror: *avutil
                    .get(b"av_strerror\0")
                    .context("av_strerror missing")?,
            };

            let codec = find_decoder(AV_CODEC_ID_H264);
            if codec.is_null() {
                bail!("FFmpeg build has no H.264 decoder");
            }

            let ctx = alloc_context(codec);
            if ctx.is_null() {
                bail!("avcodec_alloc_context3 failed");
            }

            let mut decoder = Self {
                _avcodec: avcodec,
                _avutil: avutil,
                ctx,
                frame: std::ptr::null_mut(),
                functions,
            };

            let status = open2(decoder.ctx, codec, std::ptr::null_mut());
            if status < 0 {
                bail!("avcodec_open2 failed: {}", decoder.error_text(status));
            }

            decoder.frame = (decoder.functions.frame_alloc)();
            if decoder.frame.is_null() {
                bail!("av_frame_alloc failed");
            }

            Ok(decoder)
        }
    }

    fn error_text(&self, code: c_int) -> String {
        let mut buffer = [0 as c_char; 256];
        unsafe {
            (self.functions.strerror)(code, buffer.as_mut_ptr(), buffer.len());
            let bytes: Vec<u8> = buffer
                .iter()
                .map(|&c| c as u8)
                .take_while(|&b| b != 0)
                .collect();
            String::from_utf8_lossy(&bytes).into_owned()
        }
    }

    pub fn decode(&mut self, data: &[u8]) -> Result<Vec<DecodedFrame>> {
        if data.is_empty() {
            return Ok(Vec::new());
        }

        unsafe {
            let mut packet = (self.functions.packet_alloc)();
            if packet.is_null() {
                bail!("av_packet_alloc failed");
            }

            let status = (self.functions.new_packet)(packet, data.len() as c_int);
            if status < 0 {
                let message = self.error_text(status);
                (self.functions.packet_free)(&mut packet);
                bail!("av_new_packet failed: {message}");
            }

            let prefix = packet as *mut AvPacketPrefix;
            std::ptr::copy_nonoverlapping(data.as_ptr(), (*prefix).data, data.len());

            let status = (self.functions.send_packet)(self.ctx, packet);
            (self.functions.packet_free)(&mut packet);
            if status < 0 && status != AVERROR_EAGAIN {
                bail!("avcodec_send_packet failed: {}", self.error_text(status));
            }
        }

        let mut frames = Vec::new();
        loop {
            let status = unsafe { (self.functions.receive_frame)(self.ctx, self.frame) };
            if status < 0 {
                break;
            }
            frames.push(unsafe { self.copy_frame() }?);
        }
        Ok(frames)
    }

    unsafe fn copy_frame(&self) -> Result<DecodedFrame> {
        let prefix = self.frame as *const AvFramePrefix;
        let width = unsafe { (*prefix).width };
        let height = unsafe { (*prefix).height };
        if width <= 0 || height <= 0 {
            bail!("decoder produced an empty frame ({width}x{height})");
        }

        let format = unsafe { (*prefix).format };
        let plane_count = match format {
            AV_PIX_FMT_YUV420P | AV_PIX_FMT_YUVJ420P => 3,
            AV_PIX_FMT_NV12 => 2,
            other => bail!("unsupported decoded pixel format {other}"),
        };

        let mut planes = Vec::with_capacity(plane_count);
        let mut linesizes = Vec::with_capacity(plane_count);
        for index in 0..plane_count {
            let stride = unsafe { (*prefix).linesize[index] };
            if stride <= 0 {
                bail!("unexpected linesize {stride} on plane {index}");
            }
            let rows = if index == 0 {
                height as usize
            } else {
                (height as usize).div_ceil(2)
            };
            let data = unsafe { (*prefix).data[index] };
            if data.is_null() {
                bail!("plane {index} is null");
            }
            let len = stride as usize * rows;
            planes.push(unsafe { std::slice::from_raw_parts(data, len) }.to_vec());
            linesizes.push(stride as usize);
        }

        unsafe { (self.functions.frame_unref)(self.frame) };

        Ok(DecodedFrame {
            width: width as usize,
            height: height as usize,
            format,
            planes,
            linesizes,
        })
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        unsafe {
            if !self.frame.is_null() {
                (self.functions.frame_free)(&mut self.frame);
            }
            if !self.ctx.is_null() {
                (self.functions.free_context)(&mut self.ctx);
            }
        }
    }
}

fn open_library(dir: &Path, stem: &str) -> Result<Library> {
    use libloading::os::windows::{
        LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, Library as OsLibrary,
    };

    let path = dir.join(format!("{stem}.dll"));
    let path = std::fs::canonicalize(&path)
        .with_context(|| format!("could not resolve {}", path.display()))?;

    // FFmpeg DLLs depend on each other by bare name. The default search path
    // does not include the DLL's own directory, so ask the loader to look
    // there first.
    unsafe {
        let library = OsLibrary::load_with_flags(
            &path,
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
        )
        .with_context(|| format!("could not load {}", path.display()))?;
        Ok(Library::from(library))
    }
}

fn locate_ffmpeg_dir() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("RUSTDROID_FFMPEG_DIR") {
        let dir = PathBuf::from(dir);
        if dir.is_dir() {
            return Ok(dir);
        }
        bail!("RUSTDROID_FFMPEG_DIR is not a directory: {}", dir.display());
    }

    let mut candidates = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("third_party").join("ffmpeg").join("bin"));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("third_party").join("ffmpeg").join("bin"));
            candidates.push(dir.to_path_buf());
        }
    }

    candidates
        .into_iter()
        .find(|dir| dir.join("avcodec-63.dll").is_file())
        .context("FFmpeg DLLs not found (expected third_party/ffmpeg/bin)")
}

#[cfg(test)]


#[cfg(test)]
mod tests {
    use super::*;

    fn dlls_available() -> bool {
        locate_ffmpeg_dir().is_ok()
    }

    /// Loads the bundled DLLs and opens the H.264 decoder. Skipped when the
    /// DLLs are not present (for example on a fresh checkout).
    #[test]
    fn loads_bundled_decoder() {
        if !dlls_available() {
            eprintln!("skipping: FFmpeg DLLs not found");
            return;
        }

        let decoder = Decoder::new().expect("decoder should open");
        assert!(!decoder.ctx.is_null());
        assert!(!decoder.frame.is_null());
    }

    /// Feeds a truncated NAL unit: the decoder must report an error or produce
    /// no frame, but it must not crash.
    #[test]
    fn rejects_garbage_without_crashing() {
        if !dlls_available() {
            eprintln!("skipping: FFmpeg DLLs not found");
            return;
        }

        let mut decoder = Decoder::new().expect("decoder should open");
        let _ = decoder.decode(&[0xff, 0xff, 0xff, 0xff]);
    }

    /// A merged config + key frame (as produced by `PacketMerger`) must decode
    /// into a full-resolution picture.
    #[test]
    fn decodes_real_key_frame() {
        if !dlls_available() {
            eprintln!("skipping: FFmpeg DLLs not found");
            return;
        }

        let mut decoder = Decoder::new().expect("decoder should open");
        let config = include_bytes!("../tests/fixtures/h264-config.bin");
        let key = include_bytes!("../tests/fixtures/h264-key.bin");

        // The captured key frame references SPS/PPS 0, which only exist in the
        // config packet: this is exactly why the merger exists.
        let mut payload = config.to_vec();
        payload.extend_from_slice(key);

        let frames = decoder.decode(&payload).expect("merged packet rejected");
        let frame = frames.first().expect("key frame produced no picture");
        assert_eq!((frame.width, frame.height), (1080, 2400));
        assert!(frame.format == AV_PIX_FMT_YUV420P || frame.format == AV_PIX_FMT_YUVJ420P);

        let bgra = frame.to_bgra().expect("conversion failed");
        assert_eq!(bgra.len(), 1080 * 2400 * 4);
        assert!(bgra.chunks_exact(4).any(|pixel| pixel[3] == 255));
    }

    /// A key frame without its parameter sets must be rejected, not crash.
    #[test]
    fn rejects_key_frame_without_parameter_sets() {
        if !dlls_available() {
            eprintln!("skipping: FFmpeg DLLs not found");
            return;
        }

        let mut decoder = Decoder::new().expect("decoder should open");
        let key = include_bytes!("../tests/fixtures/h264-key.bin");
        assert!(decoder.decode(key).is_err());
    }
}

#[cfg(test)]
mod benches {
    use super::*;
    use std::time::Instant;

    /// Not a correctness test: prints per-stage cost for a 1080x2400 frame.
    /// Run with `cargo test --release frame_pipeline -- --ignored --nocapture`.
    #[test]
    #[ignore = "timing measurement"]
    fn frame_pipeline() {
        if locate_ffmpeg_dir().is_err() {
            eprintln!("skipping: FFmpeg DLLs not found");
            return;
        }

        let mut decoder = Decoder::new().expect("decoder should open");
        let mut payload = include_bytes!("../tests/fixtures/h264-config.bin").to_vec();
        payload.extend_from_slice(include_bytes!("../tests/fixtures/h264-key.bin"));

        let frames = decoder.decode(&payload).expect("decode failed");
        let frame = frames.first().expect("no frame");

        let iterations = 30;

        let start = Instant::now();
        let mut bgra = Vec::new();
        for _ in 0..iterations {
            bgra = frame.to_bgra_scaled(272, 601).expect("scaled conversion failed");
        }
        let scaled = start.elapsed() / iterations;

        let start = Instant::now();
        for _ in 0..iterations {
            let _ = crate::scale::scale_plane(
                &bgra,
                272 * 4,
                272,
                601,
                272,
                601,
            )
            .expect("scale failed");
        }
        let noop_scale = start.elapsed() / iterations;

        let start = Instant::now();
        for _ in 0..iterations {
            let _ = decoder.decode(&payload).expect("decode failed");
        }
        let decode = start.elapsed() / iterations;

        println!("decode        : {:?}", decode);
        println!("convert+scale : {:?}", scaled);
        println!("total         : {:?}", decode + scaled);
        let _ = noop_scale;
    }
}
