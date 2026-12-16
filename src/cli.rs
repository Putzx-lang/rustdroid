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

fn parse_cursor_sensitivity(value: &str) -> Result<f32, String> {
    let sensitivity: f32 = value
        .parse()
        .map_err(|_| format!("invalid cursor sensitivity: {value}"))?;
    if !sensitivity.is_finite() || sensitivity <= 0.0 || sensitivity > 10.0 {
        return Err(format!("cursor sensitivity must be in (0, 10]: {value}"));
    }
    Ok(sensitivity)
}

fn parse_max_fps(value: &str) -> Result<f32, String> {
    let fps: f32 = value
        .parse()
        .map_err(|_| format!("invalid frame rate: {value}"))?;
    if !fps.is_finite() || fps < 0.0 {
        return Err(format!("frame rate must be >= 0: {value}"));
    }
    Ok(fps)
}

/// How keyboard input reaches the device, mirroring scrcpy's
/// `--keyboard` modes that this client implements.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Default)]
pub enum KeyboardMode {
    /// Inject keycodes / Unicode text (default).
    #[default]
    Sdk,
    /// Virtual physical HID keyboard via UHID (`-K` in scrcpy).
    Uhid,
}

/// How mouse input reaches the device, mirroring scrcpy's `--mouse`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Default)]
pub enum MouseMode {
    /// Inject touch/scroll at the cursor position (default).
    #[default]
    Sdk,
    /// Virtual physical HID mouse via UHID (`-M` in scrcpy): relative
    /// motion, real Android pointer.
    Uhid,
}

/// A `--new-display` request: virtual display size and/or density.
/// Both may be absent, in which case the server uses the main display's
/// size and density (upstream `parseNewDisplay` semantics).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NewDisplay {
    pub width: Option<u16>,
    pub height: Option<u16>,
    pub dpi: Option<u16>,
}

impl std::fmt::Display for NewDisplay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let (Some(width), Some(height)) = (self.width, self.height) {
            write!(f, "{width}x{height}")?;
        }
        if let Some(dpi) = self.dpi {
            write!(f, "/{dpi}")?;
        }
        Ok(())
    }
}

