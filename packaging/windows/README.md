# Windows 11 x64 分发包

| 包 | 用法 | 数据位置 |
| --- | --- | --- |
| `LANHub-0.5.0-windows-x64-setup.exe` | 双击安装，完成后从开始菜单打开 | `%LOCALAPPDATA%\LANHub` |
| `LANHub-0.5.0-windows-x64-portable.zip` | 完整解压到自己的可写目录，双击根目录 `LANHub.exe` | 解压目录 |

两种版本都以当前用户身份运行，包含 Rust 后端、原生托盘、GPUI 桌面界面、图标和所需的 x64 VC 运行库。无需另装 Rust 或开发工具。界面使用 Windows 自带的 Direct3D 11、DirectWrite 和 ICU。文件发送需要本机 OpenSSH 客户端和远端 SFTP 权限。SSHFS 挂载需要 WinFsp 和 SSHFS-Win。SMB 临时映射使用 Windows 自带的网络提供程序。安装 LANHub 不会启用 Windows SSH 服务。主动选择启用服务时，Windows 会单独请求管理员确认。

## 键鼠共享

使用本分支的 Windows 构建，在本机已解锁的普通桌面启动 LANHub。与 Mac 配对后，在两端的「我的设备」中分别开启「键鼠共享」。此项独立于剪贴板和 SSH。出现防火墙提示时，先核对程序路径和网络类型。仅监听端需要允许受信任对端访问 TCP 47524。

打开键鼠卡片中的向导，可以检查当前输入桌面和对端状态。若提示「等待对方授权」，在 Mac 中完成授权并重新检测。「我的设备 → 显示器」可核对 LG 的两端接线。只识别到 HDMI 时，在接 HDMI 的电脑上按插口编号校准。

显示「已就绪」后，从屏幕右侧移出鼠标即可控制对方。配置了 LG 联动时使用 `Ctrl + Alt + 1` 选择 Mac、`Ctrl + Alt + 2` 选择 Windows。在发出控制的 Windows 键盘上按 `Ctrl + Alt + Esc` 收回本机控制。点击托盘中的「关闭键鼠共享」可撤销本机授权。管理员窗口及 UAC 提示请使用本地键鼠操作。

在程序目录执行 `.\lanhub-worker.exe input-status` 查看状态。第一次使用请按[键鼠共享指南](../../docs/input-sharing.md)完成 Mac 授权和两套实体键鼠测试。

## 终端、站点与磁盘

- 在「我的设备」或「SSH 管理」中打开 SSH 或 SFTP 终端。优先使用 Windows Terminal，未检测到时尝试系统控制台。交互式登录优先使用系统 OpenSSH，找不到客户端时尝试标准安装目录下 Git for Windows 的 OpenSSH。首次连接请核对指纹。「SFTP 浏览」使用密钥或 SSH Agent，若终端可用但图形浏览失败，请检查两个客户端使用的配置和主机指纹。
- 「远程文件 → 添加站点」支持 SFTP、FTP 与显式 FTPS。FTP/FTPS 调用 `%SystemRoot%\System32\curl.exe`，可在 PowerShell 执行 `& "$env:SystemRoot\System32\curl.exe" --version` 检查协议支持。匿名和账号密码均使用被动模式直连。FTP 明文发送密码和文件，发布时优先使用 SFTP 或显式 FTPS。FTP/FTPS 上传可能覆盖已有文件，中断后可能留下不完整的文件。
- 「网络磁盘 → 已挂载」查看本机和挂载容量。由 LANHub 管理且仍能匹配 SSH 别名的 SSHFS 挂载可选「分析远端主目录」。需要本机 `System32\OpenSSH\ssh.exe`、免密登录和远程命令权限。Linux 目标需 GNU `du`，Windows 目标需 Windows PowerShell。只查看该账号主目录汇总，不提供远端清理。
- 「磁盘分析」可逐层读取本地目录、定位大文件和筛选缓存。普通文件只能移入系统回收站。核对无误后再手动清空回收站释放空间。「永久清理缓存」不可恢复，仅可用于核验通过的缓存。Rust 构建目录只允许移入回收站。关闭窗口前请完成或取消磁盘操作和站点传输。
- 在磁盘列表中选择本机 NTFS 固定磁盘，可按需启用高速扫描。确认 Windows 管理员权限请求时，请核对程序名 `lanhub-ntfs.exe` 和所在目录。仅此辅助程序提权，读取所选卷的主文件表后退出。高速视图按文件逻辑大小汇总，支持逐层浏览，不提供清理操作。拒绝授权后仍可使用普通分析。

