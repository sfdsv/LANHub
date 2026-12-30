//! Read-only Windows drive discovery and one-shot, user-authorized NTFS scans.
mod index;
pub use index::{Index, read_index};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::{drives, scan};

#[cfg(all(windows, feature = "scanner"))]
mod scanner;
#[cfg(all(windows, feature = "scanner"))]
pub use scanner::serve;

#[derive(Clone, Debug)]
pub struct Drive {
    pub letter: char,
    pub ntfs: bool,
    pub total: u64,
    pub available: u64,
}

// Keep the Windows UI state machine testable on other builders without making
// either volume access or an elevation request possible there.
#[cfg(not(windows))]
pub fn drives() -> std::io::Result<Vec<Drive>> {
    Err(std::io::ErrorKind::Unsupported.into())
}

#[cfg(not(windows))]
pub fn scan(
    _: char,
    _: &std::sync::atomic::AtomicBool,
    _: impl FnMut(u64, u64),
) -> std::io::Result<Index> {
    Err(std::io::ErrorKind::Unsupported.into())
}
