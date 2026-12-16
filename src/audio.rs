//! Audio playback: Opus decode (FFmpeg DLLs) -> bounded ring -> WASAPI.
//!
//! Latency budget (steady state, default settings): one Opus packet is
//! 20 ms of audio that only exists once the packet arrives; decode is
//! well under 1 ms; the ring is trimmed to at most 40 ms queued and is
//! near-empty in steady state because playback drains it every 2 ms; the
//! WASAPI device buffer is kept at a target padding of
//! `--audio-buffer-ms` (default 30 ms) instead of being filled to its
//! full allocation; the shared-mode engine then adds about one device
//! period (typically 10 ms). The old loop filled the entire 60 ms device
//! buffer (mostly silence at startup) and kept it full, which put a
//! constant ~60 ms queue in front of every sample on top of the ring.
//! Any failure here (no device, decoder error) degrades to draining the
//! socket: audio must never take the video down with it.

#![allow(unsafe_code)]

use std::io::Read;
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use windows::Win32::Media::Audio::{
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioClient, IAudioRenderClient, IMMDeviceEnumerator,
    WAVEFORMATEX, eConsole, eRender,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize,
};
use windows::core::GUID;

use crate::audio_buffer::{AudioRing, frames_to_write};
use crate::ffi::Decoder;
use crate::protocol::{self, Header};

const SAMPLE_RATE: u32 = 48_000;
const CHANNELS: u32 = 2;
/// Ring capacity: 80 ms of stereo audio. Capacity is only burst
/// absorption; queued latency is capped much lower by trimming after
/// every push (see RING_TARGET_SAMPLES).
const RING_SAMPLES: usize = (SAMPLE_RATE as usize * 80 / 1000) * CHANNELS as usize;
/// Queued-latency cap in the ring: after a hiccup, samples older than
/// 40 ms are dropped instead of being played late.
const RING_TARGET_SAMPLES: usize = (SAMPLE_RATE as usize * 40 / 1000) * CHANNELS as usize;
const MAX_PACKET_SIZE: u32 = 64 * 1024 * 1024;

#[derive(Default)]
pub struct AudioStats {
    pub packets: u64,
    pub bytes: u64,
    pub decoded_frames: u64,
    pub decode_errors: u64,
    pub dropped_samples: u64,
    pub underrun_samples: u64,
    pub playback: bool,
}