两种版本的 `sites.json` 均位于上表的数据目录，明文记录站点名称、协议、主机、端口、用户名和目录，不保存密码。安装版可能缓存目录占用估算，便携版不持久化该缓存。详见[使用说明](../../README.md)。

## 安装、升级与卸载

1. 先比对发布者提供的 SHA-256。此构建脚本未对安装程序和启动器执行代码签名。
2. 升级时请先保存工作，结束高速扫描、完成传输、卸载 LANHub 创建的挂载，并从托盘选择「退出 LANHub」。关掉窗口仍会保留托盘。运行中的程序会阻止覆盖。
3. 手工安装在 `%LOCALAPPDATA%\LANHub` 的旧版本可以原地升级。建议先在本机私有目录备份 `device.key`、`device.der`、`peer.der`、`devices.json`、`sites.json`、`sshfs-history.json`、`profile`、`endpoint` 和 `sent.json` 中已有的文件。不要把私钥移动到其他电脑。
4. 全新安装在首次打开前创建本机身份，已有身份会复用。如果密钥和证书只剩一份、文件为空，或存在旧配置却找不到身份，安装会停止。请从同一台电脑的备份恢复，不要重复初始化。
5. 安装器将应用加入当前用户的开始菜单，并刷新已授权的「发送到」目标。原有登录自启偏好保留。使用系统 Windows PowerShell 处理安装和快捷方式，脚本使用的 `RemoteSigned` 设置仅对该进程生效。若组织策略禁止运行脚本，请联系系统管理员。
6. 从 Windows「设置 → 应用 → 已安装的应用」卸载。卸载程序仅移除与内置清单哈希匹配的程序文件、经核实的 LANHub 快捷方式和卸载入口。用户改过的程序文件、配置、密钥、传输记录和收到的文件会保留。卸载不会撤销已有 SSH 公钥授权，也不会关闭已另行启用的 SSH 服务。

## 便携版

- 请将整个 ZIP 解压后使用。保留根目录的空文件 `portable.flag`。双击 `LANHub.exe` 会启动同目录 `lanhub-tray.exe settings`，由 Rust 托盘处理首次初始化。不要直接运行 `ui\lanhub.exe`。
- 不注册安装入口、登录自启或「发送到」快捷方式。使用应用窗口或托盘发送文件。SSH 配置、主机指纹和 SSH 密钥仍按当前系统用户管理，文件接收目录由设备设置决定。
- 解压目录第一次使用后就包含私人身份信息。给其他电脑分发时请使用原始 ZIP。更新时先退出托盘，备份本机身份和配置，再将新 ZIP 解压到同一目录。请勿解压至安装版目录。

## 在 Windows x64 上构建 0.5.0

准备 Rust 1.100.0 的 `x86_64-pc-windows-msvc` 工具链、Visual Studio Build Tools 的 x64 MSVC 工具集和 Windows SDK。`cargo.exe` 需要能在当前 PowerShell 中直接调用。SDK 的 `rc.exe` 编译图标资源，`fxc.exe` 编译 Direct3D 着色器。使用 64 位 PowerShell，从仓库根目录执行。

**正式构建使用同一版本的完整仓库。** GPUI 工程依赖共享库 `crates/lanhub-sftp/` 和 `crates/lanhub-ntfs/`。先将后端构建到仓库根目录的 `target/`，再运行 `build-ui.ps1`。脚本读取下表中的 `lanhub-ntfs.exe`，通过 `LANHUB_NTFS_SHA256` 将其 SHA-256 写入界面程序。请始终成套分发这两个文件，重新编译或签名扫描程序后也要重新构建界面。校验不通过时，界面会拒绝为该程序请求提权。

