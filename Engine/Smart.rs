use super::*;
use pinyin::ToPinyinMulti;
use std::ops::Range;

// 多音字只保留已匹配到的查询位置。同一位置只保留最早起点，不枚举整条名称的读音组合。
#[derive(Default)]
pub(super) struct Phonetic {
    active: Vec<(usize, usize)>,
    next: Vec<(usize, usize)>,
}

impl Phonetic {
    pub(super) fn find(&mut self, name: &str, key: &str, initials: bool) -> Option<Range<usize>> {
        if name.is_ascii() || key.is_empty() {
            return None;
        }
        self.active.clear();
        let mut best: Option<Range<usize>> = None;
        let mut converted = false;
        for (at, ch) in name.char_indices() {
            // 没有未完成的读音时，ASCII 只能从与查询首字节相同的位置开始。
            let readings = if ch.is_ascii() {
                if self.active.is_empty() && !(ch as u8).eq_ignore_ascii_case(&key.as_bytes()[0]) {
                    continue;
                }
                None
            } else {
                ch.to_pinyin_multi()
            };
            converted |= readings.is_some();
            let end = at + ch.len_utf8();
            self.active.push((0, at));
            self.next.clear();
            let mut advance = |piece: &str, syllable: bool| {
                for &(used, start) in &self.active {
                    let rest = &key.as_bytes()[used..];
                    // 全拼允许从首音节中间开始，后续音节必须连续。
                    let offsets = if syllable && used == 0 {
                        piece.len()
                    } else {
                        1
                    };
                    for offset in 0..offsets {
                        let part = &piece.as_bytes()[offset..];
                        let n = rest.len().min(part.len());
                        if n == 0 || !rest[..n].eq_ignore_ascii_case(&part[..n]) {
                            continue;
                        }
                        if n == rest.len() {
                            if best.as_ref().is_none_or(|r| start < r.start) {
                                best = Some(start..end);
                            }
                        } else if let Some((_, old)) =
                            self.next.iter_mut().find(|(pos, _)| *pos == used + n)
                        {
                            *old = (*old).min(start);
                        } else {
                            self.next.push((used + n, start));
                        }
                    }
                }
            };
            let mut buf = [0; 4];
            if ch.is_ascii() || readings.is_some() {
                advance(ch.encode_utf8(&mut buf), false);
            } else {
                advance(&ch.to_lowercase().collect::<String>(), false);
            }
            if let Some(readings) = readings {
                for py in readings {
                    if !initials {
                        advance(py.plain(), true);
                    }
                    advance(py.first_letter(), false);
                }
            }
            std::mem::swap(&mut self.active, &mut self.next);
            // 只保留最早起点，已开始的音节都不可能再提前命中时就可以结束。
            if converted
                && best
                    .as_ref()
                    .is_some_and(|r| self.active.iter().all(|&(_, at)| at >= r.start))
            {
                break;
            }
        }
        if converted {
            best
        } else {
            None
        }
    }
}

pub(super) fn rank(name: &str, span: &Range<usize>) -> usize {
    if span.start != 0 {
        CONTAINS
    } else if span.end == name.len() {
        0
    } else {
        PREFIX
    }
}

// 对至少四个字符的关键词容许一次替换、缺字、多字或相邻交换。命中完整子串时不走此分支。
fn one_edit(s: &str, key: &str) -> Option<usize> {
    let mut text = s.chars();
    let mut query = key.chars();
    while let Some(q) = query.next() {
        let before = text.as_str();
        let ch = text.next();
        if ch.is_some_and(|c| c.eq_ignore_ascii_case(&q)) {
            continue;
        }
        let rest = query.as_str();
        let after = text.as_str();
        let ends = |tail: &str, needle: &str| {
            tail.as_bytes()
                .get(..needle.len())
                .filter(|v| v.eq_ignore_ascii_case(needle.as_bytes()))
                .map(|_| s.len() - tail.len() + needle.len())
        };
        if let Some(n) = ends(before, rest).or_else(|| ends(after, rest)) {
            return Some(n);
        }
        if let Some(next) = text.next() {
            if next.eq_ignore_ascii_case(&q) {
                if let Some(n) = ends(text.as_str(), rest) {
                    return Some(n);
                }
                if query
                    .next()
                    .is_some_and(|q2| ch.is_some_and(|c| c.eq_ignore_ascii_case(&q2)))
                {
                    return ends(text.as_str(), query.as_str());
                }
            }
        }
        return None;
    }
    Some(s.len() - text.as_str().len())
}