/// Parse `1920x1080`, `1920x1080/180`, `/180`, or `` (server defaults),
/// the same shapes upstream scrcpy accepts.
pub fn parse_new_display(value: &str) -> Result<NewDisplay, String> {
    let invalid = || {
        format!(
            "invalid new display: {value:?} (expected WIDTHxHEIGHT, WIDTHxHEIGHT/DPI, or /DPI, e.g. 1920x1080/180)"
        )
    };
    if value.is_empty() {
        return Ok(NewDisplay::default());
    }
    let mut parts = value.split('/');
    let size_part = parts.next().unwrap_or("");
    let dpi_part = parts.next();
    if parts.next().is_some() {
        return Err(invalid());
    }
    let (width, height) = if size_part.is_empty() {
        (None, None)
    } else {
        let (w, h) = size_part.split_once('x').ok_or_else(invalid)?;
        let width: u16 = w.parse().map_err(|_| invalid())?;
        let height: u16 = h.parse().map_err(|_| invalid())?;
        if width == 0 || height == 0 {
            return Err(invalid());
        }
        (Some(width), Some(height))
    };
    let dpi = match dpi_part {
        None => None,
        Some(part) => {
            let dpi: u16 = part.parse().map_err(|_| invalid())?;
            if dpi == 0 {
                return Err(invalid());
            }
            Some(dpi)
        }
    };
    if width.is_none() && dpi.is_none() {
        return Err(invalid());
    }
    Ok(NewDisplay { width, height, dpi })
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
    /// With --new-display and no explicit --max-size, the virtual
    /// display size is used instead of the 1024 default, so the
    /// session is not silently capped below the requested display.
    #[arg(long)]
    pub max_size: Option<u16>,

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

    /// Keyboard input mode: sdk (inject, default) or uhid (virtual
    /// physical HID keyboard, like scrcpy --keyboard=uhid).
    #[arg(long, value_enum, default_value_t = KeyboardMode::Sdk)]
    pub keyboard: KeyboardMode,

    /// Same as --keyboard=uhid (scrcpy -K).
    #[arg(short = 'K', conflicts_with = "keyboard")]
    pub keyboard_uhid: bool,

    /// Mouse input mode: sdk (inject touch, default) or uhid (virtual
    /// physical HID mouse with relative motion and a real Android
    /// pointer, like scrcpy --mouse=uhid). In UHID mode click the
    /// picture to capture the mouse; Ctrl+Alt releases it.
    #[arg(long, value_enum, default_value_t = MouseMode::Sdk)]
    pub mouse: MouseMode,

    /// Same as --mouse=uhid (scrcpy -M).
    #[arg(short = 'M', conflicts_with = "mouse")]
    pub mouse_uhid: bool,

    /// Keep the device awake while plugged in (scrcpy --stay-awake).
    /// Forwarded to the server as stay_awake=true; the device restores
    /// its previous setting when the session ends.
    #[arg(short = 'w', long)]
    pub stay_awake: bool,

    /// Create a new virtual display instead of mirroring the physical
    /// one (scrcpy --new-display), e.g. --new-display=1920x1080/180.
    /// Without a value the server uses the main display size/density.
    /// Experimental: some devices (including the POCO this was tested
    /// on with upstream scrcpy) show a black screen for virtual
    /// displays. Not the default.
    #[arg(
        long,
        value_parser = parse_new_display,
        num_args = 0..=1,
        default_missing_value = "",
        require_equals = false
    )]
    pub new_display: Option<NewDisplay>,

    /// Start an Android app by package name on connect (scrcpy
    /// --start-app), e.g. --start-app=com.android.settings. Useful
    /// with --new-display: some devices have no launcher on virtual
    /// displays and show a black screen until an app is started.
    #[arg(long)]
    pub start_app: Option<String>,

    /// Keep the device active by simulating user activity (scrcpy
    /// --keep-active); prevents virtual displays sleeping from
    /// inactivity. Forwarded as keep_active=true.
    #[arg(long)]
    pub keep_active: bool,

    /// Disable system decorations on the virtual display (scrcpy
    /// --no-vd-system-decorations). Combine with --start-app.
    #[arg(long)]
    pub no_vd_system_decorations: bool,

    /// Do not draw the client-side synthetic cursor in UHID mouse
    /// mode. The overlay exists because on some Xiaomi/POCO devices
    /// the Android pointer never becomes visible in UHID mode even
    /// though motion works; disable it if your device shows the
    /// real pointer.
    #[arg(long)]
    pub no_cursor_overlay: bool,

    /// Calibration for the synthetic cursor overlay: how far the
    /// drawn cursor moves per mouse count, relative to the session
    /// size. Android pointer speed/acceleration is not observable
    /// from the client, so the estimate drifts; lower this if the
    /// overlay runs ahead of the real pointer, raise it if it lags.
    /// Ctrl+Shift+R recenters the overlay while captured.
    #[arg(long, default_value_t = 1.0, value_parser = parse_cursor_sensitivity)]
    pub cursor_sensitivity: f32,
}

impl Args {
    pub fn keyboard_mode(&self) -> KeyboardMode {
        if self.keyboard_uhid {
            KeyboardMode::Uhid
        } else {
            self.keyboard
        }
    }

    /// Effective max_size sent to the server. An explicit --max-size
    /// always wins. Without one, --new-display uses its own longest
    /// side (or unlimited for a bare --new-display, whose size the
    /// server picks) instead of the 1024 mirroring default.
    pub fn effective_max_size(&self) -> u16 {
        if let Some(max_size) = self.max_size {
            return max_size;
        }
        match self.new_display {
            Some(display) => match (display.width, display.height) {
                (Some(width), Some(height)) => width.max(height),
                _ => 0,
            },
            None => DEFAULT_MAX_SIZE,
        }
    }

