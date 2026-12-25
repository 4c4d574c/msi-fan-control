use clap::{Parser, Subcommand};
use msi_fan_control::config::{format_curve, shift_label};
use msi_fan_control::daemon::SOCKET_FILE;
use msi_fan_control::ec::{self, Ec, OriginalState};
use msi_fan_control::protocol::{self, Request, ResponseData};
use std::fmt::Display;
use std::path::{Path, PathBuf};

/// CLI for the MSI fan control daemon (fand)
#[derive(Parser, Debug)]
#[command(name = "fanctl", version, about)]
struct Cli {
    /// 守护进程 Unix socket 路径（默认 <state-dir>/fanctl.sock）
    #[arg(long, global = true)]
    socket: Option<PathBuf>,
    /// 运行状态目录
    #[arg(long, global = true, default_value = "/run/msi-fan-control")]
    state_dir: PathBuf,
    /// EC 内存文件路径（restore-factory 用；仅测试用）
    #[arg(long, global = true, default_value = ec::DEFAULT_EC_PATH)]
    ec_path: PathBuf,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// 显示当前状态（温度、转速、预设、EC 模式）
    Status,
    /// 管理预设
    Profile {
        #[command(subcommand)]
        cmd: ProfileCmd,
    },
    /// 重新加载配置文件并重新应用当前预设
    Reload,
    /// 立即恢复原厂 EC 状态并暂停风扇控制
    Restore,
    /// 不经过守护进程，直接按原厂快照恢复 EC（供 systemd ExecStopPost 兜底）
    RestoreFactory,
}

#[derive(Subcommand, Debug)]
enum ProfileCmd {
    /// 列出所有预设
    List,
    /// 显示某个预设的定义
    Show {
        /// 预设名
        name: String,
    },
    /// 应用某个预设（手动覆盖，直到下一次电源切换）
    Set {
        /// 预设名
        name: String,
    },
}

fn main() {
    let cli = Cli::parse();
    let socket = cli
        .socket
        .unwrap_or_else(|| cli.state_dir.join(SOCKET_FILE));

    let code = match cli.cmd {
        Cmd::Status => ask(&socket, Request::Status, print_status),
        Cmd::Reload => ask(&socket, Request::Reload, print_message),
        Cmd::Restore => ask(&socket, Request::Restore, print_message),
        Cmd::Profile { cmd } => match cmd {
            ProfileCmd::List => ask(&socket, Request::ProfileList, print_profiles),
            ProfileCmd::Show { name } => ask(&socket, Request::ProfileShow { name }, print_profile),
            ProfileCmd::Set { name } => ask(&socket, Request::ProfileSet { name }, print_message),
        },
        Cmd::RestoreFactory => match restore_factory(&cli.state_dir, &cli.ec_path) {
            Ok(Some(msg)) => {
                println!("{msg}");
                0
            }
            Ok(None) => 0,
            Err(e) => {
                eprintln!("fanctl: {e}");
                1
            }
        },
    };
    std::process::exit(code);
}

fn ask<F>(socket: &Path, req: Request, render: F) -> i32
where
    F: FnOnce(ResponseData),
{
    match protocol::roundtrip(socket, &req) {
        Ok(resp) => {
            if resp.ok {
                match resp.data {
                    Some(d) => {
                        render(d);
                        0
                    }
                    None => {
                        eprintln!("fanctl: 守护进程返回了空数据");
                        1
                    }
                }
            } else {
                eprintln!(
                    "fanctl: {}",
                    resp.error.unwrap_or_else(|| "未知错误".to_string())
                );
                1
            }
        }
        Err(e) => {
            eprintln!("fanctl: {e}");
            1
        }
    }
}

fn print_message(d: ResponseData) {
    match d {
        ResponseData::Message { text } => println!("{text}"),
        other => print_json(&other),
    }
}

fn print_json(d: &ResponseData) {
    println!(
        "{}",
        serde_json::to_string(d).unwrap_or_else(|_| "<unserializable>".to_string())
    );
}

fn fmt_opt<T: Display>(v: &Option<T>) -> String {
    match v {
        Some(v) => v.to_string(),
        None => "n/a".to_string(),
    }
}

fn fan_mode_label(v: u8) -> &'static str {
    match v {
        0x0D => "auto",
        0x8D => "advanced",
        0x1D => "silent",
        _ => "unknown",
    }
}

