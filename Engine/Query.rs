use super::*;
#[path = "Smart.rs"]
mod smart;
use regex::{Regex, RegexBuilder};
use std::borrow::Cow;
use std::ops::Range;
use std::ops::RangeInclusive;
use windows_sys::Win32::{
    Foundation::{FILETIME, SYSTEMTIME},
    System::{
        SystemInformation::GetLocalTime,
        Time::{FileTimeToSystemTime, SystemTimeToFileTime, TzSpecificLocalTimeToSystemTime},
    },
};

fn bytes(s: &str) -> Option<u64> {
    let cut = s
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(s.len());
    let (n, unit) = s.split_at(cut);
    let scale: u64 = match unit {
        "" | "b" => 1,
        "kb" | "kib" | "k" => 1 << 10,
        "mb" | "mib" | "m" => 1 << 20,
        "gb" | "gib" | "g" => 1 << 30,
        "tb" | "tib" | "t" => 1 << 40,
        _ => return None,
    };
    let (int, frac) = n.split_once('.').unwrap_or((n, ""));
    if frac.len() > 9 || n.ends_with('.') {
        return None;
    }
    let extra = if frac.is_empty() {
        0
    } else {
        (frac.parse::<u128>().ok()? * scale as u128 / 10u128.pow(frac.len() as u32)) as u64
    };
    int.parse::<u64>()
        .ok()?
        .checked_mul(scale)?
        .checked_add(extra)
}
fn ticks(s: SYSTEMTIME) -> Option<u64> {
    let mut f = FILETIME::default();
    (unsafe { SystemTimeToFileTime(&s, &mut f) } != 0)
        .then_some((u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime))
}
fn date(s: &str) -> Option<(u64, u64)> {
    const DAY: u64 = 864_000_000_000;
    let mut local = SYSTEMTIME::default();
    unsafe { GetLocalTime(&mut local) };
    local.wHour = 0;
    local.wMinute = 0;
    local.wSecond = 0;
    local.wMilliseconds = 0;
    let (start, end) = match s {
        "today" | "yesterday" | "thisweek" => {
            let days = match s {
                "yesterday" => 1,
                "thisweek" => u64::from((local.wDayOfWeek + 6) % 7),
                _ => 0,
            };
            let start = ticks(local)? - days * DAY;
            (start, start + if s == "thisweek" { 7 * DAY } else { DAY })
        }
        "thismonth" | "thisyear" => {
            local.wDay = 1;
            if s == "thisyear" {
                local.wMonth = 1;
            }
            let start = ticks(local)?;
            if s == "thisyear" || local.wMonth == 12 {
                local.wYear += 1;
                local.wMonth = 1;
            } else {
                local.wMonth += 1;
            }
            (start, ticks(local)?)
        }
        _ => {
            let mut parts = s.split('-');
            local.wYear = parts.next()?.parse().ok()?;
            local.wMonth = parts.next()?.parse().ok()?;
            local.wDay = parts.next()?.parse().ok()?;
            if parts.next().is_some() {
                return None;
            }
            let start = ticks(local)?;
            (start, start.checked_add(DAY)?)
        }
    };
    // 分别转换两个本地午夜，避免跨夏令时时把一天固定为 24 小时。
    let utc = |t: u64| {
        let f = FILETIME {
            dwLowDateTime: t as u32,
            dwHighDateTime: (t >> 32) as u32,
        };
        let mut date = SYSTEMTIME::default();
        let mut universal = SYSTEMTIME::default();
        if unsafe { FileTimeToSystemTime(&f, &mut date) } == 0
            || unsafe { TzSpecificLocalTimeToSystemTime(std::ptr::null(), &date, &mut universal) }
                == 0
        {
            return None;
        }
        ticks(universal)
    };
    Some((utc(start)?, utc(end)?.checked_sub(1)?))
}
fn bounds(s: &str, time: bool) -> Option<RangeInclusive<u64>> {
    let value = |x: &str| {
        if time {
            date(x)
        } else {
            bytes(x).map(|n| (n, n))
        }
    };
    if let Some((a, b)) = s.split_once("..") {
        let low = if a.is_empty() { 0 } else { value(a)?.0 };
        let high = if b.is_empty() { u64::MAX } else { value(b)?.1 };
        return (low <= high && !(a.is_empty() && b.is_empty())).then_some(low..=high);
    }
    let n = s.trim_start_matches(['<', '>', '=']);
    let (lo, hi) = value(n)?;
    Some(match &s[..s.len() - n.len()] {
        "" | "=" => lo..=hi,
        ">" => hi.checked_add(1)?..=u64::MAX,
        ">=" => lo..=u64::MAX,
        "<" => 0..=lo.checked_sub(1)?,
        "<=" => 0..=hi,
        _ => return None,
    })
}

// 先按卷和类型跳过整段。每个条件组内取交集，组间取并集。
#[derive(Default)]
pub(super) struct Query([Vec<Group>; 2], pub(super) LiveFilters, Option<Prefixes>);

type Prefixes = std::sync::Arc<[String]>;

#[derive(Default)]
pub(super) struct LiveFilters {
    pub dates: Vec<(bool, RangeInclusive<u64>)>,
    pub empty: bool,
    pub duplicates: bool,
    pub content: Option<regex::bytes::Regex>,
}
impl LiveFilters {
    pub fn active(&self) -> bool {
        self.empty || self.duplicates || self.content.is_some() || !self.dates.is_empty()
    }
    // 实时条件只允许作用于整个查询。保留正文的大小写、斜杠和引号内的空格。
    fn parse(&mut self, word: &str) -> io::Result<bool> {
        let Some((op, arg)) = word.split_once(':') else {
            return Ok(false);
        };
        let bad = || {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "查询条件无效，请使用 dc:today、da:today、empty:、dupe: 或 content:关键词",
            )
        };
        match op.to_ascii_lowercase().as_str() {
            "dc" | "da" => self.dates.push((
                op.eq_ignore_ascii_case("dc"),
                bounds(&arg.to_ascii_lowercase(), true).ok_or_else(bad)?,
            )),
            "empty" if arg.is_empty() => self.empty = true,
            "dupe" if arg.is_empty() => self.duplicates = true,
            "content" if !arg.trim().is_empty() && self.content.is_none() => {
                self.content = Some(
                    regex::bytes::RegexBuilder::new(&regex::escape(arg))
                        .case_insensitive(true)
                        .size_limit(1 << 20)
                        .build()
                        .map_err(|_| bad())?,
                );
            }
            "empty" | "dupe" | "content" | "!empty" | "!dupe" | "!content" | "!dc" | "!da" => {
                return Err(bad())
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}
struct Group {
    drives: u32,
    terms: Vec<(bool, Term)>,
}
enum Term {
    Name(Box<Matcher>),
    Regex(Regex, bool),
    Pinyin(String, bool),
    Smart(Box<Matcher>, String),
    Fuzzy(Box<smart::Fuzzy>),
    Glob(Glob),
    Suffix(String),
    Extension(Vec<String>),
    Path(Box<Matcher>),
    PathGlob(Glob),
    Prefix(Prefixes),
    Property(bool, RangeInclusive<u64>),
    Directory(String),
}
impl Term {
    // 不含分隔符的路径词可逐个组件检查；其余路径词必须匹配拼接后的完整路径。
    fn uses_parent_chain(&self) -> bool {
        match self {
            Self::Path(m) => !m.finder.needle().iter().any(|b| matches!(b, b'\\' | b':')),
            Self::Directory(_) | Self::Prefix(_) => true,
            _ => false,
        }
    }
}
#[derive(Clone)]
struct Token {
    word: String,
    literal: bool,
    auto: bool,
    regex: Option<Regex>,
}

fn category(kind: &str) -> Option<&'static str> {
    match kind {
        "文档" => Some("pdf;doc;docx;xls;xlsx;ppt;pptx;txt;md;rtf;odt;csv"),
        "图片" => Some("jpg;jpeg;png;gif;bmp;webp;heic;avif;tif;tiff;svg"),
        "视频" => Some("mp4;mkv;avi;mov;webm;wmv;flv;m4v"),
        "音频" => Some("mp3;wav;flac;aac;ogg;m4a;opus"),
        "程序" => Some("exe;lnk;msi"),
        _ => None,
    }
}

// 只在明确使用“找:”时解析常用中文条件，不把普通文件名或路径改写成命令。
fn chinese_filter(text: &str) -> io::Result<String> {
    let bad = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "查询条件无效，例如 找:D盘超过1GB的视频 或 找:昨天修改的PDF",
        )
    };
    let mut rest = text.trim();
    let mut parts = Vec::new();
    if let Some((drive, tail)) = rest.split_once('盘') {
        if drive.len() != 1 || !drive.as_bytes()[0].is_ascii_alphabetic() {
            return Err(bad());
        }
        parts.push(format!("{drive}:"));
        rest = tail.trim_start();
    }
    for (word, range) in [
        ("今天", "today"),
        ("昨天", "yesterday"),
        ("本周", "thisweek"),
        ("本月", "thismonth"),
        ("今年", "thisyear"),
    ] {
        if let Some(tail) = rest.strip_prefix(word) {
            parts.push(format!("dm:{range}"));
            rest = tail
                .trim_start()
                .strip_prefix("修改")
                .unwrap_or(tail.trim_start())
                .trim_start();
            break;
        }
    }
    for (word, op) in [("超过", ">"), ("大于", ">"), ("小于", "<"), ("至少", ">=")] {
        if let Some(tail) = rest.strip_prefix(word) {
            let tail = tail.trim_start();
            let n = tail
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || *b == b'.')
                .count();
            let size = tail[..n].to_ascii_lowercase();
            bytes(&size).ok_or_else(bad)?;
            parts.push(format!("size:{op}{size}"));
            rest = tail[n..].trim_start();
            break;
        }
    }
    let kind = rest.strip_prefix('的').unwrap_or(rest).trim();
    if kind == "文件" {
        parts.push("file:".into());
    } else if let Some(ext) = category(kind) {
        parts.push(format!("ext:{ext}"));
    } else if !kind.is_empty() && kind.bytes().all(|b| b.is_ascii_alphanumeric()) {
        parts.push(format!("ext:{kind}"));
    } else {
        return Err(bad());
    }
    Ok(parts.join(" "))
}

