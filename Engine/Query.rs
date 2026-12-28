use super::*;
#[path = "Smart.rs"]
mod smart;
use regex::{Regex, RegexBuilder};
use std::borrow::Cow;
use std::ops::Range;
use std::ops::RangeInclusive;
use std::sync::Arc;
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

type Prefixes = Arc<[String]>;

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
#[derive(Clone)]
struct Expression {
    regex: Regex,
    hint: Arc<ExpressionHint>,
}

enum ExpressionHint {
    General,
    UnicodeOnly,
    Case(Finder<'static>),
    // 布尔值为真时只做初筛，命中后仍要运行原表达式。
    Prefix(Box<str>, bool),
    Suffix(Box<str>),
    Exact(Box<str>),
    Contains(Matcher, bool),
    Whole(Matcher),
}

impl ExpressionHint {
    // 由正则库自身判断字面量能否与纯 ASCII 名称等价，避免漏掉 K、ſ 等字符。
    fn unicode_literal(text: &str, build: impl FnOnce(&str) -> Self) -> Self {
        static ASCII: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
        let expressible = ASCII.get_or_init(|| Regex::new(r"(?i)\A[\x00-\x7F]+\z").unwrap());
        if !expressible.is_match(text) {
            return Self::UnicodeOnly;
        }
        // 只在存在 ASCII 等价形式时构建。按正则库自身的大小写规则取对应字母。
        static LETTERS: std::sync::OnceLock<regex::RegexSet> = std::sync::OnceLock::new();
        let letters = LETTERS.get_or_init(|| {
            regex::RegexSet::new((b'a'..=b'z').map(|c| format!(r"(?i)\A{}\z", char::from(c))))
                .unwrap()
        });
        let mut key = String::with_capacity(text.len());
        for ch in text.chars() {
            if ch.is_ascii() {
                key.push(ch);
                continue;
            }
            let mut bytes = [0; 4];
            let Some(i) = letters
                .matches(ch.encode_utf8(&mut bytes))
                .into_iter()
                .next()
            else {
                return Self::General;
            };
            key.push(char::from(b'a' + i as u8));
        }
        build(&key)
    }
    fn literal(key: &str, start: bool, end: bool) -> Self {
        match (start, end) {
            (true, true) => Self::Exact(key.into()),
            (true, false) => Self::Prefix(key.into(), false),
            (false, true) => Self::Suffix(key.into()),
            (false, false) => Self::Contains(Matcher::new(&key.to_ascii_lowercase()), false),
        }
    }
    fn new(prefix: &str, raw: &str) -> Self {
        match prefix {
            "case:" => return Self::Case(Finder::new(raw.as_bytes()).into_owned()),
            "whole:" if raw.is_ascii() => {
                return Self::Whole(Matcher::new(&raw.to_ascii_lowercase()))
            }
            "whole:" => {
                return Self::unicode_literal(raw, |s| {
                    Self::Whole(Matcher::new(&s.to_ascii_lowercase()))
                })
            }
            _ => {}
        }
        // 限定为可直接判定的字面量，支持文件扩展名中常用的转义点号。
        let start = raw.strip_prefix('^');
        let text = start.unwrap_or(raw);
        let end = text.strip_suffix('$');
        let key = end.unwrap_or(text);
        let literal = |s: &str| Self::literal(s, start.is_some(), end.is_some());
        if !key.is_ascii() && key.split(r"\.").all(|part| regex::escape(part) == part) {
            return Self::unicode_literal(&key.replace(r"\.", "."), literal);
        }
        let simple = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-');
        if !key.is_empty() && key.split(r"\.").all(|part| part.bytes().all(simple)) {
            return literal(&key.replace(r"\.", "."));
        }
        // 仅在下一个元素不可能量化前面的字符、且没有备选分支时筛掉必然不匹配的名称。
        let n = text.bytes().take_while(|&b| simple(b)).count();
        if n > 0
            && matches!(text.as_bytes().get(n), Some(b'.' | b'[' | b'('))
            && !text.contains('|')
        {
            if start.is_some() {
                return Self::Prefix(text[..n].into(), true);
            }
            return Self::Contains(Matcher::new(&text[..n].to_ascii_lowercase()), true);
        }
        Self::General
    }
}

impl Expression {
    #[inline]
    fn matches(&self, name: Name, pool: &str) -> bool {
        use ExpressionHint::*;
        let text = name.get(pool);
        let bytes = text.as_bytes();
        match self.hint.as_ref() {
            Case(finder) => return finder.find(bytes).is_some(),
            // 正则的 Unicode 大小写折叠和词边界规则不能用名称的小写化代替。
            General => {}
            UnicodeOnly => return !name.is_ascii() && self.regex.is_match(text),
            _ if !name.is_ascii() => {}
            Exact(key) => return text.eq_ignore_ascii_case(key),
            Prefix(key, verify) => {
                let found = bytes
                    .get(..key.len())
                    .is_some_and(|part| part.eq_ignore_ascii_case(key.as_bytes()));
                if !found || !verify {
                    return found;
                }
            }
            Suffix(key) => {
                return bytes.len() >= key.len()
                    && bytes[bytes.len() - key.len()..].eq_ignore_ascii_case(key.as_bytes())
            }
            Contains(m, verify) => {
                let found = m.any_position(name, pool, |_| true);
                if !found || !verify {
                    return found;
                }
            }
            Whole(m) => {
                let key = m.finder.needle();
                let word = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
                // \b 表示两侧只有一个单词字符，查询词自身也可能以标点开始或结束。
                return m.any_position(name, pool, |at| {
                    let end = at + key.len();
                    (word(key[0]) != (at > 0 && word(bytes[at - 1])))
                        && (word(key[key.len() - 1]) != (end < bytes.len() && word(bytes[end])))
                });
            }
        }
        self.regex.is_match(text)
    }
}
enum Term {
    Name(Box<Matcher>),
    Regex(Expression),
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
    regex: Option<Expression>,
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
                    g.terms.push((neg, Term::Regex(re.clone())));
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
            regex: Some(Expression {
                regex: re,
                hint: Arc::new(ExpressionHint::new(prefix, raw)),
            }),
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
        if prefixes.iter().any(|p| p.len() > 3) {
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
            let prefix: Arc<[String]> =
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
        // 高亮逐组复查，分组下标变化后不能复用原来的父链判定。
        scan.parent_terms.clear();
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
                    Term::Regex(re) => {
                        original = true;
                        marks.extend(re.regex.find_iter(name).map(|m| m.range()));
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
        let mut other_dirs = Vec::new();
        let simple = match groups.as_slice() {
            [g] => match g.terms.as_slice() {
                [(false, term)]
                    if matches!(
                        term,
                        Term::Name(_)
                            | Term::Fuzzy(_)
                            | Term::Suffix(_)
                            | Term::Extension(_)
                            | Term::Pinyin(..)
                            | Term::Smart(..)
                    ) || term.uses_parent_chain() =>
                {
                    Some(term)
                }
                _ => None,
            },
            // 正向目录条件的并集只需一次父链回溯，命中任一项后子树都属于结果。
            [first, rest @ ..]
                if groups
                    .iter()
                    .all(|g| matches!(g.terms.as_slice(), [(false, Term::Directory(_))])) =>
            {
                for group in rest {
                    let Term::Directory(dir) = &group.terms[0].1 else {
                        unreachable!()
                    };
                    other_dirs.push(dir.as_str());
                }
                Some(&first.terms[0].1)
            }
            _ => None,
        };
        // 侧栏筛选保留第一个分区。其余路径和排除条件分别缓存，超额部分仍用完整路径。
        let parent_terms = if simple.is_none() {
            groups
                .iter()
                .enumerate()
                .flat_map(|(i, g)| {
                    g.terms
                        .iter()
                        .enumerate()
                        .filter(|(_, (_, term))| term.uses_parent_chain())
                        .map(move |(j, _)| (i, j))
                })
                .take(PARENT_TERMS - usize::from(self.2.is_some()))
                .collect()
        } else {
            Vec::new()
        };
        Scan {
            suffix_masks: SuffixMask::collect(&groups).unwrap_or_default(),
            folder,
            v,
            literals: if simple.is_none() {
                literal_steps(&groups)
            } else {
                Vec::new()
            },
            groups,
            simple,
            other_dirs,
            parent_terms,
            regexes: None,
            roots: self.2.as_ref(),
            located: false,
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
        // 整盘与其他卷的子目录混选时，整盘的位置表无法缩小范围。
        // 保留原路径条件，仍需检查排除项、缺失父目录和深度上限。
        if roots
            .iter()
            .any(|s| s.len() == 3 && s.as_bytes()[0].eq_ignore_ascii_case(&(v.letter as u8)))
        {
            return None;
        }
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
            Term::Regex(re) => Self::Regex(
                re.regex.as_str().to_owned(),
                matches!(re.hint.as_ref(), ExpressionHint::Case(_)),
            ),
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
            // 单组中只能延长正向名称词。路径条件的键含目录版本，属性值另有分段版本，不借用旧等级。
            (Self::Groups(left), Self::Groups(right))
                if left.len() == 1 && right.len() == 1 && left[0].len() == right[0].len() =>
            {
                let mut length = None;
                for ((neg, term), (other, old)) in left[0].iter().zip(&right[0]) {
                    if neg != other || matches!(term, Self::Property(..)) {
                        return None;
                    }
                    if term == old {
                        continue;
                    }
                    let (Self::Literal(a), Self::Literal(b)) = (term, old) else {
                        return None;
                    };
                    if *neg || !a.starts_with(b) {
                        return None;
                    }
                    length = Some(b.len());
                }
                length
            }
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
    fn record(&mut self, len: usize, i: usize, rank: usize) {
        let bits = &mut self.0[rank];
        if bits.is_empty() {
            bits.resize(len.div_ceil(64), 0);
        }
        bits[i / 64] |= 1 << (i % 64);
    }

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
                ranks.record(rows.len(), i, rank);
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
            // 已有目录候选时，避免用更大的全盘短词位图覆盖它。
            .filter(|(k, _)| query.2.is_none() || matches!(k, MatchKey::Groups(_)))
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
// 纯名称组合按组连续保存。某项不满足时直接跳到下一组，组内匹配共享折叠后的名称。
struct LiteralStep<'a> {
    matcher: &'a Matcher,
    negative: bool,
    remaining: usize,
}
fn literal_steps<'a>(groups: &[&'a Group]) -> Vec<LiteralStep<'a>> {
    if groups
        .iter()
        .any(|g| g.terms.is_empty() || g.terms.iter().any(|(_, t)| !matches!(t, Term::Name(_))))
    {
        return Vec::new();
    }
    let mut steps = Vec::with_capacity(groups.iter().map(|g| g.terms.len()).sum());
    for g in groups {
        for (i, (negative, term)) in g.terms.iter().enumerate() {
            let Term::Name(matcher) = term else {
                unreachable!()
            };
            steps.push(LiteralStep {
                matcher,
                negative: *negative,
                remaining: g.terms.len() - i,
            });
        }
    }
    steps
}

// 短后缀按 UTF-8 字节匹配，只忽略英文字母的大小写位。需变换非 ASCII 大小写的名称仍走通用路径。
// 左侧未使用的字节全部置一。有效 UTF-8 的起始字节不会与续字节相等。
struct SuffixMask {
    fold: u64,
    value: u64,
}
impl SuffixMask {
    fn new(s: &str) -> Option<Self> {
        if !(1..=8).contains(&s.len()) || s.contains('\0') {
            return None;
        }
        let mut bytes = [0; 8];
        let mut mask = [255; 8];
        for (i, b) in (8 - s.len()..).zip(s.bytes()) {
            bytes[i] = b;
            mask[i] = if b.is_ascii_alphabetic() { 32 } else { 0 };
        }
        let fold = u64::from_ne_bytes(mask);
        Some(Self {
            fold,
            value: u64::from_ne_bytes(bytes) | fold,
        })
    }
    // 只合并纯正向后缀的并集。扩展名自带分隔点，仍可与普通通配后缀一起判断。
    fn collect(groups: &[&Group]) -> Option<Vec<Self>> {
        let mut masks = Vec::new();
        let mut add = |s: &str| {
            if masks.len() >= 32 {
                return None;
            }
            masks.push(Self::new(s)?);
            Some(())
        };
        for g in groups {
            match g.terms.as_slice() {
                [(false, Term::Suffix(s))] => add(s)?,
                [(false, Term::Extension(list))] => {
                    for s in list {
                        add(s)?;
                    }
                }
                _ => return None,
            }
        }
        Some(masks)
    }
    #[inline]
    fn matches(masks: &[Self], name: Name, pool: &str) -> bool {
        let bytes = &pool.as_bytes()[name.range()];
        // 短名称在左侧补零。后缀不含零字节，不可能跨到相邻的名称。
        let tail = if let Some(a) = bytes.last_chunk() {
            u64::from_ne_bytes(*a)
        } else {
            let mut buf = [0; 8];
            buf[8 - bytes.len()..].copy_from_slice(bytes);
            u64::from_ne_bytes(buf)
        };
        let hit = |mask: &Self| tail | mask.fold == mask.value;
        let mut chunks = masks.chunks_exact(4);
        chunks.any(|c| hit(&c[0]) | hit(&c[1]) | hit(&c[2]) | hit(&c[3]))
            || chunks.remainder().iter().any(hit)
    }
}

pub(super) struct Scan<'a> {
    suffix_masks: Vec<SuffixMask>,
    folder: bool,
    v: &'a Volume,
    groups: Vec<&'a Group>,
    simple: Option<&'a Term>,
    literals: Vec<LiteralStep<'a>>,
    other_dirs: Vec<&'a str>,
    parent_terms: Vec<(usize, usize)>,
    regexes: Option<Vec<Vec<Option<Expression>>>>,
    roots: Option<&'a Prefixes>,
    located: bool,
    path: PathBuffer,
    phonetic: smart::Phonetic,
    parents: Vec<ParentHit>,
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
                if self.parts.len() >= v.dirs.len().min(PARENT_LIMIT) {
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

const PARENT_TERMS: usize = 16;
const PARENT_SLOTS: usize = 1024;
// 复用祖先时也要计入它到卷根的深度，防止分次回溯越过上限。
#[derive(Clone, Copy, Default)]
struct ParentHit {
    id: u64,
    depth: u16,
    found: Option<bool>,
}
impl ParentHit {
    fn lookup(self, id: u64) -> Option<bool> {
        if self.id == id {
            self.found
        } else {
            None
        }
    }
}
impl Scan<'_> {
    // 只有位置候选已经验证了侧栏追加的同一组根目录，才可略过这个条件。
    // 用户输入的路径、排除目录和单行复核仍要各自判断。
    fn checked_roots(&self, prefixes: &Prefixes) -> bool {
        self.located && self.roots.is_some_and(|roots| Arc::ptr_eq(roots, prefixes))
    }
    fn parent_offset(&self, group: usize, term: usize) -> Option<usize> {
        self.parent_terms
            .iter()
            .position(|&p| p == (group, term))
            .map(|i| (i + usize::from(self.roots.is_some())) * PARENT_SLOTS)
    }
    // 只回溯到已知祖先，保留原有的缺失父项、环和过深目录保护。
    fn parent_chain(&mut self, mut at: u64, base: usize) -> Option<ParentHit> {
        self.chain.clear();
        let limit = self.v.dirs.len().min(PARENT_LIMIT);
        loop {
            let cached = self.parents[base + at as usize % PARENT_SLOTS];
            if cached.lookup(at).is_some() {
                return (self.chain.len() + usize::from(cached.depth) <= limit).then_some(cached);
            }
            if at & 0xffff_ffff_ffff == 5 {
                return Some(ParentHit {
                    id: at,
                    ..Default::default()
                });
            }
            if self.chain.len() >= limit {
                return None;
            }
            let d = self.v.directory(at)?;
            self.chain.push((at, d.name));
            at = d.parent;
        }
    }
    // 侧栏根目录按完整组件比较。一旦进入目标或偏离所有根，整棵子树的归属就已确定。
    fn in_scope(&mut self, parent: u64, roots: &[Vec<&str>]) -> bool {
        if let Some(found) = self.parents[parent as usize % PARENT_SLOTS].lookup(parent) {
            return found;
        }
        let Some(ancestor) = self.parent_chain(parent, 0) else {
            return false;
        };
        let mut depth = 0;
        let found = ancestor.found.unwrap_or_else(|| {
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
        for (index, &(id, _)) in self
            .chain
            .iter()
            .rev()
            .enumerate()
            .skip(depth.saturating_sub(1))
        {
            self.parents[id as usize % PARENT_SLOTS] = ParentHit {
                id,
                depth: ancestor.depth + index as u16 + 1,
                found: Some(found),
            };
        }
        found
    }
    // 按完整父编号校验命中，冲突时重算。缓存不跨卷、不跨查询。
    fn parent_match(&mut self, node: &Entry, term: &Term, base: usize) -> Option<bool> {
        if self.parents.len() <= base {
            let count = self.parent_terms.len() + usize::from(self.roots.is_some());
            self.parents
                .resize(PARENT_SLOTS * count.max(1), ParentHit::default());
        }
        let cell = &mut self.parents[base + node.parent as usize % PARENT_SLOTS];
        if let Some(found) = cell.lookup(node.parent) {
            return Some(found);
        }
        if let Term::Prefix(prefixes) = term {
            let found = matches_parent(self.path.parent_path(self.v, node)?, prefixes);
            *cell = ParentHit {
                id: node.parent,
                depth: self.path.parts.len() as u16,
                found: Some(found),
            };
            return Some(found);
        }
        let ancestor = self.parent_chain(node.parent, base)?;
        let directory = |name: &[u8], dir: &str| {
            name.eq_ignore_ascii_case(dir.as_bytes())
                || self
                    .other_dirs
                    .iter()
                    .any(|d| name.eq_ignore_ascii_case(d.as_bytes()))
        };
        let mut found = ancestor.found.unwrap_or_else(|| {
            let drive = [self.v.letter as u8, b':'];
            match term {
                Term::Directory(dir) => directory(&drive, dir),
                Term::Path(m) => m.rank_bytes(&drive).is_some(),
                _ => unreachable!(),
            }
        });
        self.parents[base + ancestor.id as usize % PARENT_SLOTS] = ParentHit {
            found: Some(found),
            ..ancestor
        };
        for (index, &(id, name)) in self.chain.iter().rev().enumerate() {
            found = found
                || match term {
                    Term::Directory(dir) => directory(name.folded(&self.v.names).as_bytes(), dir),
                    Term::Path(m) => m.rank(name, &self.v.names).is_some(),
                    _ => unreachable!(),
                };
            self.parents[base + id as usize % PARENT_SLOTS] = ParentHit {
                id,
                depth: ancestor.depth + index as u16 + 1,
                found: Some(found),
            };
        }
        Some(found)
    }
    pub(super) fn unfiltered(&self) -> bool {
        matches!(self.groups.as_slice(), [g] if g.terms.is_empty())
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
        let ready = hints
            .as_ref()
            .is_some_and(|h| h.part.is_some() || h.prefix.is_some());
        if let Some(part) = location.filter(|_| !ready) {
            // 范围缓存用于更换关键词。同一查询的等级仍由原有四组位图管理。
            self.located = true;
            let mut ranks = RankBits::default();
            let mut check = |scan: &mut Self, i: usize| {
                let row = &rows[i];
                if row.node.name.len() == 0 {
                    return;
                }
                if let Some(rank) = scan.match_terms(&row.node, offset + i) {
                    // 只存条件匹配等级。范围配置和调用者权限在遍历结果时重新检查。
                    ranks.record(rows.len(), i, rank);
                    if scan.v.included(scan.folder, offset + i, row.node.parent) {
                        hit(i, row, rank);
                    }
                }
            };
            match part {
                LocationPart::Sparse(slots) => {
                    for &slot in slots.iter() {
                        check(self, slot as usize);
                    }
                }
                LocationPart::Dense(bits) => {
                    for (block, &word) in bits.iter().enumerate() {
                        let mut word = word;
                        while word != 0 {
                            check(self, block * 64 + word.trailing_zeros() as usize);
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
                    self.parents.resize(PARENT_SLOTS, ParentHit::default());
                    let mut slots = Vec::new();
                    let mut previous = None;
                    let mut inside = false;
                    for (i, row) in rows.iter().enumerate() {
                        if row.node.name.len() == 0 {
                            continue;
                        }
                        if previous != Some(row.node.parent) {
                            inside = self.in_scope(row.node.parent, &roots);
                            previous = Some(row.node.parent);
                        }
                        if !inside {
                            continue;
                        }
                        slots.push(i as u16);
                        check(self, i);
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
            self.located = false;
            if let Some(h) = hints {
                *h.part = Some(ranks);
            }
            return;
        }
        // 盘符和类型已由 sections 筛选。没有其他条件时省去每行的组合词匹配。
        if self.unfiltered() {
            let unrestricted = self.v.mask.is_none();
            for (i, r) in rows.iter().enumerate() {
                if r.node.name.len() != 0
                    && (unrestricted || self.v.included(self.folder, offset + i, r.node.parent))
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
                [(false, term)] if self.simple.is_some() && term.uses_parent_chain() => {
                    // 连续记录常有同一父目录。路径词仍要逐个检查文件名，遇到断链或循环则整条路径无效。
                    let names = &self.v.names;
                    let mut previous = None;
                    let mut found = None;
                    let mut parent = |node: &Entry| {
                        if previous != Some(node.parent) {
                            found = self.parent_match(node, term, 0);
                            previous = Some(node.parent);
                        }
                        found
                    };
                    if let Term::Path(m) = term {
                        RankBits::build(rows, None, |_, node| {
                            (parent(node)? || m.rank(node.name, names).is_some())
                                .then_some(CONTAINS)
                        })
                    } else {
                        RankBits::build(rows, None, |_, node| parent(node)?.then_some(CONTAINS))
                    }
                }
                _ if !self.suffix_masks.is_empty() => RankBits::build(rows, None, |i, node| {
                    if node.name.needs_fold() {
                        self.combined(node, offset + i, None)
                    } else {
                        SuffixMask::matches(&self.suffix_masks, node.name, &self.v.names)
                            .then_some(CONTAINS)
                    }
                }),
                [(false, Term::Name(m))] if self.groups.len() == 1 => {
                    RankBits::build(rows, prefix, |_, node| m.rank(node.name, &self.v.names))
                }
                [(neg, Term::Property(time, range))] if self.groups.len() == 1 => {
                    RankBits::build(rows, None, |i, _| {
                        let attrs = self.v.catalog.attrs.get(offset + i);
                        (property_matches(attrs, *time, range)? != *neg).then_some(CONTAINS)
                    })
                }
                [(false, Term::Regex(re))] if self.groups.len() == 1 => {
                    // 分段独占正则匹配缓冲，避免多个工作线程争用同一个正则实例。
                    let re = re.clone();
                    RankBits::build(rows, None, |_, node| {
                        re.matches(node.name, &self.v.names).then_some(CONTAINS)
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
    fn phonetic_rank(&mut self, name: Name, key: &str, initials: bool) -> Option<usize> {
        if name.is_ascii() {
            return None;
        }
        let text = name.get(&self.v.names);
        self.phonetic
            .find(text, key, initials)
            .map(|span| smart::rank(text, &span))
    }
    fn smart_rank(&mut self, name: Name, m: &Matcher, key: &str) -> Option<usize> {
        m.rank(name, &self.v.names)
            .or_else(|| self.phonetic_rank(name, key, false).map(|_| PHONETIC))
    }
    #[inline(always)]
    fn rank_names(&self, mut find: impl FnMut(&Matcher) -> Option<usize>) -> Option<usize> {
        let mut terms = self.literals.as_slice();
        let mut best = None::<usize>;
        let mut rank = CONTAINS;
        while let Some(step) = terms.first() {
            let hit = find(step.matcher);
            if hit.is_some() == step.negative {
                terms = &terms[step.remaining..];
                rank = CONTAINS;
                continue;
            }
            if let Some(r) = hit {
                rank = rank.min(r);
            }
            if step.remaining == 1 {
                best = Some(best.map_or(rank, |n| n.min(rank)));
                rank = CONTAINS;
            }
            terms = &terms[1..];
        }
        best
    }
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    fn short_names(&self, name: &[u8], window: &[u8; 64]) -> Option<usize> {
        let block = BytePositions::load(window);
        self.rank_names(|m| m.in_block(name, &block))
    }
    fn match_terms(&mut self, node: &Entry, slot: usize) -> Option<usize> {
        if !self.suffix_masks.is_empty() && !node.name.needs_fold() {
            return SuffixMask::matches(&self.suffix_masks, node.name, &self.v.names)
                .then_some(CONTAINS);
        }
        if let Some(term) = self.simple {
            let matches = |s: &str| suffix_matches(node.name, &self.v.names, s);
            return match term {
                Term::Name(m) => m.rank(node.name, &self.v.names),
                Term::Pinyin(key, initials) => self.phonetic_rank(node.name, key, *initials),
                Term::Smart(m, key) => self.smart_rank(node.name, m, key),
                Term::Fuzzy(f) => f.rank(node.name, &self.v.names),
                Term::Suffix(s) => matches(s).then_some(CONTAINS),
                Term::Extension(list) => {
                    extension_len(node.name, &self.v.names, list).map(|_| CONTAINS)
                }
                Term::Path(m) => (self.parent_match(node, term, 0)?
                    || m.rank(node.name, &self.v.names).is_some())
                .then_some(CONTAINS),
                Term::Prefix(p) if self.checked_roots(p) => Some(CONTAINS),
                Term::Directory(_) | Term::Prefix(_) => {
                    self.parent_match(node, term, 0)?.then_some(CONTAINS)
                }
                _ => unreachable!(),
            };
        }
        if !self.literals.is_empty() {
            let name = node.name;
            let pool = &self.v.names;
            // 普通名称词均已转为非空小写键，首项的检测也适用于同组其他词。
            #[cfg(target_arch = "x86_64")]
            if !name.needs_fold() {
                if let Some(window) = self.literals[0].matcher.short_window(name, pool) {
                    return unsafe { self.short_names(&pool.as_bytes()[name.range()], window) };
                }
            }
            let folded = name.folded(pool);
            return self.rank_names(|m| m.rank_bytes(folded.as_bytes()));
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
                    Term::Directory(dir) => {
                        if let Some(base) = self.parent_offset(i, j) {
                            self.parent_match(node, term, base)?
                        } else {
                            self.path
                                .parent_path(self.v, node)?
                                .split('\\')
                                .any(|d| d.eq_ignore_ascii_case(dir))
                        }
                    }
                    Term::Name(m) => {
                        let r = m.rank(node.name, &self.v.names);
                        if let Some(n) = r {
                            rank = Some(rank.map_or(n, |old| old.min(n)));
                        }
                        r.is_some()
                    }
                    Term::Regex(re) => {
                        let name = node.name.get(&self.v.names);
                        match &mut self.regexes {
                            None => re.regex.is_match(name),
                            Some(local) => {
                                if local.is_empty() {
                                    *local = self
                                        .groups
                                        .iter()
                                        .map(|g| vec![None; g.terms.len()])
                                        .collect();
                                }
                                local[i][j]
                                    .get_or_insert_with(|| re.clone())
                                    .matches(node.name, &self.v.names)
                            }
                        }
                    }
                    Term::Smart(m, key) => {
                        let r = self.smart_rank(node.name, m, key);
                        supplemented |= r == Some(PHONETIC);
                        if let Some(n) = r {
                            rank = Some(rank.map_or(n, |old| old.min(n)));
                        }
                        r.is_some()
                    }
                    Term::Pinyin(m, initials) => {
                        let r = self.phonetic_rank(node.name, m, *initials);
                        if let Some(n) = r {
                            rank = Some(rank.map_or(n, |old| old.min(n)));
                        }
                        r.is_some()
                    }
                    Term::Fuzzy(f) => {
                        let r = f.rank(node.name, &self.v.names);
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
                        if let Some(base) = self.parent_offset(i, j) {
                            self.parent_match(node, term, base)?
                                || m.rank(node.name, &self.v.names).is_some()
                        } else {
                            let r = m.rank_bytes(self.path.full(self.v, node)?.as_bytes());
                            if r == Some(0) {
                                rank = Some(0);
                            }
                            r.is_some()
                        }
                    }
                    Term::PathGlob(pattern) => pattern.matches(self.path.full(self.v, node)?),
                    Term::Prefix(prefixes) => {
                        if self.checked_roots(prefixes) {
                            true
                        } else if let Some(base) = self.parent_offset(i, j) {
                            self.parent_match(node, term, base)?
                        } else {
                            matches_parent(self.path.parent_path(self.v, node)?, prefixes)
                        }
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
    fn check_cached_ranks(v: &Volume, q: &Query, expected: &[(usize, usize)], word: &str) {
        let mut part = None;
        for _ in 0..2 {
            let mut got = Vec::new();
            q.scan(v, false).visit(
                &v.rows,
                0,
                Some(NameHint {
                    part: &mut part,
                    prefix: None,
                }),
                None,
                |i, _, rank| got.push((i, rank)),
            );
            // 位图按等级再按槽号遍历，逐行判断只按槽号。
            got.sort_unstable();
            assert_eq!(got, expected, "{word}");
        }
    }

    #[test]
    fn suffix_masks_preserve_short_names_and_group_filters() -> io::Result<()> {
        let mut v = Volume {
            letter: 'D',
            ..Default::default()
        };
        for name in [
            "s",
            "k",
            "K",
            "K",
            "É.txt",
            "foo.K",
            "a.İ",
            "a.ſ",
            "a.ß",
            "a.S",
            "x1",
            ".2",
            "a1",
            "a-b",
            "._",
            "_",
            "ABC.EXE",
            "你好.ExE",
            "long.tar.gz",
            "D.ext",
            "app.txt",
            "1.测试",
            "1.文件",
            "foo.文é",
            "foo.文É",
            "1.🚲汉",
            "1.νΔ",
            "1.ΔΔ",
            "1.Ａａ",
            "1.α文",
            "1.İX",
            "1.Ñ",
            "1.ñ",
            "12345678",
            "2345678",
            "x12345678",
            "a.1",
            "a.\u{11}",
            "a\u{e}x",
            "a.x",
        ] {
            v.put_name(None, 5, name);
        }
        let many = (0..33)
            .map(|n| format!("*{n}"))
            .collect::<Vec<_>>()
            .join(" | ");
        for pattern in [
            "ext:txt",
            "ext:k;s;exe;txt",
            "ext:1;x",
            "ext:测试;txt",
            "ext:文件;img",
            "ext:文é;文è",
            "ext:νΔ;δδ",
            "ext:🚲汉",
            "ext:测试中;文件",
            "*.Ａａ | *α文 | *件",
            "ext:İx;Ñ",
            "*.文件 | *.txt | *É | *.νδ",
            "ext:İ;K",
            "ext:exe | *.txt",
            "C: ext:x | D: ext:s | *k",
            "*.tar.gz | *a1 | *-b | *._",
            "*12345678",
            "*123456789",
            "*1 | *2 | *3 | *4 | *5",
            "*",
            "!ext:exe",
            "ext:exe !abc | *.txt",
            "ext:k | *.exe | a",
            &many,
        ] {
            let q = Query::new(pattern)?;
            let mut scan = q.scan(&v, false);
            let mut full = q.scan(&v, false);
            let mut expected = Vec::new();
            for (i, r) in v.rows.iter().enumerate() {
                let rank = full.combined(&r.node, i, None);
                assert_eq!(
                    scan.match_terms(&r.node, i),
                    rank,
                    "{pattern} {:?}",
                    r.node.name.get(&v.names)
                );
                if let Some(rank) = rank {
                    expected.push((i, rank));
                }
            }
            check_cached_ranks(&v, &q, &expected, pattern);
        }
        Ok(())
    }

    #[test]
    fn expression_shortcuts_keep_unicode_boundaries_and_quantifiers() -> io::Result<()> {
        let mut pool = String::new();
        let mut values = vec![
            "",
            "a",
            "a.txt",
            "x_test",
            "5a2",
            "a.a",
            "S-1 Test",
            "ab",
            "aks",
            "A-Test",
            "test.k",
            "abc.txt",
            "A.txt.exe",
            "a+a",
            "File",
            "ſ",
            "K",
            "İ",
            "a\u{301}",
            "项目.Txt",
            "中文.txt",
            "ſ.txt",
            "S.TXT",
            "system",
            "ſyſtem",
            "K.s",
            "s.K",
            "K.ſ",
            "开头.S",
            "KeyS",
            "中文a",
            "a测试",
            "Δ.A.π",
            "a\n",
            ".a",
            "_",
            "9-9",
            "x.x.x.",
            "s𐐀",
            "x_a-a-a test",
            "test.TXT",
        ]
        .into_iter()
        .map(|s| Name::push(&mut pool, s))
        .collect::<Vec<_>>();
        for n in [31, 32, 63, 64, 65] {
            for tail in ["a", ".a", ".txt", "_a"] {
                values.push(Name::push(
                    &mut pool,
                    &format!("{}{tail}", "a".repeat(n - tail.len())),
                ));
            }
        }
        values.push(Name::push(&mut pool, ".txt"));
        for pattern in [
            r"regex:^a",
            r"regex:a$",
            r"regex:^A$",
            r"regex:^a$|ks",
            r"regex:^A-test$",
            r"regex:^s",
            r"regex:k",
            r"regex:k$",
            r"regex:^k$",
            r"regex:a(?i)x",
            r"regex:a?",
            r"regex:ab*c",
            r"regex:a+{0}",
            r"regex:^k?x",
            r"regex:a{0,2}",
            r"regex:\.txt$",
            r"regex:a\.TXT",
            r"regex:a[bc]",
            r"regex:^te(s|x)t",
            r"regex:^t[es]+",
            r"regex:a.+t",
            r"regex:^a.*exe$",
            r"regex:\w+$",
            r"regex:.*",
            r"whole:a",
            r"whole:.",
            r"whole:9-",
            r"whole:.txt",
            r"whole:a-a",
            r"whole:_",
            r"whole:test",
            r"whole:k",
            r"whole:项目",
            r"whole:K",
            r"whole:ſ",
            r"regex:中文",
            r"regex:^K$",
            r"regex:ſ",
            r"regex:^ſ",
            r"regex:ſ$",
            r"regex:ſ\.txt$",
            r"regex:^Keys",
            r"regex:中文\.txt$",
            r"regex:^ſ\.K$",
            r"regex:ſ(?-i:s)",
            r"regex:ſ|k",
            r"whole:K.ſ",
            r"whole:ſyſtem",
            r"case:ſ",
            r"case:a.txt",
            r"case:a+a",
            r"case:项目",
            r"!File:Case:File",
            r"folder:regex:^ab$",
        ] {
            let exp = parse_token(pattern, false, false, &mut 0)?.regex.unwrap();
            for &name in &values {
                let s = name.get(&pool);
                assert_eq!(
                    exp.matches(name, &pool),
                    exp.regex.is_match(s),
                    "{pattern} {s:?}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn parent_cache_counts_the_entire_chain() -> io::Result<()> {
        let mut v = Volume {
            letter: 'D',
            ..Default::default()
        };
        let limit = PARENT_LIMIT as u64;
        for depth in 1..=limit + 2 {
            let id = 5 + depth;
            v.put_dir_name(id, id - 1, if depth == 1 { "source" } else { "a" });
        }
        // 先查浅层路径，再从临界点向下延伸。缓存命中不能使深度从零重新计数。
        for depth in [1, limit - 1, limit, limit + 1, limit + 2, limit] {
            let parent = 5 + depth;
            v.put_name(None, parent, "note.txt");
            assert_eq!(
                v.write_path(parent, None, &mut Vec::new(), &mut String::new())
                    .is_some(),
                depth <= limit
            );
            assert_eq!(
                v.path(&v.rows.last().unwrap().node).is_some(),
                depth <= limit
            );
        }
        for word in [
            "dir:source",
            "path:source",
            "!dir:missing",
            "dir:source !dir:missing",
            "",
        ] {
            let q = if word.is_empty() {
                Query::scoped(word, &[r"D:\source".into()])?
            } else {
                Query::new(word)?
            };
            let mut location = LocationPart::Cold;
            for _ in 0..2 {
                let mut found = Vec::new();
                q.scan(&v, false).visit(
                    &v.rows,
                    0,
                    None,
                    word.is_empty().then_some(&mut location),
                    |i, _, _| found.push(i),
                );
                assert_eq!(found, [0, 1, 2, 5], "{word}");
            }
        }
        Ok(())
    }

    #[test]
    fn parent_conditions_share_only_equivalent_paths() -> io::Result<()> {
        let mut v = Volume {
            letter: 'D',
            ..Default::default()
        };
        let collision = 6 + PARENT_SLOTS as u64;
        for (id, parent, name) in [
            (6, 5, "Source"),
            (collision, 5, "Local"),
            (9, 6, "Été"),
            (10, 9, "Bin"),
            (11, collision, "Bin"),
            (12, 5, "Other"),
            (13, 123456, "Missing"),
            (14, 15, "Cycle"),
            (15, 14, "Loop"),
        ] {
            v.put_dir_name(id, parent, name);
        }
        for parent in [5, 6, collision, 6, 10, 11, 12, 9, 13, 14, 15, 10] {
            v.put_name(None, parent, "readme.txt");
            v.put_name(None, parent, "local.exe");
        }
        let mut many = (0..PARENT_TERMS)
            .map(|n| format!("dir:dir{n} | "))
            .collect::<String>();
        many.push_str("path:local | dir:été !ext:exe");
        for word in [
            "readme",
            "dir:source",
            "path:local",
            "path:été",
            "ext:txt",
            "*.exe",
            "regex:^read",
            "readme | ext:exe",
            "readme | !dir:source",
            r"D:\source\",
            "dir:source | dir:local",
            "dir:missing | dir:été | dir:bin",
            "dir:source !dir:bin | path:local !path:exe",
            "dir:bin | path:source !ext:txt",
            r"D:\source\ | path:local",
            r"!dir:été path:source\été",
            &many,
        ] {
            for roots in [
                vec![],
                vec![r"D:\source".into(), r"D:\local".into()],
                vec![r"C:\".into(), r"D:\source\Été".into()],
                vec![r"D:\".into(), r"C:\other".into()],
            ] {
                let mut query = Query::scoped(word, &roots)?;
                if !roots.is_empty() {
                    query.exclude(&[r"D:\local\bin".into()])?;
                }
                let mut scan = query.scan(&v, false);
                let mut full = query.scan(&v, false);
                full.parent_terms.clear();
                let mut expected = Vec::new();
                for (i, row) in v.rows.iter().enumerate() {
                    let rank = full.combined(&row.node, i, None);
                    assert_eq!(
                        scan.match_terms(&row.node, i),
                        rank,
                        "{word} roots={roots:?} row={i}"
                    );
                    if let Some(rank) = rank {
                        expected.push((i, rank));
                    }
                }
                check_cached_ranks(&v, &query, &expected, word);
                if !roots.is_empty() {
                    // 测试实际分派，整盘混选时应直接扫描，其他范围继续建立缓存。
                    let mut cache = LocationCache::default();
                    let parts = cache.prepare(&v, &query);
                    assert_eq!(parts.is_none(), roots.iter().any(|p| p == r"D:\"));
                    let mut direct = Vec::new();
                    query.scan(&v, false).visit(
                        &v.rows,
                        0,
                        None,
                        parts.map(|p| &mut p[0][0]),
                        |i, _, rank| direct.push((i, rank)),
                    );
                    assert_eq!(direct, expected, "{word} roots={roots:?}");
                    // 首次收集位置和复用候选时都必须重新匹配其他路径条件。
                    let mut location = LocationPart::Cold;
                    for _ in 0..2 {
                        let mut got = Vec::new();
                        query.scan(&v, false).visit(
                            &v.rows,
                            0,
                            None,
                            Some(&mut location),
                            |i, _, rank| got.push((i, rank)),
                        );
                        assert_eq!(got, expected, "{word} roots={roots:?}");
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn literal_groups_preserve_exclusions_and_best_rank() -> io::Result<()> {
        let mut v = Volume {
            letter: 'D',
            ..Default::default()
        };
        for text in ["a", "AB.exe", "aaab.txt", "ba", "K中", "Σ", "![中]", "z"] {
            v.put_name(None, 5, text);
        }
        for n in [31, 32, 63, 64, 65] {
            v.put_name(None, 5, &format!("{}a", "x".repeat(n - 1)));
        }
        v.put_name(None, 5, "b");
        for q in [
            "a | AB",
            "aa ab | !b !z",
            "a !ab | !a b",
            "a !a | z",
            "k 中 | σ",
            "xa | ab",
            "file:a | C:b",
            "file: | 中",
            "a | regex:^x",
        ] {
            let query = Query::new(q)?;
            let mut scan = query.scan(&v, false);
            let mut check = query.scan(&v, false);
            for (i, row) in v.rows.iter().enumerate() {
                assert_eq!(
                    scan.match_terms(&row.node, i),
                    check.combined(&row.node, i, None),
                    "{q} row={i}"
                );
            }
        }
        Ok(())
    }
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
