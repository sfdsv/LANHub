//! Read-only display index for a single MFT snapshot. Names never become paths.
//! A breadth-first stream needs only a child count per node. Every child has
//! exactly one parent and a larger ID, even at pathological directory depths.
use std::io::{self, Read};

const VERSION: [u8; 4] = *b"LHI1";
pub(crate) const MAX_NODES: usize = 8_000_000;
const MAX_NAMES: usize = 384 * 1024 * 1024;
const MAX_NAME: usize = 1024;
const FILE: u32 = u32::MAX;

struct Node {
    size: u64,
    name: u32,
    first: u32,
    count: u32,
    files: u32,
}

pub struct Index {
    nodes: Vec<Node>,
    names: String,
    children: Vec<u32>,
    errors: u64,
}

// Diagnostics must not print the filenames of other users on the volume.
impl std::fmt::Debug for Index {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Index")
            .field("entries", &self.nodes.len())
            .field("errors", &self.errors)
            .finish()
    }
}

impl Index {
    pub fn root(&self) -> u32 {
        0
    }

    pub fn name(&self, id: u32) -> &str {
        let i = id as usize;
        let start = self.nodes[i].name as usize;
        let end = self
            .nodes
            .get(i + 1)
            .map_or(self.names.len(), |n| n.name as usize);
        &self.names[start..end]
    }

    pub fn is_dir(&self, id: u32) -> bool {
        self.nodes[id as usize].count != FILE
    }

    pub fn size(&self, id: u32) -> u64 {
        self.nodes[id as usize].size
    }

    pub fn files(&self, id: u32) -> u64 {
        self.nodes[id as usize].files.into()
    }

    pub fn children(&self, id: u32) -> &[u32] {
        let node = &self.nodes[id as usize];
        if node.count == FILE {
            return &[];
        }
        &self.children[node.first as usize..(node.first + node.count) as usize]
    }

    pub fn errors(&self) -> u64 {
        self.errors
    }
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "磁盘索引无效或超出容量限制")
}