/// Run the audio socket until EOF, error, or `stop`. `opus` is false for
/// codecs we do not decode yet (the socket is drained so the server does
/// not block).
pub fn run_audio(
    mut stream: TcpStream,
    opus: bool,
    stop: &Arc<AtomicBool>,
    buffer_ms: u32,
) -> AudioStats {
    let ring = Arc::new(Mutex::new(AudioRing::new(RING_SAMPLES)));
    let playback_stop = Arc::new(AtomicBool::new(false));
    let playback = if opus {
        let ring = Arc::clone(&ring);
        let playback_stop = Arc::clone(&playback_stop);
        Some(std::thread::spawn(move || {
            playback_loop(&ring, &playback_stop, buffer_ms)
        }))
    } else {
        None
    };

    let mut stats = AudioStats::default();
    let mut decoder: Option<Decoder> = None;
    let mut packet = Vec::new();
    let mut logged_error = false;

    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let header = match protocol::read_header(&mut stream) {
            Ok(Some(header)) => header,
            Ok(None) => break,
            Err(err) => {
                if !stop.load(Ordering::Relaxed) {
                    eprintln!("audio: {err:#}");
                }
                break;
            }
        };
        let Header::Media { config, size, .. } = header else {
            continue;
        };
        if size > MAX_PACKET_SIZE {
            eprintln!("audio: refusing packet of {size} bytes");
            break;
        }
        packet.clear();
        match Read::by_ref(&mut stream)
            .take(u64::from(size))
            .read_to_end(&mut packet)
        {
            Ok(read) if read == size as usize => {}
            Ok(read) => {
                eprintln!("audio: truncated packet ({read} of {size} bytes)");
                break;
            }
            Err(err) => {
                if !stop.load(Ordering::Relaxed) {
                    eprintln!("audio: {err:#}");
                }
                break;
            }
        }
        stats.packets += 1;
        stats.bytes += u64::from(size);

        if !opus {
            continue;
        }
        if config {
            // OpusHead: (re)create the decoder with this extradata.
            match Decoder::new_opus(Some(&packet)) {
                Ok(new_decoder) => decoder = Some(new_decoder),
                Err(err) => {
                    if !logged_error {
                        eprintln!("audio: could not start Opus decoder: {err:#}");
                        logged_error = true;
                    }
                    stats.decode_errors += 1;
                }
            }
            continue;
        }
        if decoder.is_none() {
            match Decoder::new_opus(None) {
                Ok(new_decoder) => decoder = Some(new_decoder),
                Err(err) => {
                    if !logged_error {
                        eprintln!("audio: could not start Opus decoder: {err:#}");
                        logged_error = true;
                    }
                    stats.decode_errors += 1;
                    continue;
                }
            }
        }
        let Some(decoder) = decoder.as_mut() else {
            continue;
        };
        match decoder.decode_audio(&packet) {
            Ok(chunks) => {
                for (samples, sample_rate) in chunks {
                    stats.decoded_frames += 1;
                    if sample_rate != SAMPLE_RATE && !logged_error {
                        eprintln!(
                            "audio: stream is {sample_rate} Hz, playback assumes {SAMPLE_RATE} Hz"
                        );
                        logged_error = true;
                    }
                    if let Ok(mut ring) = ring.lock() {
                        ring.push(&samples);
                        ring.trim_to(RING_TARGET_SAMPLES);
                    }
                }
            }
            Err(err) => {
                if stats.decode_errors == 0 {
                    eprintln!("audio: decode failed: {err:#}");
                }
                stats.decode_errors += 1;
            }
        }
    }

    playback_stop.store(true, Ordering::Relaxed);
    if let Some(playback) = playback {
        match playback.join() {
            Ok(Ok(())) => stats.playback = true,
            Ok(Err(err)) => eprintln!("audio: playback unavailable: {err:#}"),
            Err(_) => eprintln!("audio: playback thread panicked"),
        }
    }
    if let Ok(ring) = ring.lock() {
        stats.dropped_samples = ring.dropped_samples();
        stats.underrun_samples = ring.underrun_samples();
    }
    stats
}

/// WASAPI shared-mode playback. Polls every few milliseconds and tops up
/// the device buffer from the ring; silence on underrun.
fn playback_loop(ring: &Arc<Mutex<AudioRing>>, stop: &AtomicBool, buffer_ms: u32) -> Result<()> {
    unsafe {
        let init = CoInitializeEx(None, COINIT_MULTITHREADED);
        if init.is_err() {
            bail!("CoInitializeEx failed: {init:?}");
        }
        let result = playback_loop_inner(ring, stop, buffer_ms);
        CoUninitialize();
        result
    }
}

