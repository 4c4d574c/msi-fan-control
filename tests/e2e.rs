//! End-to-end tests for `fand` + protocol using a fake EC memory file and a fake
//! power_supply directory. No root required.

use msi_fan_control::daemon::{MAX_CONNECTIONS, MAX_REQUEST_LINE};
use msi_fan_control::protocol::{self, Request, ResponseData};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const FW: &[u8] = b"15M2IMS1.109";

const CPU_TEMPS: [u8; 7] = [50, 57, 64, 70, 76, 82, 100];
const CPU_SPEEDS: [u8; 7] = [0, 40, 50, 60, 75, 89, 103];
const GPU_TEMPS: [u8; 7] = [50, 55, 60, 65, 70, 75, 100];
const GPU_SPEEDS: [u8; 7] = [0, 50, 60, 70, 82, 93, 104];

fn fake_ec_dump() -> [u8; 256] {
    let mut d = [0u8; 256];
    d[0x68] = 60;
    d[0x6A..0x71].copy_from_slice(&CPU_TEMPS);
    d[0x71] = 103;
    d[0x72..0x79].copy_from_slice(&CPU_SPEEDS);
    d[0x80] = 55;
    d[0x82..0x89].copy_from_slice(&GPU_TEMPS);
    d[0x89] = 70;
    d[0x8A..0x91].copy_from_slice(&GPU_SPEEDS);
    d[0xA0..0xA0 + FW.len()].copy_from_slice(FW);
    d[0xD2] = 0xC1;
    d[0xD4] = 0x0D;
    d
}