fn print_status(d: ResponseData) {
    let s = match d {
        ResponseData::Status(s) => s,
        other => return print_json(&other),
    };
    let active = match &s.active_profile {
        Some(name) => {
            let mut tags: Vec<&str> = Vec::new();
            if s.active_mode.as_deref() == Some("dynamic") {
                tags.push("dynamic");
            }
            if s.manual_override {
                tags.push("manual");
            } else if s.auto_switch {
                tags.push("auto");
            }
            if tags.is_empty() {
                name.clone()
            } else {
                format!("{name} ({})", tags.join(", "))
            }
        }
        None => "(paused — factory state restored)".to_string(),
    };
    println!("Active profile: {active}");
    println!("Power source:   {}", s.power);
    println!(
        "Fan mode:       {} (0x{:02x})",
        fan_mode_label(s.fan_mode),
        s.fan_mode
    );
    println!("Shift mode:     {}", shift_label(s.shift));
    println!(
        "EC temps:       CPU {}°C, GPU {}°C",
        s.ec_cpu_temp, s.ec_gpu_temp
    );
    println!(
        "Core max temp:  {}",
        match s.cpu_temp_core_max {
            Some(v) => format!("{v:.1}°C"),
            None => "n/a".to_string(),
        }
    );
    println!(
        "Fans:           CPU {} RPM, GPU {} RPM",
        fmt_opt(&s.fan1_rpm),
        fmt_opt(&s.fan2_rpm)
    );
    println!("Duty target:    CPU {}%, GPU {}%", s.cpu_duty, s.gpu_duty);
    println!("CPU curve:      {}", format_curve(&s.cpu_speeds));
    println!("GPU curve:      {}", format_curve(&s.gpu_speeds));
    if s.auto_switch {
        println!(
            "Auto switch:    on (AC -> {}, battery -> {})",
            s.ac_profile, s.battery_profile
        );
    } else {
        println!("Auto switch:    off");
    }
}

fn print_profiles(d: ResponseData) {
    let (names, active) = match d {
        ResponseData::Profiles { names, active } => (names, active),
        other => return print_json(&other),
    };
    println!("profiles:");
    for n in names {
        let mark = if active.as_deref() == Some(n.as_str()) {
            "*"
        } else {
            " "
        };
        println!("  {mark} {n}");
    }
}

fn print_profile(d: ResponseData) {
    let p = match d {
        ResponseData::Profile(p) => p,
        other => return print_json(&other),
    };
    println!("name:  {}", p.name);
    println!("mode:  {}", p.mode);
    if p.mode == "curve" {
        println!(
            "cpu:   {}   (6 speeds at 50,57,64,70,76,82°C; 100°C -> 100%)",
            fmt_curve_opt(&p.cpu)
        );
        println!("gpu:   {}", fmt_curve_opt(&p.gpu));
    } else if p.mode == "dynamic" {
        println!("cpu_points: {}", fmt_points_opt(&p.cpu_points));
        println!("gpu_points: {}", fmt_points_opt(&p.gpu_points));
        if let Some(db) = p.deadband {
            println!("deadband:   {db}%");
        }
    }
    match &p.shift {
        Some(label) => println!("shift: {label}"),
        None => println!("shift: (keep original)"),
    }
}

fn fmt_curve_opt(v: &Option<Vec<u8>>) -> String {
    match v {
        Some(v) => {
            let parts: Vec<String> = v.iter().map(|x| x.to_string()).collect();
            format!("[{}]", parts.join(", "))
        }
        None => "n/a".to_string(),
    }
}

fn fmt_points_opt(v: &Option<Vec<[u8; 2]>>) -> String {
    match v {
        Some(pts) => {
            let parts: Vec<String> = pts
                .iter()
                .map(|p| format!("[{}, {}]", p[0], p[1]))
                .collect();
            format!("[{}]", parts.join(", "))
        }
        None => "n/a".to_string(),
    }
}

/// Direct EC restore for systemd ExecStopPost: only acts if a snapshot is still
/// present (i.e. the daemon did not exit cleanly).
fn restore_factory(state_dir: &Path, ec_path: &Path) -> Result<Option<String>, String> {
    let snap = state_dir.join(ec::ORIGINAL_STATE_FILE);
    if !snap.exists() {
        return Ok(None);
    }
    let orig = OriginalState::load(&snap)?;
    let ec = Ec::open(ec_path)?;
    let fw = ec.verify_model()?;
    ec.restore_original(&orig)?;
    Ok(Some(format!(
        "已从 {} 恢复原厂 EC 状态（固件 {fw}）",
        snap.display()
    )))
}