impl Group {
    fn parse(tokens: &[Token], folder: bool) -> Option<Self> {
        let mut g = Self {
            drives: u32::MAX,
            terms: vec![],
        };
        'tokens: for Token {
            word,
            literal,
            auto,
            regex,
        } in tokens
        {
            let mut s = word.as_str();
            let neg = !*literal && s.starts_with('!') && s.len() > 1;
            if neg {
                s = &s[1..];
            }
            if !literal {
                for (prefix, kind) in [("file:", false), ("folder:", true)] {
                    if let Some(rest) = s.strip_prefix(prefix) {
                        if kind != folder {
                            if neg {
                                continue 'tokens;
                            }
                            return None;
                        }
                        if neg && rest.is_empty() {
                            return None;
                        }
                        s = rest;
                        break;
                    }
                }
                if let Some(re) = regex {
                    g.terms
                        .push((neg, Term::Regex(re.clone(), s.starts_with("case:"))));
                    continue;
                }
                if let Some(py) = s.strip_prefix("py:").or_else(|| s.strip_prefix("jp:")) {
                    if py.is_empty() {
                        return None;
                    }
                    g.terms
                        .push((neg, Term::Pinyin(py.into(), s.starts_with("jp:"))));
                    continue;
                }
                if let Some(key) = s.strip_prefix("smart:") {
                    if key.is_empty() {
                        return None;
                    }
                    g.terms
                        .push((neg, Term::Smart(Box::new(Matcher::new(key)), key.into())));
                    continue;
                }
                if let Some(key) = s.strip_prefix("fuzzy:") {
                    if key.is_empty() {
                        return None;
                    }
                    g.terms
                        .push((neg, Term::Fuzzy(Box::new(smart::Fuzzy::new(key)))));
                    continue;
                }
                if let Some(dir) = s.strip_prefix("dir:") {
                    let name = dir.trim_matches('\\');
                    if name.is_empty() {
                        return None;
                    }
                    g.terms.push((neg, Term::Directory(name.to_owned())));
                    continue;
                }
                if let Some(value) = s.strip_prefix("size:").or_else(|| s.strip_prefix("dm:")) {
                    let time = s.starts_with("dm:");
                    let range = bounds(value, time)?;
                    if folder {
                        if neg {
                            continue;
                        }
                        return None;
                    }
                    g.terms.push((neg, Term::Property(time, range)));
                    continue;
                }
                if let Some(ext) = s
                    .strip_prefix("ext:")
                    .or_else(|| s.strip_prefix("kind:").and_then(category))
                {
                    if folder {
                        if neg {
                            continue;
                        }
                        return None;
                    }
                    let suffixes = ext
                        .split(';')
                        .map(|x| x.trim_start_matches('.'))
                        .filter(|x| !x.is_empty() && !x.contains('.'))
                        .map(|x| format!(".{x}"))
                        .collect();
                    g.terms.push((neg, Term::Extension(suffixes)));
                    continue;
                }
            }
            let path = s.strip_prefix("path:");
            if path == Some("") {
                return None;
            }
            s = path.unwrap_or(s);
            if s.as_bytes().get(1) == Some(&b':') && s.as_bytes()[0].is_ascii_alphabetic() {
                let bit = drive_bit(s.as_bytes()[0] as char);
                if !neg {
                    g.drives &= bit;
                }
                if s.len() == 2 || &s[2..] == "\\" {
                    if neg {
                        g.drives &= !bit;
                    }
                    continue;
                }
                if !neg && !s[2..].starts_with('\\') {
                    s = &s[2..];
                }
            }
            if s.is_empty() {
                continue;
            }
            let wild = s.contains(['*', '?']);
            let term = if path.is_some() || s.contains('\\') {
                if wild {
                    Term::PathGlob(Glob::new(s))
                } else if s.as_bytes().get(1) == Some(&b':') && s.ends_with('\\') {
                    Term::Prefix([s.to_owned()].into())
                } else {
                    Term::Path(Box::new(Matcher::new(s)))
                }
            } else if *auto
                && !neg
                && !literal
                && s.len() >= 2
                && s.bytes().all(|c| c.is_ascii_alphabetic())
            {
                Term::Smart(Box::new(Matcher::new(s)), s.to_owned())
            } else if let Some(suffix) = s.strip_prefix('*').filter(|x| !x.contains(['*', '?'])) {
                Term::Suffix(suffix.to_owned())
            } else if wild {
                Term::Glob(Glob::new(s))
            } else {
                Term::Name(Box::new(Matcher::new(s)))
            };
            g.terms.push((neg, term));
        }
        // 文件名和扩展名先筛掉不匹配项，再按需展开父链。
        g.terms.sort_by_key(|(_, t)| {
            matches!(
                t,
                Term::Path(..)
                    | Term::PathGlob(..)
                    | Term::Prefix(..)
                    | Term::Directory(..)
                    | Term::Smart(..)
                    | Term::Fuzzy(..)
                    | Term::Pinyin(..)
                    | Term::Regex(..)
            )
        });
        (g.drives != 0).then_some(g)
    }
}
pub(super) fn drive_bit(c: char) -> u32 {
    1 << (c.to_ascii_uppercase() as u8 - b'A')
}

