//! Local SSH readiness. Opening the page only probes dependencies, never
//! starts a service, authenticates to a host or requests elevation.
use super::*;

const WARN: u32 = 0xb84233;

#[derive(Default)]
pub(super) struct Local {
    pub(super) client: Option<bool>,
    #[cfg(target_os = "linux")]
    apt: bool,
    #[cfg(target_os = "linux")]
    polkit: bool,
}

impl Local {
    fn detect(unix_client: Option<bool>) -> Self {
        // On Windows the worker reports sshd, not the outbound SSH client.
        let client = if cfg!(windows) {
            Some(sftp::executable().is_absolute())
        } else {
            unix_client
        };
        #[cfg(target_os = "linux")]
        let apt = client == Some(false) && std::path::Path::new("/usr/bin/apt-get").is_file();
        Self {
            client,
            #[cfg(target_os = "linux")]
            apt,
            #[cfg(target_os = "linux")]
            polkit: apt && std::path::Path::new("/usr/bin/pkexec").is_file(),
        }
    }

    fn label(&self) -> (&'static str, u32) {
        match self.client {
            Some(true) => ("OpenSSH 客户端已安装", TEAL),
            Some(false) => ("未检测到 OpenSSH 客户端", WARN),
            None => ("客户端状态未知", QUIET),
        }
    }
}

