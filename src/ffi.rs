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
const AV_CODEC_ID_OPUS: c_int = 86076;
const AVERROR_EAGAIN: c_int = -11;

const AV_PIX_FMT_YUV420P: c_int = 0;
const AV_PIX_FMT_YUVJ420P: c_int = 12;
const AV_PIX_FMT_NV12: c_int = 23;

// AVSampleFormat values (libavutil/samplefmt.h).
const AV_SAMPLE_FMT_U8: c_int = 0;
const AV_SAMPLE_FMT_S16: c_int = 1;
const AV_SAMPLE_FMT_S32: c_int = 2;
const AV_SAMPLE_FMT_FLT: c_int = 3;
const AV_SAMPLE_FMT_DBL: c_int = 4;
const AV_SAMPLE_FMT_U8P: c_int = 5;
const AV_SAMPLE_FMT_S16P: c_int = 6;
const AV_SAMPLE_FMT_S32P: c_int = 7;
const AV_SAMPLE_FMT_FLTP: c_int = 8;
const AV_SAMPLE_FMT_DBLP: c_int = 9;

/// Largest frame we accept from the audio decoder. A 120 ms Opus frame at
/// 48 kHz is 5760 samples per channel; anything far beyond that means the
/// frame header cannot be trusted, and copying it would read out of bounds.
const MAX_AUDIO_FRAME_SAMPLES: c_int = 16_384;

#[derive(Debug, PartialEq, Eq)]
struct AudioFrameLayout {
    channels: usize,
    planar: bool,
}

/// Validate a decoded audio frame header before any sample is read.
/// Pure logic so it can be unit-tested without the FFmpeg DLLs.
fn audio_frame_layout(
    format: c_int,
    nb_samples: c_int,
    linesize: [c_int; 2],
    has_data: [bool; 2],
) -> Result<AudioFrameLayout> {
    let (planar, bytes_per_sample) = match format {
        AV_SAMPLE_FMT_U8 => (false, 1usize),
        AV_SAMPLE_FMT_S16 => (false, 2),
        AV_SAMPLE_FMT_S32 | AV_SAMPLE_FMT_FLT => (false, 4),
        AV_SAMPLE_FMT_DBL => (false, 8),
        AV_SAMPLE_FMT_U8P => (true, 1),
        AV_SAMPLE_FMT_S16P => (true, 2),
        AV_SAMPLE_FMT_S32P | AV_SAMPLE_FMT_FLTP => (true, 4),
        AV_SAMPLE_FMT_DBLP => (true, 8),
        other => bail!("unsupported decoded audio sample format {other}"),
    };
    if nb_samples <= 0 || nb_samples > MAX_AUDIO_FRAME_SAMPLES {
        bail!("implausible audio frame size {nb_samples} samples");
    }
    if !has_data[0] {
        bail!("audio decoder produced a null data plane");
    }
    let nb = nb_samples as usize;
    if planar {
        let channels = if has_data[1] { 2 } else { 1 };
        for plane in 0..channels {
            let required = nb * bytes_per_sample;
            if linesize[plane] > 0 && (linesize[plane] as usize) < required {
                bail!(
                    "audio plane {plane} linesize {} smaller than {required} bytes",
                    linesize[plane]
                );
            }
        }
        Ok(AudioFrameLayout { channels, planar })
    } else {
        // Packed: scrcpy audio is stereo, but trust linesize over the
        // assumption when it only fits one channel.
        let stereo_bytes = nb * 2 * bytes_per_sample;
        let mono_bytes = nb * bytes_per_sample;
        let channels = if linesize[0] > 0 && (linesize[0] as usize) < stereo_bytes {
            if (linesize[0] as usize) < mono_bytes {
                bail!(
                    "audio linesize {} smaller than one channel ({mono_bytes} bytes)",
                    linesize[0]
                );
            }
            1
        } else {
            2
        };
        Ok(AudioFrameLayout { channels, planar })
    }
}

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
/// `av_opt_set` from libavutil: set an AVCodecContext option by name, so
/// low-delay flags can be applied without knowing the struct layout.
type OptSet = unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char, c_int) -> c_int;
type ParametersAlloc = unsafe extern "C" fn() -> *mut c_void;
type ParametersFree = unsafe extern "C" fn(*mut *mut c_void);
type ParametersTransfer = unsafe extern "C" fn(*mut c_void, *const c_void) -> c_int;
type Mallocz = unsafe extern "C" fn(usize) -> *mut c_void;
type AvFree = unsafe extern "C" fn(*mut c_void);

