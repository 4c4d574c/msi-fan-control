//! Configuration file parsing and validation.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::Path;

pub const EDITABLE_POINTS: usize = 6;
/// Default deadband (percentage points) for dynamic (closed-loop) profiles.
pub const DEFAULT_DEADBAND: u8 = 2;

/// Fixed hardware temperature points (°C) of the EC fan curve tables.
pub const CURVE_TEMPS: [u8; 7] = [50, 57, 64, 70, 76, 82, 100];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Factory fan mode (EC fan_mode auto, original speed tables).
    Auto,
    /// Custom curve executed by the EC (fan_mode advanced, 6 speeds at fixed temps).
    Curve,
    /// Closed-loop control by the daemon: speed computed from live temps and written
    /// to the EC as a flat 7-byte speed table.
    Dynamic,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Auto => "auto",
            Mode::Curve => "curve",
            Mode::Dynamic => "dynamic",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Profile {
    pub name: String,
    pub mode: Mode,
    /// 6 editable speed points (%) for the fixed temperature points 50..82 °C.
    pub cpu: Option<[u8; EDITABLE_POINTS]>,
    pub gpu: Option<[u8; EDITABLE_POINTS]>,
    /// Dynamic mode: (temperature °C, speed %) points, linearly interpolated.
    pub cpu_points: Option<Vec<(u8, u8)>>,
    pub gpu_points: Option<Vec<(u8, u8)>>,
    /// Dynamic mode deadband in percentage points.
    pub deadband: u8,
    /// Optional shift mode override byte (0xD2); None = original shift mode.
    pub shift: Option<u8>,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub auto_switch: bool,
    pub ac_profile: String,
    pub battery_profile: String,
    pub profiles: BTreeMap<String, Profile>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    #[serde(default = "default_auto_switch")]
    auto_switch: bool,
    #[serde(default = "default_ac_profile")]
    ac_profile: String,
    #[serde(default = "default_battery_profile")]
    battery_profile: String,
    profiles: BTreeMap<String, RawProfile>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawProfile {
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    cpu: Option<Vec<i64>>,
    #[serde(default)]
    gpu: Option<Vec<i64>>,
    #[serde(default)]
    cpu_points: Option<Vec<Vec<i64>>>,
    #[serde(default)]
    gpu_points: Option<Vec<Vec<i64>>>,
    #[serde(default)]
    deadband: Option<i64>,
    #[serde(default)]
    shift: Option<String>,
}

fn default_auto_switch() -> bool {
    true
}
fn default_ac_profile() -> String {
    "balanced".to_string()
}
fn default_battery_profile() -> String {
    "quiet".to_string()
}

impl Config {
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = fs::read_to_string(path)
            .map_err(|e| format!("读取配置 {} 失败: {e}", path.display()))?;
        Self::parse(&text).map_err(|e| format!("解析配置 {} 失败: {e}", path.display()))
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        let raw: RawConfig = toml::from_str(text).map_err(|e| e.to_string())?;

        if raw.profiles.is_empty() {
            return Err("配置中没有定义任何预设（需要 [profiles.<name>] 段）".to_string());
        }

        let mut profiles = BTreeMap::new();
        for (name, rp) in raw.profiles {
            if name.trim().is_empty() {
                return Err("预设名不能为空".to_string());
            }
            let shift = match &rp.shift {
                Some(s) => {
                    Some(parse_shift(s).map_err(|e| format!("预设 `{name}` 的 shift 无效: {e}"))?)
                }
                None => None,
            };

            let mode_raw = rp.mode.as_deref().map(|s| s.trim().to_ascii_lowercase());
            let has_curve = rp.cpu.is_some() || rp.gpu.is_some();
            let has_points = rp.cpu_points.is_some() || rp.gpu_points.is_some();
            let mode = match mode_raw.as_deref() {
                Some("auto") => {
                    if has_curve || has_points {
                        return Err(format!(
                            "预设 `{name}`: mode = \"auto\" 时不能同时定义 cpu/gpu 曲线或折线点"
                        ));
                    }
                    Mode::Auto
                }
                Some("curve") => {
                    if has_points {
                        return Err(format!(
                            "预设 `{name}`: mode = \"curve\" 使用 cpu/gpu 数组（6 个转速）；折线请用 mode = \"dynamic\""
                        ));
                    }
                    if !has_curve {
                        return Err(format!(
                            "预设 `{name}`: mode = \"curve\" 需要提供 cpu/gpu 数组"
                        ));
                    }
                    Mode::Curve
                }
                Some("dynamic") => {
                    if has_curve {
                        return Err(format!(
                            "预设 `{name}`: mode = \"dynamic\" 使用 cpu_points/gpu_points，不能用 cpu/gpu"
                        ));
                    }
                    if !has_points {
                        return Err(format!(
                            "预设 `{name}`: mode = \"dynamic\" 需要提供 cpu_points/gpu_points"
                        ));
                    }
                    Mode::Dynamic
                }
                None => {
                    if has_points && has_curve {
                        return Err(format!(
                            "预设 `{name}`: 不能同时定义 cpu/gpu 和 cpu_points/gpu_points"
                        ));
                    }
                    if has_points {
                        Mode::Dynamic
                    } else if has_curve {
                        Mode::Curve
                    } else {
                        return Err(format!(
                            "预设 `{name}`: 需要 mode = \"auto\"，或提供 cpu/gpu 曲线，或 cpu_points/gpu_points"
                        ));
                    }
                }
                Some(other) => {
                    return Err(format!(
                    "预设 `{name}`: 未知 mode `{other}`（可用: \"auto\", \"curve\", \"dynamic\"）"
                ))
                }
            };

            let deadband = match rp.deadband {
                Some(v) => {
                    if !(0..=20).contains(&v) {
                        return Err(format!("预设 `{name}`: deadband = {v} 超出范围 0..=20"));
                    }
                    if mode != Mode::Dynamic {
                        return Err(format!("预设 `{name}`: deadband 仅用于 mode = \"dynamic\""));
                    }
                    v as u8
                }
                None => DEFAULT_DEADBAND,
            };

            let (cpu, gpu, cpu_points, gpu_points) = match mode {
                Mode::Auto => (None, None, None, None),
                Mode::Curve => (
                    Some(parse_curve(&name, "cpu", rp.cpu)?),
                    Some(parse_curve(&name, "gpu", rp.gpu)?),
                    None,
                    None,
                ),
                Mode::Dynamic => (
                    None,
                    None,
                    Some(parse_points(&name, "cpu_points", rp.cpu_points)?),
                    Some(parse_points(&name, "gpu_points", rp.gpu_points)?),
                ),
            };

            profiles.insert(
                name.clone(),
                Profile {
                    name,
                    mode,
                    cpu,
                    gpu,
                    cpu_points,
                    gpu_points,
                    deadband,
                    shift,
                },
            );
        }

        if raw.auto_switch {
            if !profiles.contains_key(&raw.ac_profile) {
                return Err(format!(
                    "ac_profile = \"{}\" 未在 [profiles] 中定义",
                    raw.ac_profile
                ));
            }
            if !profiles.contains_key(&raw.battery_profile) {
                return Err(format!(
                    "battery_profile = \"{}\" 未在 [profiles] 中定义",
                    raw.battery_profile
                ));
            }
        }

        Ok(Config {
            auto_switch: raw.auto_switch,
            ac_profile: raw.ac_profile,
            battery_profile: raw.battery_profile,
            profiles,
        })
    }
}