// 查询词与纯 ASCII 文件名比较时可用的匹配方式。
enum AsciiKey {
    Plain,
    One { start: usize, end: usize },
    Never,
}

pub(super) struct Fuzzy {
    pub(super) key: String,
    direct: Matcher,
    edit: bool,
    ascii: AsciiKey,
}

impl Fuzzy {
    pub(super) fn new(key: &str) -> Self {
        let edit = key.chars().take(4).count() == 4;
        let mut other = key.char_indices().filter(|(_, c)| !c.is_ascii());
        let ascii = match other.next() {
            None => AsciiKey::Plain,
            Some((i, c)) if edit && other.next().is_none() => AsciiKey::One {
                start: i,
                end: i + c.len_utf8(),
            },
            Some(_) => AsciiKey::Never,
        };
        Self {
            ascii,
            key: key.into(),
            direct: Matcher::new(key),
            edit,
        }
    }
    // 跳字失败后才检查一次编辑，多出的文本字符已经由跳字覆盖。
    fn ascii_edit(&self, name: &[u8]) -> Option<usize> {
        let key = self.key.as_bytes();
        let mut tail = name;
        while tail.len() + 1 >= key.len() {
            let c = tail[0].to_ascii_lowercase();
            if c == key[0] || c == key[1] {
                let same = |s: &[u8], q: &[u8]| {
                    s.get(..q.len()).is_some_and(|p| p.eq_ignore_ascii_case(q))
                };
                let n = tail
                    .iter()
                    .zip(key)
                    .take_while(|(a, b)| a.eq_ignore_ascii_case(b))
                    .count();
                let s = &tail[n..];
                let q = &key[n..];
                if q.is_empty()
                    || same(s, &q[1..])
                    || s.get(1..).is_some_and(|t| same(t, &q[1..]))
                    || (q.len() >= 2
                        && s.len() >= 2
                        && s[0].eq_ignore_ascii_case(&q[1])
                        && s[1].eq_ignore_ascii_case(&q[0])
                        && same(&s[2..], &q[2..]))
                {
                    return Some(EDIT);
                }
            }
            tail = &tail[1..];
        }
        None
    }
    // 纯 ASCII 名称只能删去或替换查询中唯一的非 ASCII 字符。其余两段必须连续匹配。
    fn mixed_edit(&self, name: &[u8], start: usize, end: usize) -> Option<usize> {
        let key = self.key.as_bytes();
        let (head, tail) = (&key[..start], &key[end..]);
        let span = name.len().checked_sub(head.len() + tail.len())?;
        let ch = if head.is_empty() { tail[0] } else { head[0] };
        for i in memchr::memchr2_iter(ch, ch.to_ascii_uppercase(), &name[..=span]) {
            if !name[i..i + start].eq_ignore_ascii_case(head) {
                continue;
            }
            let rest = &name[i + start..];
            if rest[..tail.len()].eq_ignore_ascii_case(tail)
                || (i < span && rest[1..][..tail.len()].eq_ignore_ascii_case(tail))
            {
                return Some(EDIT);
            }
        }
        None
    }
    // 每一位表示当前查询前缀可以结束的名称位置。连续匹配、一次编辑和贪心跳字并行推进。
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    fn short_rank(&self, name: &[u8], window: &[u8; 64]) -> Option<usize> {
        let block = BytePositions::load(window);
        let key = self.key.as_bytes();
        let valid = u64::MAX >> (64 - name.len());
        let mask = |q| block.hits(q) & valid;
        let lowest = |bits: u64| bits & bits.wrapping_neg();
        let mut exact = mask(key[0]);
        let mut previous = exact;
        let mut before = u64::MAX;
        let mut edited = u64::MAX;
        let first = lowest(exact);
        let mut last = first;
        for (i, &q) in key.iter().enumerate().skip(1) {
            let hits = mask(q);
            last = lowest(hits & (last.wrapping_neg() << 1));
            // 已编辑的前缀再匹配一字，或本次替换、删除、交换相邻两字。多出的文本字符由跳字覆盖。
            let swap = ((before & hits) << 1) & previous;
            let extend = ((edited << 1) | u64::from(i == 1)) & hits;
            edited = extend | (exact << 1) | exact | swap;
            previous = hits;
            before = exact << 1;
            exact = before & hits;
            if edited | last == 0 {
                return None;
            }
        }
        if exact != 0 {
            let start = exact.trailing_zeros() as usize + 1 - key.len();
            return Some(self.direct.rank_at(name, start));
        }
        if last != 0 {
            let width = last.trailing_zeros() - first.trailing_zeros() + 1;
            return Some(if width <= key.len() as u32 + 3 {
                NEAR
            } else {
                DISTANT
            });
        }
        (self.edit && edited & valid != 0).then_some(EDIT)
    }
    fn ascii_rank(&self, name: &[u8]) -> Option<usize> {
        let key = self.key.as_bytes();
        let mut rest = name;
        let mut gaps = 0;
        for (i, &ch) in key.iter().enumerate() {
            let Some(at) = memchr::memchr2(ch, ch.to_ascii_uppercase(), rest) else {
                if !self.edit {
                    return None;
                }
                // 跳字在 i 处失败，一次编辑只能发生在 i 或更早，余下的字符必须仍能依次找到。
                let mut suffix = name;
                for &c in key[i + 1..].iter().rev() {
                    let last = memchr::memrchr2(c, c.to_ascii_uppercase(), suffix)?;
                    suffix = &suffix[..last];
                }
                return self.ascii_edit(name);
            };
            if i != 0 {
                gaps += at;
            }
            rest = &rest[at + 1..];
        }
        self.direct
            .rank_bytes(name)
            .or(Some(if gaps <= 3 { NEAR } else { DISTANT }))
    }
    pub(super) fn rank(&self, name: Name, pool: &str) -> Option<usize> {
        if name.is_ascii() {
            let bytes = &pool.as_bytes()[name.range()];
            return match self.ascii {
                AsciiKey::Plain => {
                    if bytes.len() + usize::from(self.edit) < self.key.len() {
                        return None;
                    }
                    #[cfg(target_arch = "x86_64")]
                    if let Some(window) = self.direct.short_window(name, pool) {
                        return unsafe { self.short_rank(bytes, window) };
                    }
                    self.ascii_rank(bytes)
                }
                AsciiKey::Never => None,
                AsciiKey::One { start, end } => self.mixed_edit(bytes, start, end),
            };
        }
        self.find(&name.folded(pool), None)
    }
    pub(super) fn find(
        &self,
        name: &str,
        mut marks: Option<&mut Vec<Range<usize>>>,
    ) -> Option<usize> {
        if let Some(rank) = self.direct.rank_bytes(name.as_bytes()) {
            if let Some(out) = marks {
                super::literal_spans(name, &self.key, out);
            }
            return Some(rank);
        }
        let mut chars = name.char_indices();
        let mut found = true;
        let mut gaps = 0;
        let mut previous = None;
        for q in self.key.chars() {
            let Some((pos, c)) = chars.find(|(_, c)| c.eq_ignore_ascii_case(&q)) else {
                found = false;
                break;
            };
            if let Some(end) = previous {
                gaps += name[end..pos].chars().take(4).count();
            }
            previous = Some(pos + c.len_utf8());
            if let Some(out) = marks.as_deref_mut() {
                out.push(pos..pos + c.len_utf8());
            }
        }
        if found {
            return Some(if gaps <= 3 { NEAR } else { DISTANT });
        }
        if let Some(out) = marks.as_deref_mut() {
            out.clear()
        }
        if self.edit {
            let first = self.key.chars().next()?;
            let second = self.key.chars().nth(1)?;
            for (i, c) in name.char_indices() {
                if c.eq_ignore_ascii_case(&first) || c.eq_ignore_ascii_case(&second) {
                    if let Some(len) = one_edit(&name[i..], &self.key) {
                        if let Some(out) = marks {
                            out.push(i..i + len);
                        }
                        return Some(EDIT);
                    }
                }
            }
        }
        None
    }
}