/// Leading fields of `AVCodecParameters` (libavcodec/codec_par.h), stable
/// since the API was introduced: media type, codec id, codec tag, then
/// extradata. Only these fields are touched, and only on a struct allocated
/// by `avcodec_parameters_alloc`.
#[repr(C)]
struct AvCodecParametersPrefix {
    codec_type: c_int,
    codec_id: c_int,
    codec_tag: u32,
    extradata: *mut u8,
    extradata_size: c_int,
}

#[derive(Default)]
pub struct DecodedFrame {
    pub width: usize,
    pub height: usize,
    pub format: c_int,
    pub planes: Vec<Vec<u8>>,
    pub linesizes: Vec<usize>,
}

/// Reusable scratch buffers for scale + convert, owned by the converter
/// thread so the steady-state frame path allocates nothing.
#[derive(Default)]
pub struct ConvertScratch {
    luma: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
    split_u: Vec<u8>,
    split_v: Vec<u8>,
    columns: Vec<(usize, usize)>,
}

impl DecodedFrame {
    pub fn to_bgra(&self) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        self.to_bgra_into(&mut out)?;
        Ok(out)
    }

    /// Convert into a caller-owned buffer (see `yuv::resize_uninit`).
    pub fn to_bgra_into(&self, out: &mut Vec<u8>) -> Result<()> {
        let width = self.width;
        let height = self.height;
        match self.format {
            AV_PIX_FMT_YUV420P | AV_PIX_FMT_YUVJ420P => {
                if self.planes.len() < 3 {
                    bail!("luma/chroma planes missing");
                }
                yuv::yuv420p_to_bgra_into(
                    width,
                    height,
                    Plane {
                        data: &self.planes[0],
                        stride: self.linesizes[0],
                    },
                    Plane {
                        data: &self.planes[1],
                        stride: self.linesizes[1],
                    },
                    Plane {
                        data: &self.planes[2],
                        stride: self.linesizes[2],
                    },
                    out,
                );
                Ok(())
            }
            AV_PIX_FMT_NV12 => {
                if self.planes.len() < 2 {
                    bail!("NV12 planes missing");
                }
                yuv::nv12_to_bgra_into(
                    width,
                    height,
                    Plane {
                        data: &self.planes[0],
                        stride: self.linesizes[0],
                    },
                    Plane {
                        data: &self.planes[1],
                        stride: self.linesizes[1],
                    },
                    out,
                );
                Ok(())
            }
            other => bail!("unsupported decoded pixel format {other}"),
        }
    }

    /// Scale to the window size in YUV space, then convert.
    ///
    /// Conversion is the expensive part (~19 ms for 1080x2400), so doing it at
    /// the destination size instead of the source size is what makes 60 fps
    /// possible.
    #[allow(dead_code)] // used by tests/benches
    pub fn to_bgra_scaled(&self, dst_width: usize, dst_height: usize) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        let mut scratch = ConvertScratch::default();
        self.to_bgra_scaled_into(dst_width, dst_height, &mut scratch, &mut out)?;
        Ok(out)
    }

    /// [`to_bgra_scaled`](Self::to_bgra_scaled) reusing `scratch` and `out`.
    pub fn to_bgra_scaled_into(
        &self,
        dst_width: usize,
        dst_height: usize,
        scratch: &mut ConvertScratch,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        if dst_width == self.width && dst_height == self.height {
            return self.to_bgra_into(out);
        }
        if self.planes.is_empty() {
            bail!("luma plane missing");
        }

        let chroma_width = self.width.div_ceil(2);
        let chroma_height = self.height.div_ceil(2);
        let dst_chroma_width = dst_width.div_ceil(2);
        let dst_chroma_height = dst_height.div_ceil(2);

        // Split the scratch borrow: scale_plane_into needs the output plane
        // and the column table at the same time.
        let ConvertScratch {
            luma,
            u,
            v,
            split_u,
            split_v,
            columns,
        } = scratch;

        scale::scale_plane_into(
            &self.planes[0],
            self.linesizes[0],
            self.width,
            self.height,
            dst_width,
            dst_height,
            luma,
            columns,
        )?;

        match self.format {
            AV_PIX_FMT_YUV420P | AV_PIX_FMT_YUVJ420P => {
                if self.planes.len() < 3 {
                    bail!("luma/chroma planes missing");
                }
                scale::scale_plane_into(
                    &self.planes[1],
                    self.linesizes[1],
                    chroma_width,
                    chroma_height,
                    dst_chroma_width,
                    dst_chroma_height,
                    u,
                    columns,
                )?;
                scale::scale_plane_into(
                    &self.planes[2],
                    self.linesizes[2],
                    chroma_width,
                    chroma_height,
                    dst_chroma_width,
                    dst_chroma_height,
                    v,
                    columns,
                )?;
            }
            AV_PIX_FMT_NV12 => {
                if self.planes.len() < 2 {
                    bail!("NV12 planes missing");
                }

                // Interleaved UV: split first so the box filter never averages
                // a U sample with a V sample.
                yuv::resize_uninit(split_u, chroma_width * chroma_height);
                yuv::resize_uninit(split_v, chroma_width * chroma_height);
                for row in 0..chroma_height {
                    let start = row * self.linesizes[1];
                    let end = start + chroma_width * 2;
                    let dst = row * chroma_width;
                    for (index, pair) in self.planes[1][start..end].chunks_exact(2).enumerate() {
                        split_u[dst + index] = pair[0];
                        split_v[dst + index] = pair[1];
                    }
                }

                scale::scale_plane_into(
                    split_u,
                    chroma_width,
                    chroma_width,
                    chroma_height,
                    dst_chroma_width,
                    dst_chroma_height,
                    u,
                    columns,
                )?;
                scale::scale_plane_into(
                    split_v,
                    chroma_width,
                    chroma_width,
                    chroma_height,
                    dst_chroma_width,
                    dst_chroma_height,
                    v,
                    columns,
                )?;
            }
            other => bail!("unsupported decoded pixel format {other}"),
        }

        yuv::yuv420p_to_bgra_into(
            dst_width,
            dst_height,
            Plane {
                data: luma,
                stride: dst_width,
            },
            Plane {
                data: u,
                stride: dst_chroma_width,
            },
            Plane {
                data: v,
                stride: dst_chroma_width,
            },
            out,
        );
        Ok(())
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
    opt_set: Option<OptSet>,
    parameters_alloc: Option<ParametersAlloc>,
    parameters_free: Option<ParametersFree>,
    parameters_from_context: Option<ParametersTransfer>,
    parameters_to_context: Option<ParametersTransfer>,
    mallocz: Option<Mallocz>,
    av_free: Option<AvFree>,
}

