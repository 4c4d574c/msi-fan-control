//! The `fand` daemon: applies TOML profiles to the EC, auto-switches on AC/battery
//! changes, re-applies after suspend/EC resets, serves the `fanctl` socket, and
//! restores the factory EC state on exit.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use crate::config::{self, Config, Mode, Profile};
use crate::ec::{self, Ec, OriginalState, CURVE_POINTS, FAN_MODE_ADVANCED, FAN_MODE_AUTO};
use crate::protocol::{ProfileInfo, Request, Response, ResponseData, StatusInfo};
use crate::sensors::{self, SensorReadings};

pub const SOCKET_FILE: &str = "fanctl.sock";
/// Group allowed to talk to the daemon socket (created by install.sh).
pub const SOCKET_GROUP: &str = "msi-fan-control";
const INSTANCE_LOCK_FILE: &str = "fand.lock";
const RUNTIME_STATE_FILE: &str = "runtime.json";
const POLL_INTERVAL: Duration = Duration::from_millis(1000);
const SLEEP_STEP: Duration = Duration::from_millis(100);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
pub const MAX_REQUEST_LINE: usize = 64 * 1024;
pub const MAX_CONNECTIONS: usize = 16;
const MAX_CONSECUTIVE_TICK_ERRORS: u32 = 10;
/// Dynamic mode: force CPU fan to 100 % at or above this temperature.
const CPU_EMERGENCY_TEMP: u8 = 95;
/// Dynamic mode: force GPU fan to 100 % at or above this temperature.
const GPU_EMERGENCY_TEMP: u8 = 90;

struct Context {
    config_path: PathBuf,
    state_dir: PathBuf,
    ec: Ec,
    config: Config,
    original: OriginalState,
    /// `Some(profile)` = controlling fans with that profile; `None` = paused after `restore`.
    active: Option<String>,
    /// True after a manual `profile set`; cleared on the next power-source change.
    manual: bool,
    ac_online: bool,
}

impl Context {
    fn rule_profile(&self, ac: bool) -> Option<String> {
        if !self.config.auto_switch {
            return None;
        }
        let name = if ac {
            &self.config.ac_profile
        } else {
            &self.config.battery_profile
        };
        if self.config.profiles.contains_key(name) {
            Some(name.clone())
        } else {
            None
        }
    }

    fn initial_profile(&self, ac: bool) -> String {
        if let Some(n) = self.rule_profile(ac) {
            return n;
        }
        if self.config.profiles.contains_key("auto") {
            return "auto".to_string();
        }
        self.config
            .profiles
            .keys()
            .next()
            .cloned()
            .unwrap_or_else(|| "auto".to_string())
    }

    /// Fixed targets for `auto` / `curve` profiles: (cpu speeds, gpu speeds, fan_mode).
    /// Returns None for dynamic profiles (targets depend on live temperatures).
    fn fixed_targets(&self, p: &Profile) -> Option<([u8; CURVE_POINTS], [u8; CURVE_POINTS], u8)> {
        match p.mode {
            Mode::Auto => Some((
                self.original.cpu_speeds(),
                self.original.gpu_speeds(),
                FAN_MODE_AUTO,
            )),
            Mode::Curve => Some((
                config::expand_curve(p.cpu.expect("curve profile validated at load")),
                config::expand_curve(p.gpu.expect("curve profile validated at load")),
                FAN_MODE_ADVANCED,
            )),
            Mode::Dynamic => None,
        }
    }

    /// Closed-loop targets for a dynamic profile at the current temperatures.
    /// CPU temperature = max(EC 0x68, rounded-up coretemp max); GPU temperature = EC 0x80.
    fn dynamic_duties(
        p: &Profile,
        ec_cpu_temp: u8,
        ec_gpu_temp: u8,
        s: &SensorReadings,
    ) -> (u8, u8) {
        let core = s
            .cpu_temp_core_max
            .map(|v| v.ceil().clamp(0.0, 125.0) as u8)
            .unwrap_or(0);
        let cpu_t = ec_cpu_temp.max(core);
        let mut cpu = config::eval_curve(
            p.cpu_points.as_deref().expect("dynamic profile validated"),
            cpu_t,
        );
        let mut gpu = config::eval_curve(
            p.gpu_points.as_deref().expect("dynamic profile validated"),
            ec_gpu_temp,
        );
        if cpu_t >= CPU_EMERGENCY_TEMP {
            cpu = 100;
        }
        if ec_gpu_temp >= GPU_EMERGENCY_TEMP {
            gpu = 100;
        }
        (cpu, gpu)
    }

    /// Flat 6-byte speed table for dynamic mode plus the fixed 100 % safety
    /// row at 100 °C, so the EC keeps an independent over-temperature fallback
    /// even if the daemon stops updating.
    fn dynamic_table(duty: u8) -> [u8; CURVE_POINTS] {
        let mut table = [duty; CURVE_POINTS];
        table[CURVE_POINTS - 1] = 100;
        table
    }

