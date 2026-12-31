//! Dispatch the same platform navigation commands to the frontmost view.
use super::*;
use gpui::{
    Modifiers,
    NavigationDirection::{self, Back, Forward},
};
use std::collections::VecDeque;

// Use the navigation commands delivered by the platform. A mouse configured
// to send another shortcut must keep that command.
pub(crate) fn key_direction(key: &str, modifiers: Modifiers) -> Option<NavigationDirection> {
    let alt_only = Modifiers {
        alt: true,
        ..Default::default()
    };
    match key {
        "back" if !modifiers.modified() => Some(Back),
        "forward" if !modifiers.modified() => Some(Forward),
        "left" if modifiers == alt_only => Some(Back),
        "right" if modifiers == alt_only => Some(Forward),
        _ => None,
    }
}

/// Bounded local history. Only store view positions, never callbacks, passwords
/// or operations that might run a second time on Forward.
#[derive(Clone, Debug)]
pub(crate) struct Trail<T> {
    past: VecDeque<T>,
    future: VecDeque<T>,
}

impl<T> Default for Trail<T> {
    fn default() -> Self {
        Self {
            past: VecDeque::new(),
            future: VecDeque::new(),
        }
    }
}

impl<T> Trail<T> {
    fn push(stack: &mut VecDeque<T>, item: T) {
        if stack.len() == 64 {
            stack.pop_front();
        }
        stack.push_back(item);
    }
    pub(crate) fn visit(&mut self, previous: T) {
        self.future.clear();
        Self::push(&mut self.past, previous);
    }
    pub(crate) fn target(&self, direction: NavigationDirection) -> Option<&T> {
        match direction {
            Back => self.past.back(),
            Forward => self.future.back(),
        }
    }
    pub(crate) fn step(&mut self, current: T, direction: NavigationDirection) -> Option<T> {
        let (from, to) = match direction {
            Back => (&mut self.past, &mut self.future),
            Forward => (&mut self.future, &mut self.past),
        };
        let target = from.pop_back()?;
        Self::push(to, current);
        Some(target)
    }
    pub(crate) fn clear(&mut self) {
        self.past.clear();
        self.future.clear();
    }
    pub(crate) fn clear_forward(&mut self) {
        self.future.clear();
    }
    pub(crate) fn retain(&mut self, keep: impl Fn(&T) -> bool) {
        self.past.retain(&keep);
        self.future.retain(keep);
    }
}

impl Hub {
    pub(super) fn mouse_navigation(
        &mut self,
        event: &gpui::MouseDownEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let gpui::MouseButton::Navigate(direction) = event.button {
            self.browse(direction, cx);
        }
    }

    pub(super) fn confirm_leave(&mut self, cx: &mut Context<Self>) {
        let epoch = self.epoch;
        let message = if self.modal == "pairing" {
            "退出将结束当前配对，设备不会自动建立信任。"
        } else {
            "返回后将丢弃当前窗口中未保存的内容。"
        };
        self.confirm("确认退出当前操作？", message, cx, move |h, cx| {
            if h.epoch == epoch {
                h.close(cx)
            }
        });
    }

    pub(super) fn branch_navigation(&mut self) {
        self.page_history.clear_forward();
    }

    pub(super) fn visit_page(&mut self, page: usize) {
        self.analyzer.dismiss_menu();
        if page != self.page {
            self.page_history.visit(self.page);
            self.page = page;
        }
    }

    fn navigate_dialog(&mut self, direction: NavigationDirection, cx: &mut Context<Self>) {
        match self.modal.split('-').next().unwrap_or("") {
            "editor" => self.editor_navigation(direction, cx),
            "pairing" => self.pairing_navigation(direction, cx),
            "site" => self.site_dialog_navigation(direction, cx),
            "disk" => self.disk_dialog_navigation(direction, cx),
            "ssh" => self.ssh_dialog_navigation(direction, cx),
            _ if direction == Back => self.close(cx),
            _ => (),
        }
    }

    pub(super) fn browse(&mut self, direction: NavigationDirection, cx: &mut Context<Self>) {
        // The overlay occludes the window hitbox. Both listen to the same
        // command, which must only ever close or move one layer per press.
        cx.stop_propagation();
        if self.picking {
            return;
        }
        if self.analyzer.dismiss_menu() {
            cx.notify();
            return;
        }
        if self.confirm_box.is_some() {
            if direction == Back {
                self.confirm_box = None;
            }
        } else if !self.modal.is_empty() {
            self.navigate_dialog(direction, cx);
        } else {
            self.note.clear();
            let handled = match self.page {
                1 => self.task_navigation(direction, cx),
                3 => self.disk_navigation(direction, cx),
                4 => self.analyzer_navigation(direction, cx),
                5 => self.remote_navigation(direction, cx),
                _ => false,
            };
            if !handled && let Some(target) = self.page_history.step(self.page, direction) {
                self.page = target;
                // Restore the existing view. Replaying sidebar actions here
                // could reset filters, start a scan or reopen a system folder.
                if target == 1 {
                    self.restore_tasks(cx);
                }
                if matches!(target, 0 | 1) {
                    self.refresh(cx);
                }
            }
        }
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn trail_is_bounded_and_branches_on_new_visits() {
        let mut trail = Trail::default();
        for page in 0..128 {
            trail.visit(page);
        }
        for current in (65..=128).rev() {
            assert_eq!(trail.step(current, Back), Some(current - 1));
        }
        assert_eq!(trail.step(64, Back), None);
        assert_eq!(trail.step(64, Forward), Some(65));
        trail.visit(65);
        assert_eq!(trail.step(200, Forward), None);
        assert_eq!(trail.step(200, Back), Some(65));
    }

    #[test]
    fn only_navigation_commands_and_exact_shortcuts_are_consumed() {
        let alt = Modifiers {
            alt: true,
            ..Default::default()
        };
        assert_eq!(key_direction("back", Modifiers::default()), Some(Back));
        assert_eq!(
            key_direction("forward", Modifiers::default()),
            Some(Forward)
        );
        assert_eq!(key_direction("left", alt), Some(Back));
        assert_eq!(key_direction("right", alt), Some(Forward));
        for key in ["backspace", "left", "right", "c", "v", "mouse4"] {
            assert_eq!(key_direction(key, Modifiers::default()), None);
        }
        assert_eq!(
            key_direction(
                "left",
                Modifiers {
                    control: true,
                    ..alt
                }
            ),
            None
        );
        assert_eq!(
            key_direction("right", Modifiers { shift: true, ..alt }),
            None
        );
    }
}