pub struct Decoder {
    _avcodec: Library,
    _avutil: Library,
    ctx: *mut c_void,
    frame: *mut c_void,
    functions: Functions,
    /// Running audio timestamp in samples, stamped on Opus packets.
    next_audio_pts: i64,
}

// SAFETY: a Decoder is only ever used from the single decode thread that
// owns it; it is never shared (`Sync` is deliberately not implemented), so
// moving it to that thread cannot race FFmpeg state.
unsafe impl Send for Decoder {}

impl Decoder {
    pub fn new() -> Result<Self> {
        Self::new_codec(AV_CODEC_ID_H264, None, true)
    }

    /// Opus decoder for the audio stream. `extradata` is the codec config
    /// packet (OpusHead) the server sends first, when present.
    pub fn new_opus(extradata: Option<&[u8]>) -> Result<Self> {
        Self::new_codec(AV_CODEC_ID_OPUS, extradata, false)
    }

    fn new_codec(codec_id: c_int, extradata: Option<&[u8]>, low_delay: bool) -> Result<Self> {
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
                // Optional: older/other FFmpeg builds still decode without it.
                opt_set: avutil.get(b"av_opt_set\0").ok().map(|symbol| *symbol),
                parameters_alloc: avcodec
                    .get(b"avcodec_parameters_alloc\0")
                    .ok()
                    .map(|symbol| *symbol),
                parameters_free: avcodec
                    .get(b"avcodec_parameters_free\0")
                    .ok()
                    .map(|symbol| *symbol),
                parameters_from_context: avcodec
                    .get(b"avcodec_parameters_from_context\0")
                    .ok()
                    .map(|symbol| *symbol),
                parameters_to_context: avcodec
                    .get(b"avcodec_parameters_to_context\0")
                    .ok()
                    .map(|symbol| *symbol),
                mallocz: avutil.get(b"av_mallocz\0").ok().map(|symbol| *symbol),
                av_free: avutil.get(b"av_free\0").ok().map(|symbol| *symbol),
            };

