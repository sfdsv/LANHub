//! Disk history holds numerical estimates only. It can neither provide a
//! pathname nor reconstruct an Entry eligible for a cleanup operation.
use crate::usage::{Entry, Summary};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    hash::{DefaultHasher, Hash, Hasher},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

const LIMIT: usize = 2048;
const MAX_AGE: u64 = 7 * 86400;
const MAX_BYTES: u64 = 384 * 1024;
const NAME: &str = "disk-estimates-v1.json";

#[derive(Copy, Clone, Serialize, Deserialize, Debug)]
pub struct Estimate {
    pub bytes: u64,
    when: u64,
}

pub type Estimates = HashMap<PathBuf, Estimate>;

#[derive(Serialize, Deserialize)]
struct Store {
    salt: u64,
    sizes: HashMap<u64, Estimate>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

impl Estimate {
    pub fn label(&self) -> String {
        let age = now().saturating_sub(self.when);
        match age {
            0..60 => "历史估算 · 刚刚".into(),
            60..3600 => format!("历史估算 · {} 分钟前", age / 60),
            3600..86400 => format!("历史估算 · {} 小时前", age / 3600),
            _ => format!("历史估算 · {} 天前", age / 86400),
        }
    }
}

fn store_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let ui = exe.parent()?;
    if ui.file_name()? != "ui" {
        return None;
    }
    #[cfg(target_os = "macos")]
    let profile = PathBuf::from(std::env::var_os("LANHUB_HOME")?);
    #[cfg(not(target_os = "macos"))]
    let profile = ui.parent()?;
    // Do not persist machine-specific paths or usage in a portable copy.
    if profile.join("portable.flag").try_exists().ok()? {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if profile.symlink_metadata().ok()?.mode() & 0o077 != 0 {
            return None;
        }
    }
    Some(profile.join(NAME))
}

fn nonce() -> io::Result<u64> {
    let mut bytes = [0; 8];
    getrandom::getrandom(&mut bytes).map_err(|_| io::Error::other("无法生成缓存标记"))?;
    Ok(u64::from_ne_bytes(bytes))
}

impl Store {
    fn key(&self, entry: &Entry) -> u64 {
        let mut hash = DefaultHasher::new();
        self.salt.hash(&mut hash);
        entry.path.hash(&mut hash);
        entry.cache_stamp().hash(&mut hash);
        hash.finish()
    }

    fn read(path: &Path) -> io::Result<Self> {
        let meta = match path.symlink_metadata() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(Self {
                    salt: nonce()?,
                    sizes: HashMap::new(),
                });
            }
            other => other?,
        };
        if !meta.is_file() || meta.len() > MAX_BYTES {
            return Err(io::ErrorKind::InvalidData.into());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.mode() & 0o077 != 0 || meta.nlink() != 1 {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if meta.file_attributes() & 0x400 != 0 {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
        }
        let mut data = Vec::new();
        File::open(path)?
            .take(MAX_BYTES + 1)
            .read_to_end(&mut data)?;
        if data.len() as u64 > MAX_BYTES {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut store: Self = serde_json::from_slice(&data)?;
        if store.sizes.len() > LIMIT {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let current = now();
        store
            .sizes
            .retain(|_, v| v.when <= current && current - v.when < MAX_AGE);
        Ok(store)
    }

    fn save(&mut self, path: &Path) -> io::Result<()> {
        if self.sizes.len() > LIMIT {
            let mut values: Vec<_> = self.sizes.drain().collect();
            values.sort_unstable_by_key(|(_, m)| std::cmp::Reverse((m.when, m.bytes)));
            self.sizes.extend(values.into_iter().take(LIMIT));
        }
        let bytes = serde_json::to_vec(self)?;
        let temp = path.with_extension(format!("{:016x}.tmp", nonce()?));
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp)?;
        let written = file.write_all(&bytes);
        drop(file);
        let result = written.and_then(|_| fs::rename(&temp, path));
        if result.is_err() {
            let _ = fs::remove_file(temp);
        }
        result
    }
}

/// All cache I/O is worker-only and best effort. Only attach a size to a
/// directory just observed by the scanner, never to a stale disk listing.
pub fn load(data: &Summary) -> Estimates {
    let Some(store) = store_path().and_then(|p| Store::read(&p).ok()) else {
        return Estimates::new();
    };
    data.children
        .iter()
        .filter(|v| v.is_dir)
        .filter_map(|e| Some((e.path.clone(), *store.sizes.get(&store.key(e))?)))
        .collect()
}

pub fn store(data: &Summary, parent: Option<&Entry>) {
    let Some(path) = store_path() else { return };
    let Ok(mut store) = Store::read(&path) else {
        return;
    };
    let when = now();
    // An inaccessible subtree must not invalidate all its readable siblings.
    for e in data.children.iter().filter(|e| e.is_dir) {
        if e.errors > 0 || e.approximate || data.progress.untracked > 0 {
            store.sizes.remove(&store.key(e));
            continue;
        }
        store.sizes.insert(
            store.key(e),
            Estimate {
                bytes: e.bytes,
                when,
            },
        );
    }
    if let Some(e) = parent.filter(|e| e.path == data.root) {
        if data.progress.errors > 0 || data.progress.untracked > 0 {
            store.sizes.remove(&store.key(e));
        } else {
            store.sizes.insert(
                store.key(e),
                Estimate {
                    bytes: data.progress.bytes,
                    when,
                },
            );
        }
    }
    let _ = store.save(&path);
}

pub fn clear() {
    if let Some(path) = store_path()
        && let Ok(mut store) = Store::read(&path)
        && !store.sizes.is_empty()
    {
        store.sizes.clear();
        let _ = store.save(&path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_private_and_expiring() {
        let path = std::env::temp_dir().join(format!("lanhub-estimate-{:x}", nonce().unwrap()));
        let mut store = Store {
            salt: nonce().unwrap(),
            sizes: HashMap::new(),
        };
        let stamp = now();
        for i in 0..=LIMIT as u64 {
            store.sizes.insert(
                i,
                Estimate {
                    bytes: i,
                    when: stamp,
                },
            );
        }
        store.save(&path).unwrap();
        let mut loaded = Store::read(&path).unwrap();
        assert_eq!(loaded.sizes.len(), LIMIT);
        assert!(!loaded.sizes.contains_key(&0));
        loaded.sizes.get_mut(&5).unwrap().when = stamp - MAX_AGE;
        loaded.save(&path).unwrap();
        assert_eq!(Store::read(&path).unwrap().sizes.len(), LIMIT - 1);
        fs::remove_file(path).unwrap();
    }
}
