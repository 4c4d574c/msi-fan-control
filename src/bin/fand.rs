use clap::Parser;
use std::path::PathBuf;

/// MSI fan control daemon (MS-15M2 / EC 15M2IMS1.x)
#[derive(Parser, Debug)]
#[command(name = "fand", version, about)]
struct Args {
    /// 配置文件路径
    #[arg(long, default_value = "/etc/msi-fan-control/config.toml")]
    config: PathBuf,
    /// 运行状态目录（原厂 EC 快照保存于此）
    #[arg(long, default_value = "/run/msi-fan-control")]
    state_dir: PathBuf,
    /// Unix socket 路径（默认 <state-dir>/fanctl.sock）
    #[arg(long)]
    socket: Option<PathBuf>,
    /// EC 内存文件路径（默认 /sys/kernel/debug/ec/ec0/io；仅测试用）
    #[arg(long, default_value = msi_fan_control::ec::DEFAULT_EC_PATH)]
    ec_path: PathBuf,
}

fn main() {
    let args = Args::parse();
    let socket = args
        .socket
        .unwrap_or_else(|| args.state_dir.join(msi_fan_control::daemon::SOCKET_FILE));
    if let Err(e) =
        msi_fan_control::daemon::start(args.config, socket, args.state_dir, args.ec_path)
    {
        eprintln!("fand: {e}");
        std::process::exit(1);
    }
}