    pub fn mouse_mode(&self) -> MouseMode {
        if self.mouse_uhid {
            MouseMode::Uhid
        } else {
            self.mouse
        }
    }

    /// Reject combinations that cannot work, before touching the device.
    pub fn validate(&self) -> Result<(), String> {
        let uhid =
            self.keyboard_mode() == KeyboardMode::Uhid || self.mouse_mode() == MouseMode::Uhid;
        if uhid && self.no_control {
            return Err("-K/-M (UHID input) need the control socket; drop --no-control".to_owned());
        }
        if uhid && self.no_window {
            return Err("-K/-M (UHID input) need the window; drop --no-window".to_owned());
        }
        if let Some(package) = &self.start_app {
            if package.is_empty()
                || package.len() > 255
                || !package
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_')
            {
                return Err(format!("invalid --start-app package name: {package:?}"));
            }
            if self.no_control {
                return Err("--start-app needs the control socket; drop --no-control".to_owned());
            }
        }
        if self.keyboard_mode() == KeyboardMode::Uhid && self.raw_keys {
            return Err(
                "--raw-keys conflicts with UHID keyboard (-K): UHID already sends physical keys"
                    .to_owned(),
            );
        }
        Ok(())
    }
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
        assert_eq!(args.effective_max_size(), 1024);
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

