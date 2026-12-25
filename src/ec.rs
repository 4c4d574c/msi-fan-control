//! Low-level access to the MSI embedded controller (EC) via the kernel `ec_sys` driver.
//!
//! Layout for MS-15M2 / EC firmware 15M2IMS1.x (verified on 15M2IMS1.109):
//!
//! | Register            | Meaning                                      |
//! |---------------------|----------------------------------------------|
//! | 0xA0..0xAB          | EC firmware version string ("15M2IMS1.109")  |
//! | 0x68 / 0x80         | EC realtime CPU / GPU temperature (°C)       |
//! | 0x6A..0x70          | CPU curve temperature points (7 × °C)        |
//! | 0x71                | CPU current target duty (%)                 |
//! | 0x72..0x78          | CPU curve speed points (7 × %; 6 editable)   |
//! | 0x82..0x88          | GPU curve temperature points (7 × °C)        |
//! | 0x89                | GPU current target duty (%)                 |
//! | 0x8A..0x90          | GPU curve speed points (7 × %; 6 editable)   |
//! | 0xD2                | shift mode (performance profile / fan cap)   |
//! | 0xD4                | fan mode (0x0D auto, 0x8D advanced, 0x1D silent) |
//!
//! The EC evaluates the speed table itself at the (fixed) temperature points.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{FileExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub const DEFAULT_EC_PATH: &str = "/sys/kernel/debug/ec/ec0/io";
pub const EC_DUMP_LEN: usize = 256;
pub const FW_PREFIX: &str = "15M2IMS1.";
pub const ORIGINAL_STATE_FILE: &str = "original.bin";

pub const ADDR_FW_VERSION: usize = 0xA0;
pub const FW_VERSION_LEN: usize = 12;
pub const ADDR_CPU_TEMP_LIVE: usize = 0x68;
pub const ADDR_CPU_SPEEDS: usize = 0x72;
pub const ADDR_GPU_TEMP_LIVE: usize = 0x80;
pub const ADDR_GPU_SPEEDS: usize = 0x8A;
pub const ADDR_SHIFT_MODE: usize = 0xD2;
pub const ADDR_FAN_MODE: usize = 0xD4;

pub const CURVE_POINTS: usize = 7;
pub const EDITABLE_POINTS: usize = 6;

pub const FAN_MODE_AUTO: u8 = 0x0D;
pub const FAN_MODE_ADVANCED: u8 = 0x8D;

/// Dynamic EC values sampled for status and drift detection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EcState {
    pub cpu_temp: u8,
    pub gpu_temp: u8,
    pub cpu_duty: u8,
    pub gpu_duty: u8,
    pub cpu_speeds: [u8; CURVE_POINTS],
    pub gpu_speeds: [u8; CURVE_POINTS],
    pub shift_mode: u8,
    pub fan_mode: u8,
}

/// Snapshot of the EC state taken (or loaded) at daemon start; used for `auto`
/// profiles and for restoring the factory state on shutdown.
#[derive(Debug, Clone)]
pub struct OriginalState {
    dump: [u8; EC_DUMP_LEN],
}

impl OriginalState {
    pub fn from_dump(dump: [u8; EC_DUMP_LEN]) -> Self {
        Self { dump }
    }

    pub fn load(path: &Path) -> Result<Self, String> {
        let data =
            fs::read(path).map_err(|e| format!("读取原厂快照 {} 失败: {e}", path.display()))?;
        if data.len() != EC_DUMP_LEN {
            return Err(format!(
                "原厂快照 {} 长度错误: {}（期望 {EC_DUMP_LEN}）",
                path.display(),
                data.len()
            ));
        }
        let mut dump = [0u8; EC_DUMP_LEN];
        dump.copy_from_slice(&data);
        let ver = fw_version_from_dump(&dump);
        if !ver.starts_with(FW_PREFIX) {
            return Err(format!(
                "原厂快照 {} 的固件版本不匹配: {ver:?}（期望 {FW_PREFIX}*）",
                path.display()
            ));
        }
        Ok(Self { dump })
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        let tmp = path.with_extension("bin.tmp");
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| format!("保存原厂快照 {} 失败: {e}", tmp.display()))?;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        file.write_all(&self.dump)
            .map_err(|e| format!("保存原厂快照 {} 失败: {e}", tmp.display()))?;
        drop(file);
        fs::rename(&tmp, path).map_err(|e| format!("保存原厂快照 {} 失败: {e}", path.display()))?;
        Ok(())
    }

    pub fn firmware_version(&self) -> String {
        fw_version_from_dump(&self.dump)
    }

    pub fn cpu_speeds(&self) -> [u8; CURVE_POINTS] {
        copy7(&self.dump, ADDR_CPU_SPEEDS)
    }

    pub fn gpu_speeds(&self) -> [u8; CURVE_POINTS] {
        copy7(&self.dump, ADDR_GPU_SPEEDS)
    }

    pub fn fan_mode(&self) -> u8 {
        self.dump[ADDR_FAN_MODE]
    }

    pub fn shift_mode(&self) -> u8 {
        self.dump[ADDR_SHIFT_MODE]
    }
}

