//! Audio playback: Opus decode (FFmpeg DLLs) -> bounded ring -> WASAPI.
//!
//! Latency discipline mirrors the video path: the ring holds at most
//! ~250 ms and drops the oldest samples when the producer outruns the
//! speakers, so audio can never drift seconds behind the picture. WASAPI
//! shared mode with autoconvert handles sample-rate/format conversion to
//! whatever the output device wants. Any failure here (no device, decoder
//! error) degrades to draining the socket: audio must never take the video
//! down with it.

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
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::core::GUID;

use crate::audio_buffer::AudioRing;
use crate::ffi::Decoder;
use crate::protocol::{self, Header};

const SAMPLE_RATE: u32 = 48_000;
const CHANNELS: u32 = 2;
/// Ring capacity: 250 ms of stereo audio. Beyond this, oldest is dropped.
const RING_SAMPLES: usize = (SAMPLE_RATE as usize / 4) * CHANNELS as usize;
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

        let format = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_IEEE_FLOAT,
            nChannels: CHANNELS as u16,
            nSamplesPerSec: SAMPLE_RATE,
            nAvgBytesPerSec: SAMPLE_RATE * CHANNELS * 4,
            nBlockAlign: (CHANNELS * 4) as u16,
            wBitsPerSample: 32,
            cbSize: 0,
        };
        // Buffer duration in 100-ns units. Autoconvert lets WASAPI resample
        // our 48 kHz float stream to the device mix format.
        let buffer_duration = i64::from(buffer_ms.max(20)) * 10_000;
        client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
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

        // Start from silence and an empty ring so nothing stale plays.
        if let Ok(mut ring) = ring.lock() {
            ring.clear();
        }
        client.Start().context("IAudioClient::Start failed")?;
        println!("audio: WASAPI playback started ({buffer_frames} frame device buffer)");

        let mut scratch: Vec<f32> = Vec::new();
        let result = (|| -> Result<()> {
            while !stop.load(Ordering::Relaxed) {
                let padding = client
                    .GetCurrentPadding()
                    .context("GetCurrentPadding failed")?;
                let available = buffer_frames.saturating_sub(padding);
                if available == 0 {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
                let data = render
                    .GetBuffer(available)
                    .context("IAudioRenderClient::GetBuffer failed")?;
                if data.is_null() {
                    // Never copy into a null device buffer. Release the
                    // frames we asked for and stop playback cleanly;
                    // video/control keep running without audio.
                    let _ = render.ReleaseBuffer(available, 0);
                    bail!("IAudioRenderClient::GetBuffer returned null");
                }
                let samples_needed = available as usize * CHANNELS as usize;
                scratch.resize(samples_needed, 0.0);
                if let Ok(mut ring) = ring.lock() {
                    ring.pop_into(&mut scratch);
                } else {
                    scratch.fill(0.0);
                }
                std::ptr::copy_nonoverlapping(scratch.as_ptr(), data as *mut f32, samples_needed);
                render
                    .ReleaseBuffer(available, 0)
                    .context("ReleaseBuffer failed")?;
                // Sleep roughly half the time the buffer we just filled
                // will take to play, capped for responsiveness.
                let filled_ms = available * 1000 / SAMPLE_RATE;
                std::thread::sleep(Duration::from_millis(u64::from(
                    (filled_ms / 2).clamp(1, 10),
                )));
            }
            Ok(())
        })();

        let _ = client.Stop();
        result
    }
}