fn temp_dir(tag: &str) -> PathBuf {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "msi-fan-control-test-{}-{}-{}",
        std::process::id(),
        tag,
        n
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_fake_power(dir: &Path, ac_online: bool) {
    let ac = dir.join("ADP1");
    fs::create_dir_all(&ac).unwrap();
    fs::write(ac.join("type"), "Mains\n").unwrap();
    fs::write(ac.join("online"), if ac_online { "1\n" } else { "0\n" }).unwrap();
    let bat = dir.join("BAT1");
    fs::create_dir_all(&bat).unwrap();
    fs::write(bat.join("type"), "Battery\n").unwrap();
}

fn set_ac_online(dir: &Path, online: bool) {
    fs::write(dir.join("ADP1/online"), if online { "1\n" } else { "0\n" }).unwrap();
}

struct Daemon {
    child: Child,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn wait_until<F: FnMut() -> bool>(what: &str, timeout: Duration, mut f: F) {
    let deadline = Instant::now() + timeout;
    loop {
        if f() {
            return;
        }
        if Instant::now() >= deadline {
            panic!("timeout waiting for: {what}");
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn write_fake_hwmon(dir: &Path, core_temp_mc: i64) {
    let core = dir.join("hwmon0");
    fs::create_dir_all(&core).unwrap();
    fs::write(core.join("name"), "coretemp\n").unwrap();
    fs::write(core.join("temp1_input"), format!("{core_temp_mc}\n")).unwrap();
    let fan = dir.join("hwmon1");
    fs::create_dir_all(&fan).unwrap();
    fs::write(fan.join("name"), "msi_wmi_platform\n").unwrap();
    fs::write(fan.join("fan1_input"), "3000\n").unwrap();
    fs::write(fan.join("fan2_input"), "3100\n").unwrap();
}

fn daemon_command(
    ec: &Path,
    config: &Path,
    state_dir: &Path,
    socket: &Path,
    power_dir: &Path,
    hwmon_dir: &Path,
) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_fand"));
    cmd.arg("--config")
        .arg(config)
        .arg("--state-dir")
        .arg(state_dir)
        .arg("--socket")
        .arg(socket)
        .arg("--ec-path")
        .arg(ec)
        .env("MSI_FAN_CONTROL_POWER_SUPPLY_DIR", power_dir)
        .env("MSI_FAN_CONTROL_HWMON_DIR", hwmon_dir);
    cmd
}

fn start_daemon(
    ec: &Path,
    config: &Path,
    state_dir: &Path,
    socket: &Path,
    power_dir: &Path,
    hwmon_dir: &Path,
) -> Daemon {
    let child = daemon_command(ec, config, state_dir, socket, power_dir, hwmon_dir)
        .spawn()
        .unwrap();
    wait_until("daemon socket", Duration::from_secs(5), || socket.exists());
    wait_until("daemon ready", Duration::from_secs(5), || {
        protocol::roundtrip(socket, &Request::Status)
            .map(|r| r.ok)
            .unwrap_or(false)
    });
    Daemon { child }
}

fn dtable(duty: u8) -> [u8; 7] {
    [duty, duty, duty, duty, duty, duty, 100]
}

fn read_line_from(stream: &mut UnixStream) -> String {
    let mut data = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match stream.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => {
                if byte[0] == b'\n' {
                    break;
                }
                data.push(byte[0]);
            }
            Err(e) => {
                panic!("read failed: {e}; got {:?}", String::from_utf8_lossy(&data));
            }
        }
    }
    String::from_utf8_lossy(&data).to_string()
}

fn status(socket: &Path) -> msi_fan_control::protocol::StatusInfo {
    let resp = protocol::roundtrip(socket, &Request::Status).unwrap();
    assert!(resp.ok, "status error: {:?}", resp.error);
    match resp.data {
        Some(ResponseData::Status(s)) => s,
        other => panic!("unexpected status response: {other:?}"),
    }
}

fn request_ok(socket: &Path, req: Request) -> String {
    let resp = protocol::roundtrip(socket, &req).unwrap();
    assert!(resp.ok, "request {req:?} failed: {:?}", resp.error);
    match resp.data {
        Some(ResponseData::Message { text }) => text,
        other => panic!("unexpected response: {other:?}"),
    }
}

fn ec_bytes(ec: &Path) -> [u8; 256] {
    let v = fs::read(ec).unwrap();
    assert_eq!(v.len(), 256);
    let mut d = [0u8; 256];
    d.copy_from_slice(&v);
    d
}

fn wait_ec<F: FnMut(&[u8; 256]) -> bool>(what: &str, ec: &Path, mut f: F) {
    wait_until(what, Duration::from_secs(5), || f(&ec_bytes(ec)));
}

/// pwrite a few bytes into the fake EC file (avoids truncating while the daemon reads).
fn write_ec_at(ec: &Path, off: usize, data: &[u8]) {
    use std::os::unix::fs::FileExt;
    let f = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(ec)
        .unwrap();
    f.write_all_at(data, off as u64).unwrap();
}

fn write_test_config(path: &Path, quiet_cpu: [u8; 6]) {
    let mut text = include_str!("../config/config.toml").to_string();
    // The e2e test uses explicit profile switches: start on `balanced`, not the
    // dynamic default `smart`.
    text = text.replace("ac_profile = \"smart\"", "ac_profile = \"balanced\"");
    assert!(
        text.contains("ac_profile = \"balanced\""),
        "test config replacement failed"
    );
    // Replace only the quiet profile's cpu line.
    let old = "cpu = [0, 0, 20, 35, 55, 80]\ngpu = [0, 0, 20, 35, 55, 80]";
    let new = format!(
        "cpu = [{}, {}, {}, {}, {}, {}]\ngpu = [0, 0, 20, 35, 55, 80]",
        quiet_cpu[0], quiet_cpu[1], quiet_cpu[2], quiet_cpu[3], quiet_cpu[4], quiet_cpu[5]
    );
    text = text.replace(old, &new);
    assert!(text.contains(&new), "test config replacement failed");
    fs::write(path, text).unwrap();
}

#[test]
fn daemon_end_to_end_with_fake_ec() {
    let dir = temp_dir("e2e");
    let ec = dir.join("fake_ec.bin");
    let original = fake_ec_dump();
    fs::write(&ec, original).unwrap();

    let ps = dir.join("power_supply");
    write_fake_power(&ps, true);
    let hwmon = dir.join("hwmon");
    write_fake_hwmon(&hwmon, 50000);
    let config = dir.join("config.toml");
    write_test_config(&config, [0, 0, 20, 35, 55, 80]);
    let state_dir = dir.join("state");
    let socket = state_dir.join("fanctl.sock");

    let mut daemon = start_daemon(&ec, &config, &state_dir, &socket, &ps, &hwmon);

    // 1. Initial profile on AC is `balanced` (curve + advanced + original shift).
    wait_ec("initial balanced applied", &ec, |d| {
        d[0xD4] == 0x8D
            && d[0xD2] == 0xC1
            && d[0x72..0x79] == [25, 35, 45, 55, 70, 90, 100]
            && d[0x8A..0x91] == [20, 30, 40, 55, 70, 90, 100]
    });
    assert!(state_dir.join("original.bin").exists(), "snapshot saved");
    let snap_mode = fs::metadata(state_dir.join("original.bin"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(snap_mode, 0o600, "snapshot must be private");
    let sock_mode = fs::metadata(&socket).unwrap().permissions().mode() & 0o777;
    assert!(
        sock_mode == 0o600 || sock_mode == 0o660,
        "unexpected socket mode {sock_mode:o}"
    );
    assert_eq!(sock_mode & 0o007, 0, "socket must not be world accessible");
    let state_mode = fs::metadata(&state_dir).unwrap().permissions().mode() & 0o777;
    let expected_state = if sock_mode == 0o660 { 0o710 } else { 0o700 };
    assert_eq!(
        state_mode, expected_state,
        "state dir must allow group traversal only when socket is group-accessible"
    );
    assert_eq!(
        state_mode & 0o007,
        0,
        "state dir must not be world accessible"
    );
    let st = status(&socket);
    assert_eq!(st.active_profile.as_deref(), Some("balanced"));
    assert_eq!(st.active_mode.as_deref(), Some("curve"));
    assert!(!st.manual_override);
    assert_eq!(st.power, "ac");
    assert_eq!(st.fan_mode, 0x8D);
    assert_eq!(st.cpu_speeds, [25, 35, 45, 55, 70, 90, 100]);
    assert_eq!(st.gpu_duty, 70);

    // 1b. External shift change on a profile without a shift override is healed.
    write_ec_at(&ec, 0xD2, &[0xC4]);
    wait_ec("shift drift restored", &ec, |d| d[0xD2] == 0xC1);

    // 2. CLI binary works.
    let out = Command::new(env!("CARGO_BIN_EXE_fanctl"))
        .arg("--socket")
        .arg(&socket)
        .arg("status")
        .output()
        .unwrap();
    assert!(out.status.success(), "fanctl status failed: {:?}", out);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Active profile: balanced (auto)"),
        "{stdout}"
    );

    // 3. profile list / show
    let resp = protocol::roundtrip(&socket, &Request::ProfileList).unwrap();
    match resp.data {
        Some(ResponseData::Profiles { names, active }) => {
            assert_eq!(
                names,
                vec!["auto", "balanced", "full", "performance", "quiet", "smart"]
            );
            assert_eq!(active.as_deref(), Some("balanced"));
        }
        other => panic!("unexpected: {other:?}"),
    }
    let resp = protocol::roundtrip(
        &socket,
        &Request::ProfileShow {
            name: "performance".into(),
        },
    )
    .unwrap();
    match resp.data {
        Some(ResponseData::Profile(p)) => {
            assert_eq!(p.mode, "curve");
            assert_eq!(p.shift_raw, Some(0xC4));
            assert_eq!(p.cpu.unwrap().len(), 6);
        }
        other => panic!("unexpected: {other:?}"),
    }

    // 4. Manual set to performance: curve + extreme shift.
    request_ok(
        &socket,
        Request::ProfileSet {
            name: "performance".into(),
        },
    );
    wait_ec("performance applied", &ec, |d| {
        d[0xD4] == 0x8D
            && d[0xD2] == 0xC4
            && d[0x72..0x79] == [35, 45, 55, 70, 85, 100, 100]
            && d[0x8A..0x91] == [30, 45, 60, 75, 90, 100, 100]
    });
    let st = status(&socket);
    assert_eq!(st.active_profile.as_deref(), Some("performance"));
    assert!(st.manual_override);
    assert_eq!(st.shift, 0xC4);

    // 5. Unplug AC -> auto-switch to `quiet`, clearing manual override.
    set_ac_online(&ps, false);
    wait_ec("quiet applied on battery", &ec, |d| {
        d[0xD4] == 0x8D
            && d[0xD2] == 0xC1 // shift back to original since quiet has no shift
            && d[0x72..0x79] == [0, 0, 20, 35, 55, 80, 100]
            && d[0x8A..0x91] == [0, 0, 20, 35, 55, 80, 100]
    });
    let st = status(&socket);
    assert_eq!(st.active_profile.as_deref(), Some("quiet"));
    assert!(!st.manual_override);
    assert_eq!(st.power, "battery");

    // 6. Plug AC back in -> `balanced` again.
    set_ac_online(&ps, true);
    wait_ec("balanced re-applied on AC", &ec, |d| {
        d[0xD4] == 0x8D && d[0xD2] == 0xC1 && d[0x72..0x79] == [25, 35, 45, 55, 70, 90, 100]
    });

    // 7. External EC reset (like resume from suspend): daemon re-applies.
    fs::write(&ec, original).unwrap();
    wait_ec("re-applied after EC reset", &ec, |d| {
        d[0xD4] == 0x8D && d[0x72..0x79] == [25, 35, 45, 55, 70, 90, 100]
    });

    // 8. Reload config with a changed quiet curve, after switching to quiet.
    request_ok(
        &socket,
        Request::ProfileSet {
            name: "quiet".into(),
        },
    );
    write_test_config(&config, [0, 0, 10, 20, 30, 40]);
    request_ok(&socket, Request::Reload);
    wait_ec("reloaded quiet curve applied", &ec, |d| {
        d[0x72..0x79] == [0, 0, 10, 20, 30, 40, 100]
    });

    // 9. Restore: factory state immediately and stay there (control paused).
    request_ok(&socket, Request::Restore);
    assert_eq!(
        ec_bytes(&ec),
        original,
        "restore must reproduce factory EC bytes"
    );
    let st = status(&socket);
    assert_eq!(st.active_profile, None);
    assert!(!st.manual_override);
    thread::sleep(Duration::from_millis(1500));
    assert_eq!(ec_bytes(&ec), original, "paused daemon must not re-apply");

    // 10. Resume with `full`, then graceful SIGTERM => factory restored + snapshot removed.
    request_ok(
        &socket,
        Request::ProfileSet {
            name: "full".into(),
        },
    );
    wait_ec("full applied", &ec, |d| {
        d[0xD4] == 0x8D && d[0xD2] == 0xC4 && d[0x72..0x79] == [100; 7] && d[0x8A..0x91] == [100; 7]
    });
    let pid = daemon.child.id() as i32;
    unsafe {
        libc_kill(pid, 15); // SIGTERM
    }
    let exit = daemon.child.wait().unwrap();
    assert!(exit.success(), "daemon should exit cleanly on SIGTERM");
    assert_eq!(
        ec_bytes(&ec),
        original,
        "graceful exit must restore factory EC"
    );
    assert!(
        !state_dir.join("original.bin").exists(),
        "snapshot removed on clean exit"
    );
    assert!(
        !state_dir.join("runtime.json").exists(),
        "runtime state removed on clean exit"
    );
    drop(daemon);

    // 11. Crash case: kill -9, then ExecStopPost fallback `fanctl restore-factory`.
    let mut daemon2 = start_daemon(&ec, &config, &state_dir, &socket, &ps, &hwmon);
    request_ok(
        &socket,
        Request::ProfileSet {
            name: "performance".into(),
        },
    );
    wait_ec("performance applied (2nd daemon)", &ec, |d| {
        d[0xD2] == 0xC4 && d[0x72..0x79] == [35, 45, 55, 70, 85, 100, 100]
    });
    let pid2 = daemon2.child.id() as i32;
    unsafe {
        libc_kill(pid2, 9); // SIGKILL
    }
    let _ = daemon2.child.wait();
    drop(daemon2);
    assert_ne!(ec_bytes(&ec), original, "kill -9 leaves EC modified");
    let out = Command::new(env!("CARGO_BIN_EXE_fanctl"))
        .arg("--state-dir")
        .arg(&state_dir)
        .arg("--ec-path")
        .arg(&ec)
        .arg("restore-factory")
        .output()
        .unwrap();
    assert!(out.status.success(), "restore-factory failed: {:?}", out);
    assert_eq!(
        ec_bytes(&ec),
        original,
        "restore-factory must restore factory EC"
    );
    assert_refuses_other_firmware(&state_dir);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn dynamic_profile_tracks_temperatures() {
    let dir = temp_dir("dynamic");
    let ec = dir.join("fake_ec.bin");
    let mut dump = fake_ec_dump();
    dump[0x68] = 50; // EC CPU temp
    dump[0x80] = 45; // EC GPU temp
    fs::write(&ec, dump).unwrap();

    let ps = dir.join("power_supply");
    write_fake_power(&ps, true);
    let hwmon = dir.join("hwmon");
    write_fake_hwmon(&hwmon, 30000); // coretemp max 30 °C (below EC CPU temp)
    let config = dir.join("config.toml");
    // Default config: ac_profile = "smart" (dynamic closed-loop).
    fs::write(&config, include_str!("../config/config.toml")).unwrap();
    let state_dir = dir.join("state");
    let socket = state_dir.join("fanctl.sock");

    let mut daemon = start_daemon(&ec, &config, &state_dir, &socket, &ps, &hwmon);

    // 1. Initial dynamic targets: CPU 50 °C -> 10 %, GPU 45 °C -> 0 %.
    //    The last speed slot (100 °C) must always stay at 100 % as EC failsafe.
    wait_ec("dynamic initial targets", &ec, |d| {
        d[0xD4] == 0x8D
            && d[0xD2] == 0xC4
            && d[0x72..0x79] == dtable(10)[..]
            && d[0x8A..0x91] == dtable(0)[..]
    });
    let st = status(&socket);
    assert_eq!(st.active_profile.as_deref(), Some("smart"));
    assert_eq!(st.active_mode.as_deref(), Some("dynamic"));
    assert!(!st.manual_override);
    assert_eq!(st.shift, 0xC4);
    assert_eq!(st.cpu_speeds, dtable(10));
    {
        let bytes = ec_bytes(&ec);
        assert_eq!(bytes[0x78], 100, "CPU 100 °C failsafe row must stay 100%");
        assert_eq!(bytes[0x90], 100, "GPU 100 °C failsafe row must stay 100%");
    }

    // 2. Temperatures rise: CPU 75 °C -> 60 %, GPU 70 °C -> 50 %.
    write_ec_at(&ec, 0x68, &[75]);
    write_ec_at(&ec, 0x80, &[70]);
    wait_ec("dynamic follows rising temps", &ec, |d| {
        d[0x72..0x79] == dtable(60)[..] && d[0x8A..0x91] == dtable(50)[..]
    });

    // 3. coretemp max can drive the CPU fan when it is hotter than EC temp:
    //    EC CPU 50, coretemp 77 -> CPU temp 77 -> 65 %; GPU 45 -> 0 %.
    write_fake_hwmon(&hwmon, 77000);
    write_ec_at(&ec, 0x68, &[50]);
    write_ec_at(&ec, 0x80, &[45]);
    wait_ec("coretemp source drives CPU fan", &ec, |d| {
        d[0x72..0x79] == dtable(65)[..] && d[0x8A..0x91] == dtable(0)[..]
    });

    // 4. Emergency override: CPU 96 °C and GPU 91 °C force 100 % on both fans.
    write_fake_hwmon(&hwmon, 30000);
    write_ec_at(&ec, 0x68, &[96]);
    write_ec_at(&ec, 0x80, &[91]);
    wait_ec("emergency override 100%", &ec, |d| {
        d[0x72..0x79] == [100; 7] && d[0x8A..0x91] == [100; 7]
    });

    // 5. Deadband: cool down to CPU 48 -> 6 %, GPU 43 -> 0 %.
    write_ec_at(&ec, 0x68, &[48]);
    write_ec_at(&ec, 0x80, &[43]);
    wait_ec("low temps applied", &ec, |d| {
        d[0x72..0x79] == dtable(6)[..] && d[0x8A..0x91] == dtable(0)[..]
    });
    // CPU 49 °C -> desired 8 % (2 points away, within deadband 2): stays 6 %.
    write_ec_at(&ec, 0x68, &[49]);
    thread::sleep(Duration::from_millis(2500));
    assert_eq!(
        &ec_bytes(&ec)[0x72..0x79],
        &dtable(6)[..],
        "deadband should hold 6% at 49°C (desired 8%)"
    );
    // CPU 50 °C -> desired 10 % (4 points away): updates.
    write_ec_at(&ec, 0x68, &[50]);
    wait_ec("deadband exited at 50C", &ec, |d| {
        d[0x72..0x79] == dtable(10)[..]
    });

    // 6. Recovers after external EC reset (like resume): dynamic tables re-applied.
    fs::write(&ec, dump).unwrap(); // original dump has EC CPU 50 / GPU 45
    wait_ec("dynamic re-applied after EC reset", &ec, |d| {
        d[0xD4] == 0x8D && d[0x72..0x79] == dtable(10)[..] && d[0x8A..0x91] == dtable(0)[..]
    });
    // 7. Even a SIGKILL while running leaves the EC 100 °C failsafe rows at 100 %.
    let pid = daemon.child.id() as i32;
    unsafe {
        libc_kill(pid, 9);
    }
    let _ = daemon.child.wait();
    let bytes = ec_bytes(&ec);
    assert_eq!(bytes[0x78], 100);
    assert_eq!(bytes[0x90], 100);
    drop(daemon);
    let _ = fs::remove_dir_all(&dir);
}

struct TestEnv {
    dir: PathBuf,
    ec: PathBuf,
    original: [u8; 256],
    ps: PathBuf,
    hwmon: PathBuf,
    config: PathBuf,
    state_dir: PathBuf,
    socket: PathBuf,
}

fn test_config_text() -> String {
    let mut text = include_str!("../config/config.toml").to_string();
    text = text.replace("ac_profile = \"smart\"", "ac_profile = \"balanced\"");
    text
}

fn test_env(tag: &str, config_text: &str) -> TestEnv {
    let dir = temp_dir(tag);
    let ec = dir.join("fake_ec.bin");
    let original = fake_ec_dump();
    fs::write(&ec, original).unwrap();
    let ps = dir.join("power_supply");
    write_fake_power(&ps, true);
    let hwmon = dir.join("hwmon");
    write_fake_hwmon(&hwmon, 30000);
    let config = dir.join("config.toml");
    fs::write(&config, config_text).unwrap();
    let state_dir = dir.join("state");
    let socket = state_dir.join("fanctl.sock");
    TestEnv {
        dir,
        ec,
        original,
        ps,
        hwmon,
        config,
        state_dir,
        socket,
    }
}

#[test]
fn startup_failure_leaves_ec_untouched() {
    let env = test_env("failstart", &test_config_text());
    let blocker = env.dir.join("blocker");
    fs::write(&blocker, "not a directory").unwrap();
    let bad_socket = blocker.join("fanctl.sock");
    let out = daemon_command(
        &env.ec,
        &env.config,
        &env.state_dir,
        &bad_socket,
        &env.ps,
        &env.hwmon,
    )
    .output()
    .unwrap();
    assert!(
        !out.status.success(),
        "daemon must fail when socket dir cannot be created"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("创建 socket 目录"),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        ec_bytes(&env.ec),
        env.original,
        "failed startup must not leave the EC modified"
    );
    assert!(
        !env.state_dir.join("original.bin").exists(),
        "created snapshot must be cleaned up when startup fails before apply"
    );
    assert!(!env.state_dir.join("runtime.json").exists());
    let _ = fs::remove_dir_all(&env.dir);
}

#[test]
fn second_instance_is_rejected() {
    let env = test_env("second", &test_config_text());
    let mut daemon = start_daemon(
        &env.ec,
        &env.config,
        &env.state_dir,
        &env.socket,
        &env.ps,
        &env.hwmon,
    );
    wait_ec("balanced applied", &env.ec, |d| {
        d[0xD4] == 0x8D && d[0x72..0x79] == [25, 35, 45, 55, 70, 90, 100]
    });
    let inode_before = fs::metadata(&env.socket).unwrap().ino();
    let out = daemon_command(
        &env.ec,
        &env.config,
        &env.state_dir,
        &env.socket,
        &env.ps,
        &env.hwmon,
    )
    .output()
    .unwrap();
    assert!(
        !out.status.success(),
        "second instance must be rejected: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("另一个 fand"),
        "unexpected stderr: {stderr}"
    );
    assert_eq!(
        fs::metadata(&env.socket).unwrap().ino(),
        inode_before,
        "second instance must not replace the live socket"
    );
    assert!(
        daemon.child.try_wait().unwrap().is_none(),
        "first daemon must stay alive"
    );
    let st = status(&env.socket);
    assert_eq!(st.active_profile.as_deref(), Some("balanced"));
    drop(daemon);
    let _ = fs::remove_dir_all(&env.dir);
}

#[test]
fn crash_restart_restores_runtime_state() {
    let env = test_env("crashstate", &test_config_text());
    let mut d1 = start_daemon(
        &env.ec,
        &env.config,
        &env.state_dir,
        &env.socket,
        &env.ps,
        &env.hwmon,
    );
    wait_ec("balanced applied", &env.ec, |d| d[0xD4] == 0x8D);
    request_ok(
        &env.socket,
        Request::ProfileSet {
            name: "performance".into(),
        },
    );
    wait_ec("performance applied", &env.ec, |d| {
        d[0x72..0x79] == [35, 45, 55, 70, 85, 100, 100] && d[0xD2] == 0xC4
    });
    let runtime = env.state_dir.join("runtime.json");
    assert!(runtime.exists());
    let runtime_mode = fs::metadata(&runtime).unwrap().permissions().mode() & 0o777;
    assert_eq!(runtime_mode, 0o600, "runtime state must be private");
    unsafe {
        libc_kill(d1.child.id() as i32, 9);
    }
    let _ = d1.child.wait();
    drop(d1);

    // Restart after crash: manual profile must be re-applied, not the initial rule.
    let mut d2 = start_daemon(
        &env.ec,
        &env.config,
        &env.state_dir,
        &env.socket,
        &env.ps,
        &env.hwmon,
    );
    let st = status(&env.socket);
    assert_eq!(st.active_profile.as_deref(), Some("performance"));
    assert!(st.manual_override);
    wait_ec("performance re-applied after crash", &env.ec, |d| {
        d[0x72..0x79] == [35, 45, 55, 70, 85, 100, 100]
    });

    // Pause via restore, crash again, and verify the paused state survives.
    request_ok(&env.socket, Request::Restore);
    assert_eq!(ec_bytes(&env.ec), env.original);
    assert_eq!(status(&env.socket).active_profile, None);
    unsafe {
        libc_kill(d2.child.id() as i32, 9);
    }
    let _ = d2.child.wait();
    drop(d2);

    let mut d3 = start_daemon(
        &env.ec,
        &env.config,
        &env.state_dir,
        &env.socket,
        &env.ps,
        &env.hwmon,
    );
    let st = status(&env.socket);
    assert_eq!(st.active_profile, None);
    assert!(!st.manual_override);
    thread::sleep(Duration::from_millis(1300));
    assert_eq!(
        ec_bytes(&env.ec),
        env.original,
        "recovered paused state must not re-apply any profile"
    );
    unsafe {
        libc_kill(d3.child.id() as i32, 15);
    }
    let exit = d3.child.wait().unwrap();
    assert!(exit.success(), "clean exit expected");
    assert_eq!(ec_bytes(&env.ec), env.original);
    assert!(!env.state_dir.join("original.bin").exists());
    assert!(!env.state_dir.join("runtime.json").exists());
    drop(d3);
    let _ = fs::remove_dir_all(&env.dir);
}

#[test]
fn reload_invalid_config_keeps_old_config() {
    let env = test_env("reloadbad", &test_config_text());
    let daemon = start_daemon(
        &env.ec,
        &env.config,
        &env.state_dir,
        &env.socket,
        &env.ps,
        &env.hwmon,
    );
    wait_ec("balanced applied", &env.ec, |d| d[0xD4] == 0x8D);
    let ok = protocol::roundtrip(&env.socket, &Request::Reload).unwrap();
    assert!(ok.ok, "valid reload failed: {:?}", ok.error);

    fs::write(&env.config, "this is not valid toml [[[").unwrap();
    let bad = protocol::roundtrip(&env.socket, &Request::Reload).unwrap();
    assert!(!bad.ok, "invalid config reload must fail");
    let st = status(&env.socket);
    assert_eq!(st.active_profile.as_deref(), Some("balanced"));
    assert_eq!(st.ac_profile, "balanced");
    match protocol::roundtrip(&env.socket, &Request::ProfileList)
        .unwrap()
        .data
    {
        Some(ResponseData::Profiles { names, active }) => {
            assert!(names.contains(&"balanced".to_string()));
            assert_eq!(active.as_deref(), Some("balanced"));
        }
        other => panic!("unexpected response: {other:?}"),
    }
    drop(daemon);
    let _ = fs::remove_dir_all(&env.dir);
}

#[test]
fn hostile_ipc_input_is_bounded() {
    let env = test_env("ipc", &test_config_text());
    let mut daemon = start_daemon(
        &env.ec,
        &env.config,
        &env.state_dir,
        &env.socket,
        &env.ps,
        &env.hwmon,
    );
    wait_ec("balanced applied", &env.ec, |d| d[0xD4] == 0x8D);

    // Oversized request without newline is rejected without waiting for EOF.
    let mut stream = UnixStream::connect(&env.socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    stream.write_all(&vec![b'x'; MAX_REQUEST_LINE + 1]).unwrap();
    let start = Instant::now();
    let resp = read_line_from(&mut stream);
    assert!(resp.contains("请求过长"), "unexpected response: {resp}");
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "rejection should be immediate, took {:?}",
        start.elapsed()
    );
    drop(stream);
    assert!(status(&env.socket).active_profile.is_some());

    // Excess concurrent connections are rejected instead of spawning threads.
    let mut idle = Vec::new();
    for _ in 0..MAX_CONNECTIONS {
        idle.push(UnixStream::connect(&env.socket).unwrap());
    }
    let pid = daemon.child.id();
    wait_until("connection handler threads", Duration::from_secs(5), || {
        let n = fs::read_dir(format!("/proc/{pid}/task"))
            .map(|d| d.count())
            .unwrap_or(0);
        n >= 2 + MAX_CONNECTIONS
    });
    let mut extra = UnixStream::connect(&env.socket).unwrap();
    extra
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let resp = read_line_from(&mut extra);
    assert!(resp.contains("连接过多"), "unexpected response: {resp}");
    drop(extra);
    drop(idle);
    wait_until(
        "daemon responsive after idle clients",
        Duration::from_secs(3),
        || {
            protocol::roundtrip(&env.socket, &Request::Status)
                .map(|r| r.ok)
                .unwrap_or(false)
        },
    );
    assert!(daemon.child.try_wait().unwrap().is_none());
    drop(daemon);
    let _ = fs::remove_dir_all(&env.dir);
}

/// `restore-factory` must refuse a snapshot whose firmware prefix is wrong.
fn assert_refuses_other_firmware(state_dir: &Path) {
    let bad = temp_dir("badfw");
    let ec = bad.join("fake_ec.bin");
    let mut dump = fake_ec_dump();
    dump[0xA0..0xA0 + FW.len()].copy_from_slice(b"15M2IMS9.999");
    fs::write(&ec, dump).unwrap();
    let snap = state_dir.join("original.bin");
    // Replace whatever snapshot is there with one carrying a foreign firmware version.
    fs::write(&snap, dump).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_fanctl"))
        .arg("--state-dir")
        .arg(state_dir)
        .arg("--ec-path")
        .arg(&ec)
        .arg("restore-factory")
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "bad firmware snapshot must be rejected"
    );
    let _ = fs::remove_file(&snap);
    let _ = fs::remove_dir_all(&bad);
}

extern "C" {
    #[link_name = "kill"]
    fn libc_kill(pid: i32, sig: i32) -> i32;
}
