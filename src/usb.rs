//! One-click fix for USB flashing permissions inside WSL2.
//!
//! The user-facing mechanism is the `espfix` alias appended to `~/.bashrc`:
//!
//! ```text
//! alias espfix='sudo chmod 666 /dev/ttyUSB* /dev/ttyACM* 2>/dev/null'
//! ```
//!
//! The plugin also runs the same permission fix non-interactively before every
//! flash: `chmod 666` directly, then `sudo -n chmod`. When sudo needs a
//! password it opens a terminal running `espfix` so the user can type it.

use openidea_plugin::{Error, Project, host};
use serde::Serialize;

/// Written verbatim into `~/.bashrc`.
pub const ALIAS_LINE: &str =
    "alias espfix='sudo chmod 666 /dev/ttyUSB* /dev/ttyACM* 2>/dev/null'";
const ALIAS_MARKER: &str =
    "# esp-idf plugin: run `espfix` before flashing to make /dev/ttyUSB* writable";

pub const TERMINAL_KEY: &str = "esp-idf-usb-fix";
pub const TERMINAL_TITLE: &str = "ESP-IDF: 修复 USB 串口权限 (espfix)";

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UsbDevice {
    pub device: String,
    pub writable: bool,
}

#[derive(Clone, Debug, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UsbState {
    /// Whether `~/.bashrc` already defines `alias espfix=…`.
    pub alias_present: bool,
    pub devices: Vec<UsbDevice>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApplyOutcome {
    /// No `/dev/ttyUSB*` or `/dev/ttyACM*` exists in WSL2.
    NoDevices,
    /// All existing devices were already writable by the current user.
    AlreadyWritable,
    /// The permission fix ran and every device is now writable.
    Fixed,
    /// sudo requires a password (or failed); permissions are unchanged.
    NeedsPassword,
}

/// Result of the pre-flash check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FlashPrep {
    /// Ports are writable (or there is nothing the plugin can fix).
    Ready,
    /// No USB serial device present; let `idf.py flash` report it.
    NoDevice,
    /// These devices are still not writable and sudo wants a password.
    NeedsPassword(Vec<String>),
}

/// Appends the `espfix` alias to `~/.bashrc` if it is not there yet. Returns
/// `Ok(true)` when the line was added, `Ok(false)` when it already existed.
pub fn ensure_alias(project: &Project) -> Result<bool, Error> {
    let script = format!(
        r#"rc="$HOME/.bashrc"
if [ -f "$rc" ] && grep -Fq "alias espfix=" "$rc" 2>/dev/null; then echo exists; exit 0; fi
mkdir -p "$HOME" 2>/dev/null || true
if printf '\n%s\n%s\n' {marker} {alias} >> "$rc" 2>/dev/null; then echo added; exit 0; fi
echo error; exit 1"#,
        marker = crate::env::sh_quote(ALIAS_MARKER),
        alias = crate::env::sh_quote(ALIAS_LINE),
    );
    let out = crate::env::probe(project, &script)
        .map_err(|e| Error::Failed(format!("写入 ~/.bashrc 失败：{e}")))?;
    match out.trim() {
        "added" => Ok(true),
        "exists" => Ok(false),
        other => Err(Error::Failed(format!("写入 ~/.bashrc 失败：{other}"))),
    }
}

const SCAN_SCRIPT: &str = r#"rc="$HOME/.bashrc"
if [ -f "$rc" ] && grep -Fq "alias espfix=" "$rc" 2>/dev/null; then printf 'alias|1\n'; else printf 'alias|0\n'; fi
for d in /dev/ttyUSB* /dev/ttyACM*; do
  [ -c "$d" ] || continue
  if [ -w "$d" ]; then w=1; else w=0; fi
  printf '%s|%s\n' "$d" "$w"
done
exit 0"#;

/// Parses [`SCAN_SCRIPT`] output (`alias|0/1` plus `<device>|0/1` lines).
pub fn parse_scan(stdout: &str) -> UsbState {
    let mut state = UsbState::default();
    for line in stdout.lines() {
        let Some((key, val)) = line.trim().split_once('|') else { continue };
        if key == "alias" {
            state.alias_present = val == "1";
        } else if key.starts_with("/dev/") {
            state.devices.push(UsbDevice { device: key.to_string(), writable: val == "1" });
        }
    }
    state
}

/// Scans `~/.bashrc` and `/dev/ttyUSB*`, `/dev/ttyACM*` on the project machine.
pub fn scan(project: &Project) -> UsbState {
    crate::env::probe(project, SCAN_SCRIPT).map(|s| parse_scan(&s)).unwrap_or_default()
}

const APPLY_SCRIPT: &str = r#"devs=()
for d in /dev/ttyUSB* /dev/ttyACM*; do
  [ -c "$d" ] && devs+=("$d")