fn playback_loop_inner(
    ring: &Arc<Mutex<AudioRing>>,
    stop: &AtomicBool,
    buffer_ms: u32,
) -> Result<()> {
    // CLSID_MMDeviceEnumerator
    const CLSID_MM_DEVICE_ENUMERATOR: GUID =
        GUID::from_u128(0xbcde0395_e52f_467c_8e3d_c4579291692e);
    const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
    const WAVE_FORMAT_EXTENSIBLE: u16 = 0xfffe;

    // Target queue in the device buffer. Clamped so a typo cannot ask
    // for a multi-second queue or a sub-period target that underruns
    // constantly.
    let target_ms = buffer_ms.clamp(10, 200);
    let target_frames = SAMPLE_RATE * target_ms / 1000;

    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&CLSID_MM_DEVICE_ENUMERATOR, None, CLSCTX_ALL)
                .context("could not create MMDeviceEnumerator")?;
        let device = enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .context("no default audio output device")?;
        let client: IAudioClient = device
            .Activate(CLSCTX_ALL, None)
            .context("could not activate IAudioClient")?;

        // Device period: the shared-mode engine wakes roughly this often
        // and it is a floor on playback latency. Logged so a test report
        // shows the real numbers instead of guesses.
        let mut default_period: i64 = 0;
        let mut min_period: i64 = 0;
        let period_ms =
            match client.GetDevicePeriod(Some(&mut default_period), Some(&mut min_period)) {
                Ok(()) => (
                    default_period as f64 / 10_000.0,
                    min_period as f64 / 10_000.0,
                ),
                Err(_) => (0.0, 0.0),
            };

        // If the device mix format already is 48 kHz stereo float (the
        // common case), skip autoconvert/resampling entirely: one less
        // conversion stage between decode and speakers.
        let mut stream_flags =
            AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        if let Ok(mix) = client.GetMixFormat() {
            if !mix.is_null() {
                let mix_format = &*mix;
                if mix_format.nSamplesPerSec == SAMPLE_RATE
                    && mix_format.nChannels == CHANNELS as u16
                    && mix_format.wBitsPerSample == 32
                    && (mix_format.wFormatTag == WAVE_FORMAT_IEEE_FLOAT
                        || mix_format.wFormatTag == WAVE_FORMAT_EXTENSIBLE)
                {
                    stream_flags = 0;
                }
                CoTaskMemFree(Some(mix as *const std::ffi::c_void));
            }
        }

        let format = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_IEEE_FLOAT,
            nChannels: CHANNELS as u16,
            nSamplesPerSec: SAMPLE_RATE,
            nAvgBytesPerSec: SAMPLE_RATE * CHANNELS * 4,
            nBlockAlign: (CHANNELS * 4) as u16,
            wBitsPerSample: 32,
            cbSize: 0,
        };
        // Allocate twice the target so there is always room to top up;
        // allocation size is not latency as long as we only *fill* to
        // the target padding (frames_to_write).
        let buffer_duration = i64::from(target_ms.max(20) * 2) * 10_000;
        client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                stream_flags,
                buffer_duration,
                0,
                &format,
                None,
            )
            .context("IAudioClient::Initialize failed")?;
        let buffer_frames = client.GetBufferSize().context("GetBufferSize failed")?;
        let render: IAudioRenderClient = client
            .GetService()
            .context("could not get IAudioRenderClient")?;

        // Start from an empty ring so nothing stale plays. Deliberately
        // do not pre-fill the device buffer with silence: that silence
        // would sit in front of the first real samples as pure delay.
        if let Ok(mut ring) = ring.lock() {
            ring.clear();
        }
        client.Start().context("IAudioClient::Start failed")?;
        println!(
            "audio: WASAPI playback started ({} frame device buffer, target queue {} ms, device period {:.1}/{:.1} ms default/min{})",
            buffer_frames,
            target_ms,
            period_ms.0,
            period_ms.1,
            if stream_flags == 0 {
                ", native mix format"
            } else {
                ", autoconvert"
            }
        );

        let mut scratch: Vec<f32> = Vec::new();
        let result = (|| -> Result<()> {
            while !stop.load(Ordering::Relaxed) {
                let padding = client
                    .GetCurrentPadding()
                    .context("GetCurrentPadding failed")?;
                let ring_frames = ring
                    .lock()
                    .map(|ring| ring.len() / CHANNELS as usize)
                    .unwrap_or(0);
                let write = frames_to_write(padding, target_frames, ring_frames, buffer_frames);
                if write == 0 {
                    // Poll again shortly. 2 ms granularity keeps the
                    // queue close to target without burning CPU; an
                    // event callback would only wake once per device
                    // period (~10 ms), which is coarser.
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
                let data = render
                    .GetBuffer(write)
                    .context("IAudioRenderClient::GetBuffer failed")?;
                if data.is_null() {
                    // Never copy into a null device buffer. Release the
                    // frames we asked for and stop playback cleanly;
                    // video/control keep running without audio.
                    let _ = render.ReleaseBuffer(write, 0);
                    bail!("IAudioRenderClient::GetBuffer returned null");
                }
                let samples_needed = write as usize * CHANNELS as usize;
                scratch.resize(samples_needed, 0.0);
                if let Ok(mut ring) = ring.lock() {
                    ring.pop_into(&mut scratch);
                } else {
                    scratch.fill(0.0);
                }
                std::ptr::copy_nonoverlapping(scratch.as_ptr(), data as *mut f32, samples_needed);
                render
                    .ReleaseBuffer(write, 0)
                    .context("ReleaseBuffer failed")?;
            }
            Ok(())
        })();

        let _ = client.Stop();
        result
    }
}
