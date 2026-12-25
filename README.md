# msi-fan-control

针对 **MSI Vector GP68HX 13VF（主板 MS-15M2，EC 固件 15M2IMS1.x）** 的 Linux 风扇控制：
用 Rust 写的 root 守护进程 `fand` + 普通用户 CLI `fanctl`，通过内核自带的 `ec_sys`
直接读写 EC，无需内核模块、无需 msi-ec。

支持三种预设类型：

- `curve`：把 6 点温度-转速表写入 EC，由 EC 自主调速（7 档固定温度点，不插值）
- `dynamic`：**用户态闭环**——daemon 每秒读取 CPU/GPU 温度，按折线曲线线性插值算出
  左右风扇目标转速并写入 EC（低温安静、高温自动提速，左右风扇分别跟随 CPU / GPU 温度）；
  写入前 6 档为当前目标占空比、100 °C 档固定 100%，daemon 异常退出时仍保留 EC 侧超温兜底
- `auto`：原厂 auto 模式

> 已在 15M2IMS1.109 上实测：写入曲线表、切换到 advanced 模式、切换 shift 模式、
> 恢复原厂状态均正常。仅支持这一机型，固件前缀不匹配时拒绝写入。

## 安装

依赖：Rust 工具链（cargo）、`sudo`、systemd、debugfs（Ubuntu 默认已挂载）。

```bash
./install.sh
```

脚本会：

1. `cargo build --release` 构建 `fand` 和 `fanctl`
2. 安装到 `/usr/local/bin/`
3. 安装默认配置 `/etc/msi-fan-control/config.toml`（已存在则保留）
4. 写入 `/etc/modprobe.d/msi-fan-control-ec-sys.conf`（`options ec_sys write_support=1`）
   和 `/etc/modules-load.d/msi-fan-control-ec-sys.conf`（开机加载 `ec_sys`）
5. 创建 `msi-fan-control` 系统组并把安装用户（直接运行脚本的用户，或 `sudo` 时的 `$SUDO_USER`）加入该组（需重新登录后 `fanctl` 才可访问 socket）
6. 检查 `ec_sys` 的 `write_support` 已生效并安装启用 `msi-fan-control.service`，立即启动

## 使用

```bash
fanctl status                 # 温度、转速、当前预设、EC 模式
fanctl profile list           # 列出预设（* 为当前生效）
fanctl profile show quiet     # 查看预设定义
fanctl profile set performance  # 手动切换（保持到下一次插拔电源）
fanctl profile set auto       # 回到原厂 auto
fanctl restore                # 立即恢复原厂 EC 状态并暂停控制
fanctl reload                 # 重载 /etc/msi-fan-control/config.toml（等同 SIGHUP）
```

`status` 输出示例（`smart` 动态预设生效时）：

```
Active profile: smart (dynamic, auto)
Power source:   ac
Fan mode:       advanced (0x8d)
Shift mode:     extreme (0xc4)
EC temps:       CPU 63°C, GPU 55°C
Core max temp:  68.5°C
Fans:           CPU 3609 RPM, GPU 3555 RPM
Duty target:    CPU 50%, GPU 30%
CPU curve:      [50, 50, 50, 50, 50, 50, 100]
GPU curve:      [30, 30, 30, 30, 30, 30, 100]
Auto switch:    on (AC -> smart, battery -> quiet)
```

> 动态模式下 `CPU/GPU curve` 显示 `[dd, dd, dd, dd, dd, dd, 100]`：前 6 档为当前目标占空比，
> 100 °C 档固定 100%，作为 EC 侧独立的安全兜底。

## 配置（/etc/msi-fan-control/config.toml）

默认为 `auto`、`smart`、`quiet`、`balanced`、`performance`、`full` 六套预设，可任意增删改。
预设的 `mode` 由内容决定：`mode = "auto"`、写了 `cpu/gpu` 数组 → `curve`、写了
`cpu_points/gpu_points` → `dynamic`（也可以显式写 `mode`，未知字段会报错）。

### curve 模式（EC 自主曲线）

EC 的曲线表固定 7 个温度档：**50, 57, 64, 70, 76, 82, 100 °C**。
每个预设给 CPU、GPU 各写 **6 个转速百分比**（0–100，非递减），对应前 6 个温度档；
100 °C 档由程序固定写 100% 作为安全兜底。温度档本身不改。

- EC 取"上一档"的转速（不插值）；例如表里 64 °C 的档位在 EC 温度 60 °C 时就会生效
- 风扇转速变化较慢：满量程约 15–30 秒

### dynamic 模式（用户态闭环温控）

```toml
[profiles.smart]
shift = "extreme"
deadband = 2
cpu_points = [[45, 0], [55, 20], [65, 40], [75, 60], [85, 85], [92, 100]]
gpu_points = [[45, 0], [55, 20], [65, 40], [75, 60], [85, 85], [90, 100]]
```

