# Linux 远程主目录扫描

在 LANHub 的「网络磁盘」中，对自己挂载的 SSHFS 连接点击「分析主目录」。统计范围是 SSH 登录账号的主目录，包括挂载路径之外的内容。后台通过 SSH 请求远端先列出当前层，再返回占用量。客户端保留最多 8 个最近的完整结果，时效 2 分钟。点击刷新会丢弃缓存。

Linux 端默认使用 Bash、GNU find、du 和 coreutils。如果需要并行扫描，可在目标 Linux 主机上使用与桌面端相同的 Rust 扫描模块。以目标账号在项目根目录执行以下命令。

```sh
cargo build --locked --release --manifest-path desktop-ui/tools/remote-usage/Cargo.toml
install -Dm755 "${CARGO_TARGET_DIR:-desktop-ui/tools/remote-usage/target}/release/usage-v1" "$HOME/.local/libexec/lanhub/usage-v1"
```

扫描工具只读，按需启动，不常驻，不开监听端口。它从当前工作目录统计文件实际分配的空间，跳过链接和嵌套挂载。缺少工具、单层超过 1024 项或返回异常时会尝试 GNU du。超宽目录的单层响应有大小上限，界面会提示统计不完整。硬链接只计算一次，多个目录共享同一文件时，归属可能与 du 不同。

「移入回收站」在 Linux 端单独调用 /usr/bin/gio。操作前会重新验证 SSH 目标、用户主目录、路径、身份和修改状态，受保护的配置、挂载点以及无法安全检查的项目会被拒绝。SSH 账号需具备命令执行权限。回收站位于远端，移动不会立即释放空间。LANHub 不会自动清空回收站，也不会在回收失败后改为永久删除。
