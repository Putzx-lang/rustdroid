//! Command-line arguments for rustdroid.
//!
//! Only the options needed by milestone 1 are implemented. The full scrcpy
//! option set is tracked in `replica/features.csv`.

use std::path::PathBuf;

use clap::Parser;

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
    #[arg(long)]
    pub max_size: Option<u16>,

    /// Video bit rate in bits per second.
    #[arg(long)]
    pub video_bit_rate: Option<u32>,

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
        assert_eq!(args.max_size, Some(1024));
        assert_eq!(args.video_bit_rate, Some(8_000_000));
        assert!(!args.no_audio);
    }

    #[test]
    fn defaults_to_audio_and_control_enabled() {
        let args = Args::parse_from(["rustdroid"]);

        assert!(!args.no_audio);
        assert!(!args.no_control);
        assert_eq!(args.duration, None);
    }
}