impl Hub {
    pub(super) fn detect_ssh_client(&mut self, cx: &mut Context<Self>) {
        let installed = self.ssh.server["installed"].as_bool();
        let probe = cx.background_spawn(async move { Local::detect(installed) });
        cx.spawn(async move |this, cx| {
            let local = probe.await;
            let _ = this.update(cx, |hub, cx| {
                hub.ssh.local = local;
                hub.reload_hosts("", cx);
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn ssh_status_bar(&self, cx: &mut Context<Self>) -> Div {
        let state = &self.ssh;
        let server = &state.server;
        let mut bar = status_bar();
        let (client, color) = state.local.label();
        if !server.is_null() || !state.server_error.is_empty() {
            bar = bar.child(status_indicator(client, color));
        }
        let windows = server["windows"] == true;
        if windows {
            let (service, color) = if server["running"] == true {
                (
                    format!(
                        "服务运行中 · 端口 {}",
                        server["port"].as_u64().unwrap_or(22)
                    ),
                    TEAL,
                )
            } else if server["installed"] == true {
                ("服务已停止".into(), QUIET)
            } else {
                ("未安装服务端".into(), QUIET)
            };
            bar = bar.child(status_indicator(service, color));
        }
        let (message, color) = if state.page_busy() {
            (&state.busy, TEAL)
        } else if state.failed {
            (&state.message, WARN)
        } else if !state.server_error.is_empty() {
            (&state.server_error, WARN)
        } else {
            (&state.message, TEAL)
        };
        let label = if state.local.client == Some(false) {
            "安装客户端 ›"
        } else if windows && server["running"] != true {
            if server["installed"] == true {
                "启用服务 ›"
            } else {
                "安装服务端 ›"
            }
        } else {
            "详情 ›"
        };
        bar.child(
            text(message.clone(), 13., color)
                .flex_1()
                .min_w_0()
                .truncate(),
        )
        .when(!state.page_busy(), |r| {
            r.child(
                action("ssh-details", cx, |h, _, cx| h.begin(DETAILS, cx))
                    .h(px(30.))
                    .px(px(6.))
                    .flex_shrink_0()
                    .child(text(label, 13., TEAL)),
            )
        })
    }

    pub(crate) fn ssh_status_content(&self, cx: &mut Context<Self>) -> Div {
        let state = &self.ssh;
        let (client, color) = state.local.label();
        let mut details = column().gap(px(12.));
        if state.failed {
            details = details.child(text(state.message.clone(), 14., WARN));
        }
        let mut card = surface()
            .gap(px(10.))
            .child(status_indicator(client, color));
        if state.local.client == Some(false) {
            card = self.ssh_install_guide(card, cx);
        } else if state.local.client == Some(true) {
            card = card.child(text("连接其他电脑时，只需对方开启 SSH 服务。", 13., QUIET));
        }
        details = details.child(card);
        if state.server["windows"] == true || !state.server_error.is_empty() {
            details = details.child(self.server_card(cx));
        }
        #[cfg(target_os = "macos")]
        let details = details.child(
            surface()
                .gap(px(8.))
                .child(text(
                    "需要接收 SSH 或 SFTP 连接时，在「共享 → 远程登录」中只允许所需账号登录。",
                    14.,
                    INK,
                ))
                .child(row().child(button(
                    "mac-sharing",
                    "打开共享设置",
                    cx,
                    |_, _, cx| {
                        cx.open_url(
                            "x-apple.systempreferences:com.apple.Sharing-Settings.extension",
                        )
                    },
                ))),
        );
        details.child(text(
            "首次连接请核对对方的 SSH 指纹，指纹变化时请先向对方核实。",
            13.,
            QUIET,
        ))
    }

    pub(super) fn ssh_status_details(&self, cx: &mut Context<Self>) -> Div {
        self.ssh_status_content(cx)
            .child(row().justify_end().child(button(
                "ssh-recheck",
                "重新检测",
                cx,
                |h, _, cx| {
                    h.close(cx);
                    h.enter_ssh(cx);
                },
            )))
    }

    fn ssh_install_guide(&self, card: Div, cx: &mut Context<Self>) -> Div {
        #[cfg(windows)]
        {
            card.child(text(
                "在「可选功能」里添加 OpenSSH 客户端，按系统提示授权。安装后重新检测。",
                14.,
                INK,
            ))
            .child(row().child(button(
                "ssh-features",
                "打开可选功能",
                cx,
                |_, _, cx| cx.open_url("ms-settings:optionalfeatures"),
            )))
        }
        #[cfg(target_os = "macos")]
        {
            let _ = cx;
            card.child(text("macOS 自带 SSH 客户端。请在终端检查 /usr/bin/ssh -V，若缺失请联系管理员修复系统组件。",14., INK))
        }
        #[cfg(target_os = "linux")]
        {
            if !self.ssh.local.apt {
                return card.child(text(
                    "请用系统软件包管理器安装 OpenSSH 客户端，安装后重新检测。",
                    14.,
                    INK,
                ));
            }
            const COMMAND: &str = "sudo apt install openssh-client";
            let buttons = row()
                .gap(px(8.))
                .child(button(
                    "ssh-copy-install",
                    "复制命令",
                    cx,
                    |h, _, cx| {
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(COMMAND.into()));
                        h.note = "已复制安装命令".into();
                    },
                ))
                .when(self.ssh.local.polkit && self.ssh.busy.is_empty(), |r| {
                    r.child(primary("ssh-apt", "安装客户端", cx, |h, _, cx| {
                        h.confirm_ssh_client(cx)
                    }))
                });
            card.child(text("在终端执行以下命令，安装后重新检测。", 14., INK))
                .child(strong(COMMAND, 14.))
                .child(buttons)
        }
    }

    #[cfg(target_os = "linux")]
    fn confirm_ssh_client(&mut self, cx: &mut Context<Self>) {
        self.confirm(
            "安装 OpenSSH 客户端？",
            "将通过系统软件源安装 openssh-client 和所需依赖，需管理员授权。不会启用 SSH 服务。",
            cx,
            |h, cx| {
                if h.page != 2
                    || (h.modal != DETAILS && !h.modal.starts_with("setup-"))
                    || !h.ssh.busy.is_empty()
                    || h.ssh.local.client != Some(false)
                    || !h.ssh.local.polkit
                {
                    return;
                }
                h.close(cx);
                h.ssh.start("正在安装客户端，请确认系统授权…");
                let result = cx.background_spawn(async { install_client() });
                cx.spawn(async move |this, cx| {
                    let outcome = result.await;
                    let _ = this.update(cx, |h, cx| {
                        match outcome {
                            Ok(()) => {
                                h.ssh.busy.clear();
                                h.enter_ssh(cx);
                            }
                            Err(reason) => h.ssh.finish(Err(reason)),
                        }
                        cx.notify();
                    });
                })
                .detach();
            },
        );
    }
}

#[cfg(target_os = "linux")]
fn install_command() -> std::process::Command {
    use std::process::{Command, Stdio};
    let mut command = Command::new("/usr/bin/pkexec");
    command
        .args([
            "--disable-internal-agent",
            "/usr/bin/apt-get",
            "install",
            "--yes",
            "--no-remove",
            "openssh-client",
        ])
        .current_dir("/")
        .env_remove("LANHUB_TOKEN")
        .env_remove("LANHUB_PORT")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

#[cfg(target_os = "linux")]
fn install_client() -> Result<(), String> {
    let status = install_command()
        .status()
        .map_err(|e| format!("无法启动安装 · {e}"))?;
    match status.code() {
        Some(0) => Ok(()),
        Some(126) => Err("已取消安装".into()),
        Some(127) => Err("未获得系统授权，可复制命令手动安装".into()),
        _ => Err("安装失败，可复制命令在终端查看原因".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_client_is_not_an_install_prompt() {
        let mut local = Local::default();
        assert_eq!(local.label().1, QUIET);
        local.client = Some(false);
        assert_eq!(local.label().1, WARN);
    }

    #[cfg(windows)]
    #[test]
    fn service_presence_does_not_determine_windows_client_status() {
        assert_eq!(
            Local::detect(Some(false)).client,
            Local::detect(Some(true)).client
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn client_install_is_fixed_and_does_not_request_a_server() {
        let cmd = install_command();
        assert_eq!(cmd.get_program(), "/usr/bin/pkexec");
        assert!(cmd.get_args().eq([
            "--disable-internal-agent",
            "/usr/bin/apt-get",
            "install",
            "--yes",
            "--no-remove",
            "openssh-client"
        ]));
        assert!(!Local::detect(Some(true)).polkit);
        assert!(!Local::detect(None).polkit);
    }
}