    /// Extract the current flat duty from a dynamic table, if it has the
    /// expected `[duty; 6] + [100]` shape.
    fn dynamic_duty(table: &[u8; CURVE_POINTS]) -> Option<u8> {
        let duty = table[0];
        let flat = table[..CURVE_POINTS - 1].iter().all(|&v| v == duty);
        let safe = table[CURVE_POINTS - 1] == 100;
        if flat && safe {
            Some(duty)
        } else {
            None
        }
    }

    fn apply_profile(&mut self, name: &str) -> Result<(), String> {
        let p = self
            .config
            .profiles
            .get(name)
            .cloned()
            .ok_or_else(|| format!("未知预设 `{name}`"))?;
        let shift = p.shift.unwrap_or_else(|| self.original.shift_mode());
        let (cpu, gpu, fan_mode) = match self.fixed_targets(&p) {
            Some(t) => t,
            None => {
                let st = self.ec.read_state()?;
                let s = sensors::read();
                let (dc, dg) = Self::dynamic_duties(&p, st.cpu_temp, st.gpu_temp, &s);
                (
                    Self::dynamic_table(dc),
                    Self::dynamic_table(dg),
                    FAN_MODE_ADVANCED,
                )
            }
        };
        match self.ec.apply(&cpu, &gpu, fan_mode, shift) {
            Ok(()) => Ok(()),
            Err(e) => {
                eprintln!("fand: 应用预设 `{name}` 失败: {e}；尝试恢复原厂状态");
                if let Err(re) = self.ec.restore_original(&self.original) {
                    eprintln!("fand: 恢复原厂状态也失败: {re}");
                }
                Err(e)
            }
        }
    }

    fn tick(&mut self) -> Result<(), String> {
        // Power-source change: release manual override and re-apply the rule profile.
        let s = sensors::read();
        if s.ac_online != self.ac_online {
            self.ac_online = s.ac_online;
            println!(
                "fand: 电源切换 -> {}",
                if s.ac_online { "AC" } else { "电池" }
            );
            if self.active.is_some() && self.config.auto_switch {
                if let Some(name) = self.rule_profile(s.ac_online) {
                    // Commit the target state before applying so a transient
                    // failure is retried against the new power rule instead of
                    // falling back to the previous profile.
                    self.manual = false;
                    self.active = Some(name.clone());
                    self.save_runtime_state();
                    self.apply_profile(&name)?;
                    println!("fand: 自动切换预设 -> `{name}`");
                }
            }
        }

        // Drift detection: re-apply when the EC was reset (suspend/resume, battery loss)
        // or modified externally; for dynamic profiles also track live temperatures.
        if let Some(name) = self.active.clone() {
            let Some(p) = self.config.profiles.get(&name).cloned() else {
                return Ok(());
            };
            let expected_shift = p.shift.unwrap_or_else(|| self.original.shift_mode());
            if p.mode == Mode::Dynamic {
                self.check_dynamic(&name, &p, &s)?;
            } else {
                let st = self.ec.read_state()?;
                let (cpu_exp, gpu_exp, mode_exp) =
                    self.fixed_targets(&p).expect("non-dynamic profile");
                let drift = st.cpu_speeds != cpu_exp
                    || st.gpu_speeds != gpu_exp
                    || st.fan_mode != mode_exp
                    || st.shift_mode != expected_shift;
                if drift {
                    println!("fand: EC 状态偏离当前预设 `{name}`（休眠恢复或外部改动），重新应用");
                    self.apply_profile(&name)?;
                }
            }
        }
        Ok(())
    }

    /// Dynamic-mode tick: compute desired duties from live temps and update the
    /// EC flat speed tables only when the target moved beyond the deadband, the
    /// EC state drifted, or the emergency override requires 100 %.
    fn check_dynamic(&mut self, name: &str, p: &Profile, s: &SensorReadings) -> Result<(), String> {
        let st = self.ec.read_state()?;
        let (dc, dg) = Self::dynamic_duties(p, st.cpu_temp, st.gpu_temp, s);
        let expected_shift = p.shift.unwrap_or_else(|| self.original.shift_mode());
        let mode_ok = st.fan_mode == FAN_MODE_ADVANCED;
        let shift_ok = st.shift_mode == expected_shift;
        let db = p.deadband as i16;
        let acceptable = |current: Option<u8>, desired: u8| -> bool {
            match current {
                None => false,
                Some(c) => {
                    c == desired || (desired != 100 && (c as i16 - desired as i16).abs() <= db)
                }
            }
        };
        let cpu_ok = acceptable(Self::dynamic_duty(&st.cpu_speeds), dc);
        let gpu_ok = acceptable(Self::dynamic_duty(&st.gpu_speeds), dg);
        if mode_ok && shift_ok && cpu_ok && gpu_ok {
            return Ok(());
        }
        println!("fand: 动态预设 `{name}` 更新目标 (cpu {dc}%, gpu {dg}%)");
        self.apply_profile(name)
    }

