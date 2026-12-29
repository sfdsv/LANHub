use super::error::{EmulationError, WindowsEmulationCreationError};
use input_event::{
    scancode, Event, KeyboardEvent, PointerEvent, BTN_BACK, BTN_FORWARD, BTN_LEFT, BTN_MIDDLE,
    BTN_RIGHT,
};

use async_trait::async_trait;
use std::ops::BitOrAssign;
use std::time::Duration;
use tokio::task::JoinHandle;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT_0, KEYEVENTF_EXTENDEDKEY, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE,
    MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEEVENTF_WHEEL, MOUSEINPUT,
};
use windows::Win32::UI::WindowsAndMessaging::{XBUTTON1, XBUTTON2};

use super::{Emulation, EmulationHandle};

const DEFAULT_REPEAT_DELAY: Duration = Duration::from_millis(500);
const DEFAULT_REPEAT_INTERVAL: Duration = Duration::from_millis(32);

pub(crate) struct WindowsEmulation {
    repeat_task: Option<(u32, JoinHandle<()>)>,
    /// sub-pixel remainder of relative motion not yet injected
    motion_remainder: (f64, f64),
}

impl WindowsEmulation {
    pub(crate) fn new() -> Result<Self, WindowsEmulationCreationError> {
        Ok(Self {
            repeat_task: None,
            motion_remainder: (0.0, 0.0),
        })
    }
}

#[async_trait]
impl Emulation for WindowsEmulation {
    fn check_failure(&mut self) -> Result<(), EmulationError> {
        // A repeat task only exits early on injection failure. Notify the
        // caller on the next input, before it records a new transition.
        if self
            .repeat_task
            .as_ref()
            .is_some_and(|(_, task)| task.is_finished())
        {
            self.kill_repeat_task();
            return Err(std::io::Error::other("SendInput failed during key repeat").into());
        }
        Ok(())
    }

    async fn consume(&mut self, event: Event, _: EmulationHandle) -> Result<(), EmulationError> {
        match event {
            Event::Pointer(pointer_event) => match pointer_event {
                PointerEvent::Motion { time: _, dx, dy } => {
                    // SendInput takes whole pixels; casting used to truncate
                    // every event, losing fractional motion from senders that
                    // report it (macOS, libinput). Carry the remainder instead.
                    let (rx, ry) = &mut self.motion_remainder;
                    *rx += dx;
                    *ry += dy;
                    let (ix, iy) = (rx.trunc(), ry.trunc());
                    *rx -= ix;
                    *ry -= iy;
                    if ix != 0.0 || iy != 0.0 {
                        rel_mouse(ix as i32, iy as i32)?;
                    }
                }
                PointerEvent::Button {
                    time: _,
                    button,
                    state,
                } => mouse_button(button, state)?,
                PointerEvent::Axis {
                    time: _,
                    axis,
                    value,
                } => scroll(axis, value as i32)?,
                PointerEvent::AxisDiscrete120 { axis, value } => scroll(axis, value)?,
            },
            Event::Keyboard(keyboard_event) => match keyboard_event {
                KeyboardEvent::Key {
                    time: _,
                    key,
                    state,
                } => {
                    if state == 1 || self.repeat_task.as_ref().is_some_and(|(k, _)| *k == key) {
                        self.kill_repeat_task();
                    }
                    if let Some(scan) = linux_keycode_to_windows_scancode(key) {
                        key_event(scan, state)?;
                        if state == 1 {
                            self.spawn_repeat_task(key, scan);
                        }
                    }
                }
                KeyboardEvent::Modifiers { .. } => {}
            },
        }
        Ok(())
    }

    async fn create(&mut self, _handle: EmulationHandle) {}

    async fn destroy(&mut self, _handle: EmulationHandle) {
        self.kill_repeat_task();
        self.motion_remainder = (0.0, 0.0);
    }

    async fn terminate(&mut self) {
        self.kill_repeat_task();
    }
}

impl WindowsEmulation {
    fn spawn_repeat_task(&mut self, key: u32, scan: u16) {
        let task = tokio::task::spawn_local(async move {
            tokio::time::sleep(DEFAULT_REPEAT_DELAY).await;
            loop {
                if key_event(scan, 1).is_err() {
                    return;
                }
                tokio::time::sleep(DEFAULT_REPEAT_INTERVAL).await;
            }
        });
        self.repeat_task = Some((key, task));
    }

    fn kill_repeat_task(&mut self) {
        if let Some((_, task)) = self.repeat_task.take() {
            task.abort();
        }
    }
}

impl Drop for WindowsEmulation {
    fn drop(&mut self) {
        self.kill_repeat_task();
    }
}