fn read<const N: usize>(reader: &mut impl Read) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    reader.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn hidden(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

pub fn read_index(mut r: impl Read) -> io::Result<Index> {
    if read::<4>(&mut r)? != VERSION {
        return Err(invalid());
    }
    let count = u32::from_le_bytes(read(&mut r)?) as usize;
    let bytes = u32::from_le_bytes(read(&mut r)?) as usize;
    let errors = u64::from_le_bytes(read(&mut r)?);
    let max_bytes = MAX_NAMES.min(count.saturating_mul(MAX_NAME));
    if !(1..=MAX_NODES).contains(&count) || !(count..=max_bytes).contains(&bytes) {
        return Err(invalid());
    }
    let mut nodes = Vec::new();
    let mut names = String::new();
    let mut children = Vec::new();
    nodes.try_reserve_exact(count).map_err(|_| invalid())?;
    names.try_reserve_exact(bytes).map_err(|_| invalid())?;
    children
        .try_reserve_exact(count - 1)
        .map_err(|_| invalid())?;
    let mut buf = [0; MAX_NAME];
    let mut remaining = bytes;
    for i in 0..count {
        let size = u64::from_le_bytes(read(&mut r)?);
        let n = u32::from_le_bytes(read(&mut r)?);
        let len = u16::from_le_bytes(read(&mut r)?) as usize;
        if i > children.len() || (i == 0 && n == FILE) || !(1..=MAX_NAME).contains(&len) {
            return Err(invalid());
        }
        remaining = remaining.checked_sub(len).ok_or_else(invalid)?;
        r.read_exact(&mut buf[..len])?;
        let label = std::str::from_utf8(&buf[..len]).map_err(|_| invalid())?;
        let name = names.len() as u32;
        if label.contains(hidden) {
            names.extend(label.chars().map(|c| if hidden(c) { '?' } else { c }));
        } else {
            names.push_str(label);
        }
        let first = children.len() as u32;
        if n != FILE {
            if n as usize > count - 1 - children.len() {
                return Err(invalid());
            }
            children.extend(first + 1..first + 1 + n);
        }
        nodes.push(Node {
            size,
            name,
            first,
            count: n,
            files: u32::from(n == FILE),
        });
    }
    if remaining != 0 || children.len() != count - 1 {
        return Err(invalid());
    }
    // Directories may have their own data streams in addition to their children.
    for i in (0..count).rev() {
        let node = &nodes[i];
        if node.count == FILE {
            continue;
        }
        let rows = &mut children[node.first as usize..(node.first + node.count) as usize];
        let mut left = node.size;
        let mut files = 0;
        for &id in rows.iter() {
            let child = &nodes[id as usize];
            left = left.checked_sub(child.size).ok_or_else(invalid)?;
            files += child.files;
        }
        rows.sort_unstable_by_key(|&id| (std::cmp::Reverse(nodes[id as usize].size), id));
        nodes[i].files = files;
    }
    Ok(Index {
        nodes,
        names,
        children,
        errors,
    })
}

#[cfg(any(all(windows, feature = "scanner"), test))]
pub fn write_index(mut w: impl io::Write, tree: &disktree::index::Tree) -> io::Result<()> {
    let nodes = &tree.nodes;
    if nodes.len() > MAX_NODES || !nodes.get(tree.root).is_some_and(|n| n.is_dir && !n.deleted) {
        return Err(invalid());
    }
    // Do not assume disktree's arena is in display order, or that all its
    // nodes are reachable. Detached records must never enter the pipe.
    let mut queue = Vec::with_capacity(nodes.len());
    let mut seen = vec![false; nodes.len()];
    queue.push(tree.root as u32);
    seen[tree.root] = true;
    let mut bytes = 0;
    let mut i = 0;
    while i < queue.len() {
        let node = &nodes[queue[i] as usize];
        let len = node.name.to_string_lossy().len();
        if !(1..=MAX_NAME).contains(&len)
            || bytes + len > MAX_NAMES
            || (!node.is_dir && !node.children.is_empty())
        {
            return Err(invalid());
        }
        bytes += len;
        for &child in &node.children {
            if child >= nodes.len() || seen[child] || nodes[child].deleted {
                return Err(invalid());
            }
            seen[child] = true;
            queue.push(child as u32);
        }
        i += 1;
    }
    drop(seen);
    w.write_all(&VERSION)?;
    w.write_all(&(queue.len() as u32).to_le_bytes())?;
    w.write_all(&(bytes as u32).to_le_bytes())?;
    w.write_all(&tree.errors.to_le_bytes())?;
    for id in queue {
        let node = &nodes[id as usize];
        let count = if node.is_dir {
            node.children.len() as u32
        } else {
            FILE
        };
        let name = node.name.to_string_lossy();
        w.write_all(&node.size.to_le_bytes())?;
        w.write_all(&count.to_le_bytes())?;
        w.write_all(&(name.len() as u16).to_le_bytes())?;
        w.write_all(name.as_bytes())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use disktree::index::{Node, Tree};

    fn node(name: &str, size: u64, children: Option<Vec<usize>>) -> Node {
        Node {
            name: name.into(),
            size,
            is_dir: children.is_some(),
            children: children.unwrap_or_default(),
            parent: None,
            n_files: 0,
            deleted: false,
        }
    }

    fn sample() -> Tree {
        Tree {
            nodes: vec![
                node("hidden", 200, None),
                node("子目录", 10, Some(vec![3, 5])),
                node(r"D:\", 12, Some(vec![4, 1])),
                node("测试\u{202e}\n", 9, None),
                node("small", 2, None),
                node("empty", 0, Some(vec![])),
            ],
            root: 2,
            root_path: r"D:\".into(),
            errors: 7,
            scan_secs: 1.2,
        }
    }

    fn encode(tree: &Tree) -> Vec<u8> {
        let mut buf = Vec::new();
        write_index(&mut buf, tree).unwrap();
        buf
    }

    #[test]
    fn round_trip_only_reachable_display_metadata() {
        let wire = encode(&sample());
        assert!(!wire.windows(6).any(|s| s == b"hidden"));
        let index = read_index(wire.as_slice()).unwrap();
        let root = index.root();
        assert_eq!(index.name(root), r"D:\");
        assert_eq!(index.errors(), 7);
        assert_eq!(index.files(root), 2);
        assert_eq!(index.size(root), 12);
        let &[big, small] = index.children(root) else {
            panic!()
        };
        assert_eq!(index.name(big), "子目录");
        assert_eq!(index.size(big), 10);
        assert_eq!(index.files(big), 1);
        assert!(!index.is_dir(small));
        assert!(index.children(small).is_empty());
        let &[file, empty] = index.children(big) else {
            panic!()
        };
        assert_eq!(index.name(file), "测试??");
        assert_eq!(index.name(empty), "empty");
        assert!(index.is_dir(empty));
        assert!(index.children(empty).is_empty());
        assert_eq!(index.files(empty), 0);
        assert!(!format!("{index:?}").contains("子目录"));
    }

    #[test]
    fn empty_drive_has_one_browsable_directory() {
        let mut tree = sample();
        tree.nodes[tree.root] = node(r"D:\", 0, Some(Vec::new()));
        let index = read_index(encode(&tree).as_slice()).unwrap();
        assert!(index.is_dir(index.root()));
        assert_eq!(index.files(index.root()), 0);
        assert!(index.children(index.root()).is_empty());
    }

    #[test]
    fn rejects_broken_structure_lengths_and_truncated_streams() {
        let wire = encode(&sample());
        for end in 0..wire.len() {
            assert!(read_index(&wire[..end]).is_err());
        }
        for (offset, value) in [
            (0, 0),
            (4, u32::MAX),
            (8, u32::MAX),
            (20, 0),
            (28, 0),
            (28, FILE),
            (28, FILE - 1),
            (32, u32::MAX),
            (34, u32::MAX),
        ] {
            let mut bad = wire.clone();
            bad[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
            assert!(read_index(bad.as_slice()).is_err());
        }
        for child in [2, 4, usize::MAX] {
            let mut tree = sample();
            tree.nodes[1].children.push(child);
            assert!(write_index(io::sink(), &tree).is_err());
        }
    }

    #[test]
    fn deeply_nested_directories_do_not_recurse() {
        let mut tree = sample();
        tree.root = 0;
        tree.nodes = (1..=32_768).map(|i| node("x", 1, Some(vec![i]))).collect();
        tree.nodes.push(node("last", 1, None));
        let index = read_index(encode(&tree).as_slice()).unwrap();
        assert_eq!(index.files(index.root()), 1);
        assert_eq!(index.name(32_768), "last");
    }
}
