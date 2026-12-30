//! Small monochrome icons rendered by GPUI. No font or Flutter asset dependency.
use gpui::{AssetSource, Result, SharedString};
use std::borrow::Cow;

pub struct Icons;

impl AssetSource for Icons {
    fn load(&self, name: &str) -> Result<Option<Cow<'static, [u8]>>> {
        let d = match name {
            "usage" => {
                r#"<path d="M10 3a9 9 0 1 0 11 11H10Z"/><path d="M14 2v8h8a9 9 0 0 0-8-8Z"/>"#
            }
            "remote" => {
                r#"<path d="M3 6V4h7l2 3h9v3M2 10h20l-2 10H4Z"/><path d="M8 15h8m-3-3 3 3-3 3"/>"#
            }
            "hub" => {
                r#"<path d="M12 4v8L3 9m9 3 9-3m-9 3-6 8m6-8 6 8" /><g fill="black" stroke="none"><circle cx="12" cy="12" r="4.5"/><circle cx="12" cy="3" r="3"/><circle cx="3" cy="9" r="3"/><circle cx="21" cy="9" r="3"/><circle cx="6" cy="20" r="3"/><circle cx="18" cy="20" r="3"/></g>"#
            }
            "devices" => {
                r#"<path d="M13 19H2m2 0V5h16v2"/><rect x="15" y="10" width="7" height="10" rx="1"/>"#
            }
            "tasks" => r#"<path d="M8 15V4L5 7m3-3 3 3m5 2v11l3-3m-3 3-3-3"/>"#,
            "terminal" => {
                r#"<rect x="2" y="4" width="20" height="16" rx="2"/><path d="m6 9 3 3-3 3m6 0h5"/>"#
            }
            "disk" => {
                r#"<rect x="3" y="4" width="18" height="6" rx="1"/><rect x="3" y="14" width="18" height="6" rx="1"/><path d="M6 7h2M6 17h2"/>"#
            }
            "settings" => {
                r#"<path d="M3 5h9m4 0h5M3 12h3m4 0h11M3 19h12m4 0h2M14 3v4m-6 3v4m9 3v4"/>"#
            }
            "inbox" => r#"<path d="M2 18V5a1 1 0 0 1 1-1h6l3 3h8v11a1 1 0 0 1-1 1H3Z"/>"#,
            "power" => r#"<path d="M12 3v9M6 6a9 9 0 1 0 12 0"/>"#,
            "shield" => r#"<path d="m12 2 8 3v6q0 7-8 11-8-4-8-11V5Z"/>"#,
            "screen" => {
                r#"<rect x="2" y="4" width="20" height="13" rx="2"/><path d="M12 17v3m-4 0h8"/>"#
            }
            "server" => {
                r#"<rect x="3" y="4" width="18" height="6" rx="1"/><rect x="3" y="14" width="18" height="6" rx="1"/><path d="M7 7h1m-1 10h1"/>"#
            }
            "mouse" => r#"<rect x="5" y="2" width="14" height="20" rx="7"/><path d="M12 6v4"/>"#,
            "clipboard" => {
                r#"<rect x="8" y="2" width="8" height="4" rx="1.5"/><path d="M7 4H5a1 1 0 0 0-1 1v15a1 1 0 0 0 1 1h14a1 1 0 0 0 1-1V5a1 1 0 0 0-1-1h-2"/>"#
            }
            "link" => r#"<path d="M10 7H7a5 5 0 0 0 0 10h3m4 0h3a5 5 0 0 0 0-10h-3M8 12h8"/>"#,
            "plus" => r#"<path d="M12 4v16M4 12h16"/>"#,
            "send" => r#"<path d="m3 3 18 9-18 9 2-9Z M5 12h8"/>"#,
            "more" => r#"<path stroke-width="3.5" d="M12 5h.01m0 7H12m0 7h.01"/>"#,
            "folder" => r#"<path d="M21 18V7H11L9 4H3v15h6m3-4 3-3 3 3m-3-3v9"/>"#,
            "refresh" => r#"<path d="M20 5v6h-6m6-1a8 8 0 1 0-1 6"/>"#,
            "copy" => {
                r#"<rect x="8" y="8" width="13" height="13" rx="2"/><path d="M15 5V4a1 1 0 0 0-1-1H5a2 2 0 0 0-2 2v9a1 1 0 0 0 1 1h1"/>"#
            }
            "locate" => {
                r#"<circle cx="12" cy="12" r="7"/><circle cx="12" cy="12" r="2"/><path d="M12 2v3m0 14v3M2 12h3m14 0h3"/>"#
            }
            "keypad" => {
                r#"<path stroke-width="3" d="M6 5h.01M12 5h.01M18 5h.01M6 11h.01M12 11h.01M18 11h.01M6 17h.01M12 17h.01M18 17h.01"/>"#
            }
            _ => return Ok(None),
        };
        Ok(Some(Cow::Owned(format!(r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" width="24" height="24" fill="none" stroke="black" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round">{d}</svg>"#).into_bytes())))
    }
    fn list(&self, _: &str) -> Result<Vec<SharedString>> {
        Ok(Vec::new())
    }
}
