//! Discover concrete Host aliases. OpenSSH, not this scanner, evaluates the
//! user's authentication, conditional Match blocks and target overrides.
use super::ssh::safe_host;
use anyhow::{Context, Result, ensure};
use std::{
    collections::HashSet,
    fs,
    io::Read,
    path::{Component, Path, PathBuf},
};

fn fields(line: &str) -> Option<Vec<String>> {
    let mut result = Vec::new();
    let mut token = String::new();
    let mut quote = None;
    let mut chars = line.trim_start_matches('\u{feff}').chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\'
            && quote != Some('\'')
            && chars
                .peek()
                .is_some_and(|ch| ch.is_whitespace() || matches!(ch, '#' | '"' | '\'' | '\\'))
        {
            token.push(chars.next()?);
        } else if quote == Some(c) {
            quote = None;
        } else if quote.is_some() {
            token.push(c);
        } else if c == '\'' || c == '"' {
            quote = Some(c);
        } else if c == '#' {
            break;
        } else if c.is_whitespace()
            || (c == '=' && (result.is_empty() || (result.len() == 1 && token.is_empty())))
        {
            if !token.is_empty() {
                result.push(std::mem::take(&mut token));
            }
        } else {
            token.push(c);
        }
    }
    if !token.is_empty() {
        result.push(token);
    }
    (quote.is_none() && !result.is_empty()).then_some(result)
}

/// Match one directory component at a time. A star can only consume characters
/// in that component, and a leading dot must be requested explicitly.
fn matches_name(pattern: &str, name: &str) -> bool {
    if name.starts_with('.') && !pattern.starts_with('.') {
        return false;
    }
    let pat: Vec<_> = pattern.chars().collect();
    let text: Vec<_> = name.chars().collect();
    let (mut p, mut i) = (0, 0);
    let mut star = None;
    while i < text.len() {
        if pat.get(p) == Some(&'*') {
            p += 1;
            star = Some((p, i));
            continue;
        }
        let mut next = p + 1;
        let matched = match pat.get(p) {
            Some('?') => true,
            Some('[') if pat[next..].contains(&']') => {
                let negative = matches!(pat[next], '!' | '^');
                if negative {
                    next += 1;
                }
                let mut hit = false;
                while pat[next] != ']' {
                    let first = pat[next];
                    next += 1;
                    if pat[next] == '-' && pat[next + 1] != ']' {
                        hit |= (first..=pat[next + 1]).contains(&text[i]);
                        next += 2;
                    } else {
                        hit |= first == text[i];
                    }
                }
                next += 1;
                hit != negative
            }
            Some(ch) => *ch == text[i],
            None => false,
        };
        if matched {
            p = next;
            i += 1;
        } else if let Some((resume, at)) = star {
            p = resume;
            i = at + 1;
            star = Some((resume, i));
        } else {
            return false;
        }
    }
    pat[p..].iter().all(|ch| *ch == '*')
}

fn includes(home: &Path, pattern: &str) -> Result<Vec<PathBuf>> {
    let path = if let Some(tail) = pattern.strip_prefix("~/") {
        home.join(tail)
    } else {
        home.join(".ssh").join(pattern)
    };
    let mut paths = vec![PathBuf::new()];
    for part in path.components() {
        if let Component::Normal(name) = part
            && let Some(glob) = name.to_str()
            && glob.contains(['*', '?', '['])
        {
            let mut next = Vec::new();
            for dir in paths {
                if !dir.is_dir() {
                    continue;
                }
                for entry in fs::read_dir(dir).context("无法读取 SSH Include 目录")? {
                    let item = entry?;
                    if item
                        .file_name()
                        .to_str()
                        .is_some_and(|n| matches_name(glob, n))
                    {
                        ensure!(next.len() < 8192, "SSH Include 匹配项过多");
                        next.push(item.path());
                    }
                }
            }
            paths = next;
        } else {
            for dir in &mut paths {
                dir.push(part);
            }
        }
    }
    paths.sort();
    Ok(paths)
}

struct Config<'a> {
    home: &'a Path,
    visited: HashSet<PathBuf>,
    names: HashSet<String>,
    result: Vec<String>,
    bytes_left: usize,
}

impl Config<'_> {
    fn visit(&mut self, path: &Path, depth: usize) -> Result<()> {
        if depth > 32
            || !path.is_file()
            || !self
                .visited
                .insert(path.canonicalize().context("无法读取 SSH 配置")?)
        {
            return Ok(());
        }
        ensure!(self.visited.len() <= 8192, "SSH Include 文件过多");
        let mut bytes = Vec::new();
        fs::File::open(path)
            .context("无法打开 SSH 配置")?
            .take(self.bytes_left as u64 + 1)
            .read_to_end(&mut bytes)?;
        self.parse(&bytes, depth)
    }

    fn parse(&mut self, bytes: &[u8], depth: usize) -> Result<()> {
        self.bytes_left = self
            .bytes_left
            .checked_sub(bytes.len())
            .context("SSH 配置过大")?;
        for line in String::from_utf8_lossy(bytes).lines() {
            let Some(parts) = fields(line) else {
                continue;
            };
            if parts[0].eq_ignore_ascii_case("host") {
                for alias in &parts[1..] {
                    if safe_host(alias) && self.names.insert(alias.clone()) {
                        self.result.push(alias.clone());
                    }
                }
            } else if parts[0].eq_ignore_ascii_case("include") {
                for pattern in &parts[1..] {
                    for child in includes(self.home, pattern)? {
                        self.visit(&child, depth + 1)?;
                    }
                }
            }
        }
        Ok(())
    }
}

fn scanner(home: &Path) -> Config<'_> {
    Config {
        home,
        visited: HashSet::new(),
        names: HashSet::new(),
        result: Vec::new(),
        bytes_left: 8 * 1024 * 1024,
    }
}

/// Scan the original user directives, excluding the generated suffix even if
/// an Include glob also matches the root configuration.
pub(crate) fn aliases_from_config(home: &Path, original: &[u8]) -> Result<Vec<String>> {
    let mut config = scanner(home);
    let path = home.join(".ssh/config");
    if path.try_exists()? {
        config.visited.insert(path.canonicalize()?);
    }
    config.parse(original, 0)?;
    Ok(config.result)
}

pub(super) fn load(home: &Path) -> Result<Vec<String>> {
    let mut config = scanner(home);
    config.visit(&home.join(".ssh/config"), 0)?;
    Ok(config.result)
}

pub fn aliases() -> Result<Vec<String>> {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .context("找不到用户主目录")?;
    load(Path::new(&home))
}