            let codec = find_decoder(codec_id);
            if codec.is_null() {
                bail!("FFmpeg build has no decoder for codec id {codec_id}");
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
                next_audio_pts: 0,
            };

            if low_delay {
                decoder.apply_low_delay_options();
            }
            if codec_id == AV_CODEC_ID_OPUS {
                decoder.apply_opus_options();
            }
            if let Some(extradata) = extradata {
                decoder.set_extradata(extradata);
            }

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

    /// Opus channel layout, set by option name on the codec context
    /// (which does carry an AVClass, unlike AVFrame).
    ///
    /// There is deliberately no `sample_rate` option here: on this
    /// FFmpeg build it is not an AVOption of the Opus decoder context
    /// ("Option not found" on a real device), and Opus always decodes
    /// at 48 kHz anyway. The rate comes from the OpusHead extradata.
    fn apply_opus_options(&self) {
        let Some(opt_set) = self.functions.opt_set else {
            return;
        };
        let options: [(&std::ffi::CStr, &std::ffi::CStr); 1] = [(c"ch_layout", c"stereo")];
        for (name, value) in options {
            let status = unsafe { opt_set(self.ctx, name.as_ptr(), value.as_ptr(), 0) };
            if status < 0 {
                eprintln!(
                    "audio: could not set {}={} ({})",
                    name.to_string_lossy(),
                    value.to_string_lossy(),
                    self.error_text(status)
                );
            }
        }
    }

    /// Set codec extradata (OpusHead) through AVCodecParameters.
    ///
    /// `extradata` is not an AVOption on AVCodecContext, so the previous
    /// `av_opt_set_bin(ctx, "extradata", ...)` always failed with
    /// "Option not found". The supported route is: allocate parameters,
    /// fill them from the context (so nothing else is clobbered), attach an
    /// av_mallocz'd copy with AV_INPUT_BUFFER_PADDING_SIZE zeroed padding,
    /// then transfer back into the context before avcodec_open2.
    /// Non-fatal: on any failure the decoder still opens with the stereo /
    /// 48 kHz options above, exactly like upstream scrcpy.
    fn set_extradata(&self, extradata: &[u8]) {
        const AV_INPUT_BUFFER_PADDING_SIZE: usize = 64;
        let (Some(alloc), Some(free), Some(from_context), Some(to_context), Some(mallocz)) = (
            self.functions.parameters_alloc,
            self.functions.parameters_free,
            self.functions.parameters_from_context,
            self.functions.parameters_to_context,
            self.functions.mallocz,
        ) else {
            eprintln!("audio: codec parameters API unavailable, extradata not set");
            return;
        };
        if extradata.is_empty() || extradata.len() > 64 * 1024 {
            eprintln!(
                "audio: ignoring implausible extradata ({} bytes)",
                extradata.len()
            );
            return;
        }
        unsafe {
            let mut par = alloc();
            if par.is_null() {
                eprintln!("audio: avcodec_parameters_alloc failed, extradata not set");
                return;
            }
            let status = from_context(par, self.ctx);
            if status < 0 {
                eprintln!(
                    "audio: avcodec_parameters_from_context failed ({})",
                    self.error_text(status)
                );
                free(&mut par);
                return;
            }
            let buffer = mallocz(extradata.len() + AV_INPUT_BUFFER_PADDING_SIZE) as *mut u8;
            if buffer.is_null() {
                eprintln!("audio: av_mallocz failed, extradata not set");
                free(&mut par);
                return;
            }
            std::ptr::copy_nonoverlapping(extradata.as_ptr(), buffer, extradata.len());
            let prefix = par as *mut AvCodecParametersPrefix;
            // from_context may have allocated its own extradata; replacing
            // the pointer without freeing would leak it. It is null for a
            // fresh context, but do not rely on that silently.
            if !(*prefix).extradata.is_null() {
                eprintln!("audio: context already has extradata, keeping it");
                if let Some(av_free) = self.functions.av_free {
                    av_free(buffer as *mut c_void);
                }
                free(&mut par);
                return;
            }
            (*prefix).extradata = buffer;
            (*prefix).extradata_size = extradata.len() as c_int;
            let status = to_context(self.ctx, par);
            if status < 0 {
                eprintln!(
                    "audio: could not set extradata ({})",
                    self.error_text(status)
                );
            } else {
                println!("audio: Opus extradata set ({} bytes)", extradata.len());
            }
            free(&mut par);
        }
    }

