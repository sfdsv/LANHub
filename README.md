# LANClip

Windows 11 ↔ Ubuntu GNOME 50 Wayland，一对一双向同步纯文本、代码和 PNG 截图。无需拦截按键。事件仅在连接期间转发，断线后需重新复制；快速连续复制只保证最新项。单项上限 16 MiB，不同步文件、富文本或历史。仅支持信任的个人设备。

**隐私**：开启期间，密码、令牌和截图也可能发送给对端；没有可靠的敏感内容识别。远程复制会替换本机剪贴板。粘贴命令前检查内容。Windows 用 Ctrl+C 停止前台进程，Ubuntu 用 `gnome-extensions disable lanclip@sfdsv.github.io` 暂停。不要同时启用 RDP 剪贴板重定向；先在独立测试会话验证，再在 mstsc 本地资源中取消剪贴板并重新连接。

## 构建与配对

在两端分别使用稳定版 Rust 执行 `cargo build --locked`，程序位于 `target/debug/`。Windows 可使用 MSVC 工具链。以下 IP 均为示例。每端使用自己的私有配置目录，不要共享整个目录。

Windows PowerShell（在仓库根目录）：

```powershell
$d = "$env:LOCALAPPDATA\LANClip"
New-Item -ItemType Directory -Force $d
Copy-Item target\debug\lanclip.exe $d
Set-Location $d
.\lanclip.exe init
```

Ubuntu（在仓库根目录）：

```sh
d="${XDG_CONFIG_HOME:-$HOME/.config}/lanclip"
e="${XDG_DATA_HOME:-$HOME/.local/share}/gnome-shell/extensions/lanclip@sfdsv.github.io"
install -d -m 700 "$d" "$e"
install -m 755 target/debug/lanclip "$d/"
install -m 644 extension/* "$e/"
cd "$d"
printf '%s\n' '192.168.1.10:47521' > endpoint
./lanclip init
```

1. 用可信渠道互换 **仅 `device.der`**，将收到的证书存为各自目录内的 `peer.der`。绝不发送 `device.key`。`init` 只执行一次。
2. 两端分别运行 `.\lanclip.exe peer` 和 `./lanclip peer`，当面核对输出与另一台 `init` 打印的 SHA-256 完全相同。TLS 1.3 双向验证且固定对端证书。换设备先停止程序，再替换并复核 `peer.der`。
3. Windows 在交互式桌面运行 `.\lanclip.exe listen 192.168.1.10:47521`（绑定实际网卡地址）。防火墙仅放行对端 IP 到该 TCP 端口。不需要公网映射。
4. Ubuntu 首次安装扩展后注销并重新登录，运行 `gnome-extensions enable lanclip@sfdsv.github.io`。查看 Windows 控制台的 `paired connection established`；Linux 日志用 `journalctl --user -f`。修改 endpoint 后禁用再启用扩展。
5. 双向分别复制含中文和缩进的多行文本及截图，检查另一端粘贴、再次复制相同内容、断线恢复。GNOME 扩展停用时会关闭子进程；Windows 进程需自行退出。若 Windows 提示找不到 DLL，请使用原生 MSVC 构建。

Linux 的 `connect` / `listen` 使用二进制标准输入输出，供扩展调用，不要直接作为交互终端运行。