fn parse_curve(
    name: &str,
    fan: &str,
    values: Option<Vec<i64>>,
) -> Result<[u8; EDITABLE_POINTS], String> {
    let values = values.ok_or_else(|| {
        format!("预设 `{name}` 缺少 `{fan}` 曲线（需要 6 个 0–100 的转速百分比）")
    })?;
    if values.len() != EDITABLE_POINTS {
        return Err(format!(
            "预设 `{name}` 的 `{fan}` 需要 {EDITABLE_POINTS} 个数值（对应 {:?} °C），实际为 {}",
            &CURVE_TEMPS[..EDITABLE_POINTS],
            values.len()
        ));
    }
    let mut out = [0u8; EDITABLE_POINTS];
    let mut prev: Option<i64> = None;
    for (i, &v) in values.iter().enumerate() {
        if !(0..=100).contains(&v) {
            return Err(format!(
                "预设 `{name}` 的 `{fan}[{i}]` = {v} 超出范围 0..=100"
            ));
        }
        if let Some(p) = prev {
            if v < p {
                return Err(format!(
                    "预设 `{name}` 的 `{fan}` 必须非递减（第 {i} 点 {v} < 前一点 {p}）"
                ));
            }
        }
        prev = Some(v);
        out[i] = v as u8;
    }
    Ok(out)
}