```powershell
$previous = $env:CARGO_ENCODED_RUSTFLAGS
try {
    $env:CARGO_ENCODED_RUSTFLAGS = @(
        '-Ctarget-feature=+crt-static'
        "--remap-path-prefix=$env:USERPROFILE=C:\build"
        "--remap-path-prefix=$PWD=C:\lanhub"
    ) -join [char]31
    cargo build --release --locked --bins --target x86_64-pc-windows-msvc
    if ($LASTEXITCODE) { throw 'Backend build failed' }
} finally {
    $env:CARGO_ENCODED_RUSTFLAGS = $previous
}
.\packaging\windows\build-ui.ps1
```

[build-ui.ps1](build-ui.ps1) 独立构建 [desktop-ui](../../desktop-ui) 下的 GPUI 程序，自动定位 MSVC 和 SDK。工具环境只在构建子进程中生效，默认并行 2 个任务。已缓存依赖时可以加 `-Offline`。脚本输出界面程序的 SHA-256。发布前检查构建路径，后端也应使用 `--remap-path-prefix` 去除用户私有路径。

将构建结果复制到 Linux 打包机的 `.planning/win-runtime/`。下表路径均相对于仓库或该运行目录。

| Windows 构建产物或资源 | 运行目录中的位置 |
| --- | --- |
| `target\x86_64-pc-windows-msvc\release\lanhub.exe` | `lanhub-agent.exe` |
| 同目录的 `lanhub-tray.exe`、`lanhub-worker.exe`、`lanhub-kvm.exe` 和 `lanhub-ntfs.exe` | 根目录，保留原名 |
| [`vendor/input-capture/LICENSE`](../../vendor/input-capture/LICENSE) | `LAN-MOUSE-LICENSE.txt` |
| `desktop-ui\target\x86_64-pc-windows-msvc\release\lanhub-ui.exe` | `ui/lanhub.exe` |
| `desktop-ui\GPUI-LICENSE.txt` | `ui/GPUI-LICENSE.txt` |
| `crates/lanhub-ntfs/DISKTREE-LICENSE.txt` | `ui/DISKTREE-LICENSE.txt` |
| `desktop-ui\lanhub.ico` | `lanhub.ico` |
| [清单](runtime.list) 中的 `desktop/` 图标 | 保留原相对路径 |

## 在 Linux 上打包

从仓库根目录执行。准备 Bash、GNU coreutils、`file`、`zip`、`unzip`、支持 `amd64-unicode` 的 NSIS 3.10 及 `7z`。批量构建时也可将 Ubuntu 的 `nsis`、`nsis-common`、`7zip` 包用 `dpkg-deb -x` 解到 `.planning/pack-win/local`，脚本会优先使用该目录。

- 仅使用未初始化的构建产物。不要从正在使用的 LANHub 目录复制配置、密钥或历史数据。
- 从 Visual Studio 的 `VC\Redist\MSVC\<版本>\x64\Microsoft.VC14*.CRT` 目录取 `vcruntime140.dll`，核对 Microsoft 签名及版本后放到 `.planning/pack-win/redist/`。若同级的 `.planning/pack-win/redist.sha256` 存在，构建会先校验其中的 SHA-256。
- `build.sh` 按 [runtime.list](runtime.list) 逐项复制普通文件，并将上述运行库放在 `ui/` 下。安装版和便携版使用相同的程序文件，便携版额外包含启动器和空标记。

```sh
packaging/windows/build.sh
packaging/windows/verify.sh
```

产物默认放在 `.planning/pack-win/release/`。也可以通过 `build.sh RUNTIME REDIST OUTPUT` 传入目录，再用 `verify.sh OUTPUT` 检查。验证脚本静态解包并核对文件名、SHA-256、启动器架构、普通用户权限声明和构建路径，不执行安装程序。完整系统集成验证应在可还原的 Windows 测试环境中进行。

### 在 Windows 桌面验证便携版

在已登录的普通用户桌面上，先核对 ZIP 来自可信构建并匹配发行清单，再用 PowerShell 运行以下测试。它会在临时目录生成独立身份，打开 GPUI 窗口，验证再次启动会复用窗口，最后退出并移除测试目录。没有图形桌面的 SSH 会话不能执行这项测试。

```powershell
.\packaging\windows\test-portable.ps1 -Archive .\dist\LANHub-0.5.0-windows-x64-portable.zip
```