    /// Decode one Opus packet into interleaved stereo f32 samples at the
    /// stream sample rate (48 kHz for scrcpy). Mono is duplicated to both
    /// channels. Returns (samples, sample_rate).
    pub fn decode_audio(&mut self, data: &[u8]) -> Result<Vec<(Vec<f32>, u32)>> {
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
            if (*prefix).data.is_null() {
                (self.functions.packet_free)(&mut packet);
                bail!("av_new_packet returned a null data buffer");
            }
            std::ptr::copy_nonoverlapping(data.as_ptr(), (*prefix).data, data.len());
            // Stamp a monotonic timestamp in samples. Without pts/dts
            // the Opus decoder cannot account for the OpusHead pre-skip
            // and logs "Could not update timestamps for skipped
            // samples" for every stream start.
            (*prefix).pts = self.next_audio_pts;
            (*prefix).dts = self.next_audio_pts;
            let mut status = (self.functions.send_packet)(self.ctx, packet);
            if status == AVERROR_EAGAIN {
                let drained = self.receive_audio_frames();
                status = (self.functions.send_packet)(self.ctx, packet);
                (self.functions.packet_free)(&mut packet);
                let mut chunks = drained?;
                if status < 0 {
                    bail!("avcodec_send_packet failed: {}", self.error_text(status));
                }
                chunks.extend(self.receive_audio_frames()?);
                return Ok(chunks);
            }
            (self.functions.packet_free)(&mut packet);
            if status < 0 {
                bail!("avcodec_send_packet failed: {}", self.error_text(status));
            }
        }
        self.receive_audio_frames()
    }

    fn receive_audio_frames(&mut self) -> Result<Vec<(Vec<f32>, u32)>> {
        let mut chunks = Vec::new();
        loop {
            let status = unsafe { (self.functions.receive_frame)(self.ctx, self.frame) };
            if status < 0 {
                break;
            }
            let chunk = unsafe { self.copy_audio_frame() }?;
            self.next_audio_pts += (chunk.0.len() / 2) as i64;
            chunks.push(chunk);
        }
        Ok(chunks)
    }

    unsafe fn copy_audio_frame(&self) -> Result<(Vec<f32>, u32)> {
        // Always unref, including on validation failure: reusing a frame
        // that still holds references is an FFmpeg API violation.
        let result = unsafe { self.copy_audio_frame_inner() };
        unsafe { (self.functions.frame_unref)(self.frame) };
        result
    }

    unsafe fn copy_audio_frame_inner(&self) -> Result<(Vec<f32>, u32)> {
        let prefix = self.frame as *const AvFramePrefix;
        let nb_samples = unsafe { (*prefix).nb_samples };
        let format = unsafe { (*prefix).format };
        let linesize = [unsafe { (*prefix).linesize[0] }, unsafe {
            (*prefix).linesize[1]
        }];
        let has_data = [
            !unsafe { (*prefix).data[0] }.is_null(),
            !unsafe { (*prefix).data[1] }.is_null(),
        ];
        let layout = audio_frame_layout(format, nb_samples, linesize, has_data)?;
        let nb_samples = nb_samples as usize;
        let (channels, planar) = (layout.channels, layout.planar);

        let read_sample = |channel: usize, index: usize| -> f32 {
            let (plane, offset) = if planar {
                (channel.min(channels - 1), index)
            } else {
                (0, index * channels + channel.min(channels - 1))
            };
            let data = unsafe { (*prefix).data[plane] };
            // audio_frame_layout already rejected null planes; keep the
            // check so this closure can never dereference null on its own.
            if data.is_null() {
                return 0.0;
            }
            unsafe {
                match format {
                    AV_SAMPLE_FMT_U8 | AV_SAMPLE_FMT_U8P => {
                        (f32::from(*data.add(offset)) - 128.0) / 128.0
                    }
                    AV_SAMPLE_FMT_S16 | AV_SAMPLE_FMT_S16P => {
                        f32::from(*(data as *const i16).add(offset)) / 32768.0
                    }
                    AV_SAMPLE_FMT_S32 | AV_SAMPLE_FMT_S32P => {
                        *(data as *const i32).add(offset) as f32 / 2_147_483_648.0
                    }
                    AV_SAMPLE_FMT_FLT | AV_SAMPLE_FMT_FLTP => *(data as *const f32).add(offset),
                    AV_SAMPLE_FMT_DBL | AV_SAMPLE_FMT_DBLP => {
                        *(data as *const f64).add(offset) as f32
                    }
                    _ => 0.0,
                }
            }
        };

        let mut samples = Vec::with_capacity(nb_samples * 2);
        for index in 0..nb_samples {
            samples.push(read_sample(0, index).clamp(-1.0, 1.0));
            samples.push(read_sample(1, index).clamp(-1.0, 1.0));
        }

        // Opus always decodes at 48 kHz and the context was opened with
        // sample_rate=48000. Do NOT read this back with av_opt_get_int on
        // the AVFrame: AVFrame has no AVClass at offset 0 (its first field
        // is the data plane pointer array), so av_opt_* would interpret a
        // sample buffer address as an AVClass and dereference garbage.
        // That was the STATUS_ACCESS_VIOLATION on the first audio frame.
        Ok((samples, 48_000))
    }

    /// Ask FFmpeg for the lowest-latency decode it can do, the same way
    /// upstream scrcpy does (`ctx->flags |= AV_CODEC_FLAG_LOW_DELAY` in
    /// `decoder.c`), plus explicit single-threaded decode: frame threading
    /// adds one frame of delay per thread, and slice threading is the only
    /// parallelism compatible with low delay. Options are set by name via
    /// `av_opt_set` because AVCodecContext is opaque here (no headers), and
    /// failures are non-fatal: decoding still works, just possibly slower.
    ///
    /// Note the option is called `threads`, not `thread_count`.
    fn apply_low_delay_options(&self) {
        let Some(opt_set) = self.functions.opt_set else {
            eprintln!("decode: av_opt_set unavailable, low-delay options not applied");
            return;
        };
        let options: [(&std::ffi::CStr, &std::ffi::CStr); 3] = [
            (c"flags", c"+low_delay"),
            (c"threads", c"1"),
            (c"thread_type", c"+slice-frame"),
        ];
        for (name, value) in options {
            let status = unsafe { opt_set(self.ctx, name.as_ptr(), value.as_ptr(), 0) };
            if status < 0 {
                eprintln!(
                    "decode: could not set {}={} ({})",
                    name.to_string_lossy(),
                    value.to_string_lossy(),
                    self.error_text(status)
                );
            }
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

    #[allow(dead_code)] // used by tests/benches
    pub fn decode(&mut self, data: &[u8]) -> Result<Vec<DecodedFrame>> {
        self.decode_recycled(data, &mut Vec::new())
    }

    /// Decode one packet, reusing plane buffers from `recycle` (frames the
    /// pipeline has finished with) instead of allocating fresh planes.
    pub fn decode_recycled(
        &mut self,
        data: &[u8],
        recycle: &mut Vec<DecodedFrame>,
    ) -> Result<Vec<DecodedFrame>> {
        if data.is_empty() {
            return Ok(Vec::new());
        }

        let mut frames = Vec::new();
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

            let mut status = (self.functions.send_packet)(self.ctx, packet);
            if status == AVERROR_EAGAIN {
                // The decoder wants output drained before it accepts more
                // input. The packet is untouched on EAGAIN, so drain and
                // resend it. The old code dropped it here, which corrupts
                // the P-frame chain until the next key frame.
                self.receive_frames(recycle, &mut frames)?;
                status = (self.functions.send_packet)(self.ctx, packet);
            }
            (self.functions.packet_free)(&mut packet);
            if status < 0 {
                bail!("avcodec_send_packet failed: {}", self.error_text(status));
            }
        }

        self.receive_frames(recycle, &mut frames)?;
        Ok(frames)
    }

    fn receive_frames(
        &mut self,
        recycle: &mut Vec<DecodedFrame>,
        frames: &mut Vec<DecodedFrame>,
    ) -> Result<()> {
        loop {
            let status = unsafe { (self.functions.receive_frame)(self.ctx, self.frame) };
            if status < 0 {
                // EAGAIN (needs more input) or EOF: nothing more to drain.
                break;
            }
            frames.push(unsafe { self.copy_frame(recycle) }?);
        }
        Ok(())
    }

    unsafe fn copy_frame(&self, recycle: &mut Vec<DecodedFrame>) -> Result<DecodedFrame> {
        let prefix = self.frame as *const AvFramePrefix;
        let width = unsafe { (*prefix).width };
        let height = unsafe { (*prefix).height };
        if width <= 0 || height <= 0 {
            bail!("decoder produced an empty frame ({width}x{height})");
        }
        let (width, height) = (width as usize, height as usize);

        let format = unsafe { (*prefix).format };
        let plane_count = match format {
            AV_PIX_FMT_YUV420P | AV_PIX_FMT_YUVJ420P => 3,
            AV_PIX_FMT_NV12 => 2,
            other => bail!("unsupported decoded pixel format {other}"),
        };

        let mut frame = recycle.pop().unwrap_or_default();
        frame.width = width;
        frame.height = height;
        frame.format = format;
        frame.planes.resize_with(plane_count, Vec::new);
        frame.linesizes.clear();

        for index in 0..plane_count {
            let stride = unsafe { (*prefix).linesize[index] };
            if stride <= 0 {
                bail!("unexpected linesize {stride} on plane {index}");
            }
            let stride = stride as usize;
            // Visible size of this plane. Only these bytes are copied: the
            // old code copied stride*rows including FFmpeg's alignment
            // padding, then carried that padding through scale/convert.
            let (plane_width, rows) = if index == 0 {
                (width, height)
            } else if format == AV_PIX_FMT_NV12 {
                (width.div_ceil(2) * 2, height.div_ceil(2))
            } else {
                (width.div_ceil(2), height.div_ceil(2))
            };
            if stride < plane_width {
                bail!("linesize {stride} smaller than plane width {plane_width}");
            }
            let data = unsafe { (*prefix).data[index] };
            if data.is_null() {
                bail!("plane {index} is null");
            }

            let plane = &mut frame.planes[index];
            yuv::resize_uninit(plane, plane_width * rows);
            if stride == plane_width {
                plane.copy_from_slice(unsafe {
                    std::slice::from_raw_parts(data, plane_width * rows)
                });
            } else {
                for row in 0..rows {
                    let src =
                        unsafe { std::slice::from_raw_parts(data.add(row * stride), plane_width) };
                    plane[row * plane_width..(row + 1) * plane_width].copy_from_slice(src);
                }
            }
            frame.linesizes.push(plane_width);
        }

        unsafe { (self.functions.frame_unref)(self.frame) };
        Ok(frame)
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

fn ffmpeg_candidates(exe_dir: Option<&Path>, cwd: Option<&Path>) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(dir) = exe_dir {
        candidates.push(dir.join("third_party").join("ffmpeg").join("bin"));
        candidates.push(dir.to_path_buf());
    }
    if let Some(dir) = cwd {
        candidates.push(dir.join("third_party").join("ffmpeg").join("bin"));
        candidates.push(dir.to_path_buf());
    }
    candidates.dedup();
    candidates
}

fn locate_ffmpeg_dir() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("RUSTDROID_FFMPEG_DIR") {
        let dir = PathBuf::from(dir);
        if dir.is_dir() {
            return Ok(dir);
        }
        bail!("RUSTDROID_FFMPEG_DIR is not a directory: {}", dir.display());
    }

    // Exe-relative first so double-clicking rustdroid.exe in Explorer
    // works regardless of the working directory: the release zip ships
    // the DLLs in third_party/ffmpeg/bin next to the exe, and DLLs
    // placed directly beside the exe are accepted too.
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    let cwd = std::env::current_dir().ok();
    ffmpeg_candidates(exe_dir.as_deref(), cwd.as_deref())
        .into_iter()
        .find(|dir| dir.join("avcodec-63.dll").is_file())
        .context(
            "FFmpeg DLLs not found. The release zip bundles them in \
             third_party\\ffmpeg\\bin next to rustdroid.exe; extract the \
             whole zip and keep that folder beside the exe (or set \
             RUSTDROID_FFMPEG_DIR to a folder containing avcodec-63.dll)",
        )
}