fn parse_points(
    name: &str,
    which: &str,
    values: Option<Vec<Vec<i64>>>,
) -> Result<Vec<(u8, u8)>, String> {
    let points = values.ok_or_else(|| {
        format!("预设 `{name}` 缺少 `{which}`（需要 [温度°C, 转速%] 折线点，至少 2 个）")
    })?;
    if points.len() < 2 {
        return Err(format!(
            "预设 `{name}` 的 `{which}` 至少需要 2 个 [温度, 转速] 点"
        ));
    }
    if points.len() > 16 {
        return Err(format!(
            "预设 `{name}` 的 `{which}` 最多 16 个点（实际 {}）",
            points.len()
        ));
    }
    let mut out: Vec<(u8, u8)> = Vec::with_capacity(points.len());
    let mut prev_t: Option<i64> = None;
    let mut prev_s: Option<i64> = None;
    for (i, p) in points.iter().enumerate() {
        if p.len() != 2 {
            return Err(format!(
                "预设 `{name}` 的 `{which}[{i}]` 必须是 [温度°C, 转速%] 两个数值"
            ));
        }
        let (t, s) = (p[0], p[1]);
        if !(0..=120).contains(&t) {
            return Err(format!(
                "预设 `{name}` 的 `{which}[{i}]` 温度 {t} 超出范围 0..=120"
            ));
        }
        if !(0..=100).contains(&s) {
            return Err(format!(
                "预设 `{name}` 的 `{which}[{i}]` 转速 {s} 超出范围 0..=100"
            ));
        }
        if let Some(pt) = prev_t {
            if t <= pt {
                return Err(format!(
                    "预设 `{name}` 的 `{which}` 温度必须严格递增（第 {i} 点 {t} <= 前一点 {pt}）"
                ));
            }
        }
        if let Some(ps) = prev_s {
            if s < ps {
                return Err(format!(
                    "预设 `{name}` 的 `{which}` 转速必须非递减（第 {i} 点 {s} < 前一点 {ps}）"
                ));
            }
        }
        prev_t = Some(t);
        prev_s = Some(s);
        out.push((t as u8, s as u8));
    }
    if out.last().map(|p| p.1) != Some(100) {
        return Err(format!(
            "预设 `{name}` 的 `{which}` 最后一点的转速必须为 100（满载兜底）"
        ));
    }
    Ok(out)
}

/// Evaluate a piecewise-linear (temperature °C -> speed %) control curve.
/// Clamps to the first/last point outside the defined range.
pub fn eval_curve(points: &[(u8, u8)], temp: u8) -> u8 {
    let Some(first) = points.first() else {
        return 100;
    };
    if temp <= first.0 {
        return first.1;
    }
    for w in points.windows(2) {
        let (t0, s0) = w[0];
        let (t1, s1) = w[1];
        if temp <= t1 {
            if t1 == t0 {
                return s1;
            }
            let frac = (temp - t0) as f32 / (t1 - t0) as f32;
            let v = s0 as f32 + (s1 as f32 - s0 as f32) * frac;
            return v.round().clamp(0.0, 100.0) as u8;
        }
    }
    points.last().map(|p| p.1).unwrap_or(100)
}

