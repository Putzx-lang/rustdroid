//! Launching `scrcpy-server` on the device.
//!
//! The argument list mirrors `execute_server()` in upstream
//! `app/src/server.c` (v5.0.1). Unlike upstream, the video size/bit-rate/fps
//! caps are always emitted explicitly: scrcpy-server's own defaults
//! (verified in `Options.java` at tag v5.0.1: `maxSize = 0`,
//! `videoBitRate = 8000000`, `maxFps = 0`) mean full device resolution at
//! panel refresh rate, which is exactly what saturates a weak laptop and
//! turns into queueing delay. Our defaults live in `cli.rs`.

use crate::cli::Args;

/// Version reported by the bundled server jar.
pub const SERVER_VERSION: &str = "5.0.1";

/// Location the jar is pushed to inside the device.
pub const DEVICE_SERVER_PATH: &str = "/data/local/tmp/scrcpy-server.jar";

/// The bundled `scrcpy-server.jar`, relative to the project root.
pub const SERVER_JAR_NAME: &str = "scrcpy-server.jar";

/// Abstract socket name, matching `DesktopConnection.getSocketName()`.
pub fn socket_name(scid: u32) -> String {
    format!("scrcpy_{scid:08x}")
}

/// A random 31-bit session id, as required by the server.
pub fn random_scid() -> u32 {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(1);
    (nanos & 0x7fff_ffff) | 1
}

/// Build the argument list passed to `adb shell`.
///
/// Result shape:
/// `CLASSPATH=... app_process / com.genymobile.scrcpy.Server <ver> scid=... ...`
pub fn build_shell_command(args: &Args, scid: u32) -> Vec<String> {
    let mut command = vec![
        format!("CLASSPATH={DEVICE_SERVER_PATH}"),
        "app_process".to_owned(),
        "/".to_owned(),
        "com.genymobile.scrcpy.Server".to_owned(),
        SERVER_VERSION.to_owned(),
        format!("scid={scid:08x}"),
        "log_level=info".to_owned(),
        "tunnel_forward=true".to_owned(),
    ];

    if args.no_audio {
        command.push("audio=false".to_owned());
    }
    if args.no_control {
        command.push("control=false".to_owned());
    }
    command.push(format!("max_size={}", args.max_size));
    command.push(format!("video_bit_rate={}", args.video_bit_rate));
    command.push(format!("max_fps={}", format_max_fps(args.max_fps)));

    command
}

/// `max_fps` is a float server-side (`Float.parseFloat`); emit whole rates
/// without a decimal point so logs stay readable.
fn format_max_fps(max_fps: f32) -> String {
    if max_fps.fract() == 0.0 {
        format!("{}", max_fps as i64)
    } else {
        format!("{max_fps}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn args(extra: &[&str]) -> Args {
        let mut argv = vec!["rustdroid"];
        argv.extend_from_slice(extra);
        Args::parse_from(argv)
    }

    #[test]
    fn builds_app_process_command() {
        let command = build_shell_command(&args(&[]), 0x0abc_1234);

        assert_eq!(command[0], "CLASSPATH=/data/local/tmp/scrcpy-server.jar");
        assert_eq!(command[1], "app_process");
        assert_eq!(command[2], "/");
        assert_eq!(command[3], "com.genymobile.scrcpy.Server");
        assert_eq!(command[4], "5.0.1");
        assert_eq!(command[5], "scid=0abc1234");
        assert!(command.contains(&"tunnel_forward=true".to_owned()));
        assert!(!command.iter().any(|a| a == "audio=false"));
        assert!(!command.iter().any(|a| a == "control=false"));
        // Low-latency caps are always explicit (see cli.rs defaults).
        assert!(command.contains(&"max_size=1024".to_owned()));
        assert!(command.contains(&"video_bit_rate=4000000".to_owned()));
        assert!(command.contains(&"max_fps=60".to_owned()));
    }

    #[test]
    fn passes_limit_options() {
        let command = build_shell_command(
            &args(&[
                "--no-audio",
                "--no-control",
                "--max-size",
                "1024",
                "--video-bit-rate",
                "4000000",
            ]),
            1,
        );

        assert!(command.contains(&"audio=false".to_owned()));
        assert!(command.contains(&"control=false".to_owned()));
        assert!(command.contains(&"max_size=1024".to_owned()));
        assert!(command.contains(&"video_bit_rate=4000000".to_owned()));
        assert!(command.contains(&"scid=00000001".to_owned()));
    }

    #[test]
    fn passes_unlimited_and_fractional_fps() {
        let command = build_shell_command(&args(&["--max-size", "0", "--max-fps", "29.97"]), 1);

        assert!(command.contains(&"max_size=0".to_owned()));
        assert!(command.contains(&"max_fps=29.97".to_owned()));
        assert_eq!(format_max_fps(0.0), "0");
        assert_eq!(format_max_fps(60.0), "60");
    }

    #[test]
    fn generates_socket_name() {
        assert_eq!(socket_name(0x1234_abcd), "scrcpy_1234abcd");
        assert_eq!(socket_name(0), "scrcpy_00000000");
    }

    #[test]
    fn random_scid_is_31_bit_and_nonzero() {
        for _ in 0..100 {
            let scid = random_scid();
            assert!(scid <= 0x7fff_ffff);
            assert_ne!(scid, 0);
        }
    }
}
