//! Command-line arguments for rustdroid.
//!
//! Only the options needed by milestone 1 are implemented. The full scrcpy
//! option set is tracked in `replica/features.csv`.

use std::path::PathBuf;

use clap::{Parser, ValueEnum};

/// Low-latency defaults tuned for a weak laptop; all overridable on the CLI.
/// See the field docs on [`Args`] for the reasoning.
pub const DEFAULT_MAX_SIZE: u16 = 1024;
pub const DEFAULT_VIDEO_BIT_RATE: u32 = 4_000_000;
pub const DEFAULT_MAX_FPS: f32 = 60.0;

fn parse_max_fps(value: &str) -> Result<f32, String> {
    let fps: f32 = value
        .parse()
        .map_err(|_| format!("invalid frame rate: {value}"))?;
    if !fps.is_finite() || fps < 0.0 {
        return Err(format!("frame rate must be >= 0: {value}"));
    }
    Ok(fps)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Renderer {
    /// Direct3D 11 if available, GDI otherwise.
    Auto,
    /// Force Direct3D 11 (fail if unavailable).
    Gpu,
    /// Force the CPU/GDI renderer.
    Gdi,
}

#[derive(Debug, Parser)]
#[command(
    name = "rustdroid",
    version,
    about = "Android screen mirroring and control over ADB",
    long_about = None,
)]
pub struct Args {
    /// Device serial (adb serial). Required when several devices are connected.
    #[arg(short = 's', long)]
    pub serial: Option<String>,

    /// Path to the adb executable.
    #[arg(long)]
    pub adb: Option<PathBuf>,

    /// Maximum video dimension (both width and height are bounded).
    ///
    /// The default caps a 1080x2400 phone at 460x1024: a quarter of the
    /// pixels to decode, scale, convert and blit on the PC, which is the
    /// single biggest latency lever on a weak laptop. `0` means unlimited
    /// (the scrcpy-server default, i.e. full device resolution).
    #[arg(long, default_value_t = DEFAULT_MAX_SIZE)]
    pub max_size: u16,

    /// Video bit rate in bits per second.
    ///
    /// Default 4 Mbit/s (scrcpy-server defaults to 8 Mbit/s at full
    /// resolution). At the default capped size this is generous per pixel
    /// while halving the bytes that can queue up in the adb tunnel.
    #[arg(long, default_value_t = DEFAULT_VIDEO_BIT_RATE)]
    pub video_bit_rate: u32,

    /// Maximum video frame rate.
    ///
    /// Default 60: phones with 90/120 Hz panels otherwise make the PC decode
    /// and convert frames it cannot even display. Lower it (e.g. 30) on a
    /// very weak machine; `0` means unlimited.
    #[arg(long, default_value_t = DEFAULT_MAX_FPS, value_parser = parse_max_fps)]
    pub max_fps: f32,

    /// Disable audio forwarding.
    #[arg(long)]
    pub no_audio: bool,

    /// Disable device control (control socket is not opened).
    #[arg(long)]
    pub no_control: bool,

    /// Fixed local TCP port for the adb forward tunnel.
    #[arg(long)]
    pub port: Option<u16>,

    /// Disable the video window (decode and count only).
    #[arg(long)]
    pub no_window: bool,

    /// Stop after this many seconds (mostly for diagnostics).
    #[arg(long)]
    pub duration: Option<u64>,

    /// Renderer: auto (GPU with GDI fallback), gpu, or gdi.
    ///
    /// The GPU renderer uploads YUV planes and converts in a shader, so the
    /// CPU neither scales nor color-converts. GDI is the old CPU path.
    #[arg(long, value_enum, default_value_t = Renderer::Auto)]
    pub renderer: Renderer,

    /// Present without waiting for vsync (lower latency, possible tearing).
    ///
    /// Default is vsync with at most one queued frame: stable pacing for a
    /// small latency cost. Try this if delay matters more than tearing.
    #[arg(long)]
    pub no_vsync: bool,

    /// Send letters/digits as raw Android keycodes instead of Unicode text.
    ///
    /// Better for games that need key hold; worse for typing with layouts
    /// or accents.
    #[arg(long)]
    pub raw_keys: bool,

    /// Target audio queued in the WASAPI device buffer, in milliseconds.
    ///
    /// This is the main audio-latency knob: samples wait roughly this long
    /// in the device buffer before reaching the speakers. Default 30 ms
    /// (about one Opus packet plus one device period of headroom). Lower
    /// it toward 20 for less delay at some underrun risk on a busy
    /// machine; raise it if audio crackles.
    #[arg(long, default_value_t = 30)]
    pub audio_buffer_ms: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_serial_and_limits() {
        let args = Args::parse_from([
            "rustdroid",
            "--serial",
            "emulator-5554",
            "--max-size",
            "1024",
            "--video-bit-rate",
            "8000000",
        ]);

        assert_eq!(args.serial.as_deref(), Some("emulator-5554"));
        assert_eq!(args.max_size, 1024);
        assert_eq!(args.video_bit_rate, 8_000_000);
        assert!(!args.no_audio);
    }

    #[test]
    fn defaults_to_audio_and_control_enabled() {
        let args = Args::parse_from(["rustdroid"]);

        assert!(!args.no_audio);
        assert!(!args.no_control);
        assert_eq!(args.duration, None);
    }

    #[test]
    fn defaults_are_low_latency() {
        let args = Args::parse_from(["rustdroid"]);

        assert_eq!(args.max_size, DEFAULT_MAX_SIZE);
        assert_eq!(args.video_bit_rate, DEFAULT_VIDEO_BIT_RATE);
        assert_eq!(args.max_fps, DEFAULT_MAX_FPS);
    }

    #[test]
    fn zero_means_unlimited_and_fractional_fps_parses() {
        let args = Args::parse_from(["rustdroid", "--max-size", "0", "--max-fps", "29.97"]);
        assert_eq!(args.max_size, 0);
        assert!((args.max_fps - 29.97).abs() < f32::EPSILON);

        assert!(Args::try_parse_from(["rustdroid", "--max-fps", "-30"]).is_err());
    }
}