    fn status(&mut self) -> Result<StatusInfo, String> {
        let st = self.ec.read_state()?;
        let s = sensors::read();
        let active_mode = self
            .active
            .as_ref()
            .and_then(|n| self.config.profiles.get(n))
            .map(|p| p.mode.as_str().to_string());
        Ok(StatusInfo {
            active_profile: self.active.clone(),
            active_mode,
            manual_override: self.manual,
            power: if s.ac_online { "ac" } else { "battery" }.to_string(),
            auto_switch: self.config.auto_switch,
            ac_profile: self.config.ac_profile.clone(),
            battery_profile: self.config.battery_profile.clone(),
            fan_mode: st.fan_mode,
            shift: st.shift_mode,
            ec_cpu_temp: st.cpu_temp,
            ec_gpu_temp: st.gpu_temp,
            cpu_temp_core_max: s.cpu_temp_core_max,
            fan1_rpm: s.fan1_rpm,
            fan2_rpm: s.fan2_rpm,
            cpu_duty: st.cpu_duty,
            gpu_duty: st.gpu_duty,
            cpu_speeds: st.cpu_speeds,
            gpu_speeds: st.gpu_speeds,
        })
    }

    fn set_profile(&mut self, name: &str) -> Result<String, String> {
        if !self.config.profiles.contains_key(name) {
            let names: Vec<&str> = self.config.profiles.keys().map(|s| s.as_str()).collect();
            return Err(format!("未知预设 `{name}`（可用: {}）", names.join(", ")));
        }
        self.apply_profile(name)?;
        self.active = Some(name.to_string());
        self.manual = true;
        self.save_runtime_state();
        let msg = format!("已应用预设 `{name}`（手动）");
        println!("fand: {msg}");
        Ok(msg)
    }

    fn restore_factory(&mut self) -> Result<String, String> {
        self.ec.restore_original(&self.original)?;
        self.active = None;
        self.manual = false;
        self.save_runtime_state();
        let msg = "已恢复原厂 EC 状态，风扇控制暂停；使用 `fanctl profile set <name>` 重新启用"
            .to_string();
        println!("fand: {msg}");
        Ok(msg)
    }

    fn reload_config(&mut self) -> Result<String, String> {
        let new_cfg = Config::load(&self.config_path)?;
        let old_cfg = std::mem::replace(&mut self.config, new_cfg);
        let result = (|| -> Result<String, String> {
            let mut msg = String::from("配置已重载");
            if let Some(active) = self.active.clone() {
                let target = if self.config.profiles.contains_key(&active) {
                    active.clone()
                } else {
                    self.initial_profile(self.ac_online)
                };
                self.apply_profile(&target)?;
                if target != active {
                    msg.push_str(&format!(
                        "，当前预设 `{active}` 已不存在，已切换为 `{target}`"
                    ));
                } else {
                    msg.push_str(&format!("，已重新应用预设 `{target}`"));
                }
                self.active = Some(target);
                self.save_runtime_state();
            } else {
                msg.push_str("，控制处于暂停状态");
            }
            Ok(msg)
        })();
        match &result {
            Ok(msg) => println!("fand: {msg}"),
            Err(_) => self.config = old_cfg,
        }
        result
    }

    /// Restore the factory EC state and drop the snapshot/runtime state on
    /// success so that `fanctl restore-factory` (systemd ExecStopPost) knows
    /// there is nothing to do.
    fn shutdown(&mut self) -> Result<String, String> {
        match self.ec.restore_original(&self.original) {
            Ok(()) => {
                println!("fand: 已恢复原厂 EC 状态");
                remove_state_file(&self.state_dir.join(ec::ORIGINAL_STATE_FILE));
                remove_state_file(&self.state_dir.join(RUNTIME_STATE_FILE));
                Ok("已恢复原厂 EC 状态".to_string())
            }
            Err(e) => {
                eprintln!("fand: 退出时恢复原厂状态失败: {e}（保留快照供 ExecStopPost 重试）");
                Err(e)
            }
        }
    }

    fn save_runtime_state(&self) {
        let state = RuntimeState {
            active: self.active.clone(),
            manual: self.manual,
        };
        if let Err(e) = save_runtime_state(&self.state_dir, &state) {
            eprintln!("fand: 保存运行状态失败: {e}");
        }
    }
}