- **温度来源**：CPU 温度 = `max(EC 0x68, coretemp 最高核心温度)`；GPU 温度 = EC `0x80`
- **控制曲线**：`cpu_points` / `gpu_points` 是 `[温度°C, 转速%]` 折线，点之间**线性插值**；
  温度严格递增、转速非递减（0–100）、至少 2 个点、最后一点转速必须为 100
- **deadband**（默认 2，范围 0–20）：新目标与当前平坦表差值不超过该百分比时不写入，避免抖动
- **超温兜底**：CPU 温度 ≥ 95°C 或 GPU 温度 ≥ 90°C 时，对应风扇强制 100%（忽略死区）；
  且写入 EC 时最后一档（100 °C）固定为 100%，daemon 崩溃/卡死时 EC 仍保有独立超温全速兜底
- **写入方式**：daemon 每秒评估一次；需要更新时把该风扇速度表前 6 档写为同一目标值、
  第 7 档（100 °C）固定写 100%，并设 `fan_mode = advanced`；EC 的 `0x71`/`0x89`
  立即变为该占空比；风扇实际转速因惯性和 EC 斜坡约需 15–30 秒跟随
- **shift 上限**：不写 `shift` 时沿用原厂 shift（0xC1，上限 ~3700 RPM）；要让动态曲线
  能超过 ~3700 RPM，预设里需要 `shift = "extreme"`（同时改变 CPU/GPU 功耗档）
- 运行时 CPU/GPU 风扇分别跟随各自的温度曲线；如果想让 GPU 风扇也参考 CPU 温度，
  把 `gpu_points` 调低/加密或使用同一套曲线即可

### auto 模式

`mode = "auto"`：原厂状态——原厂曲线 + `fan_mode = auto` + 原厂 shift（也可写 `shift` 覆盖）。

### shift mode（可选）

预设在 `[profiles.<name>]` 里写 `shift = "..."` 可以同时切换 EC 的 shift（性能/风扇上限档）：

| 写法 | 值 | 效果 |
|---|---|---|
| `"extreme"` | 0xC4 | 解锁转速上限（本机实测 ~5850 RPM），同时改变 CPU/GPU 功耗档 |
| `"balanced"` | 0xC1 | 本机默认档，风扇上限 ~3700 RPM |
| `"eco"` | 0xC2 | 节能档 |
| `"0xC0"` 等 | 原样写入 | 任意十六进制字节 |

不写 `shift` 则使用启动时快照的原厂 shift 值（安装时即 0xC1）。
**注意**：在 0xC1 下即使曲线写 100%，风扇也被限制在 ~3700 RPM；要突破上限必须设 `shift = "extreme"`。

### 自动切换

```toml
auto_switch = true
ac_profile = "smart"
battery_profile = "quiet"
```

- 插电/拔电时自动应用对应预设，并清除手动覆盖
- 手动 `fanctl profile set <name>` 后保持该预设，直到下一次电源事件
- `auto_switch = false` 时只手动切换
- 开机时按当前电源状态应用对应预设
- `fanctl restore` 后进入暂停状态（保持原厂状态），直到再次 `profile set` 或干净重启 daemon

## 安全与生命周期

- **原厂快照**：daemon 启动时把 256 字节 EC 内存保存到
  `/run/msi-fan-control/original.bin`（若已存在则沿用）；状态目录默认 `0700 root`
  （存在 `msi-fan-control` 组时 `0710 root:msi-fan-control`，只允许组成员穿越到 socket、
  不可列目录），快照/运行状态/锁文件权限 `0600`。
- **正常停止**（`systemctl stop`、SIGTERM/SIGINT）：恢复原厂曲线表、`fan_mode`、shift，
  读回校验后删除快照与运行状态 `runtime.json`。
- **异常退出/崩溃**：systemd 以 `ExecStopPost` 调用
  `fanctl restore-factory`，按快照直接恢复 EC；随后 `Restart=on-failure` 重启 daemon。
  崩溃重启时 daemon 从 `/run/msi-fan-control/runtime.json` 恢复崩溃前的
  active / manual / 暂停状态并重新应用（不会再无条件套用 AC/电池初始规则）；
  干净停止会删除该文件，下次启动按当前电源状态选择初始预设。
- **写入校验**：固件前缀非 `15M2IMS1.` 时拒绝任何写入；每次写入后读回验证，
  失败则立即恢复原厂状态。
- **启动失败清理**：socket/权限/信号等初始化完成前不写 EC；初始预设应用失败时会恢复原厂并清理快照。
- **休眠/唤醒/EC 被重置**：daemon 每秒读取 EC 状态，发现当前预设对应的字节被重置
  （或外部改动）时自动重新应用（包括未写 `shift` 的预设检查原厂 shift）；
  dynamic 预设同时按当前温度重新计算目标。
- **动态模式超温兜底**：daemon 侧 CPU 温度 ≥ 95°C 或 GPU 温度 ≥ 90°C 时对应风扇强制 100%，
  不受 `cpu_points/gpu_points` 与 `deadband` 限制；EC 曲线表 100 °C 档固定 100% 作为
  独立于 daemon 的硬件兜底。
