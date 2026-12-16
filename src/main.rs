mod adb;
mod audio;
mod audio_buffer;
mod bmp;
mod cli;
mod control;
mod cursor;
mod d3d11;
mod ffi;
mod geometry;
mod input;
mod latest;
mod packet_merger;
mod protocol;
mod scale;
mod server;
mod stats;
mod uhid;
mod win32;
mod yuv;

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::Parser;

use adb::Adb;
use cli::{Args, KeyboardMode, MouseMode, Renderer};
use control::ControlQueue;
use ffi::Decoder;
use input::{ControlAction, InputMapper};
use latest::LatestSlot;
use protocol::{Codec, Header};
use stats::{FpsMeter, StageStats};
use win32::Window;

const MAX_PACKET_SIZE: u32 = 64 * 1024 * 1024;

fn main() -> Result<()> {
    let args = Args::parse();
    run(args)
}

/// Kills the server and removes the adb forward on every exit path.
struct Guard {
    child: Child,
    adb: Adb,
    serial: String,
    port: u16,
}

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Err(err) = self.adb.forward_remove(&self.serial, self.port) {
            eprintln!("warning: {err:#}");
        }
    }
}

fn run(args: Args) -> Result<()> {
    args.validate().map_err(anyhow::Error::msg)?;
    if args.new_display.is_some() {
        eprintln!(
            "warning: --new-display is experimental; some devices (including POCO/Xiaomi) show a black screen or a small windowed app instead of a fullscreen virtual display"
        );
        eprintln!(
            "warning: apps that are not resizeable (or that the OEM forces into freeform windows) stay windowed portrait; there is no server option to force fullscreen. Try --no-vd-system-decorations --keep-active --start-app=<package>"
        );
        if let Some(display) = args.new_display {
            if let (Some(w), Some(h)) = (display.width, display.height) {
                let effective = args.effective_max_size();
                if effective > 0 && w.max(h) > effective {
                    eprintln!(
                        "warning: --max-size {effective} caps the {w}x{h} virtual display session; raise --max-size for full size"
                    );
                }
            }
        }
    }
    let adb = Adb::locate(args.adb.as_deref())?;
    let serial = adb.pick_device(args.serial.as_deref())?;
    let port = match args.port {
        Some(port) => port,
        None => free_port()?,
    };
    let scid = server::random_scid();

    let jar = locate_jar()?;
    println!("device : {serial}");
    println!("adb    : {}", adb.exe().display());
    println!("server : {}", jar.display());

    adb.push(&serial, &jar, server::DEVICE_SERVER_PATH)?;

    let socket = server::socket_name(scid);
    adb.forward(&serial, port, &format!("localabstract:{socket}"))?;

    let child = adb.spawn_shell(&serial, &server::build_shell_command(&args, scid))?;
    let mut guard = Guard {
        child,
        adb,
        serial,
        port,
    };

    let mut video = match connect_first(port) {
        Ok(stream) => stream,
        Err(err) => {
            if let Some(status) = guard.child.try_wait().context("could not poll server")? {
                bail!("scrcpy-server exited early ({status})");
            }
            return Err(err);
        }
    };
    // The server accepts video, then audio, then control *before* it sends any
    // metadata, so every socket must be connected before reading the handshake.
    let mut audio = if args.no_audio {
        None
    } else {
        Some(connect(port).context("could not open audio socket")?)
    };

    let control_stream = if args.no_control {
        None
    } else {
        Some(connect(port).context("could not open control socket")?)
    };

    video
        .set_read_timeout(Some(Duration::from_secs(15)))
        .context("could not set handshake timeout")?;
    let device_name = protocol::read_device_name(&mut video)?;
    let video_codec = protocol::read_codec_id(&mut video)?;
    video
        .set_read_timeout(None)
        .context("could not clear read timeout")?;

    println!("model  : {device_name}");
    println!("video  : {}", video_codec.name());

    let mut audio_codec = None;
    let audio = match audio.take() {
        Some(mut stream) => {
            stream
                .set_read_timeout(Some(Duration::from_secs(15)))
                .context("could not set audio timeout")?;
            let codec = protocol::read_codec_id(&mut stream)?;
            stream.set_read_timeout(None)?;
            println!("audio  : {}", codec.name());
            audio_codec = Some(codec);
            Some(stream)
        }
        None => None,
    };

    let stop = Arc::new(AtomicBool::new(false));
    let audio_shutdown = audio.as_ref().and_then(|stream| stream.try_clone().ok());
    let audio_thread = audio.map(|stream| {
        let stop = Arc::clone(&stop);
        let opus = audio_codec == Some(Codec::Opus);
        let buffer_ms = args.audio_buffer_ms;
        std::thread::spawn(move || audio::run_audio(stream, opus, &stop, buffer_ms))
    });

    if args.keyboard_mode() == KeyboardMode::Uhid {
        println!("input  : keyboard UHID (virtual physical keyboard)");
    }
    if args.mouse_mode() == MouseMode::Uhid {
        if args.no_cursor_overlay {
            println!("input  : mouse UHID (click picture to capture, Ctrl+Alt releases)");
        } else {
            println!(
                "input  : mouse UHID (click picture to capture, Ctrl+Alt releases, Ctrl+Shift+R recenters synthetic cursor)"
            );
        }
    }
    if args.stay_awake {
        println!("power  : stay awake while plugged in");
    }
    if let Some(display) = args.new_display {
        println!("display: new virtual display ({display})");
    }
    let control = control_stream.map(|stream| {
        start_control(
            stream,
            args.keyboard_mode() == KeyboardMode::Uhid,
            args.mouse_mode() == MouseMode::Uhid,
        )
    });
    if let (Some(control), Some(package)) = (control.as_ref(), args.start_app.as_deref()) {
        println!("app    : starting {package}");
        control
            .queue
            .push_undroppable(control::encode_start_app(package));
    }

    let mut window = if args.no_window {
        None
    } else {
        // Landscape virtual displays get a landscape window instead of
        // a small letterbox in the portrait default.
        let (width, height) = match args.new_display {
            Some(display) => match (display.width, display.height) {
                (Some(w), Some(h)) => (u32::from(w), u32::from(h)),
                _ => (432, 960),
            },
            None => (432, 960),
        };
        Some(Window::new("rustdroid", width, height)?)
    };

    let dump_frame = std::env::var_os("RUSTDROID_DUMP_FRAME").map(PathBuf::from);

    let decoder = match (window.is_some() || dump_frame.is_some(), video_codec) {
        (true, Codec::H264) => Some(Decoder::new().context("could not start the H.264 decoder")?),
        (true, other) => {
            println!(
                "decode : {} not wired up yet, streaming packets without a picture",
                other.name()
            );
            None
        }
        (false, _) => None,
    };

    let session_size = Arc::new((AtomicU32::new(0), AtomicU32::new(0)));
    let result = read_video(
        video,
        &args,
        window.as_mut(),
        decoder,
        dump_frame,
        control,
        &session_size,
        &stop,
    );

    stop.store(true, Ordering::Relaxed);
    if let Some(handle) = audio_shutdown {
        let _ = handle.shutdown(std::net::Shutdown::Both);
    }
    if let Some(thread) = audio_thread {
        match thread.join() {
            Ok(stats) => print_audio_stats(&stats),
            Err(_) => eprintln!("audio: thread panicked"),
        }
    }
    result
}

