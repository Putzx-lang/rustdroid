mod adb;
mod bmp;
mod cli;
mod ffi;
mod latest;
mod packet_merger;
mod protocol;
mod scale;
mod server;
mod win32;
mod yuv;

use std::io::Read;
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::Parser;

use adb::Adb;
use cli::Args;
use ffi::Decoder;
use latest::LatestSlot;
use protocol::{Codec, Header};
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

    let _control = if args.no_control {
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

    let audio = match audio.take() {
        Some(mut stream) => {
            stream
                .set_read_timeout(Some(Duration::from_secs(15)))
                .context("could not set audio timeout")?;
            let codec = protocol::read_codec_id(&mut stream)?;
            stream.set_read_timeout(None)?;
            println!("audio  : {}", codec.name());
            Some(stream)
        }
        None => None,
    };

    if let Some(audio) = audio {
        std::thread::spawn(move || {
            if let Err(err) = drain(audio, "audio") {
                eprintln!("audio: {err:#}");
            }
        });
    }

    let mut window = if args.no_window {
        None
    } else {
        Some(Window::new("rustdroid", 432, 960)?)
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

    read_video(video, args.duration, window.as_mut(), decoder, dump_frame)
}

/// A converted frame ready to blit, with its buffer owned so it can be
/// recycled back to the converter thread after presentation.
struct BgraFrame {
    bgra: Vec<u8>,
    width: u32,
    height: u32,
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
fn read_video(
    video: TcpStream,
    duration: Option<u64>,
    window: Option<&mut Window>,
    decoder: Option<Decoder>,
    dump_frame: Option<PathBuf>,
) -> Result<()> {
    let decoded_slot = Arc::new(LatestSlot::<ffi::DecodedFrame>::new());
    let bgra_slot = Arc::new(LatestSlot::<BgraFrame>::new());
    let stop = Arc::new(AtomicBool::new(false));
    let target_width = Arc::new(AtomicU32::new(0));
    let target_height = Arc::new(AtomicU32::new(0));
    if let Some(window) = window.as_deref() {
        let (width, height) = window.client_size();
        target_width.store(width, Ordering::Relaxed);
        target_height.store(height, Ordering::Relaxed);
    }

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
        let stop = Arc::clone(&stop);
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
            );
            decoded_slot.close();
            result
        })
    };

    let converter_thread = if window.is_some() {
        let decoded_slot = Arc::clone(&decoded_slot);
        let bgra_slot = Arc::clone(&bgra_slot);
        let target_width = Arc::clone(&target_width);
        let target_height = Arc::clone(&target_height);
        Some(std::thread::spawn(move || {
            let converted = convert_loop(
                &decoded_slot,
                &bgra_slot,
                &target_width,
                &target_height,
                &recycle_frame_tx,
                &recycle_bgra_rx,
            );
            bgra_slot.close();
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
        return Ok(());
    }

    let mut presented = 0u64;
    let mut window_closed = false;
    if let Some(window) = window {
        loop {
            if !window.pump() {
                println!("window closed");
                window_closed = true;
                break;
            }
            let (width, height) = window.client_size();
            target_width.store(width, Ordering::Relaxed);
            target_height.store(height, Ordering::Relaxed);

            match bgra_slot.take_timeout(Duration::from_millis(8)) {
                Some(frame) => {
                    presented += 1;
                    if let Some(previous) = window.present(frame.bgra, frame.width, frame.height) {
                        let _ = recycle_bgra_tx.try_send(previous);
                    }
                }
                None if bgra_slot.is_closed() => break,
                None => {}
            }
        }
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
    stats.dropped_before_present = bgra_slot.dropped();
    print_video_stats(&stats);
    Ok(())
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

                match decoder.decode_recycled(&packet, &mut recycle) {
                    Ok(frames) => {
                        for frame in frames {
                            stats.decoded_frames += 1;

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

/// Scale + YUV->BGRA stage. Only ever converts the newest decoded frame.
fn convert_loop(
    decoded_slot: &LatestSlot<ffi::DecodedFrame>,
    bgra_slot: &LatestSlot<BgraFrame>,
    target_width: &AtomicU32,
    target_height: &AtomicU32,
    recycle_frame_tx: &mpsc::SyncSender<ffi::DecodedFrame>,
    recycle_bgra_rx: &mpsc::Receiver<Vec<u8>>,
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

        let (client_width, client_height) = (
            target_width.load(Ordering::Relaxed),
            target_height.load(Ordering::Relaxed),
        );
        let (width, height) = if client_width > 0 && client_height > 0 {
            (client_width, client_height)
        } else {
            (frame.width as u32, frame.height as u32)
        };

        let mut bgra = spare_bgra
            .take()
            .or_else(|| recycle_bgra_rx.try_recv().ok())
            .unwrap_or_default();
        let result =
            frame.to_bgra_scaled_into(width as usize, height as usize, &mut scratch, &mut bgra);
        let _ = recycle_frame_tx.try_send(frame);

        match result {
            Ok(()) => {
                converted += 1;
                if let Some(replaced) = bgra_slot.publish(BgraFrame {
                    bgra,
                    width,
                    height,
                }) {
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
}

fn drain(mut stream: TcpStream, label: &'static str) -> Result<()> {
    let mut packet = Vec::new();
    let mut packets = 0u64;
    let mut bytes = 0u64;

    while let Some(header) = protocol::read_header(&mut stream)? {
        let size = header.payload_size();
        if size > MAX_PACKET_SIZE {
            bail!("refusing {label} packet of {size} bytes");
        }
        packet.clear();
        let read = Read::by_ref(&mut stream)
            .take(u64::from(size))
            .read_to_end(&mut packet)
            .with_context(|| format!("truncated {label} packet"))?;
        if read != size as usize {
            bail!("truncated {label} packet ({read} of {size} bytes)");
        }
        packets += 1;
        bytes += u64::from(size);
    }

    println!(
        "{label}: {packets} packets, {:.2} MiB",
        bytes as f64 / (1024.0 * 1024.0)
    );
    Ok(())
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
