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
    // Key names verified in upstream v5.0.1 Options.java
    // (case "stay_awake" / case "new_display"). UHID keyboard/mouse have
    // no server option: they are control-socket messages from the client.
    if args.stay_awake {
        command.push("stay_awake=true".to_owned());
    }
    if let Some(new_display) = args.new_display {
        command.push(format!("new_display={new_display}"));
    }
    if args.keep_active {
        command.push("keep_active=true".to_owned());
    }
    if args.no_vd_system_decorations {
        command.push("vd_system_decorations=false".to_owned());
    }
    command.push(format!("max_size={}", args.effective_max_size()));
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
    fn passes_stay_awake_and_new_display() {
        let command = build_shell_command(
            &args(&["-K", "-M", "--stay-awake", "--new-display=1920x1080/180"]),
            1,
        );
        assert!(command.contains(&"stay_awake=true".to_owned()));
        assert!(command.contains(&"new_display=1920x1080/180".to_owned()));

        // Absent by default; UHID adds no server option.
        let command = build_shell_command(&args(&["-K", "-M"]), 1);
        assert!(!command.iter().any(|a| a.starts_with("stay_awake")));
        assert!(!command.iter().any(|a| a.starts_with("new_display")));
        assert!(!command.iter().any(|a| a.contains("uhid")));

        let command =
            build_shell_command(&args(&["--keep-active", "--no-vd-system-decorations"]), 1);
        assert!(command.contains(&"keep_active=true".to_owned()));
        assert!(command.contains(&"vd_system_decorations=false".to_owned()));

        // Bare --new-display forwards the empty value (server defaults).
        let command = build_shell_command(&args(&["--new-display"]), 1);
        assert!(command.contains(&"new_display=".to_owned()));

        // Virtual display sessions are not capped by the 1024
        // mirroring default unless --max-size was explicit.
        let command = build_shell_command(&args(&["--new-display=1920x1080/180"]), 1);
        assert!(command.contains(&"max_size=1920".to_owned()));
        let command = build_shell_command(
            &args(&["--new-display=1920x1080/180", "--max-size", "1600"]),
            1,
        );
        assert!(command.contains(&"max_size=1600".to_owned()));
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