/// Control socket plumbing: a writer thread draining the coalescing queue
/// and a reader thread forwarding device messages (clipboard) to the UI.
/// Neither may block the video pipeline.
struct ControlHandle {
    queue: Arc<ControlQueue>,
    device_rx: mpsc::Receiver<control::DeviceMessage>,
    shutdown: Option<TcpStream>,
    writer: Option<std::thread::JoinHandle<()>>,
    reader: Option<std::thread::JoinHandle<()>>,
    /// UHID devices created on this socket, destroyed on exit.
    uhid_ids: Vec<u16>,
    uhid_destroyed: bool,
}

impl Drop for ControlHandle {
    fn drop(&mut self) {
        // Fallback for early-error paths that never reach
        // finish_control: still destroy UHID devices and close the
        // queue so the writer thread drains and exits. The server
        // process is killed by Guard on every exit path, which also
        // cleans up device-side, but a clean DESTROY is what lets the
        // Android pointer state recover without a reboot.
        if !self.uhid_destroyed {
            for id in &self.uhid_ids {
                self.queue
                    .push_undroppable(control::encode_uhid_destroy(*id));
            }
            self.queue.close();
        }
    }
}

fn start_control(stream: TcpStream, keyboard_uhid: bool, mouse_uhid: bool) -> ControlHandle {
    let queue = Arc::new(ControlQueue::new());
    // Create UHID devices exactly once, as the first control messages,
    // before any input can be queued. Never recreated in a session:
    // recreating a mouse device is exactly the kind of churn that can
    // leave Android pointer state confused on Xiaomi devices.
    let mut uhid_ids = Vec::new();
    if keyboard_uhid {
        queue.push_undroppable(control::encode_uhid_create(
            uhid::HID_ID_KEYBOARD,
            uhid::KEYBOARD_REPORT_DESC,
        ));
        uhid_ids.push(uhid::HID_ID_KEYBOARD);
    }
    if mouse_uhid {
        queue.push_undroppable(control::encode_uhid_create(
            uhid::HID_ID_MOUSE,
            uhid::MOUSE_REPORT_DESC,
        ));
        uhid_ids.push(uhid::HID_ID_MOUSE);
    }
    let shutdown = stream.try_clone().ok();
    let writer = {
        let queue = Arc::clone(&queue);
        let mut writer_stream = stream.try_clone().expect("clone control socket");
        // Bound the exit-time drain: a dead tunnel must not hang exit
        // forever while flushing the final UHID_DESTROY.
        let _ = writer_stream.set_write_timeout(Some(Duration::from_secs(5)));
        std::thread::spawn(move || {
            while let Some(bytes) = queue.pop() {
                if let Err(err) = writer_stream.write_all(&bytes) {
                    eprintln!("control: write failed: {err}");
                    break;
                }
            }
        })
    };
    let (device_tx, device_rx) = mpsc::channel();
    let reader = {
        let mut reader_stream = stream;
        std::thread::spawn(move || {
            loop {
                match control::read_device_message(&mut reader_stream) {
                    Ok(Some(message)) => {
                        if device_tx.send(message).is_err() {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(err) => {
                        eprintln!("control: {err:#}");
                        break;
                    }
                }
            }
        })
    };
    ControlHandle {
        queue,
        device_rx,
        shutdown,
        writer: Some(writer),
        reader: Some(reader),
        uhid_ids,
        uhid_destroyed: false,
    }
}

fn print_audio_stats(stats: &audio::AudioStats) {
    if stats.packets == 0 {
        return;
    }
    println!(
        "audio: {} packets, {:.2} MiB, {} frames decoded, playback {}, {} samples dropped (stale), {} silence samples (underrun)",
        stats.packets,
        stats.bytes as f64 / (1024.0 * 1024.0),
        stats.decoded_frames,
        if stats.playback { "on" } else { "off" },
        stats.dropped_samples,
        stats.underrun_samples
    );
    if stats.decode_errors > 0 {
        println!("audio: {} packets failed to decode", stats.decode_errors);
    }
}

/// A converted frame ready to blit, with its buffer owned so it can be
/// recycled back to the converter thread after presentation.
struct BgraFrame {
    bgra: Vec<u8>,
    width: u32,
    height: u32,
    rect: geometry::Rect,
}

/// A frame ready to present: raw YUV for the GPU shader, or converted
/// BGRA for the GDI fallback.
enum PresentFrame {
    Gpu(ffi::DecodedFrame),
    Bgra(BgraFrame),
}

/// Per-stage timings shared between pipeline threads and the UI stats line.
#[derive(Default)]
struct SharedStats {
    decode: std::sync::Mutex<StageStats>,
    convert: std::sync::Mutex<StageStats>,
    /// Frames the decoder produced. Compared with presented fps this
    /// distinguishes a 30 fps source from a pipeline that cannot keep
    /// up with a 60 fps one.
    decoded_frames: AtomicU64,
}

impl SharedStats {
    fn record_decode(&self, duration: Duration) {
        if let Ok(mut stats) = self.decode.lock() {
            stats.record(duration);
        }
    }
    fn record_decoded(&self) {
        self.decoded_frames.fetch_add(1, Ordering::Relaxed);
    }
    fn decoded_frames(&self) -> u64 {
        self.decoded_frames.load(Ordering::Relaxed)
    }
    fn record_convert(&self, duration: Duration) {
        if let Ok(mut stats) = self.convert.lock() {
            stats.record(duration);
        }
    }
    fn describe(&self) -> String {
        let mut parts = Vec::new();
        if let Ok(stats) = self.decode.lock() {
            if let Some(text) = stats.describe("decode") {
                parts.push(text);
            }
        }
        if let Ok(stats) = self.convert.lock() {
            if let Some(text) = stats.describe("convert") {
                parts.push(text);
            }
        }
        parts.join(", ")
    }
}

/// Pipeline: socket+decode thread -> latest-frame slot -> convert thread ->
/// latest-frame slot -> UI thread (this one).
///
/// The old design did everything serially on the UI thread: blocking socket
/// read, decode, plane copies, scale, YUV->BGRA, blit, then pump messages.
/// Whenever decode+convert+blit took longer than the frame interval, packets
/// piled up in the socket/adb tunnel and latency grew without bound; the
/// window also froze between packets. Now the socket is drained by its own
/// thread no matter what the UI is doing, every packet is still decoded
/// (P-frames depend on their predecessors, and config packets are merged
/// into the next key frame exactly as before), but conversion and
/// presentation only ever see the newest frame: intermediate frames are
/// overwritten in the slots and counted as dropped, never queued.
#[allow(clippy::too_many_arguments)]
fn read_video(
    video: TcpStream,
    args: &Args,
    mut window: Option<&mut Window>,
    decoder: Option<Decoder>,
    dump_frame: Option<PathBuf>,
    mut control: Option<ControlHandle>,
    session_size: &Arc<(AtomicU32, AtomicU32)>,
    stop: &Arc<AtomicBool>,
) -> Result<()> {
    let duration = args.duration;
    let decoded_slot = Arc::new(LatestSlot::<ffi::DecodedFrame>::new());
    let present_slot = Arc::new(LatestSlot::<PresentFrame>::new());
    let target_width = Arc::new(AtomicU32::new(0));
    let target_height = Arc::new(AtomicU32::new(0));
    if let Some(window) = window.as_deref() {
        let (width, height) = window.client_size();
        target_width.store(width, Ordering::Relaxed);
        target_height.store(height, Ordering::Relaxed);
    }

    // GPU renderer first; GDI is the fallback, never a hard dependency
    // (unless the user forced --renderer gpu).
    let mut gpu: Option<d3d11::GpuRenderer> = None;
    if let Some(window) = window.as_deref() {
        if args.renderer != Renderer::Gdi {
            let (width, height) = window.client_size();
            match d3d11::GpuRenderer::new(window.hwnd_raw(), width, height, !args.no_vsync) {
                Ok(renderer) => {
                    println!(
                        "render : Direct3D 11 (YUV shader, vsync {})",
                        if args.no_vsync { "off" } else { "on" }
                    );
                    gpu = Some(renderer);
                }
                Err(err) => {
                    if args.renderer == Renderer::Gpu {
                        return Err(err.context("GPU renderer requested but unavailable"));
                    }
                    eprintln!("render: Direct3D 11 unavailable ({err:#}), using GDI fallback");
                }
            }
        }
        if gpu.is_none() {
            println!("render : GDI (CPU convert + blit)");
        }
    }
    let gpu_mode = gpu.is_some();
    let shared_stats = Arc::new(SharedStats::default());

    // Buffer recycling: consumed decoded frames go back to the decoder,
    // presented BGRA buffers go back to the converter. Bounded and
    // non-blocking; a full channel just means the buffer is dropped.
    let (recycle_frame_tx, recycle_frame_rx) = mpsc::sync_channel::<ffi::DecodedFrame>(2);
    let (recycle_bgra_tx, recycle_bgra_rx) = mpsc::sync_channel::<Vec<u8>>(2);

    // Lets the UI thread unblock the reader thread's socket read on exit.
    let shutdown_handle = video.try_clone().ok();
    let publish_frames = window.is_some();

    let decoder_thread = {
        let decoded_slot = Arc::clone(&decoded_slot);
        let stop = Arc::clone(stop);
        let session_size = Arc::clone(session_size);
        let shared_stats = Arc::clone(&shared_stats);
        std::thread::spawn(move || {
            let result = decode_loop(
                video,
                duration,
                decoder,
                dump_frame,
                publish_frames,
                &decoded_slot,
                &stop,
                &recycle_frame_rx,
                &session_size,
                &shared_stats,
            );
            decoded_slot.close();
            result
        })
    };

    let converter_thread = if window.is_some() {
        let decoded_slot = Arc::clone(&decoded_slot);
        let present_slot = Arc::clone(&present_slot);
        let target_width = Arc::clone(&target_width);
        let target_height = Arc::clone(&target_height);
        let shared_stats = Arc::clone(&shared_stats);
        let recycle_frame_tx = recycle_frame_tx.clone();
        Some(std::thread::spawn(move || {
            let converted = convert_loop(
                &decoded_slot,
                &present_slot,
                &target_width,
                &target_height,
                &recycle_frame_tx,
                &recycle_bgra_rx,
                gpu_mode,
                &shared_stats,
            );
            present_slot.close();
            converted
        }))
    } else {
        None
    };

    if window.is_none() {
        // Stats/dump only: no UI to serve, just run the reader to EOF or
        // the requested duration.
        let mut stats = match decoder_thread.join() {
            Ok(result) => result?,
            Err(_) => bail!("video thread panicked"),
        };
        stats.dropped_before_convert = decoded_slot.dropped();
        print_video_stats(&stats);
        if let Some(control) = control.take() {
            finish_control(control);
        }
        return Ok(());
    }

    let mut presented = 0u64;
    let mut window_closed = false;
    let mut fps = FpsMeter::default();
    let mut present_stats = StageStats::default();
    let mut mapper = InputMapper::new(
        args.raw_keys,
        args.keyboard_mode() == KeyboardMode::Uhid,
        args.mouse_mode() == MouseMode::Uhid,
        !args.no_cursor_overlay,
        args.cursor_sensitivity,
    );
    let mut last_cursor_pos: Option<(i32, i32)> = None;
    let mut clipboard_sequence = 0u64;
    let mut last_sent_clipboard = String::new();
    let mut last_stats_print = Instant::now();
    let mut last_decoded = 0u64;
    let mut last_dropped_convert = 0u64;
    let mut last_dropped_present = 0u64;
    let mut frame_size = (0u32, 0u32);
    if let Some(window) = window.as_deref_mut() {
        loop {
            if !window.pump() {
                println!("window closed");
                window_closed = true;
                break;
            }
            let (width, height) = window.client_size();
            target_width.store(width, Ordering::Relaxed);
            target_height.store(height, Ordering::Relaxed);
            let mut gpu_failed = false;
            if let Some(gpu) = gpu.as_mut() {
                if let Err(err) = gpu.resize(width, height) {
                    eprintln!("render: resize failed ({err:#}), switching to GDI fallback");
                    gpu_failed = true;
                }
            }
            if gpu_failed {
                gpu = None;
            }

            // Geometry for input mapping: session size is authoritative;
            // the last presented frame is the fallback before it arrives.
            let session = (
                session_size.0.load(Ordering::Relaxed),
                session_size.1.load(Ordering::Relaxed),
            );
            let screen = if session.0 > 0 { session } else { frame_size };
            let rect = geometry::fit_rect(width, height, screen.0, screen.1);
            let actions = mapper.set_geometry(screen.0, screen.1, rect);
            dispatch_actions(
                actions,
                control.as_ref(),
                window,
                &mut clipboard_sequence,
                &mut last_sent_clipboard,
            );
            for event in window.drain_events() {
                let actions = mapper.handle(event);
                dispatch_actions(
                    actions,
                    control.as_ref(),
                    window,
                    &mut clipboard_sequence,
                    &mut last_sent_clipboard,
                );
            }
            // One UHID mouse report batch per UI iteration.
            let actions = mapper.flush_mouse();
            dispatch_actions(
                actions,
                control.as_ref(),
                window,
                &mut clipboard_sequence,
                &mut last_sent_clipboard,
            );
            // Synthetic cursor for devices where the Android pointer
            // stays invisible in UHID mode. Set before presenting so
            // both renderers draw it over this frame.
            let cursor_pos = mapper.cursor_overlay_pos();
            window.set_cursor_overlay(cursor_pos);
            if let Some(control) = control.as_ref() {
                while let Ok(message) = control.device_rx.try_recv() {
                    match message {
                        control::DeviceMessage::Clipboard(text) => {
                            if text != last_sent_clipboard && window.set_clipboard_text(&text) {
                                println!("clipboard: {} chars from device", text.chars().count());
                            }
                        }
                        control::DeviceMessage::AckClipboard(_) => {}
                        control::DeviceMessage::UhidOutput { .. } => {}
                    }
                }
            }

            let mut presented_this_iteration = false;
            match present_slot.take_timeout(Duration::from_millis(2)) {
                Some(frame) => {
                    let present_start = Instant::now();
                    match frame {
                        PresentFrame::Gpu(decoded) => {
                            frame_size = (decoded.width as u32, decoded.height as u32);
                            let rect =
                                geometry::fit_rect(width, height, frame_size.0, frame_size.1);
                            let mut presented_ok = false;
                            let mut gpu_failed = false;
                            if let (Some(gpu), Some(rect)) = (gpu.as_mut(), rect) {
                                match gpu.present(&decoded, rect, cursor_pos) {
                                    Ok(()) => presented_ok = true,
                                    Err(err) => {
                                        eprintln!(
                                            "render: GPU present failed ({err:#}), switching to GDI fallback"
                                        );
                                        gpu_failed = true;
                                    }
                                }
                            }
                            if gpu_failed {
                                gpu = None;
                            }
                            if !presented_ok {
                                // One-off CPU convert for this frame; the
                                // converter thread keeps producing GPU
                                // frames, so keep converting here until
                                // restart. (Rare: device lost mid-session.)
                                if let Some(rect) = rect {
                                    let mut bgra = Vec::new();
                                    let mut scratch = ffi::ConvertScratch::default();
                                    if decoded
                                        .to_bgra_scaled_into(
                                            rect.width as usize,
                                            rect.height as usize,
                                            &mut scratch,
                                            &mut bgra,
                                        )
                                        .is_ok()
                                    {
                                        if let Some(previous) =
                                            window.present(bgra, rect.width, rect.height, rect)
                                        {
                                            let _ = recycle_bgra_tx.try_send(previous);
                                        }
                                    }
                                }
                            }
                            let _ = recycle_frame_tx.try_send(decoded);
                        }
                        PresentFrame::Bgra(frame) => {
                            if let Some(previous) =
                                window.present(frame.bgra, frame.width, frame.height, frame.rect)
                            {
                                let _ = recycle_bgra_tx.try_send(previous);
                            }
                        }
                    }
                    present_stats.record(present_start.elapsed());
                    presented += 1;
                    presented_this_iteration = true;
                    fps.record(Instant::now());
                }
                None if present_slot.is_closed() => break,
                None => {}
            }
            // Static picture + moving mouse: no frame to present, so
            // redraw the synthetic cursor directly or it would freeze
            // until the next video frame (idle chat screens, menus).
            if !presented_this_iteration && cursor_pos != last_cursor_pos {
                if cursor_pos.is_some() {
                    window.draw_cursor_overlay_now(gpu.is_some());
                }
            }
            last_cursor_pos = cursor_pos;

            if last_stats_print.elapsed() >= Duration::from_secs(5) && presented > 0 {
                let now = Instant::now();
                let interval_secs = now.duration_since(last_stats_print).as_secs_f64();
                last_stats_print = now;
                let decoded_now = shared_stats.decoded_frames();
                let decoded_fps = (decoded_now - last_decoded) as f64 / interval_secs;
                last_decoded = decoded_now;
                let dropped_convert = decoded_slot.dropped();
                let dropped_present = present_slot.dropped();
                println!(
                    "stats: {}, {:.1} fps decoded, dropped {} before convert / {} before present (last interval), {}, {}",
                    fps.describe_interval(now),
                    decoded_fps,
                    dropped_convert - last_dropped_convert,
                    dropped_present - last_dropped_present,
                    shared_stats.describe(),
                    present_stats.describe("present").unwrap_or_default()
                );
                last_dropped_convert = dropped_convert;
                last_dropped_present = dropped_present;
            }
        }
    }

    // Never leave a finger/key stuck on the phone.
    let actions = mapper.release_all();
    if let (Some(control), Some(window)) = (control.as_ref(), window.as_deref()) {
        dispatch_actions(
            actions,
            Some(control),
            window,
            &mut clipboard_sequence,
            &mut last_sent_clipboard,
        );
    }

    stop.store(true, Ordering::Relaxed);
    if let Some(handle) = shutdown_handle {
        let _ = handle.shutdown(std::net::Shutdown::Both);
    }
    decoded_slot.close();

    let converted = converter_thread.map(|thread| thread.join().unwrap_or(0));
    let stats = match decoder_thread.join() {
        Ok(result) => result,
        Err(_) => bail!("video thread panicked"),
    };

    let mut stats = match stats {
        Ok(stats) => stats,
        // A read error caused by our own shutdown on window close is clean.
        Err(err) if window_closed => {
            eprintln!("video: {err:#}");
            VideoStats::default()
        }
        Err(err) => return Err(err),
    };
    stats.presented_frames = presented;
    stats.converted_frames = converted.unwrap_or(0);
    stats.dropped_before_convert = decoded_slot.dropped();
    stats.dropped_before_present = present_slot.dropped();
    stats.fps_line = fps.describe();
    stats.stage_line = format!(
        "{}, {}",
        shared_stats.describe(),
        present_stats.describe("present").unwrap_or_default()
    );
    print_video_stats(&stats);
    if let Some(control) = control.take() {
        let dropped = control.queue.dropped_moves();
        let rejected = control.queue.rejected();
        if dropped > 0 || rejected > 0 {
            println!(
                "control: {dropped} stale mouse moves coalesced, {rejected} messages rejected (queue full)"
            );
        }
        finish_control(control);
    }
    Ok(())
}

fn finish_control(mut control: ControlHandle) {
    // Destroy UHID devices after the mapper's release reports (already
    // queued), then close and let the writer drain before shutting the
    // socket down: shutting down first could eat the final DESTROY and
    // leave Android pointer/keyboard state dangling.
    for id in &control.uhid_ids {
        control
            .queue
            .push_undroppable(control::encode_uhid_destroy(*id));
    }
    control.uhid_destroyed = true;
    control.queue.close();
    if let Some(writer) = control.writer.take() {
        let _ = writer.join();
    }
    if let Some(handle) = &control.shutdown {
        let _ = handle.shutdown(std::net::Shutdown::Both);
    }
    if let Some(reader) = control.reader.take() {
        let _ = reader.join();
    }
}

/// Execute translated input actions: queue control bytes, or bridge the
/// clipboard through the window.
fn dispatch_actions(
    actions: Vec<ControlAction>,
    control: Option<&ControlHandle>,
    window: &Window,
    clipboard_sequence: &mut u64,
    last_sent_clipboard: &mut String,
) {
    for action in actions {
        if let ControlAction::SetMouseCapture(capture) = action {
            window.set_mouse_capture(capture);
            if capture {
                println!("mouse  : captured (Ctrl+Alt releases)");
            } else {
                println!("mouse  : released");
            }
            continue;
        }
        let Some(control) = control else {
            continue;
        };
        match action {
            ControlAction::Send { bytes, coalesce } => control.queue.push(bytes, coalesce),
            ControlAction::DeviceCopy { cut } => {
                control.queue.push(
                    control::encode_get_clipboard(if cut { 2 } else { 1 }),
                    false,
                );
            }
            ControlAction::SetMouseCapture(_) => unreachable!("handled above"),
            ControlAction::PasteFromPc => {
                if let Some(text) = window.clipboard_text() {
                    if !text.is_empty() {
                        *clipboard_sequence += 1;
                        *last_sent_clipboard = text.clone();
                        control.queue.push(
                            control::encode_set_clipboard(*clipboard_sequence, true, &text),
                            false,
                        );
                    }
                }
            }
        }
    }
}

/// Socket + decode stage. Runs on its own thread; never waits on the UI.
#[allow(clippy::too_many_arguments)]
fn decode_loop(
    mut video: TcpStream,
    duration: Option<u64>,
    mut decoder: Option<Decoder>,
    dump_frame: Option<PathBuf>,
    publish_frames: bool,
    decoded_slot: &LatestSlot<ffi::DecodedFrame>,
    stop: &AtomicBool,
    recycle_rx: &mpsc::Receiver<ffi::DecodedFrame>,
    session_size: &(AtomicU32, AtomicU32),
    shared_stats: &SharedStats,
) -> Result<VideoStats> {
    let start = Instant::now();
    let mut packet = Vec::new();
    let mut stats = VideoStats::default();
    let dump_packets = std::env::var_os("RUSTDROID_DUMP_PACKETS").map(PathBuf::from);
    let mut dumped_config = false;
    let mut dumped_key = false;
    let mut merger = packet_merger::PacketMerger::new();
    let mut recycle: Vec<ffi::DecodedFrame> = Vec::new();

    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        if let Some(seconds) = duration {
            if start.elapsed() >= Duration::from_secs(seconds) {
                break;
            }
        }

        let Some(header) = protocol::read_header(&mut video)? else {
            println!("server closed the video stream");
            break;
        };

        match header {
            Header::Session {
                width,
                height,
                client_resized,
            } => {
                println!(
                    "session: {width}x{height}{}",
                    if client_resized {
                        " (client resized)"
                    } else {
                        ""
                    }
                );
                stats.width = width;
                stats.height = height;
                session_size.0.store(width, Ordering::Relaxed);
                session_size.1.store(height, Ordering::Relaxed);
            }
            Header::Media {
                pts,
                key_frame,
                config,
                size,
            } => {
                if size > MAX_PACKET_SIZE {
                    bail!("refusing packet of {size} bytes (protocol corruption?)");
                }
                packet.clear();
                let read = Read::by_ref(&mut video)
                    .take(u64::from(size))
                    .read_to_end(&mut packet)
                    .context("truncated video packet")?;
                if read != size as usize {
                    bail!("truncated video packet ({read} of {size} bytes)");
                }

                stats.packets += 1;
                stats.bytes += u64::from(size);
                stats.key_frames += u64::from(key_frame);
                stats.config_packets += u64::from(config);
                if let Some(pts) = pts {
                    stats.last_pts = pts;
                }

                if let Some(dir) = dump_packets.as_deref() {
                    if config && !dumped_config {
                        dumped_config = true;
                        dump_packet(dir, "config.bin", &packet)?;
                    } else if key_frame && !dumped_key {
                        dumped_key = true;
                        dump_packet(dir, "key.bin", &packet)?;
                    }
                }

                let Some(decoder) = decoder.as_mut() else {
                    continue;
                };

                // Upstream merges the config packet into the next media packet
                // for H.26x (app/src/demuxer.c); FFmpeg rejects a packet that
                // carries SPS/PPS only. Config packets are therefore never
                // dropped by the latest-frame logic: they are not frames.
                if config {
                    merger.push_config(&packet);
                    continue;
                }
                merger.merge_into(&mut packet);

                while recycle.len() < 4 {
                    match recycle_rx.try_recv() {
                        Ok(frame) => recycle.push(frame),
                        Err(_) => break,
                    }
                }

                let decode_start = Instant::now();
                let decode_result = decoder.decode_recycled(&packet, &mut recycle);
                shared_stats.record_decode(decode_start.elapsed());
                match decode_result {
                    Ok(frames) => {
                        for frame in frames {
                            stats.decoded_frames += 1;
                            shared_stats.record_decoded();

                            if let Some(path) = dump_frame.as_deref() {
                                if stats.decoded_frames == 5 {
                                    let bgra = frame.to_bgra()?;
                                    bmp::write_bgra(
                                        path,
                                        frame.width as u32,
                                        frame.height as u32,
                                        &bgra,
                                    )?;
                                    println!("dumped frame to {}", path.display());
                                }
                            }

                            if publish_frames {
                                // Latest-frame only: an unconsumed older frame
                                // is replaced here and its buffers recycled.
                                if let Some(replaced) = decoded_slot.publish(frame) {
                                    if recycle.len() < 4 {
                                        recycle.push(replaced);
                                    }
                                }
                            } else if recycle.len() < 4 {
                                recycle.push(frame);
                            }
                        }
                    }
                    Err(err) => {
                        if stats.decode_errors == 0 {
                            eprintln!(
                                "decode: {err:#} (config={config} key_frame={key_frame} size={size})"
                            );
                        }
                        stats.decode_errors += 1;
                    }
                }
            }
        }
    }

    Ok(stats)
}

/// Frame preparation stage. In GPU mode frames pass through untouched
/// (the shader scales and converts); in GDI mode they are scaled to the
/// letterboxed picture rectangle and converted here, off the UI thread.
/// Either way only the newest frame is ever prepared.
#[allow(clippy::too_many_arguments)]
fn convert_loop(
    decoded_slot: &LatestSlot<ffi::DecodedFrame>,
    present_slot: &LatestSlot<PresentFrame>,
    target_width: &AtomicU32,
    target_height: &AtomicU32,
    recycle_frame_tx: &mpsc::SyncSender<ffi::DecodedFrame>,
    recycle_bgra_rx: &mpsc::Receiver<Vec<u8>>,
    gpu_mode: bool,
    shared_stats: &SharedStats,
) -> u64 {
    let mut scratch = ffi::ConvertScratch::default();
    let mut spare_bgra: Option<Vec<u8>> = None;
    let mut converted = 0u64;
    let mut errors = 0u64;

    loop {
        let Some(frame) = decoded_slot.take_timeout(Duration::from_millis(50)) else {
            if decoded_slot.is_closed() {
                break;
            }
            continue;
        };

        if gpu_mode {
            converted += 1;
            if let Some(PresentFrame::Gpu(replaced)) =
                present_slot.publish(PresentFrame::Gpu(frame))
            {
                let _ = recycle_frame_tx.try_send(replaced);
            }
            continue;
        }

        let (client_width, client_height) = (
            target_width.load(Ordering::Relaxed),
            target_height.load(Ordering::Relaxed),
        );
        let Some(rect) = geometry::fit_rect(
            client_width.max(1),
            client_height.max(1),
            frame.width as u32,
            frame.height as u32,
        ) else {
            let _ = recycle_frame_tx.try_send(frame);
            continue;
        };

        let mut bgra = spare_bgra
            .take()
            .or_else(|| recycle_bgra_rx.try_recv().ok())
            .unwrap_or_default();
        let convert_start = Instant::now();
        let result = frame.to_bgra_scaled_into(
            rect.width as usize,
            rect.height as usize,
            &mut scratch,
            &mut bgra,
        );
        shared_stats.record_convert(convert_start.elapsed());
        let _ = recycle_frame_tx.try_send(frame);

        match result {
            Ok(()) => {
                converted += 1;
                if let Some(PresentFrame::Bgra(replaced)) =
                    present_slot.publish(PresentFrame::Bgra(BgraFrame {
                        bgra,
                        width: rect.width,
                        height: rect.height,
                        rect,
                    }))
                {
                    spare_bgra = Some(replaced.bgra);
                }
            }
            Err(err) => {
                if errors == 0 {
                    eprintln!("convert: {err:#}");
                }
                errors += 1;
                spare_bgra = Some(bgra);
            }
        }
    }

    converted
}

fn dump_packet(dir: &Path, name: &str, data: &[u8]) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("could not create {}", dir.display()))?;
    let path = dir.join(name);
    std::fs::write(&path, data).with_context(|| format!("could not write {}", path.display()))?;
    println!("dumped {} ({} bytes)", path.display(), data.len());
    Ok(())
}