        assert_eq!(args.max_size, None);
        assert_eq!(args.effective_max_size(), DEFAULT_MAX_SIZE);
        assert_eq!(args.video_bit_rate, DEFAULT_VIDEO_BIT_RATE);
        assert_eq!(args.max_fps, DEFAULT_MAX_FPS);
    }

    #[test]
    fn zero_means_unlimited_and_fractional_fps_parses() {
        let args = Args::parse_from(["rustdroid", "--max-size", "0", "--max-fps", "29.97"]);
        assert_eq!(args.max_size, Some(0));
        assert_eq!(args.effective_max_size(), 0);
        assert!((args.max_fps - 29.97).abs() < f32::EPSILON);

        assert!(Args::try_parse_from(["rustdroid", "--max-fps", "-30"]).is_err());
    }

    #[test]
    fn uhid_aliases_and_long_forms() {
        let args = Args::parse_from(["rustdroid", "-K", "-M", "--stay-awake"]);
        assert_eq!(args.keyboard_mode(), KeyboardMode::Uhid);
        assert_eq!(args.mouse_mode(), MouseMode::Uhid);
        assert!(args.stay_awake);
        assert!(args.validate().is_ok());

        let args = Args::parse_from(["rustdroid", "--keyboard=uhid", "--mouse=uhid", "-w"]);
        assert_eq!(args.keyboard_mode(), KeyboardMode::Uhid);
        assert_eq!(args.mouse_mode(), MouseMode::Uhid);
        assert!(args.stay_awake);

        // Defaults stay on the inject path.
        let args = Args::parse_from(["rustdroid"]);
        assert_eq!(args.keyboard_mode(), KeyboardMode::Sdk);
        assert_eq!(args.mouse_mode(), MouseMode::Sdk);
        assert!(!args.stay_awake);
        assert_eq!(args.new_display, None);

        // -K together with an explicit mode is a conflict.
        assert!(Args::try_parse_from(["rustdroid", "-K", "--keyboard=sdk"]).is_err());
        assert!(Args::try_parse_from(["rustdroid", "--keyboard=aoa"]).is_err());
    }

    #[test]
    fn uhid_validation_rejects_impossible_combinations() {
        let args = Args::parse_from(["rustdroid", "-K", "--no-control"]);
        assert!(args.validate().is_err());
        let args = Args::parse_from(["rustdroid", "-M", "--no-window"]);
        assert!(args.validate().is_err());
        let args = Args::parse_from(["rustdroid", "-K", "--raw-keys"]);
        assert!(args.validate().is_err());
        // Mouse UHID alone with raw keys (SDK keyboard) is fine.
        let args = Args::parse_from(["rustdroid", "-M", "--raw-keys"]);
        assert!(args.validate().is_ok());
    }

    #[test]
    fn parses_start_app_and_virtual_display_helpers() {
        let args = Args::parse_from([
            "rustdroid",
            "--new-display=1920x1080/180",
            "--start-app=com.android.settings",
            "--keep-active",
            "--no-vd-system-decorations",
        ]);
        assert_eq!(args.start_app.as_deref(), Some("com.android.settings"));
        assert!(args.keep_active);
        assert!(args.no_vd_system_decorations);
        assert!(args.validate().is_ok());
        let args = Args::parse_from(["rustdroid", "--start-app=bad package!"]);
        assert!(args.validate().is_err());
        let args = Args::parse_from(["rustdroid", "--start-app=com.example", "--no-control"]);
        assert!(args.validate().is_err());
    }

    #[test]
    fn parses_new_display_shapes() {
        let args = Args::parse_from(["rustdroid", "--new-display=1920x1080/180"]);
        assert_eq!(
            args.new_display,
            Some(NewDisplay {
                width: Some(1920),
                height: Some(1080),
                dpi: Some(180)
            })
        );
        assert_eq!(args.new_display.unwrap().to_string(), "1920x1080/180");

        let args = Args::parse_from(["rustdroid", "--new-display=1920x1080"]);
        assert_eq!(args.new_display.unwrap().to_string(), "1920x1080");

        let args = Args::parse_from(["rustdroid", "--new-display=/240"]);
        assert_eq!(args.new_display.unwrap().to_string(), "/240");

        // Bare flag: server defaults, and following flags still parse.
        let args = Args::parse_from(["rustdroid", "--new-display", "-K", "-M", "--stay-awake"]);
        assert_eq!(args.new_display, Some(NewDisplay::default()));
        assert_eq!(args.new_display.unwrap().to_string(), "");
        assert_eq!(args.keyboard_mode(), KeyboardMode::Uhid);

        for bad in [
            "1920",
            "0x1080",
            "1920x0",
            "1920x1080/0",
            "1920x1080/180/2",
            "x1080",
            "/",
        ] {
            assert!(
                Args::try_parse_from(["rustdroid", &format!("--new-display={bad}")]).is_err(),
                "should reject {bad}"
            );
        }
    }
    #[test]
    fn new_display_not_capped_by_default_max_size() {
        // No explicit --max-size: session follows the virtual display.
        let args = Args::parse_from(["rustdroid", "--new-display=1920x1080/180"]);
        assert_eq!(args.effective_max_size(), 1920);
        // Bare --new-display: server picks the size, do not cap it.
        let args = Args::parse_from(["rustdroid", "--new-display"]);
        assert_eq!(args.effective_max_size(), 0);
        let args = Args::parse_from(["rustdroid", "--new-display=/240"]);
        assert_eq!(args.effective_max_size(), 0);
        // Explicit --max-size always wins, even below the display.
        let args = Args::parse_from([
            "rustdroid",
            "--new-display=1920x1080/180",
            "--max-size",
            "1024",
        ]);
        assert_eq!(args.effective_max_size(), 1024);
        let args = Args::parse_from([
            "rustdroid",
            "--new-display=1920x1080/180",
            "--max-size",
            "1600",
        ]);
        assert_eq!(args.effective_max_size(), 1600);
    }

    #[test]
    fn cursor_overlay_flags() {
        let args = Args::parse_from(["rustdroid", "-M"]);
        assert!(!args.no_cursor_overlay);
        assert_eq!(args.cursor_sensitivity, 1.0);
        let args = Args::parse_from([
            "rustdroid",
            "-M",
            "--no-cursor-overlay",
            "--cursor-sensitivity=0.7",
        ]);
        assert!(args.no_cursor_overlay);
        assert!((args.cursor_sensitivity - 0.7).abs() < f32::EPSILON);
        for bad in ["0", "-1", "11", "abc"] {
            assert!(
                Args::try_parse_from(["rustdroid", &format!("--cursor-sensitivity={bad}")])
                    .is_err(),
                "should reject {bad}"
            );
        }
    }
}