// 保留表达式的大小写、转义和斜杠。分组展开前只编译一次。
fn parse_token(word: &str, literal: bool, auto: bool, patterns: &mut usize) -> io::Result<Token> {
    let lower = word.to_ascii_lowercase();
    let text = lower.strip_prefix('!').unwrap_or(&lower);
    let text = text
        .strip_prefix("file:")
        .or_else(|| text.strip_prefix("folder:"))
        .unwrap_or(text);
    let modifier = ["regex:", "case:", "whole:"]
        .into_iter()
        .find(|p| !literal && text.starts_with(p));
    if let Some(prefix) = modifier {
        let raw = &word[word.len() - text.len() + prefix.len()..];
        let pattern = match prefix {
            "case:" => regex::escape(raw),
            "whole:" => format!(r"\b{}\b", regex::escape(raw)),
            _ => raw.to_owned(),
        };
        *patterns += 1;
        if raw.is_empty() || *patterns > 4 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "正则表达式、大小写或整词条件不能为空，合计最多 4 个",
            ));
        }
        let re = RegexBuilder::new(&pattern)
            .case_insensitive(prefix != "case:")
            .size_limit(1 << 20)
            .dfa_size_limit(1 << 20)
            .build()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "正则表达式无效或过于复杂"))?;
        Ok(Token {
            word: lower,
            literal: false,
            auto: false,
            regex: Some(re),
        })
    } else {
        let word = word
            .chars()
            .flat_map(char::to_lowercase)
            .map(|ch| if ch == '/' { '\\' } else { ch })
            .collect();
        Ok(Token {
            word,
            literal,
            auto,
            regex: None,
        })
    }
}
impl Query {
    pub(super) fn new(input: &str) -> io::Result<Self> {
        let input = input.trim();
        let (auto, input) = input
            .strip_prefix("auto: ")
            .map_or((false, input), |s| (true, s.trim_start()));
        let (filter, input) = match input.split_once(' ') {
            Some((header, rest)) if header.strip_prefix("filter:").and_then(category).is_some() => {
                (header.strip_prefix("filter:"), rest.trim_start())
            }
            _ => (None, input),
        };
        let translated = input.strip_prefix("找:").map(chinese_filter).transpose()?;
        let input = translated.as_deref().unwrap_or(input);
        let mut groups = [vec![], vec![]];
        let mut live = LiveFilters::default();
        let mut alternatives: Vec<Vec<Token>> = vec![];
        let mut current: Vec<Vec<Token>> = vec![vec![]];
        let mut stack = Vec::new();
        let mut grouped = false;
        let bad_group = || {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "查询分组无效或过多，请用空格分隔 < 和 >，最多嵌套 4 层、展开 32 组",
            )
        };
        let mut word = String::new();
        let (mut quoted, mut literal) = (false, false);
        let mut patterns = 0;
        let mut has_quotes = false;
        for c in input.trim().chars().chain(['\0']) {
            if c == '"' {
                if word.is_empty() {
                    literal = true;
                }
                has_quotes = true;
                quoted = !quoted;
            } else if c == '\0' || (!quoted && (c.is_whitespace() || c == '|')) {
                if !word.is_empty() {
                    if !literal && word == "<" {
                        grouped = true;
                        if stack.len() >= 4 {
                            return Err(bad_group());
                        }
                        stack.push((
                            std::mem::take(&mut alternatives),
                            std::mem::replace(&mut current, vec![vec![]]),
                        ));
                    } else if !literal && word == ">" {
                        let Some((outer, prefixes)) = stack.pop() else {
                            return Err(bad_group());
                        };
                        alternatives.append(&mut current);
                        if alternatives.iter().any(Vec::is_empty)
                            || prefixes.len() * alternatives.len() + outer.len() > 32
                        {
                            return Err(bad_group());
                        }
                        for prefix in prefixes {
                            for terms in &alternatives {
                                current.push(prefix.iter().chain(terms).cloned().collect());
                            }
                        }
                        alternatives = outer;
                    } else if !literal && live.parse(&word)? {
                        if !stack.is_empty() {
                            return Err(io::Error::other("查询条件中的实时筛选请放在分组外"));
                        }
                    } else {
                        let token =
                            parse_token(&word, literal, auto && !has_quotes, &mut patterns)?;
                        for terms in &mut current {
                            terms.push(token.clone());
                        }
                    }
                    word.clear();
                }
                literal = false;
                has_quotes = false;
                if c == '|' {
                    if !stack.is_empty()
                        && (current.iter().any(Vec::is_empty)
                            || alternatives.len() + current.len() >= 32)
                    {
                        return Err(bad_group());
                    }
                    alternatives.append(&mut current);
                    current.push(vec![]);
                }
            } else {
                word.push(c);
            }
        }
        if !stack.is_empty() || (alternatives.len() + current.len() > 32 && grouped) {
            return Err(bad_group());
        }
        alternatives.append(&mut current);
        if live.active() {
            if alternatives.len() != 1
                || quoted
                || (live.empty && (live.duplicates || live.content.is_some()))
            {
                return Err(io::Error::other(
                    "查询条件中的实时筛选不支持或运算、未闭合引号或冲突的类型",
                ));
            }
            let target = if live.empty {
                "folder:"
            } else if live.duplicates || live.content.is_some() {
                "file:"
            } else {
                ""
            };
            if !target.is_empty() || alternatives[0].is_empty() {
                alternatives[0].push(parse_token(target, false, false, &mut patterns)?);
            }
        }
        for tokens in alternatives.iter_mut().filter(|x| !x.is_empty()) {
            if let Some(kind) = filter {
                tokens.push(Token {
                    word: format!("kind:{kind}"),
                    literal: false,
                    auto: false,
                    regex: None,
                });
            }
            for (kind, group) in groups.iter_mut().enumerate() {
                if let Some(g) = Group::parse(tokens, kind == 1) {
                    group.push(g);
                }
            }
        }
        Ok(Self(groups, live, None))
    }
    // 解析后的文件分组已包含盘符交集、排除项和自然语言展开结果。
    pub(super) fn property_drives(&self) -> u32 {
        self.0[0]
            .iter()
            .filter(|g| g.terms.iter().any(|(_, t)| matches!(t, Term::Property(..))))
            .fold(0, |mask, g| mask | g.drives)
    }
    pub(super) fn has_name_terms(&self) -> bool {
        self.0.iter().flatten().any(|group| {
            group.terms.iter().any(|(neg, term)| {
                !neg && matches!(
                    term,
                    Term::Name(_) | Term::Smart(..) | Term::Pinyin(..) | Term::Fuzzy(_)
                )
            })
        })
    }

    // 侧栏的多个根目录取并集，再与每个查询分组相交。只选盘符时不展开父链。
    pub(super) fn scoped(input: &str, roots: &[String]) -> io::Result<Self> {
        if roots.is_empty() {
            return Self::new(input);
        }
        let mut query = Self::new(if input.trim().is_empty() {
            "file: | folder:"
        } else {
            input
        })?;
        let mut drives = 0;
        let mut prefixes = Vec::new();
        for path in roots {
            if !path.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
                || !path.get(1..).is_some_and(|s| s.starts_with(":\\"))
                || path[3..].contains(['*', '?', ':', '/', '"', '<', '>', '|'])
                || path.chars().any(char::is_control)
                || path[3..].split('\\').any(|part| matches!(part, "." | ".."))
            {
                return Err(invalid());
            }
            drives |= drive_bit(path.as_bytes()[0] as char);
            let mut prefix: String = path
                .trim_end_matches('\\')
                .chars()
                .flat_map(char::to_lowercase)
                .collect();
            prefix.push('\\');
            prefixes.push(prefix);
        }
        let prefixes: Prefixes = prefixes.into();
        for group in query.0.iter_mut().flatten() {
            group.drives &= drives;
            if prefixes.len() > 1 || prefixes[0].len() > 3 {
                group.terms.push((false, Term::Prefix(prefixes.clone())));
            }
        }
        if prefixes.iter().all(|p| p.len() > 3) {
            query.2 = Some(prefixes);
        }
        Ok(query)
    }

    // 全局排除作用于每个或分组，路径按字面处理，不拼入用户的正则或引号表达式。
    pub(super) fn exclude(&mut self, folders: &[String]) -> io::Result<()> {
        for path in folders {
            if path.chars().any(char::is_control) {
                return Err(invalid());
            }
            if !path.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
                || !path.get(1..).is_some_and(|s| s.starts_with(":\\"))
                || path.contains(['*', '?'])
            {
                return Err(invalid());
            }
            let prefix: std::sync::Arc<[String]> =
                [format!("{}\\", path.trim_end_matches('\\').to_lowercase())].into();
            for group in self.0.iter_mut().flatten() {
                group.terms.push((true, Term::Prefix(prefix.clone())));
            }
        }
        Ok(())
    }

    // 只有已核验且进入视口的行才需要高亮。WPF 的字符索引按 UTF-16 计数。
    pub(super) fn highlights(
        &self,
        v: &Volume,
        node: &Entry,
        slot: usize,
        folder: bool,
    ) -> Vec<[usize; 2]> {
        let name = node.name.get(&v.names);
        let normalized = fold(name);
        let mut scan = self.scan(v, folder);
        // 高亮逐组复查，原分组下标和单个父链条件的缓存不适用于其他组。
        scan.parent_term = None;
        let groups = std::mem::take(&mut scan.groups);
        let mut result = Vec::new();
        let mut marks = Vec::new();
        for &group in &groups {
            if groups.len() > 1 {
                scan.groups.clear();
                scan.groups.push(group);
                if scan.combined(node, slot, None).is_none() {
                    continue;
                }
            }
            for (negative, term) in &group.terms {
                if *negative {
                    continue;
                }
                marks.clear();
                let mut original = false;
                match term {
                    Term::Name(m) | Term::Path(m) => {
                        let key = std::str::from_utf8(m.finder.needle()).unwrap();
                        literal_spans(
                            &normalized,
                            key.rsplit('\\').next().unwrap_or_default(),
                            &mut marks,
                        );
                    }
                    Term::Regex(re, _) => {
                        original = true;
                        marks.extend(re.find_iter(name).map(|m| m.range()));
                    }
                    Term::Smart(m, key) => {
                        if m.rank(node.name, &v.names).is_some() {
                            literal_spans(&normalized, key, &mut marks);
                        } else if let Some(span) = scan.phonetic.find(name, key, false) {
                            original = true;
                            marks.push(span);
                        }
                    }
                    Term::Pinyin(key, initials) => {
                        original = true;
                        if let Some(span) = scan.phonetic.find(name, key, *initials) {
                            marks.push(span);
                        }
                    }
                    Term::Fuzzy(f) => {
                        f.find(&normalized, Some(&mut marks));
                    }
                    Term::Glob(s) => {
                        for key in s.pattern.split(['*', '?']) {
                            literal_spans(&normalized, key, &mut marks)
                        }
                    }
                    Term::Suffix(s) => {
                        marks.push(normalized.len().saturating_sub(s.len())..normalized.len())
                    }
                    Term::Extension(suffixes) => {
                        if let Some(n) = extension_len(node.name, &v.names, suffixes) {
                            marks.push(normalized.len() - n..normalized.len());
                        }
                    }
                    _ => continue,
                }
                for range in &marks {
                    if range.is_empty() {
                        continue;
                    }
                    let (mut start, mut end) = (range.start, range.end);
                    if !name.is_ascii() {
                        let mut byte = 0;
                        start = 0;
                        end = 0;
                        for ch in name.chars() {
                            if byte >= range.end {
                                break;
                            }
                            byte += if original {
                                ch.len_utf8()
                            } else {
                                ch.to_lowercase().map(char::len_utf8).sum()
                            };
                            if byte <= range.start {
                                start += ch.len_utf16();
                            }
                            end += ch.len_utf16();
                        }
                    }
                    if start < end {
                        result.push([start, end]);
                    }
                }
            }
        }
        result.sort_unstable();
        let mut merged: Vec<[usize; 2]> = Vec::new();
        for [start, end] in result {
            if let Some([_, last]) = merged.last_mut().filter(|pair| pair[1] >= start) {
                *last = (*last).max(end);
            } else {
                merged.push([start, end]);
            }
        }
        merged
    }
    pub(super) fn sections<'a>(&self, v: &'a Volume) -> impl Iterator<Item = (u32, &'a [Row])> {
        let selected = self
            .0
            .each_ref()
            .map(|groups| groups.iter().any(|g| g.drives & drive_bit(v.letter) != 0));
        [(0, v.rows.as_slice()), (FOLDER, v.folders.as_slice())]
            .into_iter()
            .filter(move |(flag, _)| selected[(*flag != 0) as usize])
    }
    pub(super) fn scan<'a>(&'a self, v: &'a Volume, folder: bool) -> Scan<'a> {
        let groups: Vec<_> = self.0[folder as usize]
            .iter()
            .filter(|g| g.drives & drive_bit(v.letter) != 0)
            .collect();
        let simple = match groups.as_slice() {
            [g] => match g.terms.as_slice() {
                [(false, term)]
                    if matches!(
                        term,
                        Term::Name(_) | Term::Fuzzy(_) | Term::Suffix(_) | Term::Extension(_)
                    ) || term.uses_parent_chain() =>
                {
                    Some(term)
                }
                _ => None,
            },
            _ => None,
        };
        // 只缓存一个父目录条件。位置候选生成也使用父链缓存，不能混用两种判定。
        let parent_term = if simple.is_none() && self.2.is_none() {
            groups.iter().enumerate().find_map(|(i, g)| {
                g.terms
                    .iter()
                    .position(|(_, term)| term.uses_parent_chain())
                    .map(|j| (i, j))
            })
        } else {
            None
        };
        Scan {
            folder,
            v,
            groups,
            simple,
            parent_term,
            regexes: None,
            roots: self.2.as_ref(),
            path: PathBuffer::default(),
            phonetic: smart::Phonetic::default(),
            parents: Vec::new(),
            chain: Vec::new(),
        }
    }
}
// 位置只记筛选权限之前的段内槽号，复用时仍按当前行重新匹配和核验。
#[derive(Default)]
pub(super) enum LocationPart {
    #[default]
    Cold,
    Sparse(Vec<u16>),
    Dense(Box<[u64]>),
}