fn print_video_stats(stats: &VideoStats) {
    println!(
        "video: {} packets, {:.2} MiB, {} key frames, {} config packets, {} frames decoded, {}x{}, last pts {}",
        stats.packets,
        stats.bytes as f64 / (1024.0 * 1024.0),
        stats.key_frames,
        stats.config_packets,
        stats.decoded_frames,
        stats.width,
        stats.height,
        stats.last_pts
    );
    if stats.converted_frames > 0 || stats.presented_frames > 0 {
        println!(
            "frames: {} converted, {} presented, {} dropped before convert, {} dropped before present (latest-frame only)",
            stats.converted_frames,
            stats.presented_frames,
            stats.dropped_before_convert,
            stats.dropped_before_present
        );
    }
    if stats.decode_errors > 0 {
        println!("decode: {} packets failed", stats.decode_errors);
    }
    if !stats.fps_line.is_empty() {
        println!("stats: {}", stats.fps_line);
    }
    if !stats.stage_line.is_empty() {
        println!("stages: {}", stats.stage_line);
    }
}

#[derive(Default)]
struct VideoStats {
    packets: u64,
    bytes: u64,
    key_frames: u64,
    config_packets: u64,
    decoded_frames: u64,
    converted_frames: u64,
    presented_frames: u64,
    dropped_before_convert: u64,
    dropped_before_present: u64,
    decode_errors: u64,
    fps_line: String,
    stage_line: String,
    width: u32,
    height: u32,
    last_pts: u64,
}