fn remove_state_file(path: &Path) {
    if let Err(e) = fs::remove_file(path) {
        if e.kind() != std::io::ErrorKind::NotFound {
            eprintln!("fand: 删除 {} 失败: {e}", path.display());
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct RuntimeState {
    active: Option<String>,
    #[serde(default)]
    manual: bool,
}

fn load_runtime_state(state_dir: &Path) -> Option<RuntimeState> {
    let path = state_dir.join(RUNTIME_STATE_FILE);
    let data = fs::read(&path).ok()?;
    match serde_json::from_slice(&data) {
        Ok(state) => Some(state),
        Err(e) => {
            eprintln!("fand: 忽略无法解析的运行状态 {}: {e}", path.display());
            None
        }
    }
}

fn save_runtime_state(state_dir: &Path, state: &RuntimeState) -> Result<(), String> {
    let path = state_dir.join(RUNTIME_STATE_FILE);
    let tmp = state_dir.join("runtime.json.tmp");
    let data = serde_json::to_vec(state).map_err(|e| format!("序列化运行状态失败: {e}"))?;
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| format!("保存运行状态 {} 失败: {e}", tmp.display()))?;
    let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    file.write_all(&data)
        .map_err(|e| format!("保存运行状态 {} 失败: {e}", tmp.display()))?;
    drop(file);
    fs::rename(&tmp, &path).map_err(|e| format!("保存运行状态 {} 失败: {e}", path.display()))?;
    Ok(())
}

fn lock(ctx: &Arc<Mutex<Context>>) -> MutexGuard<'_, Context> {
    ctx.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn profile_info(p: &Profile) -> ProfileInfo {
    ProfileInfo {
        name: p.name.clone(),
        mode: p.mode.as_str().to_string(),
        cpu: p.cpu.map(|a| a.to_vec()),
        gpu: p.gpu.map(|a| a.to_vec()),
        cpu_points: p
            .cpu_points
            .as_ref()
            .map(|pts| pts.iter().map(|&(t, s)| [t, s]).collect()),
        gpu_points: p
            .gpu_points
            .as_ref()
            .map(|pts| pts.iter().map(|&(t, s)| [t, s]).collect()),
        deadband: match p.mode {
            Mode::Dynamic => Some(p.deadband),
            _ => None,
        },
        shift: p.shift.map(config::shift_label),
        shift_raw: p.shift,
    }
}

fn dispatch(ctx: &Arc<Mutex<Context>>, req: Request) -> Response {
    let mut c = lock(ctx);
    match req {
        Request::Status => match c.status() {
            Ok(s) => Response::ok(ResponseData::Status(s)),
            Err(e) => Response::err(e),
        },
        Request::ProfileList => Response::ok(ResponseData::Profiles {
            names: c.config.profiles.keys().cloned().collect(),
            active: c.active.clone(),
        }),
        Request::ProfileShow { name } => match c.config.profiles.get(&name) {
            Some(p) => Response::ok(ResponseData::Profile(profile_info(p))),
            None => Response::err(format!("未知预设 `{name}`")),
        },
        Request::ProfileSet { name } => match c.set_profile(&name) {
            Ok(m) => Response::ok(ResponseData::message(m)),
            Err(e) => Response::err(e),
        },
        Request::Reload => match c.reload_config() {
            Ok(m) => Response::ok(ResponseData::message(m)),
            Err(e) => Response::err(e),
        },
        Request::Restore => match c.restore_factory() {
            Ok(m) => Response::ok(ResponseData::message(m)),
            Err(e) => Response::err(e),
        },
    }
}

fn peer_credentials(stream: &UnixStream) -> Option<(u32, u32)> {
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let res = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut libc::ucred as *mut libc::c_void,
            &mut len,
        )
    };
    if res == 0 {
        Some((cred.uid, cred.gid))
    } else {
        None
    }
}

fn group_gid(name: &str) -> Option<u32> {
    let c_name = std::ffi::CString::new(name).ok()?;
    unsafe {
        let gr = libc::getgrnam(c_name.as_ptr());
        if gr.is_null() {
            None
        } else {
            Some((*gr).gr_gid)
        }
    }
}

fn user_in_group(uid: u32, gid: u32) -> bool {
    let mut buf_len = unsafe { libc::sysconf(libc::_SC_GETPW_R_SIZE_MAX) };
    if buf_len <= 0 {
        buf_len = 1024;
    }
    let mut buf = vec![0 as libc::c_char; buf_len as usize];
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut result: *mut libc::passwd = std::ptr::null_mut();
    let rc = unsafe { libc::getpwuid_r(uid, &mut pwd, buf.as_mut_ptr(), buf.len(), &mut result) };
    if rc != 0 || result.is_null() {
        return false;
    }
    unsafe {
        let primary = pwd.pw_gid;
        if primary == gid {
            return true;
        }
        let name = pwd.pw_name;
        if name.is_null() {
            return false;
        }
        let mut groups = vec![0 as libc::gid_t; 64];
        let mut ngroups = groups.len() as libc::c_int;
        let mut res = libc::getgrouplist(name, primary, groups.as_mut_ptr(), &mut ngroups);
        if res == -1 && ngroups > groups.len() as libc::c_int {
            groups.resize(ngroups as usize, 0);
            res = libc::getgrouplist(name, primary, groups.as_mut_ptr(), &mut ngroups);
        }
        if res == -1 {
            return false;
        }
        groups[..ngroups.max(0) as usize].contains(&gid)
    }
}