struct LocationSlots {
    roots: Prefixes,
    parts: [Vec<LocationPart>; 2],
}

// 固定段边界，避免增加几个文件就改变后面所有段的起点。
pub(super) const LOCATION_SEGMENT: usize = 16_384;
#[derive(Default)]
pub(super) struct LocationChanges {
    generation: Generation,
    ends: [Vec<usize>; 2],
    pub(super) folder_order: std::sync::OnceLock<Vec<u32>>,
}

impl Volume {
    pub(super) fn directory_generation(&self) -> u64 {
        self.location_changes
            .get_or_init(Default::default)
            .generation
            .0
    }
    pub(super) fn location_changed(&mut self, slot: usize) {
        self.record_name_change(slot, false);
    }
    pub(super) fn directory_changed(&mut self, slot: usize) {
        self.record_name_change(slot, true);
    }
    fn record_name_change(&mut self, slot: usize, folder: bool) {
        let Some(changes) = self.location_changes.get_mut() else {
            return;
        };
        // 父目录改名会改变任意子树的位置，但只改变一个目录段的末级名称。
        if folder {
            changes.generation = Generation::default();
            changes.folder_order.take();
        }
        let ends = &mut changes.ends[folder as usize];
        let part = slot / LOCATION_SEGMENT;
        if ends.len() <= part {
            ends.resize(part + 1, 0);
        }
        ends[part] = self.names.len();
    }
}

#[derive(Default)]
pub(super) struct LocationCache {
    generation: u64,
    end: usize,
    recent: Vec<LocationSlots>,
}

impl LocationCache {
    pub(super) fn prepare(
        &mut self,
        v: &Volume,
        query: &Query,
    ) -> Option<&mut [Vec<LocationPart>; 2]> {
        let roots = query.2.as_ref()?;
        query.sections(v).next()?;
        // 各查询会话独立追踪进度。删除只留下空槽，复用或改名时才追加名称并标记所在段。
        let changes = v.location_changes.get_or_init(Default::default);
        if self.generation != changes.generation.0 {
            self.recent.clear();
            self.generation = changes.generation.0;
        } else if self.end != v.names.len() {
            for (n, &end) in changes.ends[0].iter().enumerate() {
                if end > self.end {
                    for entry in &mut self.recent {
                        if let Some(part) = entry.parts[0].get_mut(n) {
                            *part = LocationPart::Cold;
                        }
                    }
                }
            }
        }
        self.end = v.names.len();
        let i = self.recent.iter().position(|entry| &entry.roots == roots);
        if let Some(i) = i {
            self.recent[..=i].rotate_right(1);
        } else {
            // 小目录可轮换十六组。旧组的槽号合计最多保留 256 KiB。
            let mut remaining = 256 * 1024;
            let mut keep = 0;
            for entry in self.recent.iter().take(15) {
                let bytes = entry
                    .parts
                    .iter()
                    .flatten()
                    .map(|part| match part {
                        LocationPart::Sparse(slots) => slots.capacity() * size_of::<u16>(),
                        LocationPart::Dense(bits) => size_of_val(&**bits),
                        LocationPart::Cold => 0,
                    })
                    .sum::<usize>();
                if bytes > remaining {
                    break;
                }
                remaining -= bytes;
                keep += 1;
            }
            self.recent.truncate(keep);
            self.recent.insert(
                0,
                LocationSlots {
                    roots: roots.clone(),
                    parts: Default::default(),
                },
            );
        }
        let entry = &mut self.recent[0];
        for (flag, rows) in query.sections(v) {
            let parts = &mut entry.parts[(flag != 0) as usize];
            parts.resize_with(rows.len().div_ceil(LOCATION_SEGMENT), LocationPart::default);
        }
        Some(&mut entry.parts)
    }
}

