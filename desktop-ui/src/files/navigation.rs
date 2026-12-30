//! Per-connection navigation. Remember locations, never directory contents or
//! credentials. A failed or cancelled listing must not advance the history.
use super::*;
use gpui::{
    Modifiers,
    NavigationDirection::{self, Back, Forward},
    Pixels, Point,
};
use std::collections::VecDeque;

const LIMIT: usize = 64;

#[derive(Default)]
pub(super) struct History {
    past: VecDeque<Visit>,
    future: VecDeque<Visit>,
}

#[derive(Default)]
pub(super) struct Visit {
    folder: String,
    pub query: String,
    pub page: usize,
    pub offset: Point<Pixels>,
}

impl History {
    fn target(&self, direction: NavigationDirection) -> Option<&str> {
        match direction {
            Back => self.past.back(),
            Forward => self.future.back(),
        }
        .map(|item| item.folder.as_str())
    }

    fn commit(&mut self, from: Visit, direction: Option<NavigationDirection>) -> Visit {
        let (stack, restore) = match direction {
            Some(Back) => (&mut self.future, self.past.pop_back()),
            Some(Forward) => (&mut self.past, self.future.pop_back()),
            None => {
                self.future.clear();
                (&mut self.past, None)
            }
        };
        if !from.folder.is_empty() {
            if stack.len() == LIMIT {
                stack.pop_front();
            }
            stack.push_back(from);
        }
        restore.unwrap_or_default()
    }
}

impl Browser {
    pub(super) fn arrived(
        &mut self,
        folder: String,
        direction: Option<NavigationDirection>,
    ) -> Visit {
        let from = Visit {
            folder: std::mem::replace(&mut self.folder, folder),
            query: std::mem::take(&mut self.query),
            page: self.page,
            offset: self.scroll.offset(),
        };
        self.history.commit(from, direction)
    }

    fn locked(&self) -> bool {
        self.picker
            || self
                .busy
                .as_ref()
                .is_some_and(|job| job.transfer || self.publication.is_some())
    }

    pub(super) fn take_request(&mut self, token: &Arc<AtomicBool>) -> Option<Running> {
        self.busy.take_if(|job| Arc::ptr_eq(&job.stop, token))
    }
}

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

impl Hub {
    pub(crate) fn remote_sites(&mut self, cx: &mut Context<Self>) {
        if self.browser.locked() {
            self.note = "请先完成或取消当前远程操作。".into();
        } else {
            self.browser = Browser {
                sites_page: self.browser.sites_page,
                ..Default::default()
            };
            self.load_sites(cx);
        }
        cx.notify();
    }

    pub(crate) fn remote_navigation(
        &mut self,
        direction: NavigationDirection,
        cx: &mut Context<Self>,
    ) {
        if self.page != 5
            || !self.modal.is_empty()
            || self.confirm_box.is_some()
            || self.browser.site.is_none()
        {
            return;
        }
        cx.stop_propagation();
        self.note.clear();
        let b = &mut self.browser;
        if b.locked() {
            self.note = "请先完成或取消当前远程操作。".into();
        } else if b.publication.is_some() {
            if direction == Back {
                b.publication = None;
                let folder = b.folder.clone();
                self.change_dir(folder, cx);
            }
        } else if b.busy.is_some() && !b.folder.is_empty() {
            // Back while opening a directory returns to the still-visible
            // listing. Dropping Running cancels only that outstanding read.
            if direction == Back {
                b.busy = None;
            }
        } else if let Some(path) = b.history.target(direction) {
            let op = Work::List(path.to_owned());
            self.run_remote(op, Some(direction), cx);
        } else if direction == Back {
            self.remote_sites(cx);
        }
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn visit(path: &str) -> Visit {
        Visit {
            folder: path.into(),
            page: 4,
            query: "报告".into(),
            offset: gpui::point(px(0.), px(-75.)),
        }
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

    #[test]
    fn back_tracks_visits_instead_of_parents_and_only_commits_after_success() {
        let mut history = History::default();
        history.commit(visit("/release/subdir"), None);
        assert_eq!(history.target(Back), Some("/release/subdir"));
        // Failed load or cancel doesn't commit.
        assert_eq!(history.target(Back), Some("/release/subdir"));
        let restored = history.commit(visit("/start"), Some(Back));
        assert_eq!(restored.page, 4);
        assert_eq!(restored.query, "报告");
        assert_eq!(restored.offset.y, px(-75.));
        assert_eq!(history.target(Forward), Some("/start"));
        assert!(history.target(Back).is_none());
        history.commit(visit("/release/subdir"), Some(Forward));
        history.commit(visit("/start"), Some(Back));
        history.commit(visit("/release/subdir"), None);
        assert!(history.target(Forward).is_none());
        for i in 0..LIMIT * 2 {
            history.commit(visit(&format!("/{i}")), None);
        }
        assert_eq!(history.past.len(), LIMIT);
    }

    #[test]
    fn listing_may_be_abandoned_but_picker_and_transfers_are_protected() {
        let stop = Arc::new(AtomicBool::new(false));
        let mut browser = Browser {
            busy: Some(Running {
                stop: stop.clone(),
                label: String::new(),
                transfer: false,
            }),
            ..Default::default()
        };
        assert!(!browser.locked());
        let finished = browser.take_request(&stop).unwrap();
        assert!(!finished.stop.load(Relaxed));
        drop(finished);
        browser.busy = Some(Running {
            stop: Arc::new(AtomicBool::new(false)),
            label: String::new(),
            transfer: true,
        });
        assert!(stop.load(Relaxed));
        assert!(browser.take_request(&stop).is_none());
        assert!(browser.locked());
        browser.busy = None;
        browser.picker = true;
        assert!(browser.locked());
    }
}
