# LANHub 安装版 · Ubuntu x86_64

LANHub 0.5.0 适用于 Ubuntu 26.04 x86_64 桌面。托盘、后台和 GPUI 界面均由 Rust 构建。打开窗口时才启动界面进程，关闭窗口后托盘、同步和设备发送可继续运行。「远程文件」和「磁盘分析」中的操作请先完成或取消再关窗。

- **图形界面**支持 Wayland 和 X11，需要可用的图形驱动和中文字体。托盘需要桌面支持 AppIndicator。
- **剪贴板同步**需要 GNOME Shell 50 和随包提供的用户扩展。
- **文件发送**使用当前用户的 OpenSSH 客户端。接收端需开放 SFTP。
- **SSH 和 SFTP 终端**需要 `openssh-client` 和 `/usr/bin/x-terminal-emulator`。从「我的设备」或「SSH 管理」打开系统终端，首次登录时核对主机指纹。「SFTP 浏览」还需要可非交互使用的密钥或 SSH Agent。
- **FTP 和显式 FTPS**需要本机 `/usr/bin/curl`。用 `/usr/bin/curl --version` 检查协议支持，缺少时可执行 `sudo apt install curl`。从「远程文件 → 添加站点」选择匿名或账号密码。明文 FTP 会暴露密码和内容。优先使用 SFTP 或验证服务器证书的显式 FTPS。
- **网络磁盘**支持 SSHFS 和 SMB。SSHFS 需要 SSHFS、FUSE 3 和 systemd 用户会话。SMB 使用 GNOME 会话和系统认证，需要 gvfs-backends、libglib2.0-bin 和 systemd 的 busctl。查看挂载历史不会连接服务器。
- **磁盘分析**按需读取本地目录。回收文件需 `libglib2.0-bin` 的 `/usr/bin/gio` 和可用的系统回收站。普通文件仅可回收，永久清理仅针对核验通过的缓存。网络磁盘容量在「已挂载」中查看。手动分析 SSHFS 账号主目录还需远端命令权限，Linux 目标使用 GNU `du`，Windows 目标使用 Windows PowerShell，Ubuntu 无需安装 `pwsh`。

## 安装和首次运行

在软件包所在目录执行以下命令。安装仅放置系统资源和应用入口，不在安装阶段创建个人密钥或启动后台任务。

```bash
sudo apt install ./LANHub-0.5.0-ubuntu-amd64.deb
```

在应用菜单打开 **LANHub**，或以普通用户执行 `lanhub`。首次启动会准备当前用户的应用文件、桌面入口和 GNOME 扩展，并在没有设备身份时生成密钥。Ubuntu 默认目录为 `~/.config/lanhub`，已设置 XDG 目录时采用对应位置。若首次启用剪贴板，先注销并重新登录，让 GNOME 识别扩展，再从托盘启用同步。Nautilus 原生右键菜单在文件管理器下次启动时生效。

个人目录中的 `sites.json` 明文保存站点地址、用户名和目录，不保存连接密码。`disk-estimates-v1.json` 是可选的目录容量估算缓存。备份和迁移请保留站点配置并限制个人目录权限。详见[功能与安全说明](../../README.md)。

## 从手动部署迁移

此前手动复制程序到 `~/.config/lanhub` 的用户，首次打开安装版可能会收到同名文件提示。请先完成传输、卸载正在使用的挂载、停止同步并退出托盘。备份个人目录后，以原桌面账号执行以下命令。

```bash
lanhub --migrate-manual
lanhub
```

迁移要求原目录中存在 `lanhub`、`lanhub-tray`、`lanhub-worker` 和 `ui/lanhub` 四个 Linux 可执行文件。安装器先把将要替换的已知程序文件备份至用户配置目录下的 `manual-backup.XXXXXXXX/app`，可在该备份的上一级目录运行 `sha256sum --check previous.sha256` 复核。这个备份**不包含设备身份、SSH 密钥或用户配置**，这些文件保留在各自原处。请勿把个人配置目录发给他人。

迁移遇到符号链接、替换过的启动脚本或自定义扩展和图标时会停止。先单独备份这些文件，核对提示的文件路径，确认是否要保留手动安装。不要删除 `device.key`、`device.der`、`devices.json` 或 `~/.ssh` 中的任何内容。若在生成备份清单后迁移中断，重新运行 `lanhub --prepare` 完成准备，再打开应用。

## 更新和卸载

升级前等传输完成，卸载 LANHub 管理的挂载，关闭设置窗口，停止同步并退出托盘。已经安装过 `.deb` 的用户直接安装新版，再从应用菜单打开。启动器会根据上版清单核对同名文件。正在运行的旧版和已手工修改的同名文件会阻止替换。旧版的 `ui/lib`、`ui/data` 及其他未列入新包的个人文件保留在原处，GPUI 不需要这些资源。

卸载前从应用内关闭登录自启和剪贴板，再退出托盘。使用 `sudo apt remove lanhub` 移除系统软件包。当前用户的程序副本、设备身份、设置、用户扩展和菜单会保留。准备重装时可继续使用原目录。要移除这些个人文件，请先备份，再逐项核对，尤其是 `device.key` 和 `device.der`。

## 界面许可

GPUI 0.3.0，Copyright 2022 – 2025 Zed Industries, Inc.，采用 Apache License 2.0。许可原文随界面提供，安装后见 `/usr/share/doc/lanhub/GPUI-LICENSE.txt`。

## 从仓库打包

在 Ubuntu 26.04 的仓库根目录准备同版本的主工程、Nautilus 扩展和正式 GPUI 界面。以下命令使用 Rust 1.100.0 及各项目的锁文件。打包脚本会检查架构并拒绝包含个人主目录路径的可执行文件。

正式构建请使用完整仓库。即使单独构建窗口，也要按原相对路径一起同步 `desktop-ui/`、`src/tray/sftp.rs` 及整个 `src/tray/sftp/` 子目录。GPUI 窗口直接编译这些共享源码，运行时无需另行分发源码。FTP 所用的 curl 由目标系统提供。

```bash
export RUSTFLAGS="--remap-path-prefix=$HOME=/build"
cargo +1.100.0 build --locked --release --bins
cargo +1.100.0 build --locked --release --manifest-path nautilus/Cargo.toml
cargo +1.100.0 build --locked --release --manifest-path desktop-ui/Cargo.toml
packaging/linux/build.sh dist
packaging/linux/test.sh dist --desktop
```

若使用共享 Cargo 构建目录，请先将各产物放回对应工程的 `target/release`。打包只收录指定文件，`desktop-ui/target/release/lanhub-ui` 在两份发行包中统一命名为 `app/ui/lanhub`，同目录附带 GPUI 许可。

测试会把当前版本的安装包和便携包解压到临时目录，验证清单、首次启动、旧文件升级、身份保护和手动迁移。`--desktop` 额外使用 Xvfb、D-Bus、xdotool 和可用的图形驱动检查独立会话中的 GPUI 窗口、再次唤起和退出。省略该选项即可跳过窗口测试。所有测试均以普通用户执行。