fn peer_authorized(stream: &UnixStream, authorized_gid: Option<u32>) -> Result<(), String> {
    let Some((uid, _gid)) = peer_credentials(stream) else {
        return Err("无法获取调用方凭据".to_string());
    };
    let self_uid = unsafe { libc::geteuid() };
    if uid == 0 || uid == self_uid {
        return Ok(());
    }
    if let Some(gid) = authorized_gid {
        if user_in_group(uid, gid) {
            return Ok(());
        }
    }
    Err("无权访问：当前用户不在允许的组内".to_string())
}

/// Read one newline-terminated request line with a hard size cap and a total
/// wall-clock deadline so slow or oversized inputs cannot grow memory/threads.
fn read_request_line(stream: &mut UnixStream) -> Result<Vec<u8>, String> {
    let deadline = Instant::now() + REQUEST_TIMEOUT;
    let mut buf: Vec<u8> = Vec::with_capacity(256);
    let mut chunk = [0u8; 4096];
    loop {
        let now = Instant::now();
        if now >= deadline {
            return Err("读取请求超时".to_string());
        }
        let remaining = deadline - now;
        let _ = stream.set_read_timeout(Some(remaining.max(Duration::from_millis(1))));
        match stream.read(&mut chunk) {
            Ok(0) => {
                if buf.is_empty() {
                    return Err("空请求".to_string());
                }
                break;
            }
            Ok(n) => {
                let bytes = &chunk[..n];
                if let Some(pos) = bytes.iter().position(|&b| b == b'\n') {
                    if buf.len() + pos > MAX_REQUEST_LINE {
                        return Err("请求过长".to_string());
                    }
                    buf.extend_from_slice(&bytes[..pos]);
                    break;
                }
                if buf.len() + n > MAX_REQUEST_LINE {
                    return Err("请求过长".to_string());
                }
                buf.extend_from_slice(bytes);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                return Err("读取请求超时".to_string());
            }
            Err(e) => return Err(format!("读取请求失败: {e}")),
        }
    }
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    Ok(buf)
}

fn handle_conn(mut stream: UnixStream, ctx: Arc<Mutex<Context>>, authorized_gid: Option<u32>) {
    let _ = stream.set_write_timeout(Some(REQUEST_TIMEOUT));

    let resp = (|| -> Response {
        if let Err(e) = peer_authorized(&stream, authorized_gid) {
            return Response::err(e);
        }
        let line = match read_request_line(&mut stream) {
            Ok(line) => line,
            Err(e) => return Response::err(e),
        };
        let req: Request = match serde_json::from_slice(&line) {
            Ok(r) => r,
            Err(e) => return Response::err(format!("无效请求: {e}")),
        };
        dispatch(&ctx, req)
    })();

    let mut out = match serde_json::to_string(&resp) {
        Ok(s) => s,
        Err(_) => r#"{"ok":false,"error":"serialize response failed"}"#.to_string(),
    };
    out.push('\n');
    let _ = stream.write_all(out.as_bytes());
    let _ = stream.flush();
}

struct ActiveGuard(Arc<AtomicUsize>);

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn serve(listener: UnixListener, ctx: Arc<Mutex<Context>>, authorized_gid: Option<u32>) {
    let active = Arc::new(AtomicUsize::new(0));
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let mut reserved = false;
                let mut current = active.load(Ordering::SeqCst);
                while current < MAX_CONNECTIONS {
                    match active.compare_exchange_weak(
                        current,
                        current + 1,
                        Ordering::SeqCst,
                        Ordering::SeqCst,
                    ) {
                        Ok(_) => {
                            reserved = true;
                            break;
                        }
                        Err(actual) => current = actual,
                    }
                }
                if !reserved {
                    let mut stream = stream;
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
                    let _ = stream.write_all("{\"ok\":false,\"error\":\"连接过多\"}\n".as_bytes());
                    continue;
                }
                let guard = ActiveGuard(Arc::clone(&active));
                let c = Arc::clone(&ctx);
                let spawned = thread::Builder::new()
                    .name("fanctl-conn".to_string())
                    .stack_size(256 * 1024)
                    .spawn(move || {
                        let _guard = guard;
                        handle_conn(stream, c, authorized_gid);
                    });
                if let Err(e) = spawned {
                    eprintln!("fand: 创建连接处理线程失败: {e}");
                }
            }
            Err(e) => eprintln!("fand: accept 失败: {e}"),
        }
    }
}

fn acquire_instance_lock(state_dir: &Path) -> Result<File, String> {
    let path = state_dir.join(INSTANCE_LOCK_FILE);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&path)
        .map_err(|e| format!("打开实例锁 {} 失败: {e}", path.display()))?;
    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        return Err(format!(
            "另一个 fand 实例正在运行（无法锁定 {}: {err}）",
            path.display()
        ));
    }
    Ok(file)
}