// 每卷分别保留四组文件、目录条件。位图仅表示查询命中，不保存权限和索引范围。
#[derive(Default)]
pub(super) struct NameCache {
    pub(super) locations: LocationCache,
    pub(super) matches: [MatchCache; 2],
}
#[derive(Default)]
pub(super) struct MatchCache {
    generation: u64,
    end: usize,
    recent: Vec<(MatchKey, Vec<MatchPart>)>,
}

#[derive(Default)]
struct MatchPart {
    attrs: u64,
    ranks: Option<RankBits>,
}

// 正则构建器的大小写选项不在 as_str 中。路径条件还依赖整个卷的父链版本。
#[derive(PartialEq)]
enum MatchKey {
    Literal(Vec<u8>),
    Regex(String, bool),
    Pinyin(String, bool),
    Smart(String),
    Fuzzy(String),
    Glob(String),
    Suffix(String),
    Extensions(Vec<String>),
    Path(Vec<u8>, u64),
    PathGlob(String, u64),
    Prefix(Prefixes, u64),
    Directory(String, u64),
    Property(bool, RangeInclusive<u64>),
    Groups(Vec<Vec<(bool, MatchKey)>>),
}
impl MatchKey {
    fn term(t: &Term, v: &Volume) -> Self {
        match t {
            Term::Name(m) => Self::Literal(m.finder.needle().to_vec()),
            Term::Regex(re, case) => Self::Regex(re.as_str().to_owned(), *case),
            Term::Pinyin(q, initials) => Self::Pinyin(q.clone(), *initials),
            Term::Smart(_, q) => Self::Smart(q.clone()),
            Term::Fuzzy(f) => Self::Fuzzy(f.key.clone()),
            Term::Glob(s) => Self::Glob(s.pattern.clone()),
            Term::Suffix(s) => Self::Suffix(s.clone()),
            Term::Extension(list) => Self::Extensions(list.clone()),
            Term::Path(m) => Self::Path(m.finder.needle().to_vec(), v.directory_generation()),
            Term::PathGlob(s) => Self::PathGlob(s.pattern.clone(), v.directory_generation()),
            Term::Directory(d) => Self::Directory(d.clone(), v.directory_generation()),
            Term::Prefix(p) => Self::Prefix(p.clone(), v.directory_generation()),
            Term::Property(time, range) => Self::Property(*time, range.clone()),
        }
    }
    fn for_scan(scan: &Scan<'_>) -> Option<Self> {
        if let [g] = scan.groups.as_slice() {
            match g.terms.as_slice() {
                [] => return None,
                [(false, t)] => return Some(Self::term(t, scan.v)),
                _ => (),
            }
        }
        // 卷和文件类型已筛选过分组。保留“或”的边界和否定标记，缓存该行的最终最佳等级。
        let mut groups = Vec::with_capacity(scan.groups.len());
        for g in &scan.groups {
            let mut terms = Vec::with_capacity(g.terms.len());
            for (neg, term) in &g.terms {
                terms.push((*neg, Self::term(term, scan.v)));
            }
            groups.push(terms);
        }
        Some(Self::Groups(groups))
    }
    fn prefix_len(&self, shorter: &Self) -> Option<usize> {
        match (self, shorter) {
            (Self::Literal(a), Self::Literal(b)) if a.starts_with(b) => Some(b.len()),
            // 只有单组中必需的正向名称词才可以缩小候选范围。
            (Self::Groups(groups), Self::Literal(_)) if groups.len() == 1 => groups[0]
                .iter()
                .filter(|(neg, _)| !neg)
                .find_map(|(_, term)| term.prefix_len(shorter)),
            _ => None,
        }
    }
}

#[derive(Default)]
pub(super) struct RankBits([Vec<u64>; RANKS]);
pub(super) struct NameHint<'a> {
    part: &'a mut Option<RankBits>,
    prefix: Option<&'a RankBits>,
}

impl RankBits {
    fn build(
        rows: &[Row],
        prefix: Option<&Self>,
        mut rank: impl FnMut(usize, &Entry) -> Option<usize>,
    ) -> Self {
        let mut ranks = Self::default();
        let mut classify = |i: usize| {
            let node = &rows[i].node;
            if node.name.len() == 0 {
                return;
            }
            if let Some(rank) = rank(i, node) {
                let bits = &mut ranks.0[rank];
                if bits.is_empty() {
                    bits.resize(rows.len().div_ceil(64), 0);
                }
                bits[i / 64] |= 1 << (i % 64);
            }
        };
        // 长词可以排除前缀未命中项，仍需重新区分完整、前缀、子串等等级。
        if let Some(prefix) = prefix {
            prefix.visit(|i, _| classify(i));
        } else {
            (0..rows.len()).for_each(classify);
        }
        ranks
    }

    fn visit(&self, mut hit: impl FnMut(usize, usize)) {
        for (rank, bits) in self.0.iter().enumerate() {
            for (block, &word) in bits.iter().enumerate() {
                let mut word = word;
                while word != 0 {
                    hit(block * 64 + word.trailing_zeros() as usize, rank);
                    word &= word - 1;
                }
            }
        }
    }
}

impl MatchCache {
    pub(super) fn prepare(
        &mut self,
        v: &Volume,
        query: &Query,
        folder: bool,
        len: usize,
    ) -> Option<impl Iterator<Item = NameHint<'_>>> {
        let word = MatchKey::for_scan(&query.scan(v, folder))?;
        let attrs = (!folder && query.property_drives() & drive_bit(v.letter) != 0)
            .then(|| v.catalog.attrs.segments());
        let changes = v.location_changes.get_or_init(Default::default);
        if self.generation != v.generation.0 {
            self.generation = v.generation.0;
            self.recent.clear();
        } else if self.end != v.names.len() {
            // 各会话分别追踪名称池边界。删除时跳过空槽，改名、复用或追加后重算所在段。
            for (n, &end) in changes.ends[folder as usize].iter().enumerate() {
                if end > self.end {
                    for (_, parts) in &mut self.recent {
                        if let Some(part) = parts.get_mut(n) {
                            part.ranks = None;
                        }
                    }
                }
            }
        }
        self.end = v.names.len();
        if let Some(i) = self.recent.iter().position(|r| r.0 == word) {
            self.recent[..=i].rotate_right(1);
        } else {
            self.recent.truncate(3);
            self.recent.insert(0, (word, Vec::new()));
        }
        let ((word, parts), older) = self.recent.split_first_mut()?;
        parts.resize_with(len.div_ceil(LOCATION_SEGMENT), Default::default);
        let prefix = older
            .iter()
            .filter_map(|(k, parts)| Some((word.prefix_len(k)?, parts)))
            .max_by_key(|r| r.0);
        if let Some(epochs) = attrs {
            for (part, &epoch) in parts.iter_mut().zip(epochs) {
                if part.attrs != epoch {
                    part.attrs = epoch;
                    part.ranks = None;
                }
            }
        }
        Some(parts.iter_mut().enumerate().map(move |(i, part)| NameHint {
            part: &mut part.ranks,
            prefix: prefix.and_then(|(_, parts)| parts.get(i)?.ranks.as_ref()),
        }))
    }
}
pub(super) struct Scan<'a> {
    folder: bool,
    v: &'a Volume,
    groups: Vec<&'a Group>,
    simple: Option<&'a Term>,
    parent_term: Option<(usize, usize)>,
    regexes: Option<Vec<Vec<Option<Regex>>>>,
    roots: Option<&'a Prefixes>,
    path: PathBuffer,
    phonetic: smart::Phonetic,
    parents: Vec<(u64, Option<bool>)>,
    chain: Vec<(u64, Name)>,
}