fn copy7(dump: &[u8; EC_DUMP_LEN], off: usize) -> [u8; CURVE_POINTS] {
    let mut out = [0u8; CURVE_POINTS];
    out.copy_from_slice(&dump[off..off + CURVE_POINTS]);
    out
}

pub fn fw_version_from_dump(dump: &[u8; EC_DUMP_LEN]) -> String {
    let raw = &dump[ADDR_FW_VERSION..ADDR_FW_VERSION + FW_VERSION_LEN];
    let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    String::from_utf8_lossy(&raw[..end]).trim().to_string()
}

/// Handle to the EC memory file exposed by `ec_sys`.
pub struct Ec {
    file: File,
    path: PathBuf,
}

impl Ec {
    pub fn open_default() -> Result<Self, String> {
        Self::open(Path::new(DEFAULT_EC_PATH))
    }

    pub fn open(path: &Path) -> Result<Self, String> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .map_err(|e| match e.kind() {
                io::ErrorKind::NotFound => format!(
                    "找不到 EC 接口 {}：debugfs 未挂载，或 ec_sys 模块未加载",
                    path.display()
                ),
                io::ErrorKind::PermissionDenied => format!(
                    "无权打开 {}：需要 root，且 ec_sys 需以 write_support=1 加载",
                    path.display()
                ),
                _ => format!(
                    "打开 EC 接口 {} 失败: {e}（需要 root 且 ec_sys 以 write_support=1 加载）",
                    path.display()
                ),
            })?;
        Ok(Self {
            file,
            path: path.to_path_buf(),
        })
    }

    fn io_err(&self, what: &str, e: io::Error) -> String {
        format!(
            "{what} 失败 ({}): {e}（请确认以 root 运行且 ec_sys 已用 write_support=1 加载）",
            self.path.display()
        )
    }

    pub fn firmware_version(&self) -> Result<String, String> {
        let mut buf = [0u8; EC_DUMP_LEN];
        self.file
            .read_exact_at(&mut buf, 0)
            .map_err(|e| self.io_err("读取 EC 固件版本", e))?;
        Ok(fw_version_from_dump(&buf))
    }

    pub fn verify_model(&self) -> Result<String, String> {
        let ver = self.firmware_version()?;
        if !ver.starts_with(FW_PREFIX) {
            return Err(format!(
                "不支持的 EC 固件版本 {ver:?}：本程序只支持 {FW_PREFIX}*（MS-15M2）"
            ));
        }
        Ok(ver)
    }

    pub fn dump(&self) -> Result<[u8; EC_DUMP_LEN], String> {
        let mut buf = [0u8; EC_DUMP_LEN];
        self.file
            .read_exact_at(&mut buf, 0)
            .map_err(|e| self.io_err("读取 EC 内存", e))?;
        Ok(buf)
    }

    fn read_at(&self, offset: usize, buf: &mut [u8], what: &str) -> Result<(), String> {
        self.file
            .read_exact_at(buf, offset as u64)
            .map_err(|e| self.io_err(what, e))
    }

    fn write_at(&self, offset: usize, data: &[u8], what: &str) -> Result<(), String> {
        self.file
            .write_all_at(data, offset as u64)
            .map_err(|e| self.io_err(what, e))
    }

    pub fn read_state(&self) -> Result<EcState, String> {
        // 0x68..=0x91 covers live temps, duties and both speed tables.
        let mut block = [0u8; 0x92 - 0x68];
        self.read_at(ADDR_CPU_TEMP_LIVE, &mut block, "读取 EC 状态")?;
        let mut modes = [0u8; 3]; // 0xD2 shift, 0xD3, 0xD4 fan mode
        self.read_at(ADDR_SHIFT_MODE, &mut modes, "读取 EC 模式")?;

        let rel = |addr: usize| addr - ADDR_CPU_TEMP_LIVE;
        let mut cpu_speeds = [0u8; CURVE_POINTS];
        cpu_speeds
            .copy_from_slice(&block[rel(ADDR_CPU_SPEEDS)..rel(ADDR_CPU_SPEEDS) + CURVE_POINTS]);
        let mut gpu_speeds = [0u8; CURVE_POINTS];
        gpu_speeds
            .copy_from_slice(&block[rel(ADDR_GPU_SPEEDS)..rel(ADDR_GPU_SPEEDS) + CURVE_POINTS]);

        Ok(EcState {
            cpu_temp: block[rel(ADDR_CPU_TEMP_LIVE)],
            gpu_temp: block[rel(ADDR_GPU_TEMP_LIVE)],
            cpu_duty: block[rel(0x71)],
            gpu_duty: block[rel(0x89)],
            cpu_speeds,
            gpu_speeds,
            shift_mode: modes[0],
            fan_mode: modes[2],
        })
    }

    /// Write both curve speed tables and the fan/shift mode bytes, then read back and verify.
    pub fn apply(
        &self,
        cpu_speeds: &[u8; CURVE_POINTS],
        gpu_speeds: &[u8; CURVE_POINTS],
        fan_mode: u8,
        shift_mode: u8,
    ) -> Result<(), String> {
        self.write_at(ADDR_CPU_SPEEDS, cpu_speeds, "写入 CPU 曲线")?;
        self.write_at(ADDR_GPU_SPEEDS, gpu_speeds, "写入 GPU 曲线")?;
        self.write_at(ADDR_FAN_MODE, &[fan_mode], "写入 fan_mode")?;
        self.write_at(ADDR_SHIFT_MODE, &[shift_mode], "写入 shift_mode")?;

        let st = self.read_state()?;
        if st.cpu_speeds != *cpu_speeds
            || st.gpu_speeds != *gpu_speeds
            || st.fan_mode != fan_mode
            || st.shift_mode != shift_mode
        {
            return Err(format!(
                "EC 读回校验失败: fan_mode={:#04x} shift={:#04x} cpu={:?} gpu={:?}",
                st.fan_mode, st.shift_mode, st.cpu_speeds, st.gpu_speeds
            ));
        }
        Ok(())
    }

    /// Restore the original speed tables, fan mode and shift mode, then verify.
    pub fn restore_original(&self, orig: &OriginalState) -> Result<(), String> {
        self.apply(
            &orig.cpu_speeds(),
            &orig.gpu_speeds(),
            orig.fan_mode(),
            orig.shift_mode(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_dump() -> [u8; EC_DUMP_LEN] {
        let mut d = [0u8; EC_DUMP_LEN];
        d[ADDR_FW_VERSION..ADDR_FW_VERSION + FW_VERSION_LEN].copy_from_slice(b"15M2IMS1.109");
        for (i, b) in [0u8, 40, 50, 60, 75, 89, 103].iter().enumerate() {
            d[ADDR_CPU_SPEEDS + i] = *b;
        }
        for (i, b) in [0u8, 50, 60, 70, 82, 93, 104].iter().enumerate() {
            d[ADDR_GPU_SPEEDS + i] = *b;
        }
        d[ADDR_FAN_MODE] = FAN_MODE_AUTO;
        d[ADDR_SHIFT_MODE] = 0xC1;
        d
    }

    #[test]
    fn firmware_version_parsing() {
        let d = fake_dump();
        assert_eq!(fw_version_from_dump(&d), "15M2IMS1.109");
    }

    #[test]
    fn original_state_accessors() {
        let orig = OriginalState::from_dump(fake_dump());
        assert_eq!(orig.firmware_version(), "15M2IMS1.109");
        assert_eq!(orig.cpu_speeds(), [0u8, 40, 50, 60, 75, 89, 103]);
        assert_eq!(orig.gpu_speeds(), [0u8, 50, 60, 70, 82, 93, 104]);
        assert_eq!(orig.fan_mode(), FAN_MODE_AUTO);
        assert_eq!(orig.shift_mode(), 0xC1);
    }
}