- **守护进程失效保护**：systemd 服务启用 `WatchdogSec=30s`，daemon 每秒发送 watchdog 心跳；
  卡死会被 systemd 终止并由 `ExecStopPost` 恢复原厂。连续 10 次状态检查失败时 daemon
  也会主动恢复原厂状态并退出。
- **单实例与 IPC 权限**：状态目录使用 `fand.lock`（flock）保证只有一个 daemon；
  socket 属主 root、属组 `msi-fan-control`、权限 `0660`（组不存在或 chown 失败时回退
  `0600` 仅 root，状态目录同时回退 `0700`），并通过 `SO_PEERCRED` 校验调用方 UID/组；
  单请求上限 64 KiB、总超时 5 秒、并发连接上限 16。
- **损坏保护**：配置文件解析/校验失败时保留旧配置并报错（`fanctl reload` 返回错误）。

## 寄存器表（MS-15M2 / 15M2IMS1.x）

| 地址 | 含义 |
|---|---|
| `0xA0–0xAB` | EC 固件版本字符串（如 `15M2IMS1.109`） |
| `0x68` / `0x80` | EC 实时 CPU / GPU 温度（°C） |
| `0x6A–0x70` | CPU 曲线温度档（7 × °C，只读使用，不修改） |
| `0x71` | CPU 当前目标占空比（%） |
| `0x72–0x78` | CPU 曲线转速档（7 × %；curve 预设写 6 个可编辑值 + 100 °C 档 100%；dynamic 预设前 6 档 = 当前目标占空比、100 °C 档固定 100%） |
| `0x82–0x88` | GPU 曲线温度档（7 × °C） |
| `0x89` | GPU 当前目标占空比（%） |
| `0x8A–0x90` | GPU 曲线转速档（7 × %；同 `0x72–0x78`） |
| `0xD2` | shift mode |
| `0xD4` | fan mode（`0x0D` auto，`0x8D` advanced，`0x1D` silent） |

温度 / 转速读取来自 hwmon：`coretemp`（核心最高温）、`msi_wmi_platform`（fan1/fan2 RPM）；
电源状态来自 `/sys/class/power_supply/*/type == Mains` 的 `online`。

## 卸载

```bash
sudo systemctl disable --now msi-fan-control.service   # 停止时会自动恢复原厂状态
sudo rm -f /etc/systemd/system/msi-fan-control.service
sudo systemctl daemon-reload
sudo rm -f /usr/local/bin/fand /usr/local/bin/fanctl
sudo rm -f /etc/modprobe.d/msi-fan-control-ec-sys.conf /etc/modules-load.d/msi-fan-control-ec-sys.conf
sudo rm -rf /etc/msi-fan-control /usr/local/share/doc/msi-fan-control
```

## 开发与测试

```bash
cargo build --release
cargo test
```

无需 root 的端到端测试（用普通文件冒充 EC 内存）：

```bash
cp /tmp/ec_backup_full.bin /tmp/fake_ec.bin   # 任意一份符合布局的 256 字节 dump
target/release/fand --ec-path /tmp/fake_ec.bin --config config/config.toml \
  --state-dir /tmp/fand-test --socket /tmp/fand-test/fanctl.sock &
target/release/fanctl --socket /tmp/fand-test/fanctl.sock status
kill %1
```

`cargo test` 会跑这些端到端测试（假 EC + 假电源目录 + 假 hwmon 目录，环境变量
`MSI_FAN_CONTROL_POWER_SUPPLY_DIR`、`MSI_FAN_CONTROL_HWMON_DIR` 仅测试用）：初始应用、
手动切换、AC/电池自动切换、EC 复位重应用（含无 shift 预设的 shift 漂移）、reload
（非法配置保留旧配置）、restore、正常退出恢复、kill -9 后兜底恢复、启动失败清理、
双实例拒绝、崩溃重启恢复手动/暂停状态、超长请求/并发连接限制，以及 dynamic 模式的
温度跟随、coretemp 取大、超温 100%、死区、EC 复位重应用与 100 °C 兜底档保持 100%。

## 已知限制

- 仅支持 MS-15M2 / EC 15M2IMS1.x（其他机型/固件的寄存器布局不同，程序会拒绝写入）
- curve 模式不改温度档，EC 按 7 档固定温度点取"上一档"不插值；需要连续平滑调速请用 dynamic 模式
- dynamic 模式由 daemon 每秒轮询（温度源仅 CPU coretemp/EC 与 EC GPU 温度，不含 NVMe 等），
  写入依赖 EC 的曲线表机制，风扇物理响应约 15–30 秒
- 不管理 cooler boost（`0x98` bit 7）、super battery、充电阈值等其他 MSI 功能
- `fanctl restore-factory` 是给 systemd ExecStopPost 用的兜底；daemon 运行时应使用 `fanctl restore`
