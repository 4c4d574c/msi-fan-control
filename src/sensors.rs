//! Read-only sensors: core temperatures, fan RPM (msi_wmi_platform hwmon) and AC state.

use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default)]
pub struct SensorReadings {
    /// Highest coretemp reading (°C), if available.
    pub cpu_temp_core_max: Option<f32>,
    /// CPU fan RPM from the `msi_wmi_platform` hwmon driver.
    pub fan1_rpm: Option<u32>,
    /// GPU fan RPM from the `msi_wmi_platform` hwmon driver.
    pub fan2_rpm: Option<u32>,
    /// True when an AC adapter is online (defaults to true if none found).
    pub ac_online: bool,
}

/// Root of the hwmon tree; overridable only so tests can provide fake sensors.
fn hwmon_root() -> PathBuf {
    std::env::var_os("MSI_FAN_CONTROL_HWMON_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/sys/class/hwmon"))
}

fn find_hwmon(name: &str) -> Option<PathBuf> {
    let dir = fs::read_dir(hwmon_root()).ok()?;
    for entry in dir.flatten() {
        let p = entry.path();
        if let Ok(n) = fs::read_to_string(p.join("name")) {
            if n.trim() == name {
                return Some(p);
            }
        }
    }
    None
}

fn read_trim<T: std::str::FromStr>(path: &Path) -> Option<T> {
    fs::read_to_string(path).ok()?.trim().parse::<T>().ok()
}

pub fn read() -> SensorReadings {
    let mut r = SensorReadings {
        ac_online: true,
        ..Default::default()
    };

    if let Some(h) = find_hwmon("coretemp") {
        let mut max: Option<i64> = None;
        if let Ok(rd) = fs::read_dir(&h) {
            for e in rd.flatten() {
                let fname = e.file_name();
                let fname = fname.to_string_lossy();
                if fname.starts_with("temp") && fname.ends_with("_input") {
                    if let Some(v) = read_trim::<i64>(&e.path()) {
                        max = Some(max.map_or(v, |m| m.max(v)));
                    }
                }
            }
        }
        if let Some(v) = max {
            r.cpu_temp_core_max = Some(v as f32 / 1000.0);
        }
    }

    if let Some(h) = find_hwmon("msi_wmi_platform") {
        r.fan1_rpm = read_trim::<u32>(&h.join("fan1_input"));
        r.fan2_rpm = read_trim::<u32>(&h.join("fan2_input"));
    }

    // AC detection: any power supply of type "Mains" with online == 1.
    // The directory override exists only so tests can simulate AC/battery changes.
    let ps_dir = std::env::var_os("MSI_FAN_CONTROL_POWER_SUPPLY_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/sys/class/power_supply"));
    let mut found_mains = false;
    let mut online = false;
    if let Ok(rd) = fs::read_dir(&ps_dir) {
        for e in rd.flatten() {
            let p = e.path();
            let kind = fs::read_to_string(p.join("type")).unwrap_or_default();
            if kind.trim() == "Mains" {
                found_mains = true;
                if read_trim::<i32>(&p.join("online")) == Some(1) {
                    online = true;
                }
            }
        }
    }
    r.ac_online = if found_mains { online } else { true };

    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_does_not_panic() {
        let r = read();
        // On any Linux box this must at least return without panicking.
        let _ = (r.ac_online, r.fan1_rpm, r.fan2_rpm, r.cpu_temp_core_max);
    }
}
