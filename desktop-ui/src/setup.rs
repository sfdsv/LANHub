//! User-initiated setup checks. Never launch a program to discover it, log in,
//! scan directories, install software, or grant access by opening this panel.
use super::*;
#[derive(Default)]
pub(super) struct Checks {
    ssh: Option<bool>,
    curl: Option<bool>,
    generation: u64,
    #[cfg(target_os = "linux")]
    apt: bool,
}

impl Checks {
    fn detect(generation: u64) -> Self {
        let executable = sftp::executable();
        // Do not scan user PATH entries, which may be network mounts.
        let ssh = if executable.is_absolute() {
            executable.is_file()
        } else {
            !cfg!(windows) && std::path::Path::new("/usr/bin/ssh").is_file()
        };
        let curl = ftp::curl_path().is_ok();
        Self {
            ssh: Some(ssh),
            curl: Some(curl),
            generation,
            #[cfg(target_os = "linux")]
            apt: !curl && std::path::Path::new("/usr/bin/apt-get").is_file(),
        }
    }

    fn missing(&self, protocol: Option<&str>) -> bool {
        match protocol {
            Some("sftp") => self.ssh == Some(false),
            Some("ftp" | "ftps") => self.curl == Some(false),
            _ => self.ssh == Some(false) || self.curl == Some(false),
        }
    }

    pub(super) fn indicators(&self, protocol: Option<&str>) -> Div {
        let mut line = row().gap(px(12.)).flex_shrink_0();
        for (name, ready, relevant) in [
            (
                "SSH",
                self.ssh,
                protocol.is_none() || protocol == Some("sftp"),
            ),
            ("curl", self.curl, protocol != Some("sftp")),
        ] {
            if !relevant {
                continue;
            }
            let (label, color) = match ready {
                Some(true) => ("已安装", TEAL),
                Some(false) => ("未检测到", 0xb84233),
                None => ("检测中", QUIET),
            };
            line = line.child(status_indicator(format!("{name} {label}"), color));
        }
        line
    }
}

fn title(page: usize) -> &'static str {
    match page {
        1 => "setup-文件传输权限",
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
                "请在「SSH 管理」底栏查看安装说明，完成后重新检测。",
                13.,
                QUIET,
            ))
        })
    }
}

fn navigate(label: &'static str, page: usize, cx: &mut Context<Hub>) -> Stateful<Div> {
    button(("setup-page", page), label, cx, move |h, _, cx| {
        h.close(cx);
        h.navigate(page, cx);
    })
}

fn curl_client(checks: &Checks, cx: &mut Context<Hub>) -> Div {
    let card = section(
        command_label("FTP / FTPS 使用的 curl", checks.curl),
        "FTP 明文传输账号、密码和文件，建议使用 SFTP 或 FTPS。",
    );
    if checks.curl != Some(false) {
        return card;
    }
    #[cfg(target_os = "linux")]
    {
        if checks.apt {
            const INSTALL: &str = "sudo apt install curl";
            return card
                .child(text(INSTALL, 14., INK))
                .child(
                    row().child(button("copy-curl", "复制安装命令", cx, |h, _, cx| {
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(INSTALL.into()));
                        h.note = "已复制安装命令".into();
                    })),
                );
        }
        card.child(text(
            "请用系统软件包管理器安装 curl，然后重新检测。",
            13.,
            QUIET,
        ))
    }
    #[cfg(windows)]
    {
        card.child(text("请检查系统目录 System32 中的 curl.exe。若缺失，请更新 Windows 或由管理员修复系统组件。",13.,QUIET))
            .child(row().child(link("win-update","Windows 更新","ms-settings:windowsupdate",cx)))
    }
    #[cfg(target_os = "macos")]
    {
        let _ = cx;
        card.child(text(
            "请在终端检查 /usr/bin/curl --version，若缺失请联系管理员修复系统组件。",
            13.,
            QUIET,
        ))
    }
}

impl Hub {
    pub(super) fn check_file_tools(&mut self, cx: &mut Context<Self>) {
        let generation = self.setup.generation.wrapping_add(1);
        self.setup = Checks {
            generation,
            ..Default::default()
        };
        let result = cx.background_spawn(async move { Checks::detect(generation) });
        cx.spawn(async move |this, cx| {
            let checks = result.await;
            let _ = this.update(cx, |h, cx| {
                if h.setup.generation == generation {
                    h.setup = checks;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn file_help(
        &self,
        protocol: Option<&str>,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let label = if self.setup.missing(protocol) {
            "安装说明 ›"
        } else {
            "详情 ›"
        };
        action("file-help", cx, |h, _, cx| h.open_setup(cx))
            .h(px(30.))
            .px(px(6.))
            .flex_shrink_0()
            .child(text(label, 13., TEAL))
    }

    pub(super) fn open_setup(&mut self, cx: &mut Context<Self>) {
        self.begin(title(self.page), cx);
        if matches!(self.page, 1 | 5) {
            self.check_file_tools(cx);
        }
    }

    pub(super) fn setup_dialog(&self, cx: &mut Context<Self>) -> Div {
        let mut content = column().w_full().gap(px(12.));
        let mut footer = row().gap(px(8.)).flex_wrap();

        match self.page {
            1 => {
                let count = self.data["devices"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|d| d["send"] == true)
                    .count();
                content=content.child(ssh_client(&self.setup,cx))
                    .child(section(format!("允许发送的设备  ·  {count} 台"),"在「我的设备」点击设备名称，选择「编辑设备」并开启「允许发送文件」，核对接收目录并点「测试连接和写入」。请确认目标账号可写入该目录。"))
                    .child(files_permission(cx));
                footer =
                    footer
                        .child(navigate("我的设备", 0, cx))
                        .child(navigate("SSH 管理", 2, cx));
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
                if let Some((message, color)) = self.remote_feedback() {
                    content = content.child(text(message.to_owned(), 14., color));
                }
                let protocol = self.remote_protocol();
                if !matches!(protocol, Some("ftp" | "ftps")) {
                    content = content.child(ssh_client(&self.setup, cx));
                    footer = footer.child(navigate("SSH 管理", 2, cx));
                }
                if protocol != Some("sftp") {
                    content = content.child(curl_client(&self.setup, cx));
                }
                content = content.child(files_permission(cx));
            }
            _ => {}
        }
        footer = footer
            .child(spacer())
            .child(button("setup-back", "返回", cx, |h, _, cx| h.close(cx)));
        if self.page != 4 {
            footer = footer.child(primary("setup-check", "重新检测", cx, |h, _, cx| {
                if h.page == 1 {
                    h.refresh(cx);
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
    fn only_missing_tools_for_the_active_protocol_offer_installation() {
        let mut checks = Checks::default();
        assert!(!checks.missing(None));
        checks.ssh = Some(true);
        checks.curl = Some(false);
        assert!(checks.missing(None));
        assert!(checks.missing(Some("ftp")) && checks.missing(Some("ftps")));
        assert!(!checks.missing(Some("sftp")));
        checks.curl = Some(true);
        checks.ssh = Some(false);
        assert!(checks.missing(Some("sftp")));
        assert!(!checks.missing(Some("ftp")));
    }

    #[test]
    fn local_check_distinguishes_pending_missing_and_found() {
        assert!(command_label("ssh", None).contains("正在检测"));
        assert!(command_label("ssh", Some(false)).contains("未找到"));
        assert!(command_label("ssh", Some(true)).contains("已找到程序"));
        assert!(!command_label("ssh", Some(true)).contains("登录"));
    }
}