// 同一段常有多个文件共享父目录。缓冲只活到本段扫描结束。
#[derive(Default)]
struct PathBuffer {
    parent: Option<u64>,
    parts: Vec<Name>,
    text: String,
    prefix: usize,
}
impl PathBuffer {
    fn parent_path(&mut self, v: &Volume, entry: &Entry) -> Option<&str> {
        if self.parent != Some(entry.parent) {
            self.parent = None;
            let mut at = entry.parent;
            self.parts.clear();
            while at & 0xffff_ffff_ffff != 5 {
                if self.parts.len() >= v.dirs.len().min(16384) {
                    return None;
                }
                let dir = v.directory(at)?;
                self.parts.push(dir.name);
                at = dir.parent;
            }
            self.text.clear();
            self.text.push(v.letter.to_ascii_lowercase());
            self.text.push_str(":\\");
            for n in self.parts.iter().rev() {
                self.text.push_str(&n.folded(&v.names));
                self.text.push('\\');
            }
            self.prefix = self.text.len();
            self.parent = Some(entry.parent);
        }
        Some(&self.text[..self.prefix])
    }
    fn full(&mut self, v: &Volume, entry: &Entry) -> Option<&str> {
        self.parent_path(v, entry)?;
        self.text.truncate(self.prefix);
        self.text.push_str(&entry.name.folded(&v.names));
        Some(&self.text)
    }
}
fn matches_parent(path: &str, prefixes: &[String]) -> bool {
    prefixes.iter().any(|prefix| {
        path.as_bytes()
            .get(..prefix.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(prefix.as_bytes()))
    })
}

fn fold(s: &str) -> Cow<'_, str> {
    if s.is_ascii() {
        Cow::Borrowed(s)
    } else {
        Cow::Owned(s.chars().flat_map(char::to_lowercase).collect())
    }
}

// 只在文件名含需折叠的非 ASCII 字符时转换，常用扩展名从末尾直接比较。
#[inline]
fn suffix_matches(name: Name, pool: &str, suffix: &str) -> bool {
    let original = name.folded(pool);
    original.len() >= suffix.len()
        && original.as_bytes()[original.len() - suffix.len()..]
            .eq_ignore_ascii_case(suffix.as_bytes())
}

// 扩展名条件不含中间的点。多种后缀只定位一次末尾分隔符，也只折叠一次非 ASCII 名称。
fn extension_len(name: Name, pool: &str, suffixes: &[String]) -> Option<usize> {
    if let [s] = suffixes {
        return suffix_matches(name, pool, s).then_some(s.len());
    }
    let lower = name.folded(pool);
    let bytes = lower.as_bytes();
    let ext = &bytes[memchr::memrchr(b'.', bytes)?..];
    suffixes
        .iter()
        .any(|s| ext.eq_ignore_ascii_case(s.as_bytes()))
        .then_some(ext.len())
}

// 未知属性既不满足正向条件，也不满足否定条件。
#[inline]
fn property_matches(
    (size, modified): (i64, u64),
    time: bool,
    range: &RangeInclusive<u64>,
) -> Option<bool> {
    (modified != 0 && (time || size >= 0))
        .then(|| range.contains(&if time { modified } else { size as u64 }))
}

fn literal_spans(name: &str, key: &str, marks: &mut Vec<Range<usize>>) {
    if key.is_empty() {
        return;
    }
    for (i, _) in name.char_indices() {
        if name
            .get(i..i + key.len())
            .is_some_and(|s| s.eq_ignore_ascii_case(key))
        {
            marks.push(i..i + key.len());
        }
    }
}