done
if [ ${#devs[@]} -eq 0 ]; then echo none; exit 0; fi
all_ok() {
  for d in "${devs[@]}"; do [ -w "$d" ] || return 1; done
  return 0
}
if all_ok; then echo already; exit 0; fi
chmod 666 "${devs[@]}" 2>/dev/null || true
if all_ok; then echo fixed; exit 0; fi
if command -v sudo >/dev/null 2>&1 && sudo -n true 2>/dev/null; then
  sudo -n chmod 666 "${devs[@]}" >/dev/null 2>&1 || true
  if all_ok; then echo fixed; exit 0; fi
fi
echo need-password"#;

/// Parses [`APPLY_SCRIPT`] output.
pub fn parse_apply(stdout: &str) -> ApplyOutcome {
    match stdout.trim() {
        "none" => ApplyOutcome::NoDevices,
        "already" => ApplyOutcome::AlreadyWritable,
        "fixed" => ApplyOutcome::Fixed,
        _ => ApplyOutcome::NeedsPassword,
    }
}

/// Runs the same `chmod 666 /dev/ttyUSB* /dev/ttyACM*` that `espfix` performs,
/// without blocking on a password prompt.
pub fn apply_now(project: &Project) -> Result<ApplyOutcome, Error> {
    let out = crate::env::probe(project, APPLY_SCRIPT)?;
    Ok(parse_apply(&out))
}

/// Pre-flash hook: ensures the alias exists, then makes the ports writable.
/// `port` is the explicitly selected device (from `-p`), if any.
pub fn prepare_flash(project: &Project, port: Option<&str>) -> FlashPrep {
    let _ = ensure_alias(project); // idempotent, best effort

    let before = scan(project);
    if before.devices.is_empty() {
        return FlashPrep::NoDevice;
    }
    let target_ok = |st: &UsbState| -> bool {
        match port {
            Some(p) => match st.devices.iter().find(|d| d.device == p) {
                Some(d) => d.writable,
                // selected port not present: let idf.py produce its own error
                None => true,
            },
            None => st.devices.iter().all(|d| d.writable),
        }
    };
    if target_ok(&before) {
        return FlashPrep::Ready;
    }

    let outcome = match apply_now(project) {
        Ok(o) => o,
        // cannot probe/fix: let idf.py surface its own permission error
        Err(_) => return FlashPrep::Ready,
    };
    if matches!(outcome, ApplyOutcome::NoDevices) {
        return FlashPrep::NoDevice;
    }
    let after = scan(project);
    if target_ok(&after) {
        return FlashPrep::Ready;
    }
    let blocked: Vec<String> =
        after.devices.iter().filter(|d| !d.writable).map(|d| d.device.clone()).collect();
    if blocked.is_empty() {
        FlashPrep::Ready
    } else {
        FlashPrep::NeedsPassword(blocked)
    }
}

/// Opens a terminal that runs `espfix` so the user can type the sudo password.
pub fn open_fix_terminal(_project: &Project) -> Result<(), Error> {
    let script = r#"shopt -s expand_aliases 2>/dev/null
alias espfix='sudo chmod 666 /dev/ttyUSB* /dev/ttyACM* 2>/dev/null'
espfix
rc=$?
echo
if [ $rc -eq 0 ]; then
  echo '[ESP-IDF] USB 串口权限已修复，可以回到仪表盘继续烧录了。'
else
  echo "[ESP-IDF] espfix 失败（退出码 $rc）。"
fi
read -r -p '按回车关闭此终端…' _"#;
    let cmd = host::Command::new("bash").arg("-ic").arg(script);
    host::open_terminal_session(TERMINAL_KEY, TERMINAL_TITLE, &cmd)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alias_line_is_the_requested_one() {
        assert_eq!(ALIAS_LINE, "alias espfix='sudo chmod 666 /dev/ttyUSB* /dev/ttyACM* 2>/dev/null'");
    }

    #[test]
    fn parses_scan_output() {
        let st = parse_scan("alias|1\n/dev/ttyUSB0|0\n/dev/ttyACM0|1\nnoise\n");
        assert!(st.alias_present);
        assert_eq!(st.devices.len(), 2);
        assert_eq!(st.devices[0], UsbDevice { device: "/dev/ttyUSB0".into(), writable: false });
        assert_eq!(st.devices[1], UsbDevice { device: "/dev/ttyACM0".into(), writable: true });
    }

    #[test]
    fn parses_scan_empty_and_missing_alias() {
        let st = parse_scan("alias|0\n");
        assert!(!st.alias_present);
        assert!(st.devices.is_empty());
        let st = parse_scan("");
        assert!(!st.alias_present);
        assert!(st.devices.is_empty());
    }

    #[test]
    fn parses_apply_outcomes() {
        assert_eq!(parse_apply("none\n"), ApplyOutcome::NoDevices);
        assert_eq!(parse_apply("already\n"), ApplyOutcome::AlreadyWritable);
        assert_eq!(parse_apply("fixed\n"), ApplyOutcome::Fixed);
        assert_eq!(parse_apply("need-password\n"), ApplyOutcome::NeedsPassword);
        assert_eq!(parse_apply(""), ApplyOutcome::NeedsPassword);
    }
}