fn configure_socket_permissions(
    state_dir: &Path,
    socket_path: &Path,
) -> Result<Option<u32>, String> {
    let mut authorized_gid = None;
    if let Some(gid) = group_gid(SOCKET_GROUP) {
        let dir_res = std::os::unix::fs::chown(state_dir, None, Some(gid));
        let sock_res = std::os::unix::fs::chown(socket_path, None, Some(gid));
        match (dir_res, sock_res) {
            (Ok(()), Ok(())) => authorized_gid = Some(gid),
            (Err(e), _) => eprintln!(
                "fand: 无法将运行目录属组设为 {} (gid {gid}): {e}；回退为仅属主可访问",
                SOCKET_GROUP
            ),
            (_, Err(e)) => eprintln!(
                "fand: 无法将 socket 属组设为 {} (gid {gid}): {e}；回退为仅属主可访问",
                SOCKET_GROUP
            ),
        }
    }
    let (dir_mode, sock_mode) = if authorized_gid.is_some() {
        // Group members need path traversal to reach the socket, but must not
        // be able to list the private state directory contents.
        (0o710, 0o660)
    } else {
        (0o700, 0o600)
    };
    fs::set_permissions(state_dir, fs::Permissions::from_mode(dir_mode))
        .map_err(|e| format!("设置运行目录权限失败: {e}"))?;
    fs::set_permissions(socket_path, fs::Permissions::from_mode(sock_mode))
        .map_err(|e| format!("设置 socket 权限失败: {e}"))?;
    Ok(authorized_gid)
}

fn register_signals(shutdown: &Arc<AtomicBool>, reload: &Arc<AtomicBool>) -> Result<(), String> {
    signal_hook::flag::register(signal_hook::consts::SIGTERM, Arc::clone(shutdown))
        .map_err(|e| format!("注册 SIGTERM 处理失败: {e}"))?;
    signal_hook::flag::register(signal_hook::consts::SIGINT, Arc::clone(shutdown))
        .map_err(|e| format!("注册 SIGINT 处理失败: {e}"))?;
    signal_hook::flag::register(signal_hook::consts::SIGHUP, Arc::clone(reload))
        .map_err(|e| format!("注册 SIGHUP 处理失败: {e}"))?;
    Ok(())
}

/// Tell systemd about readiness/watchdog pings when running under its supervision.
fn notify_systemd(message: &str) {
    use std::os::unix::net::{SocketAddr, UnixDatagram};
    let Some(socket) = std::env::var_os("NOTIFY_SOCKET") else {
        return;
    };
    let socket = socket.to_string_lossy();
    let send = || -> std::io::Result<()> {
        let datagram = UnixDatagram::unbound()?;
        if let Some(name) = socket.strip_prefix('@') {
            use std::os::linux::net::SocketAddrExt;
            let addr = SocketAddr::from_abstract_name(name.as_bytes())?;
            datagram.connect_addr(&addr)?;
        } else {
            datagram.connect(socket.as_ref())?;
        }
        datagram.send(message.as_bytes())?;
        Ok(())
    };
    let _ = send();
}

