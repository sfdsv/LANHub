# 磁盘快满了，先看哪里

在 LANHub「磁盘分析」中按占用量进入大目录，用「大文件」找单个大文件。先判断数据归哪个系统或工具管理，再按下表处理。表中的系统入口和命令可单独使用，命令仅用于查看或预览。

**占用量不能直接相加。** 硬链接、共享数据块、虚拟磁盘和嵌套目录都可能造成重复计算。清理后请刷新磁盘的可用空间。需要离线工作时，先保留近期会用到的依赖包、云盘文件和安装包。

LANHub 的「系统清理」提供三个标签。「建议检查」显示占用和处理入口，「编辑器」单列 VS Code 和 JetBrains，「工具清理」可在核对命令后逐项执行。下面也列出了需要自行在系统或应用中操作的检查项。看到「未完整统计」时可用普通磁盘分析单独扫描该目录。

## VS Code 和 JetBrains

在「磁盘分析 → 系统清理 → 编辑器」检查。列表按需读取本机默认目录。便携安装、自定义目录和其他用户的数据可能不在统计中。此页只提供定位，不会删除文件。

**WebStorage 又变大时**，先看首行显示的分区数，点「定位」查看最大分区的 `CacheStorage`。同一窗口内再次刷新可以对比两次完整统计的差值。可以在一次图片预览或远程工作前后各刷新一次，观察增量。统计只包含数字分区中的 `CacheStorage`，不读取缓存内容。分区编号不能直接确定扩展名称。

