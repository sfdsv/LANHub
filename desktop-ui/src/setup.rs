//! User-initiated setup checks. Never launch a program to discover it, log in,
//! scan directories, install software, or grant access by opening this panel.
use super::*;
use std::path::Path;

#[derive(Default)]
pub(super) struct Checks {
    ssh: Option<bool>,
    curl: Option<bool>,
}

fn detect(page: usize) -> Checks {
    let executable = sftp::executable();
    let ssh = if executable.is_absolute() {
        executable.is_file()
    } else {
        // The worker can also find ssh via PATH. Don't enumerate potentially
        // remote PATH entries, or treat an unknown location as a failed login.
        !cfg!(windows) && Path::new("/usr/bin/ssh").is_file()
    };
    Checks {
        ssh: Some(ssh),
        curl: (page == 5).then(|| ftp::curl_path().is_ok()),
    }
}

fn title(page: usize) -> &'static str {
    match page {
        1 => "setup-文件传输权限",
        2 => "setup-SSH 权限与安装",
        3 => "setup-网络磁盘权限与安装",
        4 => "setup-磁盘分析权限",
        _ => "setup-远程文件权限与依赖",
    }
}

fn section(label: impl Into<SharedString>, body: impl Into<SharedString>) -> Div {
    surface()
        .p(px(14.))
        .gap(px(7.))
        .child(strong(label, 15.))
        .child(text(body, 14., INK))
}

#[cfg(any(windows, target_os = "macos"))]
fn link(
    id: &'static str,
    label: &'static str,
    url: &'static str,
    cx: &mut Context<Hub>,
) -> Stateful<Div> {
    button(id, label, cx, move |_, _, cx| cx.open_url(url))
}

fn files_permission(cx: &mut Context<Hub>) -> Div {
    #[cfg(windows)]
    {
        section("本机文件访问", "在资源管理器中右键目录，打开「属性 → 安全」，核对当前用户的读取或写入权限。写入仍被拦截时，在 Windows 安全中心查看保护历史记录。可改用自己的可写目录。")
            .child(row().child(link("file-protection","Windows 安全中心","ms-settings:windowsdefender",cx)))
    }
    #[cfg(target_os = "macos")]
    {
        section("本机文件访问", "请用系统选择器选取需要的目录。若被拒绝，在「隐私与安全性 → 文件与文件夹」中只允许 LANHub 访问所需位置，再重试。")
            .child(row().child(link("file-access","文件与文件夹","x-apple.systempreferences:com.apple.preference.security?Privacy_FilesAndFolders",cx)))
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = cx;
        section(
            "本机文件访问",
            "请选择当前用户能读取的文件和有写入权限的目录。",
        )
    }
}

fn command_label(name: &str, present: Option<bool>) -> String {
    let result = match present {
        Some(true) => "已找到程序",
        Some(false) => "常用位置未找到",
        None => "正在检测…",
    };
    format!("{name}  ·  {result}")
}

fn ssh_client(checks: &Checks, cx: &mut Context<Hub>) -> Div {
    let client = section(
        command_label("OpenSSH 客户端", checks.ssh),
        "访问对方需要本机 SSH 客户端和对方的 SSH 服务。在「SSH 管理」中先核对指纹，再对目标主机点「测试免密」。",
    );
    #[cfg(windows)]
    {
        client.when(checks.ssh == Some(false),|v| v
            .child(text("若尚未安装，请在 Windows「可选功能」中添加 OpenSSH 客户端。按系统提示请管理员批准后重新检测。",13.,QUIET))
            .child(row().child(link("windows-features","打开可选功能","ms-settings:optionalfeatures",cx))))
    }
    #[cfg(not(windows))]
    {
        let _ = cx;
        client.when(checks.ssh == Some(false), |v| {
            v.child(text(
                "请检查系统 ssh 命令，或请管理员安装 OpenSSH 客户端。",
                13.,
                QUIET,
            ))
        })
    }
}

fn mount_instructions(cx: &mut Context<Hub>) -> Div {
    #[cfg(windows)]
    {
        section("SSHFS 组件", "先安装 WinFsp，再安装 SSHFS-Win。请核对安装包来源并由管理员批准安装。重新检测后，选择空闲盘符，使用当前用户会话挂载。")
            .child(row().gap(px(8.))
                .child(link("winfsp","WinFsp 发布页","https://github.com/winfsp/winfsp/releases",cx))
                .child(link("sshfs-win","SSHFS-Win 发布页","https://github.com/winfsp/sshfs-win/releases",cx)))
    }
    #[cfg(target_os = "macos")]
    {
        section("SSHFS 组件", "先安装 macFUSE，再安装 SSHFS。系统要求管理员批准时请核对发布者。LANHub 在 /opt/homebrew/bin 和 /usr/local/bin 查找 sshfs，检测到命令仍需实际挂载验证。请选择主目录内自己拥有的空目录。")
            .child(row().child(link("macfuse","macFUSE 与 SSHFS 下载页","https://macfuse.github.io/",cx)))
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = cx;
        section(
            "SSHFS 组件",
            "通过系统软件包管理器安装 SSHFS、FUSE 3 和 OpenSSH 客户端。请确认当前用户有权访问 /dev/fuse。",
        )
    }
}