fn free_port() -> Result<u16> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).context("could not reserve a TCP port")?;
    let port = listener.local_addr()?.port();
    drop(listener);
    Ok(port)
}

/// Connect to the first socket and consume the dummy byte the server writes.
///
/// The adb tunnel accepts the TCP connection before the device-side server is
/// listening, so a successful `connect()` is not enough: the connection is
/// closed immediately. scrcpy retries on the dummy byte, and so do we.
/// Disable Nagle on a tunnel socket.
///
/// These sockets are loopback ends of the adb forward; Nagle mostly matters
/// for the small control messages we will send, but there is no reason to let
/// it delay anything on a mirroring path. (The device/adb side of the tunnel
/// is outside our control.)
fn configure_stream(stream: &TcpStream) {
    if let Err(err) = stream.set_nodelay(true) {
        eprintln!("warning: could not set TCP_NODELAY: {err}");
    }
}

fn connect_first(port: u16) -> Result<TcpStream> {
    const ATTEMPTS: u32 = 100;
    let mut last_error = None;

    for attempt in 0..ATTEMPTS {
        match TcpStream::connect(("127.0.0.1", port)) {
            Ok(mut stream) => {
                configure_stream(&stream);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                match protocol::read_dummy(&mut stream) {
                    Ok(()) => {
                        stream
                            .set_read_timeout(None)
                            .context("could not clear read timeout")?;
                        return Ok(stream);
                    }
                    Err(err) => last_error = Some(err),
                }
            }
            Err(err) => last_error = Some(err.into()),
        }

        if attempt + 1 < ATTEMPTS {
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    Err(last_error
        .unwrap_or_else(|| anyhow::anyhow!("could not connect to the adb tunnel"))
        .context(format!("could not reach the server on port {port}")))
}

fn connect(port: u16) -> Result<TcpStream> {
    const ATTEMPTS: u32 = 100;
    let mut last_error = None;

    for attempt in 0..ATTEMPTS {
        match TcpStream::connect(("127.0.0.1", port)) {
            Ok(stream) => {
                configure_stream(&stream);
                return Ok(stream);
            }
            Err(err) => {
                last_error = Some(err);
                if attempt + 1 < ATTEMPTS {
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
    }

    Err(last_error
        .map(anyhow::Error::from)
        .unwrap_or_else(|| anyhow::anyhow!("could not connect to the adb tunnel"))
        .context(format!("could not reach the server on port {port}")))
}

fn locate_jar() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("RUSTDROID_SERVER_JAR") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Ok(path);
        }
        bail!("RUSTDROID_SERVER_JAR does not exist: {}", path.display());
    }

    let mut candidates = Vec::new();
    if let Ok(dir) = std::env::current_dir() {
        candidates.push(dir.join("vendor").join(server::SERVER_JAR_NAME));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("vendor").join(server::SERVER_JAR_NAME));
            candidates.push(dir.join(server::SERVER_JAR_NAME));
        }
    }

    candidates
        .iter()
        .find(|path| path.is_file())
        .cloned()
        .with_context(|| {
            format!(
                "{} not found; expected it in ./vendor/",
                server::SERVER_JAR_NAME
            )
        })
}