/// Run the daemon until SIGTERM/SIGINT, then restore the factory EC state.
pub fn start(
    config_path: PathBuf,
    socket_path: PathBuf,
    state_dir: PathBuf,
    ec_path: PathBuf,
) -> Result<(), String> {
    fs::create_dir_all(&state_dir)
        .map_err(|e| format!("创建运行目录 {} 失败: {e}", state_dir.display()))?;
    fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("设置运行目录权限 {} 失败: {e}", state_dir.display()))?;
    let _lock = acquire_instance_lock(&state_dir)?;

    let ec = Ec::open(&ec_path)?;
    let fw = ec.verify_model()?;
    println!("fand: EC 固件 {fw}");

    let orig_path = state_dir.join(ec::ORIGINAL_STATE_FILE);
    let had_snapshot = orig_path.exists();
    let original = if had_snapshot {
        let o = OriginalState::load(&orig_path)?;
        println!(
            "fand: 使用已保存的原厂快照 {}（固件 {}）",
            orig_path.display(),
            o.firmware_version()
        );
        o
    } else {
        let o = OriginalState::from_dump(ec.dump()?);
        o.save(&orig_path)?;
        println!("fand: 已保存原厂 EC 快照到 {}", orig_path.display());
        o
    };

    let config = match Config::load(&config_path) {
        Ok(c) => c,
        Err(e) => {
            if !had_snapshot {
                remove_state_file(&orig_path);
            }
            return Err(e);
        }
    };
    let ac_online = sensors::read().ac_online;

    let mut ctx = Context {
        config_path,
        state_dir,
        ec,
        config,
        original,
        active: None,
        manual: false,
        ac_online,
    };

    // Socket setup happens before any EC write so failures leave the EC untouched.
    if let Some(parent) = socket_path.parent() {
        if !parent.as_os_str().is_empty() {
            if let Err(e) = fs::create_dir_all(parent) {
                if !had_snapshot {
                    remove_state_file(&orig_path);
                }
                return Err(format!("创建 socket 目录 {} 失败: {e}", parent.display()));
            }
        }
    }
    match fs::remove_file(&socket_path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            if !had_snapshot {
                remove_state_file(&orig_path);
            }
            return Err(format!("删除旧 socket {} 失败: {e}", socket_path.display()));
        }
    }
    let listener = match UnixListener::bind(&socket_path) {
        Ok(l) => l,
        Err(e) => {
            if !had_snapshot {
                remove_state_file(&orig_path);
            }
            return Err(format!("绑定 socket {} 失败: {e}", socket_path.display()));
        }
    };
    let authorized_gid = match configure_socket_permissions(&ctx.state_dir, &socket_path) {
        Ok(gid) => gid,
        Err(e) => {
            let _ = fs::remove_file(&socket_path);
            if !had_snapshot {
                remove_state_file(&orig_path);
            }
            return Err(e);
        }
    };

    let shutdown = Arc::new(AtomicBool::new(false));
    let reload = Arc::new(AtomicBool::new(false));
    if let Err(e) = register_signals(&shutdown, &reload) {
        let _ = fs::remove_file(&socket_path);
        if !had_snapshot {
            remove_state_file(&orig_path);
        }
        return Err(e);
    }

    // After a crash/unclean run (snapshot present) resume the persisted
    // active/manual/paused state; on a clean start use the AC/battery rule.
    let saved = if had_snapshot {
        load_runtime_state(&ctx.state_dir)
    } else {
        None
    };
    let mut recovered = false;
    let chosen: Option<String> = match saved {
        Some(state) => {
            recovered = true;
            match state.active {
                Some(name) if ctx.config.profiles.contains_key(&name) => {
                    ctx.manual = state.manual;
                    Some(name)
                }
                Some(_) => {
                    ctx.manual = false;
                    Some(ctx.initial_profile(ac_online))
                }
                None => {
                    ctx.manual = false;
                    None
                }
            }
        }
        None => Some(ctx.initial_profile(ac_online)),
    };
    ctx.active = chosen.clone();
    if let Some(name) = &chosen {
        if let Err(e) = ctx.apply_profile(name) {
            let _ = fs::remove_file(&socket_path);
            let restored = ctx.ec.restore_original(&ctx.original).is_ok();
            if !had_snapshot && restored {
                remove_state_file(&ctx.state_dir.join(ec::ORIGINAL_STATE_FILE));
                remove_state_file(&ctx.state_dir.join(RUNTIME_STATE_FILE));
            }
            return Err(format!("应用初始预设 `{name}` 失败: {e}"));
        }
        println!(
            "fand: {} -> `{name}`",
            if recovered {
                "恢复上次预设"
            } else {
                "初始预设"
            }
        );
    } else {
        println!("fand: 恢复暂停状态（保持原厂 EC，不接管风扇）");
    }
    ctx.save_runtime_state();

    let ctx = Arc::new(Mutex::new(ctx));
    {
        let c = Arc::clone(&ctx);
        let spawned = thread::Builder::new()
            .name("fand-serve".to_string())
            .spawn(move || serve(listener, c, authorized_gid));
        if let Err(e) = spawned {
            let _ = fs::remove_file(&socket_path);
            let _ = lock(&ctx).shutdown();
            return Err(format!("启动 socket 服务线程失败: {e}"));
        }
    }
    notify_systemd("READY=1");

    let mut consecutive_errors: u32 = 0;
    loop {
        if shutdown.load(Ordering::SeqCst) {
            break;
        }
        notify_systemd("WATCHDOG=1");
        if reload.swap(false, Ordering::SeqCst) {
            println!("fand: 收到 SIGHUP，重载配置");
            let r = lock(&ctx).reload_config();
            if let Err(e) = r {
                eprintln!("fand: 重载配置失败（保留旧配置）: {e}");
            }
        }

        match lock(&ctx).tick() {
            Ok(()) => consecutive_errors = 0,
            Err(e) => {
                consecutive_errors += 1;
                eprintln!(
                    "fand: 状态检查失败 ({consecutive_errors}/{MAX_CONSECUTIVE_TICK_ERRORS}): {e}"
                );
                if consecutive_errors >= MAX_CONSECUTIVE_TICK_ERRORS {
                    eprintln!("fand: 连续状态检查失败，恢复原厂状态并退出");
                    let _ = fs::remove_file(&socket_path);
                    let restore_note = match lock(&ctx).shutdown() {
                        Ok(_) => String::new(),
                        Err(re) => format!("；恢复原厂状态失败: {re}"),
                    };
                    return Err(format!(
                        "连续 {MAX_CONSECUTIVE_TICK_ERRORS} 次状态检查失败: {e}{restore_note}"
                    ));
                }
            }
        }

        let deadline = Instant::now() + POLL_INTERVAL;
        while Instant::now() < deadline {
            if shutdown.load(Ordering::SeqCst) || reload.load(Ordering::SeqCst) {
                break;
            }
            thread::sleep(SLEEP_STEP);
        }
    }

    let res = lock(&ctx).shutdown();
    let _ = fs::remove_file(&socket_path);
    res.map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Profile;

    fn dynamic_profile(cpu: Vec<(u8, u8)>, gpu: Vec<(u8, u8)>) -> Profile {
        Profile {
            name: "dyn".into(),
            mode: Mode::Dynamic,
            cpu: None,
            gpu: None,
            cpu_points: Some(cpu),
            gpu_points: Some(gpu),
            deadband: 2,
            shift: Some(0xC4),
        }
    }

    fn no_core() -> SensorReadings {
        SensorReadings {
            cpu_temp_core_max: None,
            ..Default::default()
        }
    }

    #[test]
    fn dynamic_duties_follow_temps() {
        let p = dynamic_profile(
            vec![(45, 0), (55, 20), (65, 40), (75, 60), (85, 85), (92, 100)],
            vec![(45, 0), (55, 20), (65, 40), (75, 60), (85, 85), (90, 100)],
        );
        let s = no_core();
        assert_eq!(Context::dynamic_duties(&p, 50, 45, &s), (10, 0));
        assert_eq!(Context::dynamic_duties(&p, 75, 70, &s), (60, 50));
        assert_eq!(Context::dynamic_duties(&p, 40, 30, &s), (0, 0));
        assert_eq!(Context::dynamic_duties(&p, 92, 90, &s), (100, 100));
        assert_eq!(Context::dynamic_duties(&p, 99, 99, &s), (100, 100));
    }

    #[test]
    fn dynamic_duties_use_max_of_ec_and_coretemp() {
        let p = dynamic_profile(vec![(45, 0), (75, 60), (85, 85)], vec![(45, 0), (85, 85)]);
        // coretemp higher than EC (77 °C -> between 75 (60%) and 85 (85%) = 65%)
        let s = SensorReadings {
            cpu_temp_core_max: Some(77.0),
            ..Default::default()
        };
        assert_eq!(Context::dynamic_duties(&p, 50, 45, &s), (65, 0));
        // coretemp 77.2 rounds up to 78 -> 67.5 -> 68
        let s = SensorReadings {
            cpu_temp_core_max: Some(77.2),
            ..Default::default()
        };
        assert_eq!(Context::dynamic_duties(&p, 50, 45, &s), (68, 0));
        // EC higher than coretemp wins
        let s = SensorReadings {
            cpu_temp_core_max: Some(40.0),
            ..Default::default()
        };
        assert_eq!(Context::dynamic_duties(&p, 80, 45, &s), (73, 0));
    }

    #[test]
    fn dynamic_emergency_override() {
        let p = dynamic_profile(
            vec![(45, 0), (80, 50), (110, 100)],
            vec![(45, 0), (80, 50), (110, 100)],
        );
        let s = no_core();
        assert_eq!(Context::dynamic_duties(&p, 80, 80, &s), (50, 50));
        assert_eq!(Context::dynamic_duties(&p, 94, 89, &s), (73, 65));
        // emergency thresholds force 100 %
        assert_eq!(Context::dynamic_duties(&p, 95, 45, &s), (100, 0));
        assert_eq!(Context::dynamic_duties(&p, 45, 90, &s), (0, 100));
        // coretemp can also trigger the CPU emergency
        let s = SensorReadings {
            cpu_temp_core_max: Some(96.0),
            ..Default::default()
        };
        assert_eq!(Context::dynamic_duties(&p, 50, 45, &s), (100, 0));
    }

    #[test]
    fn dynamic_table_layout_and_detection() {
        assert_eq!(Context::dynamic_table(60), [60, 60, 60, 60, 60, 60, 100]);
        assert_eq!(Context::dynamic_duty(&Context::dynamic_table(60)), Some(60));
        assert_eq!(Context::dynamic_duty(&Context::dynamic_table(0)), Some(0));
        assert_eq!(
            Context::dynamic_duty(&Context::dynamic_table(100)),
            Some(100)
        );
        // Legacy flat tables without the 100 °C safety row are treated as drift.
        assert_eq!(Context::dynamic_duty(&[60; 7]), None);
        assert_eq!(Context::dynamic_duty(&[0; 7]), None);
        assert_eq!(Context::dynamic_duty(&[60, 60, 60, 60, 60, 60, 61]), None);
        assert_eq!(Context::dynamic_duty(&[0, 40, 50, 60, 75, 89, 103]), None);
    }
}