#[test]
fn phonetic_matches_keep_the_earliest_span() {
    let mut search = Phonetic::default();
    for (text, key, initials, expected) in [
        ("CQ.txt", "cq", true, None),
        ("CQÉ.txt", "cq", false, None),
        ("ABC_重庆", "bc", false, Some(1..3)),
        ("File2026重庆cq", "6cq", true, Some(7..14)),
        ("test重庆银行yh", "ongqyh", false, Some(4..16)),
        ("-重q-重庆", "cq", true, Some(1..5)),
        ("İX目录", "i\u{307}xm", true, Some(0..6)),
        ("前🐾A重庆", "🐾acq", true, Some(3..14)),
        ("重庆", "", false, None),
    ] {
        assert_eq!(search.find(text, key, initials), expected, "{text} {key}");
    }
}

#[cfg(test)]
#[test]
fn ascii_matches_scalar() {
    // 与关闭字节加速的逐字路径对照，包括重复字母、交换、删除和末尾缺字。
    for key in [
        "a", "ab", "aab", "abca", "aaaa", "abcabc", "abcdabcd", "项abc", "a项bc", "aa项a", "ab中d",
        "abc项", "a🙂bcd", "a中b文", "ab中",
    ] {
        let fast = Fuzzy::new(key);
        let mut pool = String::new();
        for mut n in 0..16384 {
            let mut name = String::new();
            for _ in 0..7 {
                name.push(['A', 'b', 'c', 'd'][n % 4]);
                n /= 4;
            }
            pool.clear();
            let packed = Name::push(&mut pool, &name);
            let expected = fast.find(&name, None);
            assert_eq!(fast.rank(packed, &pool), expected, "{key} {name}");
            // 池尾走逐字节路径，追加相邻名称后可走整块匹配。后面的字节不能补齐前面的名称。
            pool.push_str("abcdabcdabcdabcdabcdabcdabcdabcdabcdabcdabcdabcdabcdabcdabcdabcd");
            assert_eq!(fast.rank(packed, &pool), expected, "{key} {name}");
        }
    }
}