const PARENT_SLOTS: usize = 1024;
impl Scan<'_> {
    // 只回溯到已知祖先，保留原有的缺失父项、环和过深目录保护。
    fn parent_chain(&mut self, mut at: u64) -> Option<(u64, Option<bool>)> {
        self.chain.clear();
        loop {
            let (id, cached) = self.parents[at as usize % PARENT_SLOTS];
            if id == at && cached.is_some() {
                return Some((at, cached));
            }
            if at & 0xffff_ffff_ffff == 5 {
                return Some((at, None));
            }
            if self.chain.len() >= self.v.dirs.len().min(16384) {
                return None;
            }
            let d = self.v.directory(at)?;
            self.chain.push((at, d.name));
            at = d.parent;
        }
    }
    // 侧栏根目录按完整组件比较。一旦进入目标或偏离所有根，整棵子树的归属就已确定。
    fn in_scope(&mut self, parent: u64, roots: &[Vec<&str>]) -> bool {
        let Some((_, inherited)) = self.parent_chain(parent) else {
            return false;
        };
        let mut depth = 0;
        let found = inherited.unwrap_or_else(|| {
            for root in roots {
                let matched = self
                    .chain
                    .iter()
                    .rev()
                    .zip(root)
                    .take_while(|((_, name), part)| {
                        name.folded(&self.v.names).eq_ignore_ascii_case(part)
                    })
                    .count();
                if matched == root.len() {
                    depth = matched;
                    return true;
                }
                // 只匹配了根的前几级时，不能把共同祖先记为不命中。
                depth = depth.max(matched + 1);
            }
            false
        });
        for &(id, _) in self.chain.iter().rev().skip(depth.saturating_sub(1)) {
            self.parents[id as usize % PARENT_SLOTS] = (id, Some(found));
        }
        found
    }
    // 只用于单个目录条件，按完整父编号校验命中，冲突时重算。缓存不跨卷、不跨查询。
    fn parent_match(&mut self, node: &Entry, term: &Term) -> Option<bool> {
        if self.parents.is_empty() {
            self.parents.resize(PARENT_SLOTS, (0, None));
        }
        let cell = &mut self.parents[node.parent as usize % PARENT_SLOTS];
        if cell.0 == node.parent && cell.1.is_some() {
            return cell.1;
        }
        if let Term::Prefix(prefixes) = term {
            let found = matches_parent(self.path.parent_path(self.v, node)?, prefixes);
            *cell = (node.parent, Some(found));
            return Some(found);
        }
        let (at, cached) = self.parent_chain(node.parent)?;
        let mut found = cached.unwrap_or_else(|| {
            let drive = [self.v.letter as u8, b':'];
            match term {
                Term::Directory(dir) => drive.eq_ignore_ascii_case(dir.as_bytes()),
                Term::Path(m) => m.rank_bytes(&drive).is_some(),
                _ => unreachable!(),
            }
        });
        self.parents[at as usize % PARENT_SLOTS] = (at, Some(found));
        for &(id, name) in self.chain.iter().rev() {
            found |= match term {
                Term::Directory(dir) => name.folded(&self.v.names).eq_ignore_ascii_case(dir),
                Term::Path(m) => m.rank(name, &self.v.names).is_some(),
                _ => unreachable!(),
            };
            self.parents[id as usize % PARENT_SLOTS] = (id, Some(found));
        }
        Some(found)
    }
    // 热查询以单个名称为主，扫描前分派一次，避免每行都判断是否为拼音或目录表达式。
    pub(super) fn visit(
        &mut self,
        rows: &[Row],
        offset: usize,
        hints: Option<NameHint<'_>>,
        location: Option<&mut LocationPart>,
        mut hit: impl FnMut(usize, &Row, usize),
    ) {
        // 并行分段各自持有正则匹配缓冲。单行复核和高亮直接使用查询本身的正则。
        self.regexes = Some(Vec::new());
        if let Some(part) = location {
            let mut check = |i: usize| {
                let row = &rows[i];
                if let Some(rank) = self.rank(&row.node, offset + i) {
                    hit(i, row, rank);
                }
            };
            match part {
                LocationPart::Sparse(slots) => {
                    for &slot in slots.iter() {
                        check(slot as usize);
                    }
                }
                LocationPart::Dense(bits) => {
                    for (block, &word) in bits.iter().enumerate() {
                        let mut word = word;
                        while word != 0 {
                            check(block * 64 + word.trailing_zeros() as usize);
                            word &= word - 1;
                        }
                    }
                }
                LocationPart::Cold => {
                    // 只按侧栏根目录收集。关键词、排除项、服务范围和权限都可能在下一次改变。
                    let roots: Vec<Vec<_>> = self
                        .roots
                        .unwrap()
                        .iter()
                        .filter(|s| s.as_bytes()[0].eq_ignore_ascii_case(&(self.v.letter as u8)))
                        .map(|s| s[3..].split_terminator('\\').collect())
                        .collect();
                    self.parents.resize(PARENT_SLOTS, (0, None));
                    let mut slots = Vec::new();
                    for (i, row) in rows.iter().enumerate() {
                        if row.node.name.len() == 0 || !self.in_scope(row.node.parent, &roots) {
                            continue;
                        }
                        slots.push(i as u16);
                        if let Some(rank) = self.rank(&row.node, offset + i) {
                            hit(i, row, rank);
                        }
                    }
                    // 密集段改用位图，每段最多 2 KiB，按升序枚举保留同等级的分页顺序。
                    *part = if slots.len() > LOCATION_SEGMENT / 16 {
                        let mut bits = vec![0u64; rows.len().div_ceil(64)];
                        for slot in slots {
                            bits[slot as usize / 64] |= 1 << (slot % 64);
                        }
                        LocationPart::Dense(bits.into_boxed_slice())
                    } else {
                        LocationPart::Sparse(slots)
                    };
                }
            }
            return;
        }
        // 盘符和类型已由 sections 筛选。没有其他条件时省去每行的组合词匹配。
        if matches!(self.groups.as_slice(), [g] if g.terms.is_empty()) {
            for (i, r) in rows.iter().enumerate() {
                if r.node.name.len() != 0 && self.v.included(self.folder, offset + i, r.node.parent)
                {
                    hit(i, r, CONTAINS);
                }
            }
            return;
        }

        if let Some(NameHint { part, prefix }) = hints {
            // 首次按槽位扫描时顺带交付命中，避免重走位图。延长前缀时须先按新等级恢复槽位顺序。
            if let (None, None, Some(Term::Name(m))) = (part.as_ref(), prefix, self.simple) {
                *part = Some(RankBits::build(rows, None, |i, node| {
                    let rank = m.rank(node.name, &self.v.names)?;
                    if self.v.included(self.folder, offset + i, node.parent) {
                        hit(i, &rows[i], rank);
                    }
                    Some(rank)
                }));
                return;
            }
            let terms = &self.groups[0].terms;
            let ranks = part.get_or_insert_with(|| match terms.as_slice() {
                [(false, Term::Name(m))] if self.groups.len() == 1 => {
                    RankBits::build(rows, prefix, |_, node| m.rank(node.name, &self.v.names))
                }
                [(neg, Term::Property(time, range))] if self.groups.len() == 1 => {
                    RankBits::build(rows, None, |i, _| {
                        let attrs = self.v.catalog.attrs.get(offset + i);
                        (property_matches(attrs, *time, range)? != *neg).then_some(CONTAINS)
                    })
                }
                [(false, Term::Regex(re, _))] if self.groups.len() == 1 => {
                    // 分段独占正则匹配缓冲，避免多个工作线程争用同一个正则实例。
                    let re = re.clone();
                    RankBits::build(rows, None, |_, node| {
                        re.is_match(node.name.get(&self.v.names))
                            .then_some(CONTAINS)
                    })
                }
                _ => RankBits::build(rows, prefix, |i, node| self.match_terms(node, offset + i)),
            });
            ranks.visit(|i, rank| {
                let r = &rows[i];
                if r.node.name.len() == 0
                    || !self.v.included(self.folder, offset + i, r.node.parent)
                {
                    return;
                }
                hit(i, r, rank);
            });
            return;
        }
        if let Some(Term::Name(m)) = self.simple {
            for (i, r) in rows.iter().enumerate() {
                if r.node.name.len() != 0 {
                    if let Some(rank) = m.rank(r.node.name, &self.v.names) {
                        if self.v.included(self.folder, offset + i, r.node.parent) {
                            hit(i, r, rank);
                        }
                    }
                }
            }
        } else {
            for (i, r) in rows.iter().enumerate() {
                if let Some(rank) = self.rank(&r.node, offset + i) {
                    hit(i, r, rank);
                }
            }
        }
    }
    #[inline]
    pub(super) fn rank(&mut self, node: &Entry, slot: usize) -> Option<usize> {
        if node.name.len() == 0 || !self.v.included(self.folder, slot, node.parent) {
            return None;
        }
        self.match_terms(node, slot)
    }
    fn match_terms(&mut self, node: &Entry, slot: usize) -> Option<usize> {
        if let Some(term) = self.simple {
            let matches = |s: &str| suffix_matches(node.name, &self.v.names, s);
            return match term {
                Term::Name(m) => m.rank(node.name, &self.v.names),
                Term::Fuzzy(f) => f.find(&node.name.folded(&self.v.names), None),
                Term::Suffix(s) => matches(s).then_some(CONTAINS),
                Term::Extension(list) => {
                    extension_len(node.name, &self.v.names, list).map(|_| CONTAINS)
                }
                Term::Path(m) => (self.parent_match(node, term)?
                    || m.rank(node.name, &self.v.names).is_some())
                .then_some(CONTAINS),
                Term::Directory(_) | Term::Prefix(_) => {
                    self.parent_match(node, term)?.then_some(CONTAINS)
                }
                _ => unreachable!(),
            };
        }
        self.combined(node, slot, None)
    }
    // 变动后的分页用已核验句柄的属性，不等下一轮日志补查。
    pub(super) fn matches_file(&mut self, node: &Entry, slot: usize, attrs: (i64, u64)) -> bool {
        node.name.len() != 0
            && self.v.included(false, slot, node.parent)
            && self.combined(node, slot, Some(attrs)).is_some()
    }
    fn combined(&mut self, node: &Entry, slot: usize, attrs: Option<(i64, u64)>) -> Option<usize> {
        let name = node.name.get(&self.v.names);
        let mut best = None;
        'groups: for i in 0..self.groups.len() {
            let g = self.groups[i];
            let mut rank = None::<usize>;
            let mut supplemented = false;
            for (j, (neg, term)) in g.terms.iter().enumerate() {
                let hit = match term {
                    Term::Property(time, range) => {
                        let values = attrs.unwrap_or_else(|| self.v.catalog.attrs.get(slot));
                        let Some(hit) = property_matches(values, *time, range) else {
                            continue 'groups;
                        };
                        hit
                    }
                    Term::Directory(_) | Term::Prefix(_) if self.parent_term == Some((i, j)) => {
                        self.parent_match(node, term)?
                    }
                    Term::Path(m) if self.parent_term == Some((i, j)) => {
                        self.parent_match(node, term)? || m.rank(node.name, &self.v.names).is_some()
                    }
                    Term::Directory(dir) => self
                        .path
                        .parent_path(self.v, node)?
                        .split('\\')
                        .any(|d| d.eq_ignore_ascii_case(dir)),
                    Term::Name(m) => {
                        let r = m.rank(node.name, &self.v.names);
                        if let Some(n) = r {
                            rank = Some(rank.map_or(n, |old| old.min(n)));
                        }
                        r.is_some()
                    }
                    Term::Regex(re, _) => match &mut self.regexes {
                        None => re.is_match(name),
                        Some(local) => {
                            if local.is_empty() {
                                *local = self
                                    .groups
                                    .iter()
                                    .map(|g| vec![None; g.terms.len()])
                                    .collect();
                            }
                            local[i][j].get_or_insert_with(|| re.clone()).is_match(name)
                        }
                    },
                    Term::Smart(m, key) => {
                        let r = m
                            .rank(node.name, &self.v.names)
                            .or_else(|| self.phonetic.find(name, key, false).map(|_| PHONETIC));
                        supplemented |= r == Some(PHONETIC);
                        if let Some(n) = r {
                            rank = Some(rank.map_or(n, |old| old.min(n)));
                        }
                        r.is_some()
                    }
                    Term::Pinyin(m, initials) => {
                        let r = self
                            .phonetic
                            .find(name, m, *initials)
                            .map(|r| smart::rank(name, &r));
                        if let Some(n) = r {
                            rank = Some(rank.map_or(n, |old| old.min(n)));
                        }
                        r.is_some()
                    }
                    Term::Fuzzy(f) => {
                        let r = f.find(&node.name.folded(&self.v.names), None);
                        if let Some(n) = r {
                            rank = Some(rank.map_or(n, |old| old.min(n)));
                        }
                        r.is_some()
                    }
                    Term::Glob(pattern) => pattern.matches(&node.name.folded(&self.v.names)),
                    Term::Suffix(s) => suffix_matches(node.name, &self.v.names, s),
                    Term::Extension(list) => {
                        extension_len(node.name, &self.v.names, list).is_some()
                    }
                    Term::Path(m) => {
                        let r = m.rank_bytes(self.path.full(self.v, node)?.as_bytes());
                        if r == Some(0) {
                            rank = Some(0);
                        }
                        r.is_some()
                    }
                    Term::PathGlob(pattern) => pattern.matches(self.path.full(self.v, node)?),
                    Term::Prefix(prefixes) => {
                        matches_parent(self.path.parent_path(self.v, node)?, prefixes)
                    }
                };
                if hit == *neg {
                    continue 'groups;
                }
            }
            // 组合词中任一项依赖拼音时，不能因另一项是原文前缀而超过纯原文命中。
            let rank = if supplemented {
                PHONETIC
            } else {
                rank.unwrap_or(CONTAINS)
            };
            best = Some(best.map_or(rank, |old: usize| old.min(rank)));
        }
        best
    }
}