| 系统 | VS Code 默认位置 |
| --- | --- |
| Windows | `%APPDATA%\Code\WebStorage\` |
| Ubuntu | `~/.config/Code/WebStorage/` |
| macOS | `~/Library/Application Support/Code/WebStorage/` |

[VS Code 问题记录](https://github.com/microsoft/vscode/issues/320928)提到重复预览媒体文件可能使缓存持续增加。微软[已合入限制活动资源缓存的修复](https://github.com/microsoft/vscode/pull/351880)，64 MiB 限制按来源计算，整个 WebStorage 仍可更大。不要整目录清空。手动处理前先保存工作、退出所有对应编辑器，确认不需要相关离线数据，并保留可恢复副本。

VS Code 和 Insiders 分开显示。运行缓存、扩展安装包和 [C/C++ IntelliSense 缓存](https://code.visualstudio.com/docs/cpp/faq-cpp)分别统计。C/C++ 可用 `C_Cpp.intelliSenseCacheSize` 控制缓存上限。保留 `User`、`workspaceStorage`、已安装扩展和[未保存文件的备份](https://code.visualstudio.com/docs/editing/codebasics#_hot-exit)。

JetBrains 按产品和版本列出 `index`、`caches`、`global-model-cache` 和 `json-schema-cache` 的占用，定位最大一项。多个版本可以同时使用。核对旧版残留时可用 IDE 的 [Help → Delete Leftover IDE Directories](https://www.jetbrains.com/help/webstorm/directories-used-by-the-ide-to-store-settings-caches-plugins-and-logs.html)。当前版本可通过 [File → Invalidate Caches](https://www.jetbrains.com/help/rider/Invalidate_caches.html) 重建缓存，保留[本地历史](https://www.jetbrains.com/help/idea/local-history.html)。安装文件、插件、日志和设置备份另占空间。

## Windows 的 C 盘

Windows 11 先打开「设置 → 系统 → 存储」，查看「临时文件」和「清理建议」。点开分类核对明细，尤其要检查「下载」和「回收站」。[微软的空间释放指南](https://support.microsoft.com/zh-cn/windows/experience/storage-filemanagement/free-up-drive-space-in-windows)

| 常见占用 | 怎么判断和处理 |
| --- | --- |
| 临时文件、缩略图、更新缓存 | 先关闭相关应用，再用系统「临时文件」或「磁盘清理」。[传递优化文件](https://support.microsoft.com/zh-cn/windows/deployment/updates-lifecycle/delivery-optimization-in-windows)是更新下载缓存，后续可能再次下载。 |
| 下载、回收站、云盘本地副本 | 设置[存储感知](https://support.microsoft.com/zh-cn/windows/experience/storage-filemanagement/manage-drive-space-with-storage-sense)前检查保留天数。已同步的 OneDrive 文件可右键选[释放空间](https://support.microsoft.com/zh-cn/onedrive/save-disk-space-with-onedrive-files-on-demand-for-windows)，保留云端副本。 |
| `Windows.old` | 确认升级稳定、旧用户文件已备份、不需要回退后，再用系统设置移除[以前的 Windows 安装](https://support.microsoft.com/zh-cn/servicing/os/windows/2022/02/kb5012334-delete-the-windows-old-folder-using-storage-sense-in-the-settings-app)。 |
| 崩溃转储和错误报告 | 应用转储可能位于 [`%LOCALAPPDATA%\CrashDumps`](https://learn.microsoft.com/zh-cn/windows/win32/wer/collecting-user-mode-dumps)。仍在排查蓝屏或闪退时，保留对应时间的转储。 |
| `WinSxS`、`Windows\Installer` | 组件存储有硬链接。在管理员终端用 `DISM.exe /Online /Cleanup-Image /AnalyzeComponentStore` 查看[真实占用和清理建议](https://learn.microsoft.com/zh-cn/windows-hardware/manufacture/desktop/determine-the-actual-size-of-the-winsxs-folder?view=windows-11)。不要手删组件或 [Installer 缓存](https://learn.microsoft.com/zh-cn/troubleshoot/windows-client/application-management/missing-windows-installer-cache)，否则更新、修复或卸载可能失败。 |
| `pagefile.sys`、`hiberfil.sys`、还原点 | [分页文件](https://learn.microsoft.com/zh-cn/troubleshoot/windows-client/performance/how-to-determine-the-appropriate-page-file-size-for-64-bit-versions-of-windows)支持内存提交和崩溃转储，[休眠文件](https://learn.microsoft.com/zh-cn/windows/desktop/power/system-power-states)关系到休眠和快速启动。保留系统管理。搜索「创建还原点」，在[系统保护](https://support.microsoft.com/zh-cn/windows/experience/backup-recovery/system-protection)中查看用量，缩小上限会影响恢复能力。 |

如果最大的目录是 `Users`，继续进入对应账号的 `AppData`。按应用排查开发缓存、浏览器或聊天附件。不要整目录删除，里面还可能有账号配置、数据库和离线文件。

传递优化可能使用稀疏文件。文件属性中的大小可以远大于实际写入磁盘的空间。LANHub 在本机普通扫描和清理建议中查询这类文件的占用，Windows 高速扫描则按文件长度排序。可参考[微软关于稀疏文件占用的说明](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-getcompressedfilesizew)。

## Ubuntu

| 常见占用 | 怎么判断和处理 |
| --- | --- |
| systemd 日志 | 用 [`journalctl --disk-usage`](https://man7.org/linux/man-pages/man1/journalctl.1.html) 查看总量。按时间清理只处理旧归档，活动日志仍保留。先确认要排查的故障发生在哪一天。 |
| APT 下载包 | [APT 的 clean 与 autoclean](https://manpages.ubuntu.com/manpages/noble/man8/apt-get.8.html) 分别针对全部下载缓存和已无法再下载的旧包。不要把卸载依赖包和删除下载缓存混在一起。 |
| 回收站和临时文件 | 在 GNOME「设置 → 隐私与安全 → 文件历史与回收站」中[分别设置保留时间](https://help.ubuntu.com/stable/ubuntu-help/privacy-purge.html.en)。先检查回收站中有无待恢复的文件。 |
| Snap 旧版本和快照 | 用 `snap list --all` 查[保留的版本](https://snapcraft.io/docs/how-to-guides/manage-snaps/manage-updates/)，用 `snap saved` 查[应用数据快照](https://snapcraft.io/docs/how-to-guides/manage-snaps/create-data-snapshots/)。旧版本提供回退能力，数据快照可能包含个人设置。不要直接删除 Snap 的存储目录。 |

## macOS

在「系统设置 → 通用 → [储存空间](https://support.apple.com/zh-cn/guide/mac-help/mchl3d437fbc/mac)」中先看应用程序、文稿和 iOS 文件。管理云端文件前确认已完成同步。仅希望释放本地空间时，对 iCloud 云盘文件选[移除下载](https://support.apple.com/zh-cn/guide/mac-help/mchl1a02d711/27/mac/27)。

| 常见占用 | 怎么判断和处理 |
| --- | --- |
| 系统数据、缓存、快照 | 系统数据还包括日志、虚拟内存和应用支持文件。不要清空整个 `~/Library`。更新系统时空间不足，可按 Apple 的[安全模式说明](https://support.apple.com/zh-cn/102624)临时腾出空间。[时间机器本地快照](https://support.apple.com/zh-cn/102154)的空间已计入可用容量。 |
| iPhone、iPad 备份 | 在访达中选择设备，打开「通用 → [管理备份](https://support.apple.com/zh-cn/108809)」。按设备和日期核对，保留可用于恢复的备份。 |
| Xcode | 在 Xcode「Settings → [Components](https://developer.apple.com/documentation/safari-developer-tools/adding-additional-simulators)」检查不用的模拟器运行时。项目构建和索引数据可在 `~/Library/Developer/Xcode/DerivedData` 排查，保留发布归档、调试符号和模拟器内的测试数据。 |
| Homebrew | 用 [`brew cleanup --dry-run`](https://docs.brew.sh/Manpage#cleanup-options-formulacask-) 预览。范围可包含旧版软件，不能把下载缓存总量当成能释放的空间。Apple Silicon 的[默认安装前缀](https://docs.brew.sh/Installation)为 `/opt/homebrew`。 |

## 开发缓存、容器和虚拟磁盘

| 工具 | 只读检查与注意事项 |
| --- | --- |
| 浏览器 | [Edge](https://support.microsoft.com/en-us/edge/view-and-delete-browser-history-in-microsoft-edge) 或 [Chrome](https://support.google.com/chrome/answer/2392709?co=GENIE.PlatformDesktop&hl=en) 中按需选择缓存的图片和文件，保留密码、Cookie 和历史记录。LANHub 只估算默认配置的磁盘缓存目录，多配置、代码缓存和站点数据可能另占空间。 |
| Gradle | [Gradle 用户目录](https://docs.gradle.org/current/userguide/directory_layout.html)包含依赖缓存和构建日志。优先由 Gradle 自动回收，保留离线构建所需的依赖。 |
| .NET / NuGet | [`dotnet nuget locals all --list`](https://learn.microsoft.com/zh-cn/nuget/consume-packages/managing-the-global-packages-and-cache-folders) 列出实际位置。优先检查 HTTP 下载缓存。清理全局包前，确认私有源可访问，项目可以重新还原。 |
| Python | [`pip cache info`](https://pip.pypa.io/en/stable/cli/pip_cache/) 查看下载包和 wheel 缓存。[`conda clean --tarballs --dry-run`](https://docs.conda.io/projects/conda/en/stable/commands/clean.html) 仅预览压缩包。[uv](https://docs.astral.sh/uv/concepts/cache/) 或 Conda 环境可能依赖缓存中的链接，避免直接清空包目录。 |
| Node.js、Go、Rust | 用 [`npm config get cache`](https://docs.npmjs.com/cli/v11/commands/npm-cache/) 找下载缓存，用 [`go env GOCACHE GOMODCACHE`](https://pkg.go.dev/cmd/go) 区分构建缓存和模块源码。在 Rust 项目内用 [`cargo clean --dry-run`](https://doc.rust-lang.org/cargo/commands/cargo-clean.html) 预览影响范围，先保存要交付的编译产物。 |
| Docker | 先核实当前 Docker 上下文指向本机，再用 [`docker system df -v`](https://docs.docker.com/reference/cli/docker/system/df/) 分开查看镜像、容器、卷和构建缓存。[清理未使用的资源](https://docs.docker.com/reference/cli/docker/system/prune/)可能移除停止的容器。未挂载的卷仍可能存有数据库。 |
| WSL 2、Docker Desktop | [WSL 的 `ext4.vhdx`](https://learn.microsoft.com/zh-cn/windows/wsl/disk-space) 和 [Mac 上的 Docker 磁盘镜像](https://docs.docker.com/desktop/troubleshoot-and-support/faqs/macfaqs/)包含整个文件系统。先在发行版内用 `df -h /` 或在 Docker 中检查用量，勿直接删除镜像。虚拟容量上限和宿主机实际占用可能相差很大。 |
