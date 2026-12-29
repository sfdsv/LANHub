//! Read-only walk. Only the names in the current stack of directories and
//! the bounded preview rows are retained. Untrusted names never reach a shell.
use super::*;
use std::collections::BTreeMap;

const MAX_ENTRIES: usize = 50_000;
const MAX_DIRS: usize = 4096;
const MAX_DEPTH: usize = 64;
const MAX_PATH_BYTES: usize = 16 * 1024 * 1024;
const MAX_DATA: u64 = 2 * 1024 * 1024 * 1024 * 1024;
const MAX_COMPARE: u64 = 8 * 1024 * 1024 * 1024;

#[derive(Default)]
struct Budget {
    entries: usize,
    directories: usize,
    names: usize,
    data: u64,
}

impl Budget {
    fn add(&mut self, path_len: usize, size: u64) -> Result<()> {
        self.entries += 1;
        self.names = self.names.saturating_add(path_len);
        self.data = self.data.saturating_add(size);
        ensure!(
            self.entries <= MAX_ENTRIES && self.names <= MAX_PATH_BYTES && self.data <= MAX_DATA,
            "预览范围过大，请选择子目录。两端合计上限为 5 万项、16 MiB 路径、2 TiB 文件"
        );
        Ok(())
    }
}

enum Node<T> {
    Directory,
    File(T),
    Unsafe,
}

#[derive(Default)]
struct Pair {
    local: Option<Node<Stamp>>,
    remote: Option<Node<u64>>,
}

pub(super) enum Connection<'a> {
    Ssh(Sftp<'a>),
    Ftp(ftp::Site<'a>),
}

struct Walk<'a> {
    cancel: &'a AtomicBool,
    progress: Reporter<'a>,
    plan: Plan,
    budget: Budget,
    partial_listing: bool,
}