/// Parse a shift mode spec: named value or raw hex byte.
pub fn parse_shift(s: &str) -> Result<u8, String> {
    let t = s.trim();
    match t.to_ascii_lowercase().as_str() {
        "extreme" => Ok(0xC4),
        "balanced" => Ok(0xC1),
        "eco" => Ok(0xC2),
        _ => {
            let hex = t
                .strip_prefix("0x")
                .or_else(|| t.strip_prefix("0X"))
                .ok_or_else(|| {
                    format!("`{t}` 无法识别（可用: extreme, balanced, eco, 或十六进制如 0xC4）")
                })?;
            u8::from_str_radix(hex, 16)
                .map_err(|_| format!("`{t}` 不是合法的十六进制字节（如 0xC4）"))
        }
    }
}

/// Human-readable shift label, e.g. "extreme (0xc4)" or "0xc0".
pub fn shift_label(v: u8) -> String {
    let name = match v {
        0xC4 => Some("extreme"),
        0xC1 => Some("balanced"),
        0xC2 => Some("eco"),
        _ => None,
    };
    match name {
        Some(n) => format!("{n} (0x{v:02x})"),
        None => format!("0x{v:02x}"),
    }
}

/// Expand the 6 editable speed points to the full 7-byte EC table (100 °C -> 100 %).
pub fn expand_curve(six: [u8; EDITABLE_POINTS]) -> [u8; EDITABLE_POINTS + 1] {
    [six[0], six[1], six[2], six[3], six[4], six[5], 100]
}

/// Render a curve table for display, e.g. "[25, 35, 45, 55, 70, 90, 100]".
pub fn format_curve(curve: &[u8; 7]) -> String {
    let parts: Vec<String> = curve.iter().map(|v| v.to_string()).collect();
    format!("[{}]", parts.join(", "))
}