fn send_input_safe(input: INPUT) -> Result<(), EmulationError> {
    // SendInput may be blocked by desktop isolation or UIPI indefinitely.
    // Do not spin on the session's event loop or replay input after focus changes.
    check_submission(unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) })
}

fn check_submission(sent: u32) -> Result<(), EmulationError> {
    if sent == 1 {
        Ok(())
    } else {
        // GetLastError is not reliable when UIPI blocks the call.
        Err(std::io::Error::other("SendInput failed to insert event").into())
    }
}

fn send_mouse_input(mi: MOUSEINPUT) -> Result<(), EmulationError> {
    send_input_safe(INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 { mi },
    })
}

fn send_keyboard_input(ki: KEYBDINPUT) -> Result<(), EmulationError> {
    send_input_safe(INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki },
    })
}

fn rel_mouse(dx: i32, dy: i32) -> Result<(), EmulationError> {
    let mi = MOUSEINPUT {
        dx,
        dy,
        mouseData: 0,
        dwFlags: MOUSEEVENTF_MOVE,
        time: 0,
        dwExtraInfo: 0,
    };
    send_mouse_input(mi)
}

fn mouse_button(button: u32, state: u32) -> Result<(), EmulationError> {
    let dw_flags = match state {
        0 => match button {
            BTN_LEFT => MOUSEEVENTF_LEFTUP,
            BTN_RIGHT => MOUSEEVENTF_RIGHTUP,
            BTN_MIDDLE => MOUSEEVENTF_MIDDLEUP,
            BTN_BACK => MOUSEEVENTF_XUP,
            BTN_FORWARD => MOUSEEVENTF_XUP,
            _ => return Ok(()),
        },
        1 => match button {
            BTN_LEFT => MOUSEEVENTF_LEFTDOWN,
            BTN_RIGHT => MOUSEEVENTF_RIGHTDOWN,
            BTN_MIDDLE => MOUSEEVENTF_MIDDLEDOWN,
            BTN_BACK => MOUSEEVENTF_XDOWN,
            BTN_FORWARD => MOUSEEVENTF_XDOWN,
            _ => return Ok(()),
        },
        _ => return Ok(()),
    };
    let mouse_data = match button {
        BTN_BACK => XBUTTON1 as u32,
        BTN_FORWARD => XBUTTON2 as u32,
        _ => 0,
    };
    let mi = MOUSEINPUT {
        dx: 0,
        dy: 0, // no movement
        mouseData: mouse_data,
        dwFlags: dw_flags,
        time: 0,
        dwExtraInfo: 0,
    };
    send_mouse_input(mi)
}

fn scroll(axis: u8, value: i32) -> Result<(), EmulationError> {
    // WHEEL is positive up but HWHEEL positive right, like lan-mouse's horizontal axis
    let (event_type, value) = match axis {
        0 => (MOUSEEVENTF_WHEEL, value.saturating_neg()),
        1 => (MOUSEEVENTF_HWHEEL, value),
        _ => return Ok(()),
    };
    let mi = MOUSEINPUT {
        dx: 0,
        dy: 0,
        mouseData: value as u32,
        dwFlags: event_type,
        time: 0,
        dwExtraInfo: 0,
    };
    send_mouse_input(mi)
}

fn key_event(scancode: u16, state: u8) -> Result<(), EmulationError> {
    let extended = scancode > 0xff;
    let scancode = scancode & 0xff;
    let mut flags = KEYEVENTF_SCANCODE;
    if extended {
        flags.bitor_assign(KEYEVENTF_EXTENDEDKEY);
    }
    if state == 0 {
        flags.bitor_assign(KEYEVENTF_KEYUP);
    }
    let ki = KEYBDINPUT {
        wVk: Default::default(),
        wScan: scancode,
        dwFlags: flags,
        time: 0,
        dwExtraInfo: 0,
    };
    send_keyboard_input(ki)
}

fn linux_keycode_to_windows_scancode(linux_keycode: u32) -> Option<u16> {
    let linux_scancode = match scancode::Linux::try_from(linux_keycode) {
        Ok(s) => s,
        Err(_) => {
            log::warn!("unknown keycode: {linux_keycode}");
            return None;
        }
    };
    log::trace!("linux code: {linux_scancode:?}");
    let windows_scancode = match scancode::Windows::try_from(linux_scancode) {
        Ok(s) => s,
        Err(_) => {
            log::warn!("failed to translate linux code into windows scancode: {linux_scancode:?}");
            return None;
        }
    };
    log::trace!("windows code: {windows_scancode:?}");
    Some(windows_scancode as u16)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_blocked_input_without_injecting_events() {
        assert!(check_submission(1).is_ok());
        assert!(matches!(check_submission(0), Err(EmulationError::Io(_))));
    }
}