fn safe_name(name: &str) -> bool {
    file_io::valid_part(name)
        && !name.contains([':', '*', '?', '"', '<', '>', '|'])
        && !name.ends_with([' ', '.'])
        && !name
            .chars()
            .any(|c| matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
        && !matches!(
            name.split('.')
                .next()
                .unwrap_or_default()
                .trim_end()
                .to_ascii_uppercase()
                .as_str(),
            "CON"
                | "PRN"
                | "AUX"
                | "NUL"
                | "CONIN$"
                | "CONOUT$"
                | "COM1"
                | "COM2"
                | "COM3"
                | "COM4"
                | "COM5"
                | "COM6"
                | "COM7"
                | "COM8"
                | "COM9"
                | "LPT1"
                | "LPT2"
                | "LPT3"
                | "LPT4"
                | "LPT5"
                | "LPT6"
                | "LPT7"
                | "LPT8"
                | "LPT9"
        )
}

pub fn preview(
    site: &Site,
    password: &str,
    remote: &str,
    local: &Path,
    cancel: &AtomicBool,
    notify: impl FnMut(Progress),
) -> Result<Plan> {
    check(cancel)?;
    local_directory(local)?;
    ensure!(
        remote.starts_with('/')
            && remote.len() <= 8192
            && (remote == "/" || remote[1..].split('/').all(file_io::valid_part)),
        "请先打开有效的站点目录"
    );
    let (connection, endpoint) = if site.protocol == "sftp" {
        let device = device(site);
        let endpoint = crate::sftp::resolve(&device)?;
        check(cancel)?;
        let ssh = Sftp::connect_pinned(&device, &endpoint, Some(cancel))
            .context("无法连接 SFTP 站点，请核对 SSH 指纹和登录权限")?;
        (Connection::Ssh(ssh), endpoint)
    } else {
        (
            Connection::Ftp(file_io::ftp_site(site, password)?),
            String::new(),
        )
    };
    walk(site, remote, local, cancel, notify, connection, endpoint)
}

pub(super) fn walk(
    site: &Site,
    remote: &str,
    local: &Path,
    cancel: &AtomicBool,
    mut notify: impl FnMut(Progress),
    mut connection: Connection<'_>,
    endpoint: String,
) -> Result<Plan> {
    check(cancel)?;
    let writable = matches!(connection, Connection::Ssh(_));
    let notice = if writable {
        "仅发布勾选的新增文件，逐字节核对内容。同名项不覆盖，远端多余项不删除。跳过链接和空目录。"
    } else {
        "FTP / 显式 FTPS 仅按名称和大小预览，未核对内容，列表可能不完整。无法保证不覆盖同名文件，请使用 SFTP 发布。"
    };
    let mut walk = Walk {
        cancel,
        progress: Reporter::new(&mut notify),
        budget: Budget::default(),
        partial_listing: false,
        plan: Plan {
            local: local.to_owned(),
            remote: remote.to_owned(),
            writable,
            notice: notice.into(),
            rows: Vec::new(),
            binding: Arc::new(Binding {
                site: site.clone(),
                local: local.to_owned(),
                remote: remote.to_owned(),
                endpoint,
                allowed: HashMap::new(),
                missing_dirs: HashSet::new(),
            }),
        },
    };
    walk.progress.emit();
    walk.visit(&mut connection, "", true, true, 0)?;
    check(cancel)?;
    if walk.partial_listing {
        walk.plan.notice.push_str(" 部分项目无法识别，已跳过。");
    }
    walk.progress.emit();
    Ok(walk.plan)
}

impl Walk<'_> {
    fn add(&mut self, path: String, bytes: u64, kind: Kind, detail: &str) {
        self.progress.state.checked += 1;
        if kind != Kind::New {
            self.progress.state.skipped += 1;
        }
        self.plan.rows.push(Row {
            path,
            bytes,
            kind,
            detail: detail.into(),
        });
        self.progress.advance(0);
    }

    fn local_entries(&mut self, relative: &str, pairs: &mut BTreeMap<String, Pair>) -> Result<()> {
        let dir = self.plan.local.join(relative);
        local_directory(&dir)?;
        for item in fs::read_dir(dir).context("无法列出本机目录")? {
            check(self.cancel)?;
            let item = item.context("读取本机目录时出现错误")?;
            let name = item.file_name();
            let metadata = item.metadata();
            let node = match metadata {
                Ok(m) if name.to_str().is_some() && !is_link(&m) => {
                    if m.is_dir() {
                        Node::Directory
                    } else {
                        Stamp::read(&m).map_or(Node::Unsafe, Node::File)
                    }
                }
                _ => Node::Unsafe,
            };
            let name = name.to_string_lossy().into_owned();
            let size = match &node {
                Node::File(stamp) => stamp.len,
                _ => 0,
            };
            self.budget.add(relative.len() + name.len() + 1, size)?;
            let pair = pairs.entry(name).or_default();
            ensure!(
                pair.local.replace(node).is_none(),
                "本机存在无法区分的文件名"
            );
        }
        Ok(())
    }

    fn remote_entries(
        &mut self,
        connection: &mut Connection<'_>,
        relative: &str,
        pairs: &mut BTreeMap<String, Pair>,
    ) -> Result<bool> {
        let dir = destination(&self.plan.remote, relative);
        let mut append = |name: String, node: Node<u64>| -> Result<()> {
            check(self.cancel)?;
            let size = match node {
                Node::File(len) => len,
                _ => 0,
            };
            self.budget.add(relative.len() + name.len() + 1, size)?;
            let pair = pairs.entry(name).or_default();
            ensure!(
                pair.remote.replace(node).is_none(),
                "远端目录含重复项，请刷新后重试"
            );
            Ok(())
        };
        match connection {
            Connection::Ssh(ssh) => {
                ssh.require_dir(&dir)?;
                // Unlike the file browser, do not treat filtered entries as absent.
                for entry in ssh.list(&dir, &|| self.cancel.load(Relaxed))? {
                    let attrs = entry.attrs;
                    let node = if attrs.is_dir() {
                        Node::Directory
                    } else if attrs.is_file() {
                        Node::File(attrs.size)
                    } else {
                        Node::Unsafe
                    };
                    append(entry.name, node)?;
                }
                Ok(true)
            }
            Connection::Ftp(site) => {
                let list = ftp::listing(site, &dir, self.cancel)?;
                for (name, dir, size) in list.rows {
                    append(
                        name,
                        if dir {
                            Node::Directory
                        } else {
                            size.map_or(Node::Unsafe, Node::File)
                        },
                    )?;
                }
                Ok(list.complete)
            }
        }
    }

    fn visit(
        &mut self,
        connection: &mut Connection<'_>,
        relative: &str,
        local: bool,
        remote: bool,
        depth: usize,
    ) -> Result<()> {
        check(self.cancel)?;
        self.budget.directories += 1;
        ensure!(
            depth <= MAX_DEPTH && self.budget.directories <= MAX_DIRS,
            "预览最多支持 64 层和 4096 个目录，请选择子目录"
        );
        self.progress.state.current = relative.to_owned();
        self.progress.advance(0);
        let mut pairs = BTreeMap::<String, Pair>::new();
        if local && !remote && self.plan.writable {
            Arc::get_mut(&mut self.plan.binding)
                .context("预览已结束")?
                .missing_dirs
                .insert(relative.to_owned());
        }
        if local {
            self.local_entries(relative, &mut pairs)?;
        }
        let complete = !remote || self.remote_entries(connection, relative, &mut pairs)?;
        self.partial_listing |= !complete;
        if !relative.is_empty() && pairs.is_empty() {
            if !local {
                self.add(relative.into(), 0, Kind::RemoteOnly, "仅远端有此目录，保留");
            } else if !remote {
                self.add(relative.into(), 0, Kind::Skipped, "不发布空目录");
            }
        }
        let mut seen = HashSet::new();
        let mut ambiguous = HashSet::new();
        for name in pairs.keys() {
            let folded = name.to_lowercase();
            if !seen.insert(folded.clone()) {
                ambiguous.insert(folded);
            }
        }
        drop(seen);
        for (name, pair) in pairs {
            check(self.cancel)?;
            let path = if relative.is_empty() {
                name.clone()
            } else {
                format!("{relative}/{name}")
            };
            let bytes = match (&pair.local, &pair.remote) {
                (Some(Node::File(stamp)), _) => stamp.len,
                (_, Some(Node::File(len))) => *len,
                _ => 0,
            };
            if !safe_name(&name) || self.plan.remote.len() + path.len() + 1 > 8192 {
                let display = path
                    .chars()
                    .map(|c| {
                        if c.is_control()
                            || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
                        {
                            '�'
                        } else {
                            c
                        }
                    })
                    .collect();
                self.add(display, bytes, Kind::Skipped, "名称不兼容或路径过长");
                continue;
            }
            self.progress.state.current.clone_from(&path);
            if ambiguous.contains(&name.to_lowercase()) {
                self.add(path, bytes, Kind::Conflict, "名称仅大小写不同，跳过");
                continue;
            }
            match (pair.local, pair.remote) {
                (Some(Node::Unsafe), _) | (_, Some(Node::Unsafe)) => {
                    self.add(path, bytes, Kind::Skipped, "链接、特殊文件或无法读取，跳过");
                }
                (_, None) if !complete => self.add(
                    path,
                    bytes,
                    Kind::Skipped,
                    "远端列表不完整，无法确认是否新增",
                ),
                (Some(Node::Directory), Some(Node::Directory)) => {
                    self.visit(connection, &path, true, true, depth + 1)?
                }
                (Some(Node::Directory), None) => {
                    self.visit(connection, &path, true, false, depth + 1)?
                }
                (None, Some(Node::Directory)) => {
                    self.visit(connection, &path, false, true, depth + 1)?
                }
                (None, Some(Node::File(_))) => {
                    self.add(path, bytes, Kind::RemoteOnly, "仅远端存在，保留")
                }
                (Some(Node::File(stamp)), None) => {
                    let detail = if self.plan.writable {
                        Arc::get_mut(&mut self.plan.binding)
                            .context("预览已结束")?
                            .allowed
                            .insert(
                                self.plan.rows.len(),
                                Source {
                                    relative: path.clone(),
                                    stamp,
                                },
                            );
                        "远端未列出，发布前再次检查"
                    } else {
                        "远端未列出，仅供参考"
                    };
                    self.add(path, bytes, Kind::New, detail);
                }
                (Some(Node::File(stamp)), Some(Node::File(size))) => {
                    let (kind, detail) = self.compare(connection, &path, &stamp, size)?;
                    self.add(path, bytes, kind, detail);
                }
                _ => self.add(path, bytes, Kind::Conflict, "文件与目录同名，不覆盖"),
            }
        }
        Ok(())
    }

    fn compare(
        &mut self,
        connection: &mut Connection<'_>,
        path: &str,
        stamp: &Stamp,
        size: u64,
    ) -> Result<(Kind, &'static str)> {
        if size != stamp.len {
            return Ok((Kind::Conflict, "同名但大小不同，不覆盖"));
        }
        let Connection::Ssh(ssh) = connection else {
            return Ok((Kind::Unverified, "同名、大小参考值一致，内容未核对"));
        };
        if self.progress.state.bytes.saturating_add(size) > MAX_COMPARE {
            return Ok((Kind::Skipped, "超出本次 8 GiB 内容核对上限，请选择子目录"));
        }
        let local = self.plan.local.join(path);
        let target = destination(&self.plan.remote, path);
        let matched = (|| -> Result<bool> {
            let mut file = stamp.open(&local)?;
            let parent = target.rsplit_once('/').context("远端路径无效")?.0;
            ssh.require_dir(if parent.is_empty() { "/" } else { parent })?;
            file_io::verify_size(ssh, &target, stamp.len)?;
            let same = same_content(ssh, &target, &mut file, size, self.cancel, |n| {
                self.progress.advance(n)
            })?;
            stamp.verify(&local, &file)?;
            Ok(same)
        })();
        check(self.cancel)?;
        Ok(match matched {
            Ok(true) => (Kind::Same, "内容相同，已逐字节核对"),
            Ok(false) => (Kind::Conflict, "大小相同但内容不同，不覆盖"),
            Err(_) => (Kind::Skipped, "文件发生变化或无法核对，跳过"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_has_independent_name_count_and_byte_limits() {
        let mut budget = Budget::default();
        assert!(budget.add(MAX_PATH_BYTES, 0).is_ok());
        assert!(budget.add(1, 0).is_err());

        let mut budget = Budget::default();
        assert!(budget.add(1, MAX_DATA).is_ok());
        assert!(budget.add(1, u64::MAX).is_err());

        let mut budget = Budget {
            entries: MAX_ENTRIES,
            ..Default::default()
        };
        assert!(budget.add(1, 0).is_err());
    }

    #[test]
    fn unsafe_cross_platform_names_never_become_destinations() {
        for invalid in [
            ".",
            "..",
            "/absolute",
            "a/b",
            "a\\b",
            "file:stream",
            "foo.",
            "name ",
            "NUL.txt",
            "aux",
            "CON",
            "COM3.bin",
            "a\u{202e}txt",
        ] {
            assert!(!safe_name(invalid), "{invalid}");
        }
        assert!(safe_name("发布 版本#1% (x64).zip"));
    }
}