// 纯星号模式先核对两端，再依次查找中间的字面片段。含问号的模式仍按字符推进。
struct Glob {
    pattern: String,
    literals: Option<(usize, usize, Vec<Matcher>)>,
}
impl Glob {
    fn new(pattern: &str) -> Self {
        // 分组可能展开多份表达式，限制单个模式持有的查找器数量。
        let literals = (!pattern.contains('?') && (1..=16).contains(&pattern.matches('*').count()))
            .then(|| {
                let mut parts = pattern.split('*');
                let start = parts.next().unwrap().len();
                let end = parts.next_back().unwrap().len();
                let inner = parts.filter(|s| !s.is_empty()).map(Matcher::new).collect();
                (start, end, inner)
            });
        Self {
            pattern: pattern.into(),
            literals,
        }
    }
    fn matches(&self, input: &str) -> bool {
        let Some((head, tail, parts)) = &self.literals else {
            return glob(&self.pattern, input);
        };
        let p = self.pattern.as_bytes();
        let s = input.as_bytes();
        if s.len() < head + tail
            || !s[s.len() - tail..].eq_ignore_ascii_case(&p[p.len() - tail..])
            || !s[..*head].eq_ignore_ascii_case(&p[..*head])
        {
            return false;
        }
        let mut rest = &s[*head..s.len() - tail];
        for part in parts {
            let Some(at) = part.find_bytes(rest) else {
                return false;
            };
            rest = &rest[at + part.finder.needle().len()..];
        }
        true
    }
}

// 通配符匹配整个名称。每次回退只推进最近的星号，问号按 Unicode 字符消耗。
fn glob(mut p: &str, mut s: &str) -> bool {
    if let Some(suffix) = p.strip_prefix('*').filter(|x| !x.contains(['*', '?'])) {
        return s
            .as_bytes()
            .get(s.len().saturating_sub(suffix.len())..)
            .is_some_and(|x| x.eq_ignore_ascii_case(suffix.as_bytes()));
    }
    if let Some(suffix) = p.strip_prefix('*').filter(|x| !x.contains('*')) {
        let mut input = s.chars().rev();
        return suffix.chars().rev().all(|c| {
            input
                .next()
                .is_some_and(|x| c == '?' || c.eq_ignore_ascii_case(&x))
        });
    }
    let mut star = None;
    while !s.is_empty() {
        if let Some(rest) = p.strip_prefix('*') {
            p = rest;
            if p.is_empty() {
                return true;
            }
            star = Some((p, s));
        } else if let Some(c) = p
            .chars()
            .next()
            .filter(|&c| c == '?' || s.chars().next().unwrap().eq_ignore_ascii_case(&c))
        {
            p = &p[c.len_utf8()..];
            s = &s[s.chars().next().unwrap().len_utf8()..];
        } else if let Some((rest, old)) = star {
            s = &old[old.chars().next().unwrap().len_utf8()..];
            p = rest;
            star = Some((p, s));
        } else {
            return false;
        }
    }
    p.trim_matches('*').is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn literal_globs_keep_anchors_and_non_overlapping_matches() {
        let pieces = ["", "a", "b", ".txt", "中", "🙂", "?", "*", "a*b"];
        for front in pieces {
            for middle in pieces {
                for back in pieces {
                    let pattern = format!("{front}*{middle}*{back}");
                    let compiled = Glob::new(&pattern);
                    for text in [
                        "",
                        "a",
                        "aa",
                        "aaa",
                        "aAb",
                        "ABa",
                        "中🙂",
                        "Aa中b.TXT",
                        "a🙂A.TXT",
                        "A.b.txt",
                        "中a中a中",
                    ] {
                        assert_eq!(
                            compiled.matches(text),
                            glob(&pattern, text),
                            "{pattern} {text}"
                        );
                    }
                }
            }
        }
        for pattern in [
            "a*a",
            "*ab",
            "中*",
            "a*b",
            "ab*ab",
            "a********************************b",
        ] {
            let compiled = Glob::new(pattern);
            for text in ["a", "aab", "ab", "aba", "abab", "中", "中a"] {
                assert_eq!(
                    compiled.matches(text),
                    glob(pattern, text),
                    "{pattern} {text}"
                );
            }
        }
    }

    #[test]
    fn property_filters_only_wait_for_relevant_drives() -> io::Result<()> {
        let c = drive_bit('C');
        let d = drive_bit('D');
        for (q, expected) in [
            ("D: readme | C: !size:0", c),
            (r"D:\work\ dm:today | C: size:1..10", c | d),
            ("C: D: size:1", 0),
            ("!C: size:1", !c),
            ("folder: !size:1", 0),
            ("找:超过1KB的文件", u32::MAX),
            ("readme", 0),
        ] {
            assert_eq!(Query::new(q)?.property_drives(), expected, "{q}");
        }
        Ok(())
    }
    #[test]
    fn sizes_dates_and_exclusions() {
        let mut v = Volume {
            letter: 'C',
            ..Default::default()
        };
        v.put_dir(
            7,
            Node {
                parent: 5,
                name: "temp".into(),
            },
        );
        v.put_dir(
            8,
            Node {
                parent: 5,
                name: "templates".into(),
            },
        );
        let day = date("2024-02-29").unwrap();
        for (parent, name, size, modified) in [
            (7, "one", 1024, day.0),
            (8, "two", 1536, day.1),
            (8, "three", 2048, day.1 + 1),
            (8, "unknown", 0, 0),
        ] {
            v.put(
                None,
                Node {
                    parent,
                    name: name.into(),
                },
            );
            v.catalog.attrs.set(v.rows.len() - 1, (size, modified));
        }
        let i = Index {
            volumes: vec![v],
            last: Instant::now(),
        };
        for (q, count) in [
            ("找:超过1KB的文件", 2),
            ("size:>1kb", 2),
            ("size:>=1.5KiB size:<2kb", 1),
            ("size:1kb..2kb", 3),
            ("dm:2024-02-29", 2),
            ("dm:>2024-02-29", 1),
            ("dm:2024-02-28..2024-02-29 !dir:temp", 1),
            ("dm:2023-02-29", 0),
            ("size:12wrong", 0),
            ("size:0", 0),
            ("file: !dir:temp", 3),
            (r"size:>=1kb !C:\temp\", 2),
            ("folder: size:>0", 0),
            ("dir:temp", 1),
        ] {
            assert_eq!(i.find(q).len(), count, "{q}");
            assert_eq!(i.candidates(q, 0, 2).unwrap().len(), count, "{q}");
            assert_eq!(i.page(q, 0, |_| Some((0, 1))).1.len(), count, "{q}");
        }
        let today = date("today").unwrap();
        assert_eq!(date("yesterday").unwrap().1 + 1, today.0);
        for current in ["thisweek", "thismonth", "thisyear"] {
            let span = date(current).unwrap();
            assert!(span.0 <= today.0 && span.1 >= today.1);
        }
    }
}
