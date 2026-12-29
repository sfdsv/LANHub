# LANHub for macOS 试用版

本地验证环境为 Apple Silicon M4、macOS 27.3.1、Rust 1.101 和 Xcode。可执行文件依赖 macOS 自带的系统框架。开发时使用 GPUI 的 runtime_shaders 功能，不需要另外安装 Metal 编译器。

## 构建和运行

在仓库根目录执行以下命令。准备稳定版 Rust 和 Xcode，首次构建需要下载 Cargo.lock 中的依赖。

```bash
export DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer
./packaging/macos/build.sh
./packaging/macos/test.sh
open target/macos/LANHub.app
```

构建脚本默认使用 release，传入 `--debug` 可构建调试包。产物为 `target/macos/LANHub.app` 和按架构命名的 ZIP。使用本地临时签名，无 Developer ID 和 Apple 公证。安装时将 App 复制到个人应用程序目录。升级前先从菜单栏退出，替换应用并保留用户数据。

## 使用

- 在菜单栏网络图标中打开主窗口、传输任务或接收目录，管理剪贴板和登录启动。关闭窗口后仍可使用菜单栏。更换应用位置后请重新设置登录启动。
- 「SSH 管理」识别现有的 SSH 别名。终端调用系统 Terminal，首次操作可能要求自动化权限。需要 Mac 接收 SSH/SFTP 时，在系统设置的「通用 → 共享 → 远程登录」选择允许的用户。
- 「我的设备」中分别为两端添加目标并确认发送权限。要使用访达服务，还需为指定目标启用右键发送。在访达中选中文件，通过「服务 → 使用 LANHub 发送」选择并确认接收方。服务是否可见也取决于 macOS 的键盘快捷键设置。
- 剪贴板默认关闭。双端配对并启用后同步新复制的文本和 PNG 格式，忽略文件 URL、隐藏和临时类型。不能保证所有密码管理器都正确标记内容。请只连接受信任的设备。只提供 TIFF 的应用暂不支持。
- SSHFS 需要额外安装兼容的 macFUSE 与 SSHFS，挂载目标为个人目录内的已有空目录。SMB 使用 Finder 的登录提示。只允许管理能从系统挂载表核实归属的挂载。SFTP 不依赖 SSHFS。
- 磁盘分析区分占用大小和逻辑大小，跳过链接与其他卷。APFS 克隆和共享数据块可能导致估算偏差。废纸篓操作失败时不会自动永久删除。

## 键鼠共享

1. 把 `LANHub.app` 放到固定位置并启动。在两台电脑上分别打开「我的设备」，完成配对并开启「键鼠共享」。不需要开启剪贴板同步或远程登录。
2. 缺少权限时，「我的设备」会弹出「设置 Mac 键鼠权限」。也可点击「授权向导」再次打开。在「控制这台 Mac」和「输入监控」中分别点「请求授权」。系统不再弹窗时，点「打开设置」。macOS 27.3 及更新版本请先阅读[全局控制的权限范围](../../docs/input-sharing.md#macos-273-及更新版本的权限选择)。本人确认后，按系统提示重启应用或点击「重新检测并连接」。
3. 两端均就绪后，从屏幕右侧移出鼠标即可控制对方。在 Mac 键盘上按 `Control + Option + Esc` 收回本机控制。启用 LG 联动后改用 `Control + Option + 1` 选 Mac，`Control + Option + 2` 选 Windows。菜单栏的「关闭键鼠共享」会撤销本机授权。

从项目根目录运行 `target/macos/LANHub.app/Contents/MacOS/lanhub-worker input-status` 查看键鼠状态。应用包内的独立组件位于 `Contents/MacOS/lanhub-kvm`，Lan Mouse 依赖的许可证位于 `Contents/Resources/LAN-MOUSE-LICENSE.txt`。详见[键鼠共享指南](../../docs/input-sharing.md)。

## 配置与验证

设备身份和私钥、站点、历史保存在 `~/Library/Application Support/LANHub`，目录权限为 0700。请勿分享此目录或提交到 Git。接收目录默认位于 `~/LANHub`。可通过绝对路径 `LANHUB_HOME` 指向独立的私有测试目录。

```bash
cargo test --locked --no-fail-fast
cargo test --locked --manifest-path desktop-ui/Cargo.toml
./packaging/macos/test.sh
```

最后一条需要已登录的图形桌面。测试使用临时用户目录和独立的 NSPasteboard，验证文本、PNG 和敏感类型过滤，检查应用启动、任务页请求、进程退出和签名。跨机验证可在两端先通过 SSH 核实指纹，在应用内授权后，运行以下命令。把 TARGET 改成实际设备名或编号。

```bash
worker=target/macos/LANHub.app/Contents/MacOS/lanhub-worker
"$worker" hosts
"$worker" probe TARGET
"$worker" send TARGET "/path/to/test folder"
```

本轮完成了与 Windows 11 的 SFTP 双向文件夹往返和内容比对，以及两台电脑系统剪贴板的双向中文和小图片测试。实体键鼠切换、SMB、SSHFS、访达服务和登录重启仍需在实际环境验证。未在 Intel Mac 上验证。
