//! Native input and macOS access checks. No socket, certificate or device configuration.
use super::{Action, Endpoint, Focus, Mode, wire};
use anyhow::{Result, bail, ensure};
use futures_util::StreamExt;
use input_capture::{CaptureEvent, InputCapture, Position};
use input_emulation::InputEmulation;
use input_event::{Event, scancode::Linux as Key};
use std::time::Duration;
use tokio::time::{sleep, timeout};
const HANDLE: u64 = 1;
const DENIED: &str = if cfg!(target_os = "macos") {
    "请在授权向导中为 LANHub 开启系统与 App 保护覆盖（旧版辅助功能）和输入监控。"
} else {
    "无法访问 Windows 本地桌面，请在本机解锁后重试。"
};

fn escape(c: &InputCapture) -> bool {
    let down = |key| c.keys_pressed(&[key]);
    down(Key::KeyEsc)
        && (down(Key::KeyLeftCtrl) || down(Key::KeyRightCtrl))
        && (down(Key::KeyLeftAlt) || down(Key::KeyRightAlt))
}

// Keep both halves of the display shortcut local. Starting capture while the
// user is still holding Control+Option/Alt can swallow its local key-up.
#[cfg(target_os = "macos")]
fn display_keys_down() -> bool {
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventSourceKeyState(source: i32, key: u16) -> bool;
    }
    // HIDSystemState, ANSI 1/2 and both sides of Option and Control.
    [0x12, 0x13, 0x3a, 0x3b, 0x3d, 0x3e]
        .into_iter()
        .any(|key| unsafe { CGEventSourceKeyState(1, key) })
}

#[cfg(windows)]
fn display_keys_down() -> bool {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, VK_1, VK_2, VK_CONTROL, VK_MENU,
    };
    [VK_1, VK_2, VK_CONTROL, VK_MENU]
        .into_iter()
        .any(|key| unsafe { GetAsyncKeyState(key.into()) < 0 })
}

pub(super) async fn await_release(
    mut pressed: impl FnMut() -> bool,
    limit: Duration,
) -> Result<()> {
    timeout(limit, async {
        while pressed() {
            sleep(Duration::from_millis(12)).await;
        }
    })
    .await?;
    Ok(())
}

pub(super) struct Desktop {
    capture: InputCapture,
    output: InputEmulation,
    pub(super) registered: bool,
}
impl Desktop {
    pub(super) async fn new() -> Result<Self> {
        #[cfg(windows)]
        let backends = (
            input_capture::Backend::Windows,
            input_emulation::Backend::Windows,
        );
        #[cfg(target_os = "macos")]
        let backends = (
            input_capture::Backend::MacOs,
            input_emulation::Backend::MacOs,
        );
        let capture = InputCapture::new(Some(backends.0), Default::default()).await?;
        let output = InputEmulation::new(Some(backends.1), Default::default()).await?;
        Ok(Self {
            capture,
            output,
            registered: false,
        })
    }
    async fn release(&mut self) -> Result<()> {
        self.output.destroy(HANDLE).await;
        self.capture.release().await?;
        if self.registered {
            self.registered = false;
            self.capture.destroy(HANDLE).await?;
        }
        Ok(())
    }
    pub(super) async fn stop(&mut self) {
        let _ = self.release().await;
        self.output.terminate().await;
        let _ = self.capture.terminate().await;
    }
}
impl Endpoint for Desktop {
    async fn next(&mut self) -> Result<Action> {
        loop {
            if !self.registered {
                return std::future::pending().await;
            }
            let Some(Ok((HANDLE, ev))) = self.capture.next().await else {
                bail!("capture unavailable")
            };
            match ev {
                CaptureEvent::Begin => return Ok(Action::Edge),
                CaptureEvent::Input(_) if escape(&self.capture) => return Ok(Action::Select(0)),
                CaptureEvent::Input(e) if wire::supported(e) => return Ok(Action::Input(e)),
                _ => (),
            }
        }
    }
    async fn apply(&mut self, ev: Event) -> Result<()> {
        self.output.consume(ev, HANDLE).await?;
        Ok(())
    }
    async fn set_mode(&mut self, focus: &Focus) -> Result<()> {
        // Keep a screen-edge capture active from Begin until explicit release.
        if focus.mode == Mode::Sending && !focus.linked {
            ensure!(self.registered);
        } else {
            self.release().await?;
            match focus.mode {
                Mode::Ready if !focus.linked => {
                    self.capture.create(HANDLE, Position::Right).await?;
                    self.registered = true;
                }
                Mode::Sending => {
                    // A stuck chord must end the session instead of switching
                    // later when an unrelated user releases a key.
                    await_release(display_keys_down, Duration::from_millis(1500)).await?;
                    self.capture.select(HANDLE, Position::Right).await?;
                    self.registered = true;
                }
                Mode::Receiving => {
                    self.output.create(HANDLE).await;
                }
                _ => (),
            }
        }
        println!(
            "{}",
            match focus.mode {
                Mode::Ready => "ready",
                Mode::Sending => "sending",
                Mode::Receiving => "receiving",
            }
        );
        Ok(())
    }
}

// Check only. The user controls both privacy switches from the dashboard.
#[cfg(target_os = "macos")]
pub(super) fn permission_check() -> Result<(), &'static str> {
    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXIsProcessTrusted() -> bool;
        fn CGPreflightListenEventAccess() -> bool;
        fn CGPreflightPostEventAccess() -> bool;
    }
    // SAFETY: these parameterless system preflights neither prompt nor read events.
    match unsafe {
        (
            AXIsProcessTrusted() && CGPreflightPostEventAccess(),
            CGPreflightListenEventAccess(),
        )
    } {
        (true, true) => Ok(()),
        (false, true) => {
            Err("请为 LANHub 开启「系统与 App 保护覆盖」（旧版辅助功能），再重新检测。")
        }
        (true, false) => Err("请为 LANHub 开启「输入监控」，然后点重试。"),
        (false, false) => Err(DENIED),
    }
}

#[cfg(target_os = "macos")]
pub(super) fn desktop_error(error: anyhow::Error) -> &'static str {
    // The peer may have been offline since startup. Recheck the current
    // grants before offering the dashboard's privacy shortcuts.
    if let Err(message) = permission_check() {
        return message;
    }
    if error.is::<input_capture::CaptureCreationError>() {
        "无法启动 Mac 的键鼠事件监听，请解锁本机并重试。"
    } else {
        "无法初始化 Mac 的键鼠输入，请解锁本机并重试。"
    }
}

#[cfg(windows)]
pub(super) fn desktop_error(_: anyhow::Error) -> &'static str {
    DENIED
}
