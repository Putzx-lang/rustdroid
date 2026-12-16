mod adb;
mod cli;
mod ffi;
mod protocol;
mod server;
mod win32;
mod yuv;

use std::io::Read;
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::Child;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::Parser;

use adb::Adb;
use cli::Args;
use ffi::Decoder;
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

    let mut decoder = match (window.is_some(), video_codec) {
        (true, Codec::H264) => {
            Some(Decoder::new().context("could not start the H.264 decoder")?)
        }
        (true, other) => {
            println!(
                "decode : {} not wired up yet, streaming packets without a picture",
                other.name()
            );
            None
        }
        (false, _) => None,
    };

    read_video(video, args.duration, window.as_mut(), decoder.as_mut())
}

fn read_video(
    mut video: TcpStream,
    duration: Option<u64>,
    mut window: Option<&mut Window>,
    mut decoder: Option<&mut Decoder>,
) -> Result<()> {
    let start = Instant::now();
    let mut packet = Vec::new();
    let mut stats = VideoStats::default();

    loop {
        if let Some(seconds) = duration {
            if start.elapsed() >= Duration::from_secs(seconds) {
                break;
            }
        }

        if let Some(window) = window.as_deref_mut() {
            if !window.pump() {
                println!("window closed");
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
                    if client_resized { " (client resized)" } else { "" }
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
                packet.resize(size as usize, 0);
                video
                    .read_exact(&mut packet)
                    .context("truncated video packet")?;

                stats.packets += 1;
                stats.bytes += u64::from(size);
                stats.key_frames += u64::from(key_frame);
                stats.config_packets += u64::from(config);
                if let Some(pts) = pts {
                    stats.last_pts = pts;
                }

                let (Some(decoder), Some(window)) = (decoder.as_deref_mut(), window.as_deref_mut())
                else {
                    continue;
                };

                match decoder.decode(&packet) {
                    Ok(frames) => {
                        for frame in frames {
                            stats.decoded_frames += 1;
                            let bgra = frame.to_bgra()?;
                            if !window.present(bgra, frame.width as u32, frame.height as u32) {
                                println!("window closed");
                                print_video_stats(&stats);
                                return Ok(());
                            }
                        }
                    }
                    Err(err) => {
                        if stats.decode_errors == 0 {
                            eprintln!("decode: {err:#}");
                        }
                        stats.decode_errors += 1;
                    }
                }
            }
        }
    }

    print_video_stats(&stats);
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
        packet.resize(size as usize, 0);
        stream
            .read_exact(&mut packet)
            .with_context(|| format!("truncated {label} packet"))?;
        packets += 1;
        bytes += u64::from(size);
    }

    println!("{label}: {packets} packets, {:.2} MiB", bytes as f64 / (1024.0 * 1024.0));
    Ok(())
}

#[derive(Default)]
struct VideoStats {
    packets: u64,
    bytes: u64,
    key_frames: u64,
    config_packets: u64,
    decoded_frames: u64,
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
fn connect_first(port: u16) -> Result<TcpStream> {
    const ATTEMPTS: u32 = 100;
    let mut last_error = None;

    for attempt in 0..ATTEMPTS {
        match TcpStream::connect(("127.0.0.1", port)) {
            Ok(mut stream) => {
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
            Ok(stream) => return Ok(stream),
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