#[cfg(test)]
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ffmpeg_candidates_prefer_exe_relative_paths() {
        let exe_dir = Path::new("C:/rustdroid");
        let cwd = Path::new("C:/elsewhere");
        let candidates = ffmpeg_candidates(Some(exe_dir), Some(cwd));
        assert_eq!(
            candidates[0],
            exe_dir.join("third_party").join("ffmpeg").join("bin")
        );
        assert_eq!(candidates[1], exe_dir.to_path_buf());
        assert!(candidates[2].starts_with(cwd));
    }

    #[test]
    fn audio_layout_accepts_planar_stereo_float() {
        let layout = audio_frame_layout(AV_SAMPLE_FMT_FLTP, 960, [3840, 3840], [true, true])
            .expect("valid planar stereo frame");
        assert_eq!(
            layout,
            AudioFrameLayout {
                channels: 2,
                planar: true
            }
        );
    }

    #[test]
    fn audio_layout_rejects_garbage_headers() {
        // Unknown format, empty frame, absurd size, null plane, and a
        // linesize too small for the claimed samples must all be refused
        // before any sample pointer is dereferenced.
        assert!(audio_frame_layout(99, 960, [3840, 3840], [true, true]).is_err());
        assert!(audio_frame_layout(AV_SAMPLE_FMT_FLTP, 0, [0, 0], [true, true]).is_err());
        assert!(
            audio_frame_layout(AV_SAMPLE_FMT_FLTP, 1_000_000, [3840, 3840], [true, true]).is_err()
        );
        assert!(audio_frame_layout(AV_SAMPLE_FMT_FLTP, 960, [3840, 3840], [false, true]).is_err());
        assert!(audio_frame_layout(AV_SAMPLE_FMT_FLTP, 960, [100, 3840], [true, true]).is_err());
        assert!(audio_frame_layout(AV_SAMPLE_FMT_S16, 960, [100, 0], [true, false]).is_err());
    }

    #[test]
    fn audio_layout_infers_mono_from_packed_linesize() {
        let layout = audio_frame_layout(AV_SAMPLE_FMT_S16, 960, [1920, 0], [true, false])
            .expect("valid packed mono frame");
        assert_eq!(
            layout,
            AudioFrameLayout {
                channels: 1,
                planar: false
            }
        );
    }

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
            bgra = frame
                .to_bgra_scaled(272, 601)
                .expect("scaled conversion failed");
        }
        let scaled = start.elapsed() / iterations;

        let start = Instant::now();
        for _ in 0..iterations {
            let _ = crate::scale::scale_plane(&bgra, 272 * 4, 272, 601, 272, 601)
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
