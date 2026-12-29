# LANHub 便携版 · Ubuntu x86_64

LANHub 0.4.0 适用于 Ubuntu 26.04 x86_64 桌面。把完整压缩包解压到自己可写的新目录，在解压后的目录中执行 `./LANHub`。无需管理员权限。请保留 `app` 的 0700 权限和 `app/portable.flag`，不要直接覆盖正在使用的目录。

Rust 托盘按需打开 GPUI 界面，窗口入口为 `app/ui/lanhub`。请从根目录的 `LANHub` 启动，由托盘建立本机会话。桌面需支持 AppIndicator、Wayland 或 X11，并具备图形驱动和中文字体。

首次运行会在 `app` 中生成设备身份。设备配置、密钥和传输记录与程序一起保存在此处。**运行过的整个目录含有私钥，请勿再打包分享。** 默认不注册登录自启或文件管理器右键菜单。

文件传输复用本机用户的 OpenSSH 客户端和 SSH 配置。接收文件使用当前用户的接收目录，默认在 `~/LANHub`。主动编辑 SSH 配置、安装公钥或挂载远程目录仍会影响相应账号和系统会话。网络磁盘按需手动挂载，SSHFS 需要 SSHFS、FUSE 3 和 systemd 用户会话。SMB 需要 GNOME 会话、GVfs 的 SMB 后端和系统认证。

## 可选的 GNOME 剪贴板同步

文件传输无需安装扩展。剪贴板同步需要 GNOME Shell 50，并会向当前用户的 GNOME 扩展目录写入便携版专用扩展。

1. 停止常规版剪贴板同步并退出常规版。将便携版放到长期使用的目录。
2. 在便携版目录中执行 `./install-clipboard.sh`。脚本只安装当前用户的 `lanhub-portable@sfdsv.github.io`，不会替换常规版扩展，也不会自动启用。
3. 注销并重新登录，启动便携版后在应用中配对并开启同步。

扩展记录解压目录的绝对路径。移动、升级或删除程序前，请先关闭同步并退出托盘，然后以普通用户执行以下命令移除专用扩展。移动后需要同步时再重新安装。

```bash
gnome-extensions disable lanhub-portable@sfdsv.github.io
gnome-extensions uninstall lanhub-portable@sfdsv.github.io
```

更新时请解压到新目录，保留旧目录的备份，在程序退出后迁移所需的身份与配置。不要同时运行多个副本，也不要将未完成传输中的目录拔出或删除。

## 界面许可

GPUI 0.3.0，Copyright 2022 – 2025 Zed Industries, Inc.，采用 Apache License 2.0。许可原文见 `app/ui/GPUI-LICENSE.txt`。
