//! Small, bounded recovery records shared by the tray and the upload worker.
use crate::records;
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{File, OpenOptions},
    path::Path,
};

pub(super) const META_LIMIT: u64 = 256 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum Phase {
    Queued,
    Running,
    Paused,
    Failed,
    Publishing,
    Changed,
    Complete,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Manifest {
    pub version: u8,
    pub device: String,
    pub target: String,
    pub folder: String,
    pub menu: bool,
    pub grant: String,
    pub effective: String,
    pub selection: String,
    pub stamp: String,
    pub first: String,
    pub total: usize,
    pub completed: usize,
    pub phase: Phase,
    pub publishing: String,
    #[serde(default)]
    pub last_published: String,
    pub generation: String,
}

impl Manifest {
    pub fn read(directory: &Path, id: &str) -> Result<Self> {
        ensure!(records::identifier(id), "无效的恢复编号");
        let data = records::document(&directory.join(format!("{id}.json")), META_LIMIT)?;
        let row: Self = serde_json::from_value(data)?;
        ensure!(
            row.version == 1
                && records::identifier(&row.device)
                && records::identifier(&row.generation)
                && row.total > 0
                && row.completed <= row.total
                && Path::new(&row.first).is_absolute()
                && !row.first.contains('\0'),
            "恢复记录无效"
        );
        Ok(row)
    }

    pub fn revision(&self) -> Result<String> {
        Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(self)?)))
    }

    pub fn blocked(&self) -> Option<&'static str> {
        if self.completed >= self.total || self.phase == Phase::Complete {
            Some("所有项目已发布，请核对接收目录，勿重复发送。")
        } else if self.phase == Phase::Publishing || !self.publishing.is_empty() {
            Some("最后一次远端改名结果未知，请核对接收目录后仅重选未送达项。")
        } else if self.phase == Phase::Changed {
            Some("文件来源或目标配置已变化，请核对后重新选择。")
        } else if self.effective.is_empty() || self.stamp.is_empty() {
            Some("中断前未完成来源或 SSH 目标校验，请核对后重新选择。")
        } else {
            None
        }
    }
}

pub(super) fn open_lock(dir: &Path, id: &str, create: bool) -> Result<File> {
    ensure!(records::identifier(id), "无效的恢复编号");
    let meta = dir.symlink_metadata()?;
    ensure!(records::plain(&meta) && meta.is_dir(), "恢复目录无效");
    let mut opts = OpenOptions::new();
    opts.read(true).write(create).create(create).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.custom_flags(0x0020_0000);
    }
    let lock = opts.open(dir.join(format!("{id}.lock")))?;
    let meta = lock.metadata()?;
    ensure!(records::plain(&meta) && meta.is_file(), "恢复锁无效");
    Ok(lock)
}
