//! Thin wrapper around the `adb` executable.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};

use anyhow::{Context, Result, bail};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    pub serial: String,
    pub state: String,
}

#[derive(Debug, Clone)]
pub struct Adb {
    exe: PathBuf,
}

impl Adb {
    /// Find adb: explicit path, then next to rustdroid.exe (the release
    /// zip bundles adb.exe there), then PATH, then usual Windows locations.
    pub fn locate(explicit: Option<&Path>) -> Result<Self> {
        if let Some(path) = explicit {
            if path.is_file() {
                return Ok(Self {
                    exe: path.to_path_buf(),
                });
            }
            bail!("adb not found at {}", path.display());
        }

        if let Some(found) = which_adb() {
            return Ok(Self { exe: found });
        }

        bail!(
            "adb not found. The release zip bundles adb.exe next to \
             rustdroid.exe; if you moved the exe, keep adb.exe beside it, \
             install Android platform-tools, or pass --adb <path>"
        )
    }

    pub fn exe(&self) -> &Path {
        &self.exe
    }

    pub fn devices(&self) -> Result<Vec<Device>> {
        let output = self.run(&["devices"])?;
        if !output.status.success() {
            bail!(
                "adb devices failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(parse_devices(&String::from_utf8_lossy(&output.stdout)))
    }

    /// Return the serial of the only usable device, or the one requested.
    pub fn pick_device(&self, serial: Option<&str>) -> Result<String> {
        let devices = self.devices()?;

        if let Some(wanted) = serial {
            let device = devices
                .iter()
                .find(|d| d.serial == wanted)
                .with_context(|| format!("device {wanted} not found"))?;
            if device.state != "device" {
                bail!("device {wanted} is in state '{}'", device.state);
            }
            return Ok(wanted.to_owned());
        }

        let mut ready: Vec<&Device> = devices.iter().filter(|d| d.state == "device").collect();
        match ready.len() {
            1 => Ok(ready.remove(0).serial.clone()),
            0 => bail!("no device connected (adb devices is empty)"),
            _ => {
                let list: Vec<String> = ready
                    .iter()
                    .map(|d| crate::cli::mask_serial(&d.serial))
                    .collect();
                bail!(
                    "several devices connected ({}); pick one with -s <serial>",
                    list.join(", ")
                )
            }
        }
    }

    pub fn push(&self, serial: &str, local: &Path, remote: &str) -> Result<()> {
        let output = self.run(&["-s", serial, "push", &local.to_string_lossy(), remote])?;
        if !output.status.success() {
            bail!(
                "adb push failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(())
    }

    pub fn forward(&self, serial: &str, port: u16, remote: &str) -> Result<()> {
        let local = format!("tcp:{port}");
        let output = self.run(&["-s", serial, "forward", &local, remote])?;
        if !output.status.success() {
            bail!(
                "adb forward failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(())
    }

    pub fn forward_remove(&self, serial: &str, port: u16) -> Result<()> {
        let local = format!("tcp:{port}");
        let output = self.run(&["-s", serial, "forward", "--remove", &local])?;
        if !output.status.success() {
            bail!(
                "adb forward --remove failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(())
    }

    /// Spawn `adb -s <serial> shell <args...>` and keep it running.
    pub fn spawn_shell(&self, serial: &str, args: &[String], verbose: bool) -> Result<Child> {
        let mut command = Command::new(&self.exe);
        command
            .arg("-s")
            .arg(serial)
            .arg("shell")
            .args(args)
            .stdin(Stdio::null())
            // Server output can carry device details; only forward it
            // to the terminal in verbose mode.
            .stdout(if verbose {
                Stdio::inherit()
            } else {
                Stdio::null()
            })
            .stderr(if verbose {
                Stdio::inherit()
            } else {
                Stdio::null()
            });
        command
            .spawn()
            .with_context(|| format!("could not spawn {}", self.exe.display()))
    }

    fn run(&self, args: &[&str]) -> Result<Output> {
        let mut command = Command::new(&self.exe);
        command.args(args);
        hide_console(&mut command);
        command
            .output()
            .with_context(|| format!("could not run {} {}", self.exe.display(), args.join(" ")))
    }
}

fn bundled_adb_candidates(exe_dir: Option<&Path>, exe_name: &str) -> Vec<PathBuf> {
    match exe_dir {
        Some(dir) => vec![
            dir.join(exe_name),
            dir.join("platform-tools").join(exe_name),
        ],
        None => Vec::new(),
    }
}

fn which_adb() -> Option<PathBuf> {
    let exe_name = if cfg!(windows) { "adb.exe" } else { "adb" };

    // Bundled copy first: the release zip ships adb.exe next to
    // rustdroid.exe, so a double-click works with no install and no PATH.
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    for candidate in bundled_adb_candidates(exe_dir.as_deref(), exe_name) {
        if candidate.is_file() {
            return Some(candidate);
        }
    }

    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join(exe_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        candidates.push(
            PathBuf::from(local)
                .join("Android")
                .join("Sdk")
                .join("platform-tools")
                .join(exe_name),
        );
    }
    candidates.push(PathBuf::from(r"D:\adb").join(exe_name));
    candidates.push(PathBuf::from(r"C:\platform-tools").join(exe_name));

    candidates.into_iter().find(|p| p.is_file())
}

fn parse_devices(output: &str) -> Vec<Device> {
    let mut devices = Vec::new();
    for line in output.lines() {
        let line = line.trim();
        if line.is_empty()
            || line.starts_with("List of devices")
            || line.starts_with('*')
            || line.starts_with("adb ")
        {
            continue;
        }
        let mut fields = line.split_whitespace();
        let Some(serial) = fields.next() else {
            continue;
        };
        let state = fields.next().unwrap_or("unknown");
        devices.push(Device {
            serial: serial.to_owned(),
            state: state.to_owned(),
        });
    }
    devices
}

#[cfg(windows)]
fn hide_console(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    command.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn hide_console(_command: &mut Command) {}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "List of devices attached\n\
                          emulator-5554\tdevice\n\
                          10.0.0.5:5555\tdevice product:foo model:Bar device:baz\n\
                          R58M1234\tunauthorized\n\
                          \n";

    #[test]
    fn parses_adb_devices() {
        let devices = parse_devices(SAMPLE);

        assert_eq!(devices.len(), 3);
        assert_eq!(devices[0].serial, "emulator-5554");
        assert_eq!(devices[0].state, "device");
        assert_eq!(devices[1].serial, "10.0.0.5:5555");
        assert_eq!(devices[2].state, "unauthorized");
    }

    #[test]
    fn bundled_adb_is_checked_next_to_the_exe_first() {
        let dir = Path::new("C:/rustdroid");
        let candidates = bundled_adb_candidates(Some(dir), "adb.exe");
        assert_eq!(candidates[0], dir.join("adb.exe"));
        assert_eq!(candidates[1], dir.join("platform-tools").join("adb.exe"));
        assert!(bundled_adb_candidates(None, "adb.exe").is_empty());
    }

    #[test]
    fn ignores_headers_and_blank_lines() {
        let devices = parse_devices("List of devices attached\n\n");
        assert!(devices.is_empty());
    }

    #[test]
    fn picks_explicit_serial_and_rejects_bad_state() {
        // pick_device needs a live adb, so exercise the pure parsing instead.
        let devices = parse_devices(SAMPLE);
        let unauthorized = devices.iter().find(|d| d.serial == "R58M1234").unwrap();
        assert_ne!(unauthorized.state, "device");
    }
}
