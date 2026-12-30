//! Per-connection navigation. Remember locations, never directory contents or
//! credentials. A failed or cancelled listing must not advance the history.
use super::*;
use gpui::{
    NavigationDirection::{self, Back},
    Pixels, Point,
};

#[derive(Default)]
pub(super) struct History(crate::navigation::Trail<Visit>);

#[derive(Default)]
pub(super) struct Visit {
    folder: String,
    pub query: String,
    pub page: usize,
    pub offset: Point<Pixels>,
}

impl History {
    fn target(&self, direction: NavigationDirection) -> Option<&str> {
        self.0.target(direction).map(|item| item.folder.as_str())
    }

    fn commit(&mut self, from: Visit, direction: Option<NavigationDirection>) -> Visit {
        if let Some(direction) = direction {
            return self.0.step(from, direction).unwrap_or_default();
        }
        if !from.folder.is_empty() {
            self.0.visit(from);
        }
        Visit::default()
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

impl Hub {
    pub(crate) fn remote_sites(&mut self, cx: &mut Context<Self>) {
        if self.browser.locked() {
            self.note = "请先完成或取消当前远程操作。".into();
        } else if self.browser.has_selection() {
            self.leave_publication(true, cx);
        } else {
            self.branch_navigation();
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
    ) -> bool {
        if self.browser.site.is_none() {
            return false;
        }
        let b = &mut self.browser;
        if b.locked() {
            self.note = "请先完成或取消当前远程操作。".into();
        } else if let Some(view) = &mut b.publication {
            if view.navigate(direction) {
                b.scroll.set_offset(Default::default());
            } else if direction == Back {
                self.leave_publication(false, cx);
            } else {
                return false;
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
            if b.source_page.is_some() && b.source_page.as_ref() == self.page_history.target(Back) {
                return false;
            }
            self.remote_sites(cx);
        } else {
            return false;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::NavigationDirection::Forward;

    fn visit(path: &str) -> Visit {
        Visit {
            folder: path.into(),
            page: 4,
            query: "报告".into(),
            offset: gpui::point(px(0.), px(-75.)),
        }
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