fn navigate(label: &'static str, page: usize, cx: &mut Context<Hub>) -> Stateful<Div> {
    button(("setup-page", page), label, cx, move |h, _, cx| {
        h.close(cx);
        h.navigate(page, cx);
    })
}

impl Hub {
    pub(super) fn open_setup(&mut self, cx: &mut Context<Self>) {
        let page = self.page;
        self.begin(title(page), cx);
        self.setup = Checks::default();
        if matches!(page, 1 | 2 | 5) {
            let epoch = self.epoch;
            let result = cx.background_spawn(async move { detect(page) });
            cx.spawn(async move |this, cx| {
                let checks = result.await;
                let _ = this.update(cx, |h, cx| {
                    if h.epoch == epoch && h.page == page && h.modal == title(page) {
                        h.setup = checks;
                        cx.notify();
                    }
                });
            })
            .detach();
        }
    }

    pub(super) fn setup_dialog(&self, cx: &mut Context<Self>) -> Div {
        let mut content = column().w_full().gap(px(12.));
        let mut footer = row().gap(px(8.)).flex_wrap();
        if matches!(self.page, 1 | 2 | 5) {
            content = content.child(ssh_client(&self.setup, cx));
        }
        match self.page {
            1 => {
                let count = self.data["devices"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|d| d["send"] == true)
                    .count();
                content=content
                    .child(section(format!("允许发送的设备  ·  {count} 台"),"在「我的设备」点击设备名称，选择「编辑设备」并开启「允许发送文件」，核对接收目录并点「测试连接和写入」。请确认目标账号可写入该目录。"))
                    .child(files_permission(cx));
                footer =
                    footer
                        .child(navigate("我的设备", 0, cx))
                        .child(navigate("SSH 管理", 2, cx));
            }
            2 => {
                content = content.child(self.server_card(cx));
                #[cfg(target_os = "macos")]
                {
                    content=content.child(section("允许访问这台 Mac", "仅在需要接收 SSH 或 SFTP 连接时，打开「系统设置 → 通用 → 共享 → 远程登录」。按系统提示确认，只允许所需账号登录。")
                        .child(row().child(link("mac-sharing","打开共享设置","x-apple.systempreferences:com.apple.Sharing-Settings.extension",cx))));
                }
                content = content.child(text(
                    "首次连接务必与对方核对 SHA256 指纹。指纹变化时停止连接，向对方核实后再操作。",
                    13.,
                    QUIET,
                ));
            }
            3 => {
                content=content.child(self.disk_status())
                    .child(mount_instructions(cx))
                    .child(section("连接方式", "SSHFS 需要已配置免密登录的 SSH 别名。只需传文件时可直接使用 SFTP。SMB 使用系统认证，请确认账号具有共享目录访问权。"));
                footer =
                    footer
                        .child(navigate("SSH 管理", 2, cx))
                        .child(navigate("远程文件", 5, cx));
            }
            4 => {
                content=content.child(section("读取与清理", "分析需要读取目录。受保护或不可读的项目会影响统计结果。可改选自己的目录重新扫描。清理需要写入权限，确认删除前请核对选中内容。"))
                    .child(files_permission(cx));
                #[cfg(windows)]
                {
                    content = content.child(section("NTFS 高速扫描", "普通扫描无需提权。选择「高速扫描（管理员）」后，请在本机核对盘符并确认 Windows 的管理员授权提示。授权仅用于本次读取文件记录。"));
                }
            }
            5 => {
                let curl=section(command_label("FTP / FTPS 使用的 curl",self.setup.curl),
                    "请确认目标账号有列出目录、读取或写入文件的相应权限。FTP 会明文传输密码，建议使用 SFTP 或显式 FTPS。")
                    .when(self.setup.curl == Some(false), |v| v.child(text("请联系管理员安装或修复系统 curl 后重新检测。",13.,QUIET)));
                content = content.child(curl).child(files_permission(cx));
                footer = footer.child(navigate("SSH 管理", 2, cx));
            }
            _ => {}
        }
        footer = footer
            .child(spacer())
            .child(button("setup-back", "返回", cx, |h, _, cx| h.close(cx)));
        if self.page != 4 {
            footer = footer.child(primary("setup-check", "重新检测", cx, |h, _, cx| {
                match h.page {
                    1 => h.refresh(cx),
                    2 => h.enter_ssh(cx),
                    3 => h.enter_disks(cx),
                    _ => {}
                }
                h.open_setup(cx);
            }));
        }
        content.child(footer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_check_distinguishes_pending_missing_and_found() {
        assert!(command_label("ssh", None).contains("正在检测"));
        assert!(command_label("ssh", Some(false)).contains("未找到"));
        assert!(command_label("ssh", Some(true)).contains("已找到程序"));
        assert!(!command_label("ssh", Some(true)).contains("登录"));
    }
}