#[cfg(test)]
#[test]
fn name_boundaries_preserve_literal_and_fuzzy_ranks() {
    let mut pool = String::new();
    for key in [
        "a",
        "ab",
        "abcd",
        "x.ab",
        "z[~]",
        "ab_cd",
        "ab-cd.exe",
        "a@bc",
    ] {
        let search = Fuzzy::new(key);
        for len in [1, 2, 3, 15, 16, 30, 31, 32, 33, 61, 62, 63, 64, 65] {
            for tail in [
                "A",
                "Abcd",
                "aCbd",
                "abD",
                "aB---Cd",
                "Ab----cd",
                "x.Ab",
                "Z[~]",
                "aB_cd",
                "ab-CD.EXE",
                "A@bC",
                "a`bc",
            ] {
                let text = format!("{tail:->len$}");
                pool.clear();
                pool.push_str("前项");
                let packed = Name::push(&mut pool, &text);
                pool.push_str(key);
                pool.push_str(&"A".repeat(64));
                assert_eq!(
                    search.direct.rank(packed, &pool),
                    search.direct.rank_bytes(text.as_bytes()),
                    "{key} {text}"
                );
                assert_eq!(
                    search.rank(packed, &pool),
                    search.find(&text, None),
                    "{key} {text}"
                );
            }
        }
    }
    for len in [31, 32, 33, 63, 64, 65] {
        let key = "a".repeat(len - 1) + "z";
        let search = Fuzzy::new(&key);
        for text in [
            key.clone(),
            key[1..].into(),
            "a".repeat(len),
            "a".repeat(len - 1),
        ] {
            let packed = Name::push(&mut pool, &text);
            pool.push_str(&key);
            assert_eq!(
                search.rank(packed, &pool),
                search.find(&text, None),
                "{key} {text}"
            );
        }
    }
}

#[cfg(test)]
#[test]
fn folded_names_preserve_fuzzy_ranks_and_single_edits() {
    let mut pool = String::new();
    for key in [
        "abc中", "ab中d", "中bcd", "中b文d", "abc", "abcde", "aabcde", "kbcde", "a🙂cd",
    ] {
        let f = Fuzzy::new(key);
        for text in [
            "abc",
            "Abcd",
            "ABD",
            "aZcd",
            "aBC中",
            "Ab中D",
            "abＤ",
            "a🙂cd",
            "KBCDe",
            "🙂ABcdÉ",
            "aAbdce",
            "ACBDe.文",
            "Æİ文A-B_CD",
        ] {
            let name = Name::push(&mut pool, text);
            let rank = f.rank(name, &pool);
            let mut marks = Vec::new();
            let original = f.find(&fold(text), Some(&mut marks));
            assert_eq!(rank, original, "{key} {text}");
        }
    }
}
