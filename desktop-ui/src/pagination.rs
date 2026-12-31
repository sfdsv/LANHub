//! Store item offsets in navigation history. Page numbers are a projection of
//! those offsets for the current window size and display scale.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Page {
    pub start: usize,
    pub end: usize,
    pub index: usize,
    pub pages: usize,
    pub size: usize,
}

impl Page {
    pub fn fit(total: usize, anchor: usize, height: f32, row_height: f32) -> Self {
        let size = ((height / row_height).floor() as usize).max(1);
        let pages = total.div_ceil(size).max(1);
        let index = (anchor / size).min(pages - 1);
        let start = index * size;
        Self {
            start,
            end: start.saturating_add(size).min(total),
            index,
            pages,
            size,
        }
    }

    pub fn previous(self) -> usize {
        self.start.saturating_sub(self.size)
    }

    pub fn next(self) -> usize {
        if self.index + 1 < self.pages {
            self.end
        } else {
            self.start
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resizing_keeps_the_anchor_visible_and_clamps_shrinking_results() {
        for height in [0., 59., 60., 121., 540., 740., 1234., 4096.] {
            let page = Page::fit(45, 21, height, 60.);
            assert!((page.start..page.end).contains(&21));
            assert_eq!(page.size, ((height / 60.).floor() as usize).max(1));
            assert!(page.end <= 45);
        }
        let last = Page::fit(16, 24, 300., 60.);
        assert_eq!(
            (last.index, last.pages, last.start, last.end),
            (3, 4, 15, 16)
        );
        assert_eq!(last.next(), 15);
        let empty = Page::fit(0, 10, -50., 60.);
        assert_eq!(
            (empty.start, empty.end, empty.index, empty.pages),
            (0, 0, 0, 1)
        );
    }

    #[test]
    fn pages_cover_every_item_once_and_round_trip() {
        for total in [1, 9, 10, 11, 63, 198] {
            for height in [44., 250., 619., 1120.] {
                let mut anchor = 0;
                let mut seen = Vec::new();
                loop {
                    let page = Page::fit(total, anchor, height, 50.);
                    seen.extend(page.start..page.end);
                    if page.next() == anchor {
                        break;
                    }
                    anchor = page.next();
                    assert_eq!(Page::fit(total, anchor, height, 50.).previous(), page.start);
                }
                assert_eq!(seen, (0..total).collect::<Vec<_>>());
            }
        }
    }
}
