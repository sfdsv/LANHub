# Mac 与 Windows 键鼠共享

两台电脑各自登录本机桌面，保留各自的键盘、鼠标和触控板。连接后，可以把一台电脑的键鼠输入送到另一台电脑。接收端仍可使用自己的键鼠。LANHub 只传输输入事件，屏幕画面由各自的视频线提供，无需远程桌面或 SSH 登录。

**紧急收回**　在发出控制的键盘上按 `Control + Option + Esc`（Mac）或 `Ctrl + Alt + Esc`（Windows）。这会恢复两套键鼠各自控制本机，显示器输入源保持不变。若要停止接收对方输入，请用本机键鼠在菜单栏或托盘选择「关闭键鼠共享」。

## 首次设置

1. 两端都使用本分支带 `lanhub-kvm` 独立组件的构建，分别启动 [Mac 应用](../packaging/macos/README.md)和 [Windows 应用](../packaging/windows/README.md)。本功能目前面向 macOS 和 Windows，未包含在 Ubuntu 版本中。
2. 在「我的设备」完成[双端配对](../README.md#配对与剪贴板同步)，逐项核对设备名和共同校验码。已有正确的配对可直接复用。仅共享键鼠时，可拒绝配对后的剪贴板同步提示。
3. 在两台电脑上分别开启「我的设备 → 键鼠共享」。有多个配对设备时，点击目标设备卡片的「⋮ → 开启键鼠共享」。核对名称后确认。一次只授权一台设备，切换目标前先关闭当前授权。
4. 在 Mac 上打开「系统设置 → 隐私与安全性」，分别在[辅助功能](https://support.apple.com/zh-cn/guide/mac-help/mh43185/mac)和[输入监控](https://support.apple.com/zh-cn/guide/mac-help/mchl4cedafb6/mac)中允许当前安装的 LANHub。权限提示卡片也提供这两个入口。若列表中没有应用，可用「＋」添加实际安装的 `LANHub.app`。按系统提示确认身份或重启应用，再点「重试」。
5. 在 Windows 上使用已解锁的普通桌面。若提示网络访问，核对应用和专用网络范围。等待两端的键鼠卡片都显示「已就绪」，再尝试切换。剪贴板的连接状态单独显示。

**只对可信设备开启。** 接收端允许对端控制应用。发送端在控制对方时输入的密码等内容也会传给对方，即使剪贴板关闭。输入敏感信息前，先收回控制并核对光标所在窗口。

开启后，LANHub 会记住该设备，下次启动托盘时自动连接。关闭管理窗口会保留共享。退出托盘将结束当前会话，关闭键鼠共享开关则同时取消下次自动连接。设备删除、解除配对或配对证书、角色、地址变更会使原授权失效。重新授权前请核对设备。文件发送与剪贴板开关互不代替键鼠授权。

## 选择切换方式

### 普通模式

任一端将鼠标从桌面最右侧移出即可控制对方。使用扩展桌面时，先移到最右边的显示器。想换另一套键鼠发出控制，先用发送端的紧急收回组合键恢复本地，再从另一台电脑移出鼠标。普通模式需要另行切换显示器输入源。

### 两台电脑共用一台 LG 显示器

此模式适用于 Mac 连接 DP 1、Windows 连接 HDMI 1 的布局。请先用 [LG Input Switch](https://github.com/sfdsv/LG-Input-Switch) 在两台电脑上分别验证输入源切换。需要带 LANHub 联动通知的脚本。确认脚本能切换实物显示器后，再在两端分别设置下表中的标记文件。文件只含小写的本机标识，使用无 BOM 的 UTF-8 纯文本。

| 本机 | 数据目录 | `input-follow-lg` 内容 |
| --- | --- | --- |
| Mac | `~/Library/Application Support/LANHub` | `mac` |
| Windows 安装版 | `%LOCALAPPDATA%\LANHub` | `windows` |
| Windows 便携版 | 解压根目录，联动脚本默认查找 `%LOCALAPPDATA%\Programs\LANHub` | `windows` |

使用其他路径时，确保 LANHub 与快捷键脚本使用同一 `LANHUB_HOME` 绝对路径。请让应用自行管理 `input-share.json` 授权文件。两端都退出托盘并重新启动，核对键鼠卡片是否显示联动快捷键。恢复普通模式时，两端移除 `input-follow-lg` 后重新启动托盘。

| 目标 | Mac 键盘 | Windows 键盘 |
| --- | --- | --- |
| Mac 画面与键鼠 | Control + Option + 1 | Ctrl + Alt + 1 |
| Windows 画面与键鼠 | Control + Option + 2 | Ctrl + Alt + 2 |
| 两套键鼠各自回本机 | Control + Option + Esc | Ctrl + Alt + Esc |

数字用主键盘数字行。按下后及时松开整组按键，等画面稳定再输入。联动时不再通过屏幕边缘切换。快捷键脚本在显示器命令成功后发布一次目标通知，LANHub 会把非目标主机的键鼠转发到目标主机。显示器命令成功并不能证明实物画面已变。使用摇杆直接切换也不会产生通知。若画面与键鼠不一致，先收回，再重新按一次目标快捷键。

## 诊断

在两台电脑上分别打开「我的设备 → 连接详情」。窗口显示托盘已有的本机局域网地址、剪贴板和键鼠各自的目标设备与状态，不会扫描网络。键鼠连接后可查看对端 IP 和心跳往返时间。如果同一设备的剪贴板已连接，键鼠却仍在等待，请确认对方已单独授权键鼠共享，并检查 TCP 47524 是否可达。

需要命令行诊断时，保持托盘运行，执行对应的只读查询。

```sh
# Mac，按实际安装位置调整
"$HOME/Applications/LANHub.app/Contents/MacOS/lanhub-worker" input-status
```

```powershell
# Windows，在安装目录或便携版解压根目录执行
.\lanhub-worker.exe input-status
```

| 现象或状态 | 检查方法 |
| --- | --- |
| `enabled` 为真但 `running` 为假 | 已保存授权，组件尚未运行。按 `message` 提示处理权限或组件问题后点「重试」。更新或移动 Mac 应用后，重新核对隐私设置中的应用路径。 |
| `waiting` | 核对两端是否运行、授权目标是否一致、局域网地址是否变化。配对发起端监听 TCP 47524。仅允许受信任的对端访问，无需公网端口映射。 |
| `ready` | 已连通，目前各自控制本机。检查 `followDisplay` 选择的切换方式。 |
| `sending` / `receiving` | 分别表示正在控制对方或接收对方输入。`peerIp` 为已连接的对端，`latencyMs` 为心跳往返毫秒数，并非键鼠端到端延迟。 |
| 提示联动配置不一致 | 检查两台电脑的标记文件。双方需同时使用普通模式，或分别以 `mac` 和 `windows` 启用联动。修正后重启两端托盘。 |
| 找不到组件 | 检查两端安装包是否完整。独立组件应与 `lanhub-tray` 在同一目录，由托盘启动。 |
| 断线、休眠或进程退出 | 会话结束时组件尝试释放已按下的键和鼠标按钮。重新连接后回到各自控制本机，离线期间的切换通知不会重放。等两端就绪后重新选择目标。 |

键鼠共享和剪贴板复用配对身份，使用不同的连接和授权。键鼠通道通过 TLS 1.3 双向认证，核对保存的对端证书，独立协商 `lanhub-input/1`。托盘诊断只记录运行状态、设备标识、网络信息和错误提示，不记录按键内容。

## 实机验收与限制

两端已实现键鼠共享。模拟输入测试覆盖双向传输和切换逻辑，仍需在实际设备完成系统授权并使用实体键鼠验证。建议先打开空白文本编辑器，避免在终端或含敏感内容的窗口试按。

1. 用 Mac 键鼠控制 Windows，验证移动、单击、滚动、拖动、英文字母和组合键。收回后确认本机输入正常。
2. 使用 Windows 键鼠反向重复。联动模式下，两套键盘都试一次数字 1、2，逐次核对实际画面和接收输入的窗口。
3. 关闭一端共享，确认本地键鼠恢复且剪贴板设置保持原状。再次开启，关闭管理窗口，确认托盘仍在工作。
4. 重启托盘后，确认只恢复已授权设备的连接，切换目标前本机仍可正常输入。

锁屏、登录界面、Windows UAC 和[权限高于 LANHub 的窗口](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-sendinput)请使用本机键鼠。按键效果受目标系统的键盘布局和输入法影响。多指手势、Touch ID、厂商专用快捷键和游戏中的原始输入需分别验证。

## 组件来源

独立程序 [`lanhub-kvm`](../src/bin/lanhub-kvm.rs) 使用 [Lan Mouse v0.12.0](https://github.com/feschber/lan-mouse/tree/v0.12.0) 的 `input-capture`、`input-emulation`、`input-event`（均为 0.5.0）和 `lan-mouse-proto`（0.4.0）。这些依赖采用 GPL-3.0-or-later。仓库保留了 [input-capture 修改说明](../vendor/input-capture/LANHUB.md)、[input-emulation 修改说明](../vendor/input-emulation/LANHUB.md)、[许可证全文](../vendor/input-capture/LICENSE)和 [Cargo.lock](../Cargo.lock)。LANHub 的[会话与传输代码](../src/kvm/)由本仓库维护，无需另外运行 Lan Mouse。

macOS 包内的许可证为 `Contents/Resources/LAN-MOUSE-LICENSE.txt`，Windows 包内为根目录下的 `LAN-MOUSE-LICENSE.txt`。
