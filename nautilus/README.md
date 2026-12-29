# Nautilus 原生发送菜单

选中本地文件或文件夹后，右键选择「LANHub 发送到」及目标设备。支持多选。只有同时启用文件发送和右键显示的设备才会出现。没有授权目标、设备配置损坏或混选了远程文件时，扩展会隐藏菜单。

## 安装与升级

在 Ubuntu 上先按[主项目说明](../README.md)安装 LANHub。扩展使用独立的 Rust 工程，链接 Nautilus 4、GLib、GObject 和 GIO 的系统运行库。安装脚本会通过 pkg-config 或 dpkg-architecture 确定扩展目录。

在仓库根目录以普通用户执行以下命令。

```sh
./nautilus/install.sh
```

脚本只在替换系统模块时使用 sudo。Ubuntu x86-64 上的安装位置为 `/usr/lib/x86_64-linux-gnu/nautilus/extensions-4/liblanhub-nautilus.so`。各用户的文件管理器分别读取自己的设备配置。当前用户的已知旧版 Python 菜单会移到 LANHub 配置目录下的 `nautilus-backup.*`，其他用户需分别运行一次脚本迁移自己的旧入口。

Nautilus 下次启动时加载扩展。若已经打开文件管理器，先等待文件操作结束，再退出并重新打开。设备列表变化后只需重新打开右键菜单。

## 运行与测试

扩展只读取当前用户的授权列表，在点击时复核权限，并通过独立参数调用 `lanhub-tray send-id`。它不读取 SSH 私钥，不启动 Python，也不执行网络操作。托盘交给 Rust 工作进程再次校验并传输。

```sh
G_DEBUG=fatal-warnings cargo test --manifest-path nautilus/Cargo.toml --locked
cargo clippy --manifest-path nautilus/Cargo.toml --locked --all-targets -- -D warnings
```

测试覆盖本地文件筛选、多选路径、权限撤销、损坏配置与子菜单释放。测试使用临时配置和模拟启动器，不向外发送文件。

## 卸载

删除系统目录中由该脚本安装的 `liblanhub-nautilus.so`，下次启动 Nautilus 时生效。此操作影响所有使用该原生菜单的用户。LANHub 的「脚本」子菜单、设备配置和传输记录会保留。
