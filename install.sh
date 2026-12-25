#!/usr/bin/env bash
# 构建并安装 msi-fan-control（fand + fanctl + 默认配置 + systemd 服务）。
# 建议以普通用户运行（脚本内部按需调用 sudo）；也可以由 root 直接运行（跳过构建）。
set -euo pipefail
cd "$(dirname "$0")"

if [ "$(id -u)" -eq 0 ]; then
  SUDO=""
  if [ ! -x target/release/fand ] || [ ! -x target/release/fanctl ]; then
    echo "以 root 运行前需要先构建：请以普通用户执行 cargo build --release（或 ./install.sh）。" >&2
    exit 1
  fi
else
  SUDO="sudo"
  echo "==> 构建 release 版本"
  cargo build --release
fi

echo "==> 安装文件"
$SUDO install -Dm755 target/release/fand /usr/local/bin/fand
$SUDO install -Dm755 target/release/fanctl /usr/local/bin/fanctl
$SUDO install -Dm644 README.md /usr/local/share/doc/msi-fan-control/README.md
$SUDO install -d -m755 /etc/msi-fan-control
if [ -f /etc/msi-fan-control/config.toml ]; then
  echo "    /etc/msi-fan-control/config.toml 已存在，保留现有配置"
else
  $SUDO install -Dm644 config/config.toml /etc/msi-fan-control/config.toml
  echo "    已安装默认配置 /etc/msi-fan-control/config.toml"
fi
printf 'options ec_sys write_support=1\n' | $SUDO tee /etc/modprobe.d/msi-fan-control-ec-sys.conf >/dev/null
printf 'ec_sys\n' | $SUDO tee /etc/modules-load.d/msi-fan-control-ec-sys.conf >/dev/null
$SUDO chmod 644 /etc/modprobe.d/msi-fan-control-ec-sys.conf /etc/modules-load.d/msi-fan-control-ec-sys.conf
$SUDO install -Dm644 systemd/msi-fan-control.service /etc/systemd/system/msi-fan-control.service

echo "==> 配置 socket 访问组"
if ! getent group msi-fan-control >/dev/null 2>&1; then
  $SUDO groupadd --system msi-fan-control
  echo "    已创建系统组 msi-fan-control"
fi
if [ "$(id -u)" -eq 0 ]; then
  TARGET_USER="${SUDO_USER:-}"
else
  TARGET_USER="$(id -un)"
fi
if [ -n "$TARGET_USER" ] && [ "$TARGET_USER" != "root" ] && id "$TARGET_USER" >/dev/null 2>&1; then
  case " $(id -nG "$TARGET_USER") " in
    *" msi-fan-control "*)
      echo "    $TARGET_USER 已在 msi-fan-control 组"
      ;;
    *)
      $SUDO usermod -aG msi-fan-control "$TARGET_USER"
      echo "    已将 $TARGET_USER 加入 msi-fan-control 组（重新登录后 fanctl 才能访问 socket）"
      ;;
  esac
fi

echo "==> 加载 ec_sys 并启动服务"
$SUDO systemctl stop msi-fan-control.service 2>/dev/null || true
if [ -d /sys/module/ec_sys ]; then
  $SUDO modprobe -r ec_sys || true
fi
if ! $SUDO mountpoint -q /sys/kernel/debug; then
  $SUDO mount -t debugfs none /sys/kernel/debug
fi
$SUDO modprobe ec_sys write_support=1
write_support="$($SUDO cat /sys/module/ec_sys/parameters/write_support 2>/dev/null || echo N)"
case "$write_support" in
  Y|y|1) ;;
  *)
    echo "错误：ec_sys 未启用 write_support=1（可能模块已被占用，无法重新加载）。" >&2
    echo "请关闭占用 ec_sys 的进程（或其他风扇/传感器工具），或重启后重新运行 ./install.sh。" >&2
    exit 1
    ;;
esac
if ! $SUDO test -e /sys/kernel/debug/ec/ec0/io; then
  echo "错误：未找到 /sys/kernel/debug/ec/ec0/io（debugfs 未挂载或 ec_sys 未生效）。" >&2
  exit 1
fi
$SUDO systemctl daemon-reload
$SUDO systemctl enable msi-fan-control.service
$SUDO systemctl restart msi-fan-control.service

sleep 1
if systemctl is-active --quiet msi-fan-control.service; then
  echo
  echo "==> 安装完成，服务已运行。试用："
  echo "    fanctl status"
  echo "    fanctl profile list"
else
  echo "服务启动失败，请查看： journalctl -u msi-fan-control -n 50" >&2
  exit 1
fi
