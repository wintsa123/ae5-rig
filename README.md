# AE5i 仪表台架

用 Rust 和 GTK 3 编写的桌面台架，在 QEMU 中启动 AE5i 仪表界面，模拟按键、车况和 OTA 升级。支持原厂 SW.1.01.15 基线及使用同一 U-Boot 的兼容固件。请自行准备本地 GEMINI BIN 文件，首次启动可以直接打开空台架。

| 系统 | 首次使用 | 以后打开 |
| --- | --- | --- |
| Linux x86_64 | [安装并编译](#安装并编译) | 在仓库目录运行 `./simulator/run` |
| Windows 11 x64 | [配置 WSL2](#windows-11) 后在 Debian 中编译 | 双击 [AE5i-Rig.exe](https://github.com/wintsa123/ae5-rig/releases/latest/download/AE5i-Rig.exe)，或将 BIN 拖到它上面 |

## Windows 11

[下载 Windows 启动器 AE5i-Rig.exe](https://github.com/wintsa123/ae5-rig/releases/latest/download/AE5i-Rig.exe)

EXE 在 Windows 桌面启动 WSL2 中的 Debian，台架在 Debian 内运行，WSLg 将图形窗口显示在 Windows 桌面。首次使用请完成以下配置。

1. 用管理员权限打开 PowerShell，运行以下命令。按提示重启并创建 Debian 用户。

   ```powershell
   wsl --install -d Debian
   wsl --update
   wsl -l -v
   ```

2. 确认 Debian 的 VERSION 为 2。若显示 1，在 PowerShell 运行 `wsl --set-version Debian 2`。从开始菜单打开 Debian，按下方「安装并编译」操作。仓库放在 Debian 的 `~/ae5-rig`，这个路径供启动脚本使用。
3. 将上面的 `AE5i-Rig.exe` 保存到 Windows 桌面。以后直接双击，或将本地 BIN 文件拖放到 EXE 上。普通启动会恢复上次使用的虚拟闪存，首次启动可在窗口里点「打开固件 BIN…」。
4. Windows 的 C 盘在文件选择器中显示为 `/mnt/c/`。如果启动报错，在 Debian 终端运行 `~/ae5-rig/simulator/run` 查看日志。

已有旧版台架的用户，在 Debian 里执行 `cd ~/ae5-rig && git pull --ff-only && ./tools/setup-runtime.sh` 更新。原有的 `start-windows.cmd` 仍可使用。

如需自行编译启动器，在已安装 Rust 的 Windows x64 开发环境中，从源码根目录执行

```powershell
rustc --edition 2021 -O windows/launcher.rs -o AE5i-Rig.exe
```

## 安装并编译

以下命令在 Linux 桌面或 Windows 的 Debian 终端执行。推荐 Debian 12 x86_64，使用普通用户。需要 Python 3.11+、稳定版 Rust 和可用的非特权用户命名空间。

```bash
sudo apt update
sudo apt install -y git curl ca-certificates build-essential pkg-config libgtk-3-dev \
  bubblewrap iproute2 socat ffmpeg python3-pip fonts-noto-cjk libnuma1 \
  libmpc3 libisl23 libzstd1 liblz4-1 liblzo2-2 liblzma5 util-linux debian-archive-keyring
```

还没有 Rust 时执行以下两行，已装 Rust 的用户可直接克隆仓库。

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
. "$HOME/.cargo/env"
```

```bash
git clone https://github.com/wintsa123/ae5-rig.git "$HOME/ae5-rig"
cd "$HOME/ae5-rig"
./tools/setup-runtime.sh
./simulator/run
```

安装脚本在仓库的 `.runtime/` 内准备 QEMU、ARM 交叉工具链和 Python 依赖，然后使用 Cargo 编译台架。请把仓库放在 Linux 文件系统的较短路径下，移动目录后重新运行安装脚本。

## Linux 日常启动

```bash
cd ~/ae5-rig
./simulator/run
```

点击 **打开固件 BIN…** 选择本地文件。已有活动槽时，再次启动会读取上次保存的台架状态。也可直接指定 BIN，或用独立目录测试不同固件。

```bash
./simulator/run "/path/to/GEMINI_PACK.BIN"
./simulator/run --volume .runtime/test-flash --profile 50
```

## 验证升级

1. 先用「打开固件 BIN…」启动已知正常的基线，保持驻车状态。
2. 点击「本地文件刷写…」选择目标包，通过虚拟 OTA 接口传输。也可以点击「开启 OTA 接收」，使用本机 `127.0.0.1:10950` 接口。
3. 查看窗口结果。默认活动槽名保存在 `.runtime/flash/active`，对应槽目录内的 `uboot-update.json` 记录分块校验、MOT 行数、擦写区间和未发送记录，`gd32.bin` 保存虚拟 GD32 应用区。升级失败时台架保留原活动槽。

台架从 SW15 U-Boot 升级脚本入口执行原厂 ARM 代码，覆盖脚本解析、`update_mcu`、MOT 解析、传输和应答状态机。NAND、串口对端和 GD32 擦写由软件模拟。物理断电、板级时序和真实硬件恢复能力需要单独验证。

## 常见问题

- **无法打开桌面窗口**。Linux 请在图形桌面终端运行。Windows 请在 PowerShell 执行 `wsl --update`，保存工作后运行 `wsl --shutdown` 并重新打开 Debian。
- **首次构建找不到 cargo**。重新打开终端或执行 `. "$HOME/.cargo/env"`。
- **unshare 报 Operation not permitted**。用 `unshare --user --map-root-user --net true` 检查系统是否允许创建用户和网络命名空间。
- **提示 U-Boot 机器码版本不支持**。请核对固件的车型及 SW15 基线。

## 测试与依赖

```bash
CARGO_TARGET_DIR="$PWD/.runtime/rust-target" cargo test --locked --manifest-path simulator/Cargo.toml
```

带有 `#[ignore]` 的集成测试需要另备对应版本的本地固件。

固件解析模块取自 [AE5i Firmware Studio](https://github.com/kiora/AE5i-Firmware-Studio/tree/dc77962544371d786a5fe7e0318fcf057dbf9498)，保留其 [AGPL-3.0-or-later 许可](tools/vendor/ae5i_studio/COPYING)。
