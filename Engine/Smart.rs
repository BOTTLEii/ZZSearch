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
            let readings = ch.to_pinyin_multi();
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
            if converted && best.as_ref().is_some_and(|r| r.start == 0) {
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

pub(super) struct Fuzzy {
    pub(super) key: String,
    direct: Matcher,
    edit: bool,
    ascii: bool,
    reject_ascii: bool,
}

impl Fuzzy {
    pub(super) fn new(key: &str) -> Self {
        let ascii = key.is_ascii();
        let edit = key.chars().take(4).count() == 4;
        Self {
            ascii,
            // 一次编辑至多消掉一个非 ASCII 字符。
            reject_ascii: !ascii
                && (!edit || key.chars().filter(|c| !c.is_ascii()).nth(1).is_some()),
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
    fn ascii_rank(&self, name: &[u8]) -> Option<usize> {
        let key = self.key.as_bytes();
        if name.len() + usize::from(self.edit) < key.len() {
            return None;
        }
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
    pub(super) fn find(
        &self,
        name: &str,
        mut marks: Option<&mut Vec<Range<usize>>>,
    ) -> Option<usize> {
        // ASCII 用连续字节比较，不必为每个候选解码字符。高亮和非 ASCII 沿用逐字符路径。
        if marks.is_none() && name.is_ascii() {
            if self.ascii {
                return self.ascii_rank(name.as_bytes());
            }
            if self.reject_ascii {
                return None;
            }
        }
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

#[cfg(test)]
#[test]
fn ascii_matches_scalar() {
    // 与关闭字节加速的逐字路径对照，包括重复字母、交换、删除和末尾缺字。
    for key in ["a", "ab", "aab", "abca", "aaaa", "abcabc", "abcdabcd"] {
        let fast = Fuzzy::new(key);
        let mut slow = Fuzzy::new(key);
        slow.ascii = false;
        for mut n in 0..16384 {
            let mut name = String::new();
            for _ in 0..7 {
                name.push(['A', 'b', 'c', 'd'][n % 4]);
                n /= 4;
            }
            assert_eq!(
                fast.find(&name, None),
                slow.find(&name, None),
                "{key} {name}"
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
            let rank = f.find(&name.folded(&pool), None);
            let mut marks = Vec::new();
            let original = f.find(&fold(text), Some(&mut marks));
            assert_eq!(rank, original, "{key} {text}");
        }
    }
}