impl fmt::Display for Profile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEFAULT_CONFIG: &str = include_str!("../config/config.toml");

    #[test]
    fn default_config_is_valid() {
        let cfg = Config::parse(DEFAULT_CONFIG).unwrap();
        assert!(cfg.auto_switch);
        assert_eq!(cfg.ac_profile, "smart");
        assert_eq!(cfg.battery_profile, "quiet");
        for name in ["auto", "quiet", "balanced", "performance", "full", "smart"] {
            assert!(cfg.profiles.contains_key(name), "missing profile {name}");
        }
        assert_eq!(cfg.profiles["auto"].mode, Mode::Auto);
        assert_eq!(cfg.profiles["performance"].shift, Some(0xC4));
        assert_eq!(cfg.profiles["quiet"].shift, None);
        let smart = &cfg.profiles["smart"];
        assert_eq!(smart.mode, Mode::Dynamic);
        assert_eq!(smart.shift, Some(0xC4));
        assert_eq!(smart.deadband, 2);
        assert_eq!(smart.cpu_points.as_ref().unwrap().len(), 6);
        assert_eq!(smart.cpu_points.as_ref().unwrap()[0], (45, 0));
        assert_eq!(smart.cpu_points.as_ref().unwrap().last(), Some(&(92, 100)));
    }

    #[test]
    fn curve_validation() {
        let base = r#"
auto_switch = false
[profiles.ok]
cpu = [1, 2, 3, 4, 5, 6]
gpu = [0, 0, 0, 0, 0, 0]
"#;
        assert!(Config::parse(base).is_ok());

        let short = base.replace("[1, 2, 3, 4, 5, 6]", "[1, 2, 3]");
        assert!(Config::parse(&short).unwrap_err().contains("6"));

        let decreasing = base.replace("[1, 2, 3, 4, 5, 6]", "[1, 5, 3, 4, 5, 6]");
        assert!(Config::parse(&decreasing).unwrap_err().contains("非递减"));

        let range = base.replace("[1, 2, 3, 4, 5, 6]", "[1, 2, 3, 4, 5, 101]");
        assert!(Config::parse(&range).unwrap_err().contains("0..=100"));

        let negative = base.replace("[1, 2, 3, 4, 5, 6]", "[-1, 2, 3, 4, 5, 6]");
        assert!(Config::parse(&negative).is_err());
    }

    #[test]
    fn auto_profile_rules() {
        let auto_with_curve = r#"
auto_switch = false
[profiles.bad]
mode = "auto"
cpu = [1, 2, 3, 4, 5, 6]
"#;
        assert!(Config::parse(auto_with_curve).is_err());

        let auto_ok = r#"
auto_switch = false
[profiles.stock]
mode = "auto"
[profiles.stock2]
mode = "auto"
shift = "extreme"
"#;
        let cfg = Config::parse(auto_ok).unwrap();
        assert_eq!(cfg.profiles["stock"].shift, None);
        assert_eq!(cfg.profiles["stock2"].shift, Some(0xC4));
    }

    #[test]
    fn mode_and_shift_validation() {
        let unknown_mode = r#"
auto_switch = false
[profiles.x]
mode = "turbo"
cpu = [1, 2, 3, 4, 5, 6]
gpu = [1, 2, 3, 4, 5, 6]
"#;
        assert!(Config::parse(unknown_mode).is_err());

        let unknown_shift = r#"
auto_switch = false
[profiles.x]
cpu = [1, 2, 3, 4, 5, 6]
gpu = [1, 2, 3, 4, 5, 6]
shift = "warp"
"#;
        assert!(Config::parse(unknown_shift).is_err());

        assert_eq!(parse_shift("extreme").unwrap(), 0xC4);
        assert_eq!(parse_shift("balanced").unwrap(), 0xC1);
        assert_eq!(parse_shift("eco").unwrap(), 0xC2);
        assert_eq!(parse_shift("0xc0").unwrap(), 0xC0);
        assert_eq!(parse_shift("0XCB").unwrap(), 0xCB);
        assert!(parse_shift("c0").is_err());
    }

    #[test]
    fn auto_switch_references() {
        let bad = r#"
auto_switch = true
ac_profile = "missing"
battery_profile = "quiet"
[profiles.quiet]
mode = "auto"
"#;
        assert!(Config::parse(bad).unwrap_err().contains("ac_profile"));

        let disabled = r#"
auto_switch = false
[profiles.only]
mode = "auto"
"#;
        assert!(Config::parse(disabled).is_ok());
    }

    #[test]
    fn expand_and_format() {
        assert_eq!(
            expand_curve([0, 10, 20, 30, 40, 50]),
            [0, 10, 20, 30, 40, 50, 100]
        );
        assert_eq!(
            format_curve(&[0, 10, 20, 30, 40, 50, 100]),
            "[0, 10, 20, 30, 40, 50, 100]"
        );
        assert_eq!(shift_label(0xC4), "extreme (0xc4)");
        assert_eq!(shift_label(0xC0), "0xc0");
    }

    #[test]
    fn dynamic_profile_validation() {
        let ok = r#"
auto_switch = false
[profiles.dyn]
mode = "dynamic"
cpu_points = [[40, 0], [60, 30], [80, 80], [90, 100]]
gpu_points = [[40, 0], [80, 100]]
deadband = 3
shift = "extreme"
"#;
        let cfg = Config::parse(ok).unwrap();
        let p = &cfg.profiles["dyn"];
        assert_eq!(p.mode, Mode::Dynamic);
        assert_eq!(p.deadband, 3);
        assert_eq!(p.cpu_points.as_ref().unwrap().len(), 4);
        assert_eq!(p.cpu_points.as_ref().unwrap()[2], (80, 80));

        let default_deadband = ok.replace("deadband = 3\n", "");
        let cfg = Config::parse(&default_deadband).unwrap();
        assert_eq!(cfg.profiles["dyn"].deadband, DEFAULT_DEADBAND);

        // inferred from points without explicit mode
        let inferred = r#"
auto_switch = false
[profiles.dyn]
cpu_points = [[40, 0], [80, 100]]
gpu_points = [[40, 0], [80, 100]]
"#;
        assert_eq!(
            Config::parse(inferred).unwrap().profiles["dyn"].mode,
            Mode::Dynamic
        );

        // one point only
        let one_point = ok.replace("[[40, 0], [60, 30], [80, 80], [90, 100]]", "[[40, 0]]");
        assert!(Config::parse(&one_point)
            .unwrap_err()
            .contains("至少需要 2"));

        // non-increasing temperature
        let bad_temp = ok.replace(
            "[[40, 0], [60, 30], [80, 80], [90, 100]]",
            "[[40, 0], [60, 30], [60, 80], [90, 100]]",
        );
        assert!(Config::parse(&bad_temp).unwrap_err().contains("严格递增"));

        // decreasing speed
        let bad_speed = ok.replace(
            "[[40, 0], [60, 30], [80, 80], [90, 100]]",
            "[[40, 0], [60, 50], [80, 40], [90, 100]]",
        );
        assert!(Config::parse(&bad_speed).unwrap_err().contains("非递减"));

        // must end at 100
        let not_full = ok.replace(
            "[[40, 0], [60, 30], [80, 80], [90, 100]]",
            "[[40, 0], [60, 30], [80, 90]]",
        );
        assert!(Config::parse(&not_full).unwrap_err().contains("必须为 100"));

        // wrong element shape
        let bad_shape = ok.replace(
            "[[40, 0], [60, 30], [80, 80], [90, 100]]",
            "[[40, 0, 1], [90, 100]]",
        );
        assert!(Config::parse(&bad_shape).unwrap_err().contains("两个数值"));

        // range
        let out_of_range = ok.replace(
            "[[40, 0], [60, 30], [80, 80], [90, 100]]",
            "[[40, 0], [140, 100]]",
        );
        assert!(Config::parse(&out_of_range)
            .unwrap_err()
            .contains("0..=120"));

        // mixing curve and points
        let mixed = r#"
auto_switch = false
[profiles.x]
cpu = [1, 2, 3, 4, 5, 6]
gpu = [1, 2, 3, 4, 5, 6]
cpu_points = [[40, 0], [80, 100]]
gpu_points = [[40, 0], [80, 100]]
"#;
        assert!(Config::parse(mixed).is_err());

        // deadband only for dynamic
        let db_on_curve = r#"
auto_switch = false
[profiles.x]
cpu = [1, 2, 3, 4, 5, 6]
gpu = [1, 2, 3, 4, 5, 6]
deadband = 2
"#;
        assert!(Config::parse(db_on_curve).unwrap_err().contains("仅用于"));

        let db_range = ok.replace("deadband = 3", "deadband = 21");
        assert!(Config::parse(&db_range).unwrap_err().contains("0..=20"));
    }

    #[test]
    fn eval_curve_interpolation() {
        let pts = [
            (45u8, 0u8),
            (55, 20),
            (65, 40),
            (75, 60),
            (85, 85),
            (92, 100),
        ];
        assert_eq!(eval_curve(&pts, 30), 0);
        assert_eq!(eval_curve(&pts, 45), 0);
        assert_eq!(eval_curve(&pts, 50), 10);
        assert_eq!(eval_curve(&pts, 55), 20);
        assert_eq!(eval_curve(&pts, 60), 30);
        assert_eq!(eval_curve(&pts, 75), 60);
        assert_eq!(eval_curve(&pts, 80), 73); // 72.5 rounds to 73
        assert_eq!(eval_curve(&pts, 92), 100);
        assert_eq!(eval_curve(&pts, 110), 100);

        // below first temperature uses the first speed
        let low = [(50u8, 15u8), (90, 100)];
        assert_eq!(eval_curve(&low, 20), 15);
        // piecewise flat then ramp
        let flat = [(40u8, 30u8), (60, 30), (70, 100)];
        assert_eq!(eval_curve(&flat, 50), 30);
        assert_eq!(eval_curve(&flat, 65), 65);
    }
}
