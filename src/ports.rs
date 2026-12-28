//! Enumerates the USB serial adapters visible inside WSL2 (`/dev/ttyUSB*`,
//! `/dev/ttyACM*`) so the dashboard can offer click-to-select ports instead
//! of asking the user to type a device node.

use openidea_plugin::Project;
use serde::Serialize;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PortInfo {
    /// Device node, e.g. `/dev/ttyUSB0`.
    pub device: String,
    /// Human-readable description from sysfs / by-id links, e.g.
    /// `CP2102 USB to UART Bridge Controller (10c4:ea60)`.
    pub desc: String,
}

/// One line per device: `<device>|<description>`.
///
/// Description comes from the USB device behind the tty (product name and
/// VID:PID read from sysfs), falling back to `/dev/serial/by-id` symlinks and
/// finally to a generic label. Runs with a plain `bash -c` (no IDF env).
const LIST_SCRIPT: &str = r#"for d in /dev/ttyUSB* /dev/ttyACM*; do
  [ -c "$d" ] || continue
  name=${d##*/}
  p=$(readlink -f "/sys/class/tty/$name/device" 2>/dev/null)
  prod=""; vidpid=""; i=0
  while [ -n "$p" ] && [ "$p" != "/" ] && [ "$i" -lt 4 ]; do
    if [ -f "$p/idVendor" ]; then
      vidpid="$(cat "$p/idVendor" 2>/dev/null):$(cat "$p/idProduct" 2>/dev/null)"
      prod="$(cat "$p/product" 2>/dev/null)"
      break
    fi
    p=$(dirname "$p"); i=$((i + 1))
  done
  desc="$prod"
  if [ -n "$vidpid" ] && [ "$vidpid" != ":" ]; then
    desc="${desc:+$desc }($vidpid)"
  fi
  if [ -z "$desc" ]; then
    desc=$(for a in /dev/serial/by-id/*; do
      [ -e "$a" ] || continue
      if [ "$(readlink -f "$a" 2>/dev/null)" = "$d" ]; then printf '%s' "${a##*/}"; break; fi
    done)
  fi
  [ -z "$desc" ] && desc="USB serial"
  printf '%s|%s\n' "$d" "$desc"
done
exit 0"#;

/// Parses the `device|description` lines printed by [`LIST_SCRIPT`].
pub fn parse_ports(stdout: &str) -> Vec<PortInfo> {
    stdout
        .lines()
        .filter_map(|line| {
            let (device, desc) = line.split_once('|')?;
            let device = device.trim();
            if !device.starts_with("/dev/") {
                return None;
            }
            Some(PortInfo { device: device.to_string(), desc: desc.trim().to_string() })
        })
        .collect()
}

/// Lists serial devices on the machine the project lives on (WSL2). Returns
/// an empty list when the enumeration fails (capability denied, no devices).
pub fn list_serial_ports(project: &Project) -> Vec<PortInfo> {
    crate::env::probe(project, LIST_SCRIPT)
        .map(|s| parse_ports(&s))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_device_lines() {
        let out = "/dev/ttyUSB0|CP2102 USB to UART Bridge Controller (10c4:ea60)\n\
                   /dev/ttyACM0|USB serial\n";
        let ports = parse_ports(out);
        assert_eq!(ports.len(), 2);
        assert_eq!(ports[0].device, "/dev/ttyUSB0");
        assert_eq!(ports[0].desc, "CP2102 USB to UART Bridge Controller (10c4:ea60)");
        assert_eq!(ports[1].device, "/dev/ttyACM0");
    }

    #[test]
    fn ignores_noise_and_empty() {
        assert!(parse_ports("").is_empty());
        assert!(parse_ports("some warning line\n").is_empty());
        assert!(parse_ports("not-a-dev|desc").is_empty());
    }

    #[test]
    fn description_may_be_empty_or_contain_pipes_only_once() {
        let ports = parse_ports("/dev/ttyUSB1|a|b\n");
        assert_eq!(ports.len(), 1);
        assert_eq!(ports[0].desc, "a|b");
    }
}
