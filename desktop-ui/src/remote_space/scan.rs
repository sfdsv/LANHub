//! Linux home browsing. Only the remote shell touches directories: no SSHFS walk.
use super::{Endpoint, Home, RemoteEntry, Reply, ssh};
use async_channel::Sender;
use base64::{Engine, engine::general_purpose::STANDARD};
use std::{collections::HashMap, sync::atomic::AtomicBool};

// $PWD is physical. Check the entire path against mountinfo before entering
// any child, including bind mounts which du -x alone cannot identify.
const ENTER: &str = r#"export LC_ALL=C
unset CDPATH
set -f
[[ $(uname -s) == Linux ]] || exit 0
[[ $HOME == /* && -r /proc/self/mountinfo ]] || exit 61
cd -P -- "$HOME" || exit 61
base=$PWD
[[ $base != / ]] || exit 61
relative=$(printf '%s' '@REL@' | base64 -d) || exit 61
target=$base${relative:+/$relative}
exclude_du=()
exclude_find=()
while read -r id parent dev root m rest; do
    printf -v m '%b' "$m"
    [[ $m == "$base/"* ]] || continue
    [[ $target != "$m" && $target != "$m/"* ]] || exit 61
    [[ $m == "$target/"* ]] || continue
    m=${m#"$target"/}
    p="${m//\[/[[]}"
    p="${p//\*/[*]}"
    p="${p//\?/[?]}"
    p="${p//\\/[\\\\]}"
    exclude_du+=("--exclude=./$p")
    [[ $m == */* ]] || exclude_find+=(! -path "./$p")
done </proc/self/mountinfo
IFS=/ read -ra pieces <<< "$relative"
for part in "${pieces[@]}"; do
    [[ -n $part && $part != . && $part != .. && ! -L ./$part ]] || exit 61
    expected=$PWD/$part
    cd -P -- "./$part" || exit 61
    [[ $PWD == "$expected" ]] || exit 61
done
[[ $PWD == "$target" ]] || exit 61
"#;

// NUL framing keeps unusual names from becoming extra rows. Only a complete,
// valid UTF-8 component can ever be offered for navigation or a trash request.
const LIST: &str = r#"printf '%s\0' "$PWD"
stat --printf='%d:%i\0' . || exit 61
find -P . -mindepth 1 -maxdepth 1 "${exclude_find[@]}" \( -type d -o -type f \) -printf '%D:%i:%C@\0%y\0%b\0%f\0' | head -c 3800000
exit "${PIPESTATUS[0]}"
"#;

// A single du invocation shares its hard-link accounting across all children.
// Preserve the trailing total even for very wide directories. The Rust side
// discards the incomplete record straddling either end of the omitted range.
const SIZE: &str = r#"[[ $(stat -c '%d:%i' .) == '@PIN@' ]] || exit 61
if [[ @FAST@ == yes && -f $HOME/.local/libexec/lanhub/usage-v1 && -x $HOME/.local/libexec/lanhub/usage-v1 ]]; then
    printf 'fast\0'
    measure() { timeout 180 nice -n 10 "$HOME/.local/libexec/lanhub/usage-v1"; }
else
    printf 'du\0'
    measure() { timeout 180 nice -n 10 du -P -a -x -B1 --max-depth=1 -0 "${exclude_du[@]}" -- .; }
fi
measure | { head -c 3800000; tail -c 8192; }
exit "${PIPESTATUS[0]}"
"#;

const LIMIT: usize = 3_800_000;
const BAD: &str = "远端返回的目录信息不完整，请刷新。";
const CHANGED: &str = "目录已变化、位于挂载点或无法访问。";

fn valid_name(s: &str) -> bool {
    !matches!(s, "" | "." | "..") && !s.contains('/') && !s.chars().any(char::is_control)
}

fn command(relative: &str, body: &str) -> String {
    let script = ENTER.replace("@REL@", &STANDARD.encode(relative)) + body;
    format!("printf '%s' {} | base64 -d | bash", STANDARD.encode(script))
}

pub(super) fn preview_command(relative: &str) -> Reply<String> {
    if relative.len() > 4095 || (!relative.is_empty() && !relative.split('/').all(valid_name)) {
        return Err("远程目录路径无效".into());
    }
    // On Windows the uname probe fails and the caller uses its PowerShell
    // fallback. On macOS only uname's output is needed.
    Ok(format!("uname -s && {}", command(relative, LIST)))
}

fn component(raw: &[u8]) -> Option<&str> {
    std::str::from_utf8(raw).ok().filter(|s| valid_name(s))
}

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn pin(s: &str) -> bool {
    s.split_once(':')
        .is_some_and(|(dev, ino)| digits(dev) && digits(ino))
}

fn entry(fields: &[&[u8]]) -> Option<RemoteEntry> {
    let identity = std::str::from_utf8(fields[0]).ok()?;
    let (object, ctime) = identity.rsplit_once(':')?;
    let (sec, nsec) = ctime.split_once('.')?;
    if !pin(object) || !digits(sec.trim_start_matches('-')) || !digits(nsec) {
        return None;
    }
    let dir = match fields[1] {
        b"d" => true,
        b"f" => false,
        _ => return None,
    };
    let blocks: u64 = std::str::from_utf8(fields[2]).ok()?.parse().ok()?;
    Some(RemoteEntry {
        name: component(fields[3])?.to_owned(),
        dir,
        bytes: if dir { 0 } else { blocks.checked_mul(512)? },
        identity: identity.to_owned(),
    })
}

fn preview(endpoint: &Endpoint, relative: &str, code: i32, raw: &[u8]) -> Reply<(Home, String)> {
    match code {
        0 | 1 => (),
        141 if raw.len() >= LIMIT => (),
        61 => return Err(CHANGED.into()),
        _ => return Err("无法列出远程目录，请检查 Bash 和 GNU find。".into()),
    }
    let mut partial = code != 0 || raw.len() >= LIMIT;
    let mut fields = raw.split(|b| *b == 0);
    let path = std::str::from_utf8(fields.next().ok_or(BAD)?).map_err(|_| BAD)?;
    let id = std::str::from_utf8(fields.next().ok_or(BAD)?).map_err(|_| BAD)?;
    if !pin(id)
        || path.len() > 4096
        || !path.starts_with('/')
        || !path[1..].split('/').all(valid_name)
        || (!relative.is_empty() && !path.ends_with(&format!("/{relative}")))
    {
        return Err(BAD.into());
    }
    let mut entries = Vec::new();
    // A split always yields a final empty field or a truncated tail.
    if fields.next_back().is_some_and(|s| !s.is_empty()) {
        partial = true;
    }
    while let Some(identity) = fields.next() {
        let (Some(kind), Some(blocks), Some(name)) = (fields.next(), fields.next(), fields.next())
        else {
            partial = true;
            break;
        };
        if let Some(item) = entry(&[identity, kind, blocks, name]) {
            entries.push(item);
        } else {
            partial = true;
        }
    }
    entries.sort_unstable_by(|a, b| b.dir.cmp(&a.dir).then_with(|| a.name.cmp(&b.name)));
    Ok((
        Home {
            path: path.to_owned(),
            entries,
            relative: relative.to_owned(),
            endpoint: Some(endpoint.clone()),
            total: 0,
            partial,
            pending: true,
            windows: false,
            dirs: vec![],
        },
        id.to_owned(),
    ))
}

fn amount(row: &[u8]) -> Option<(u64, &str)> {
    let (n, path) = std::str::from_utf8(row).ok()?.split_once('\t')?;
    Some((n.parse().ok()?, path))
}

fn apply_sizes(home: &mut Home, data: &[u8], partial: bool) -> Reply<()> {
    let mut rows = data.strip_suffix(&[0]).ok_or(BAD)?.split(|b| *b == 0);
    let (total, path) = amount(rows.next_back().ok_or(BAD)?).ok_or(BAD)?;
    if path != "." && path != home.path {
        return Err(CHANGED.into());
    }
    let prefix = format!("{}/", home.path);
    let mut sizes = HashMap::new();
    home.partial |= partial || data.len() > LIMIT;
    let mut offset = 0;
    for row in rows {
        offset += row.len() + 1;
        if offset > LIMIT {
            break;
        }
        let Some((size, path)) = amount(row) else {
            home.partial = true;
            continue;
        };
        let Some(name) = path
            .strip_prefix("./")
            .or_else(|| path.strip_prefix(&prefix))
        else {
            home.partial = true;
            continue;
        };
        if valid_name(name) {
            sizes.insert(name, size);
        }
    }
    for item in &mut home.entries {
        if let Some(bytes) = sizes.get(item.name.as_str()) {
            item.bytes = *bytes;
        } else {
            // GNU du omits repeated hard links. Never double-count them by
            // retaining preview block counts.
            home.partial |= item.dir;
            item.bytes = 0;
        }
    }
    home.entries
        .sort_by_key(|entry| std::cmp::Reverse(entry.bytes));
    home.dirs = home
        .entries
        .iter()
        .filter(|e| e.dir)
        .take(12)
        .map(|e| (e.bytes, e.name.clone()))
        .collect();
    home.total = total;
    home.pending = false;
    Ok(())
}

pub(super) fn linux(
    endpoint: &Endpoint,
    relative: &str,
    code: i32,
    raw: &[u8],
    stop: &AtomicBool,
    tx: &Sender<Reply<Home>>,
) -> Reply<Home> {
    let (mut home, id) = preview(endpoint, relative, code, raw)?;
    tx.send_blocking(Ok(home.clone())).map_err(|_| "已取消")?;
    // usage-v1 retains at most 1,024 children (usage::CHILDREN). For wider
    // directories it would walk the whole tree before asking us to retry du.
    for fast in ["yes", "no"] {
        if fast == "yes" && home.entries.len() > 1024 {
            continue;
        }
        let body = SIZE.replace("@PIN@", &id).replace("@FAST@", fast);
        let (code, data) = ssh(endpoint, &command(relative, &body), 190, stop)?;
        let helper = data.starts_with(b"fast\0");
        let points = data
            .strip_prefix(b"fast\0")
            .or_else(|| data.strip_prefix(b"du\0"));
        if let (0 | 1, Some(points)) = (code, points) {
            match apply_sizes(&mut home, points, code == 1) {
                Ok(()) => return Ok(home),
                Err(_) if helper => continue,
                Err(e) => return Err(e),
            }
        }
        if !helper {
            return Err(match code {
                61 => CHANGED,
                124 => "统计超过 3 分钟，已超时。",
                _ => "无法执行远程统计，请检查 GNU du。",
            }
            .into());
        }
    }
    Err(BAD.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint() -> Endpoint {
        Endpoint {
            alias: "lab".into(),
            host: "example.invalid".into(),
            user: "guest".into(),
            port: 22,
        }
    }

    #[test]
    fn rejects_traversal_and_never_interpolates_names() {
        for path in ["../a", "/tmp", "folder/.", "a//b", "a/", "a\nb", "a\0b"] {
            assert!(preview_command(path).is_err());
        }
        let path = "项目/$(echo hello) ' * ?";
        assert!(!preview_command(path).unwrap().contains(path));
    }

    #[test]
    fn preview_to_du_keeps_identity_and_counts_hard_links_once() {
        let listing = b"/home/test/data\0\
            1:2\0\
            1:3:1.1000000000\0f\0\x38\0copy\0\
            1:3:1.1000000000\0f\0\x38\0original\0\
            1:4:1.0000000000\0d\0\x38\0.hidden\0";
        let (mut page, id) = preview(&endpoint(), "data", 0, listing).unwrap();
        assert_eq!(id, "1:2");
        assert!(page.pending && !page.partial);
        assert_eq!(page.entries[0].name, ".hidden");
        assert_eq!(page.entries[0].identity, "1:4:1.0000000000");
        assert_eq!(page.entries[1].bytes, 4096);
        apply_sizes(
            &mut page,
            b"4096\t./original\0\x38\x31\x39\x32\t./.hidden\0\x31\x36\x33\x38\x34\t.\0",
            false,
        )
        .unwrap();
        assert!(!page.pending && !page.partial);
        assert_eq!(page.total, 16384);
        assert_eq!(page.entries[0].bytes, 8192);
        assert_eq!(page.entries[1].name, "original");
        assert_eq!(page.entries[2].bytes, 0);
    }

    #[test]
    fn fast_scan_is_scoped_and_invalid_names_are_not_lossy() {
        let listing = b"/home/test\0\
            1:2\0\
            1:3:1.0\0d\0\x38\0ok\0\
            1:4:1.0\0d\0\x38\0bad\xff\0\
            1:5:1.0\0d\0\x38\0../foo\0\
            1:6:1.0\0f\0\x38\0truncated";
        let (mut page, _) = preview(&endpoint(), "", 0, listing).unwrap();
        assert!(page.partial);
        assert_eq!(page.entries.len(), 1);
        assert!(apply_sizes(&mut page, b"1\t/other/home\0", false).is_err());
        let data = concat!(
            "12\t/home/test/ok\0",
            "123\t/home/test/sub/ok\0",
            "141\t/home/test\0"
        );
        apply_sizes(&mut page, data.as_bytes(), true).unwrap();
        assert_eq!(page.entries[0].bytes, 12);
        assert!(page.partial && !page.pending);
    }
}
