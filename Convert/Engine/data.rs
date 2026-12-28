use super::{read_limited, Result};
use encoding_rs::{Encoding, GBK};
use serde_json::{json, Value};
use std::{io::Write, path::Path};

pub fn decode(bytes: &[u8], label: Option<&str>) -> Result<String> {
    Ok(decode_text(bytes, label)?.into_owned())
}

fn decode_text<'a>(bytes: &'a [u8], label: Option<&str>) -> Result<std::borrow::Cow<'a, str>> {
    let source = if let Some(l) = label {
        let enc = Encoding::for_label(l.as_bytes()).ok_or("无法识别源编码")?;
        Some((
            enc,
            Encoding::for_bom(bytes)
                .filter(|(e, _)| *e == enc)
                .map_or(0, |(_, n)| n),
        ))
    } else {
        Encoding::for_bom(bytes)
    };
    let s = if let Some((enc, skip)) = source {
        enc.decode_without_bom_handling_and_without_replacement(&bytes[skip..])
    } else if let Ok(text) = std::str::from_utf8(bytes) {
        Some(std::borrow::Cow::Borrowed(text))
    } else {
        GBK.decode_without_bom_handling_and_without_replacement(bytes)
    }
    .ok_or("源文本编码不符，请指定 --from-encoding")?;
    if s.contains('\0') {
        return Err("包含空字符，请检查是否为无 BOM 的 UTF-16 或二进制文件".into());
    }
    Ok(s)
}
pub fn recode(path: &Path, label: Option<&str>, target: &str, mut out: impl Write) -> Result<()> {
    let bytes = read_limited(path, 32)?;
    let s = decode_text(&bytes, label)?;
    match target {
        "utf8" => out.write_all(s.as_bytes())?,
        "utf8bom" => write!(out, "\u{feff}{s}")?,
        "utf16" | "utf16be" => {
            let le = target == "utf16";
            out.write_all(if le { b"\xff\xfe" } else { b"\xfe\xff" })?;
            // 按 UTF-8 字符边界分块，转换后按指定字节序整块写出。
            let mut units = [0u16; 8192];
            let mut bytes = [0u8; 16384];
            let mut rest = s.as_ref();
            while !rest.is_empty() {
                let (part, next) = rest.split_at(rest.floor_char_boundary(units.len()));
                let n = encoding_rs::mem::convert_str_to_utf16(part, &mut units);
                for (pair, unit) in bytes.chunks_exact_mut(2).zip(&units[..n]) {
                    let b = if le {
                        unit.to_le_bytes()
                    } else {
                        unit.to_be_bytes()
                    };
                    pair.copy_from_slice(&b);
                }
                out.write_all(&bytes[..n * 2])?;
                rest = next;
            }
        }
        "crlf" | "lf" => {
            // CR、LF 不可能出现在 UTF-8 多字节字符内部。转 LF 时已有的单个 LF 直接随正文写出。
            let mut rest = s.as_bytes();
            let lf = target == "lf";
            let newline: &[u8] = if lf { b"\n" } else { b"\r\n" };
            while let Some(pos) = if lf {
                memchr::memchr(b'\r', rest)
            } else {
                memchr::memchr2(b'\r', b'\n', rest)
            } {
                out.write_all(&rest[..pos])?;
                out.write_all(newline)?;
                rest = rest[pos..]
                    .strip_prefix(b"\r\n")
                    .unwrap_or(&rest[pos + 1..]);
            }
            out.write_all(rest)?;
        }
        _ => {
            let (data, _, loss) = Encoding::for_label(target.as_bytes())
                .ok_or("未知编码")?
                .encode(&s);
            if loss {
                return Err("目标编码无法表示全部字符".into());
            }
            out.write_all(&data)?;
        }
    }
    Ok(())
}

fn ini(s: &str) -> Result<Value> {
    let mut root = json!({});
    let mut section = "";
    for line in s
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with([';', '#']))
    {
        if let Some(name) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            section = name.trim();
            if section.is_empty() || root.get(section).is_some() {
                return Err("空或重复 INI 分节".into());
            }
            root[section] = json!({});
        } else {
            let (k, v) = line.split_once('=').ok_or("INI 缺少等号")?;
            let k = k.trim();
            let obj = if section.is_empty() {
                &mut root
            } else {
                &mut root[section]
            };
            if k.is_empty() || obj.get(k).is_some() {
                return Err("空或重复 INI 键".into());
            }
            obj[k] = Value::String(v.trim().into());
        }
    }
    Ok(root)
}

fn write_ini(v: &Value, mut w: impl Write) -> Result<()> {
    let entries = v.as_object().ok_or("INI 需要对象")?;
    for (key, val) in entries
        .iter()
        .filter(|(_, v)| !v.is_object())
        .chain(entries.iter().filter(|(_, v)| v.is_object()))
    {
        if key.trim().is_empty()
            || key.starts_with(['#', ';'])
            || key.contains(['=', '[', ']', '\n', '\r'])
        {
            return Err("非法 INI 键".into());
        }
        if let Some(obj) = val.as_object() {
            if obj.values().any(Value::is_object) {
                return Err("INI 不支持多级分节".into());
            }
            writeln!(w, "[{key}]")?;
            write_section(obj, &mut w)?;
        } else {
            write_pair(key, val, &mut w)?;
        }
    }
    Ok(())
}
fn write_section(obj: &serde_json::Map<String, Value>, w: &mut impl Write) -> Result<()> {
    for (k, v) in obj {
        write_pair(k, v, w)?
    }
    Ok(())
}
fn write_pair(k: &str, v: &Value, w: &mut impl Write) -> Result<()> {
    if v.is_array()
        || v.is_null()
        || k.trim().is_empty()
        || k.starts_with(['#', ';'])
        || k.contains(['=', '[', ']', '\n', '\r'])
    {
        return Err("INI 不支持此键或值".into());
    }
    let value = if let Some(s) = v.as_str() {
        s.to_owned()
    } else {
        v.to_string()
    };
    if value.contains(['\n', '\r']) {
        return Err("INI 不支持多行值".into());
    }
    writeln!(w, "{k}={value}")?;
    Ok(())
}
pub fn check_xml(s: &str) -> Result<()> {
    if s.chars().any(|c| {
        matches!(c, '\u{fffe}' | '\u{ffff}') || (c < ' ' && !matches!(c, '\t' | '\n' | '\r'))
    }) {
        return Err("文本包含 XML 不允许的字符".into());
    }
    Ok(())
}
pub fn escape(s: &str) -> std::borrow::Cow<'_, str> {
    let mut out = String::new();
    if escape_into(s, &mut out) {
        std::borrow::Cow::Owned(out)
    } else {
        std::borrow::Cow::Borrowed(s)
    }
}

// 只在遇到首个特殊字符时写入。ASCII 字节所在位置必为 UTF-8 字符边界。
pub(super) fn escape_into(s: &str, out: &mut String) -> bool {
    out.clear();
    let mut start = 0;
    for (i, byte) in s.bytes().enumerate() {
        let entity = match byte {
            b'&' => "&amp;",
            b'<' => "&lt;",
            b'>' => "&gt;",
            b'"' => "&quot;",
            b'\'' => "&apos;",
            _ => continue,
        };
        if start == 0 {
            out.reserve(s.len() + entity.len());
        }
        out.push_str(&s[start..i]);
        out.push_str(entity);
        start = i + 1;
    }
    if start != 0 {
        out.push_str(&s[start..]);
    }
    start != 0
}

fn xml(node: roxmltree::Node, depth: usize) -> Result<Value> {
    if depth > 64 {
        return Err("XML 层级过深".into());
    }
    let mut obj = json!({});
    for attr in node.attributes() {
        obj[format!("@{}", attr.name())] = attr.value().into()
    }
    let mut text = String::new();
    for child in node.children() {
        if child.is_text() {
            text.push_str(child.text().unwrap_or_default());
        }
        if !child.is_element() {
            continue;
        }
        let name = child.tag_name().name();
        let v = xml(child, depth + 1)?;
        if let Some(old) = obj.get_mut(name) {
            if !old.is_array() {
                *old = Value::Array(vec![old.take()])
            }
            old.as_array_mut().unwrap().push(v)
        } else {
            obj[name] = v
        }
    }
    if obj == json!({}) {
        return Ok(text.into());
    }
    if !text.trim().is_empty() {
        obj["#text"] = text.into()
    }
    Ok(obj)
}
fn write_xml(v: &Value, w: &mut impl Write) -> Result<()> {
    match v {
        Value::Array(a) => {
            for item in a {
                write!(w, "<item>")?;
                write_xml(item, w)?;
                write!(w, "</item>")?;
            }
        }
        Value::Object(m) => {
            for (k, item) in m {
                check_xml(k)?;
                let ok = k.starts_with(|c: char| c.is_alphabetic() || c == '_')
                    && k.chars().all(|c| c.is_alphanumeric() || "_.-".contains(c));
                if ok {
                    write!(w, "<{k}>")?
                } else {
                    write!(w, "<field name=\"{}\">", escape(k))?
                }
                write_xml(item, w)?;
                write!(w, "</{}>", if ok { k } else { "field" })?;
            }
        }
        Value::String(s) => {
            check_xml(s)?;
            write!(w, "{}", escape(s))?
        }
        Value::Null => (),
        _ => write!(w, "{v}")?,
    }
    Ok(())
}
// serde_json 开启了任意精度，跨格式时显式序列化数值，避免泄漏内部标记。
struct Portable<'a>(&'a Value);
impl serde::Serialize for Portable<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        match self.0 {
            Value::Object(obj) => s.collect_map(obj.iter().map(|(k, v)| (k, Portable(v)))),
            Value::Array(arr) => s.collect_seq(arr.iter().map(Portable)),
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    s.serialize_i64(i)
                } else if let Some(u) = n.as_u64() {
                    s.serialize_u64(u)
                } else if let Some(f) = n
                    .as_f64()
                    .filter(|f| serde_json::Number::from_f64(*f).as_ref() == Some(n))
                {
                    s.serialize_f64(f)
                } else {
                    Err(serde::ser::Error::custom("数字精度超出目标范围"))
                }
            }
            v => v.serialize(s),
        }
    }
}
pub fn convert(path: &Path, src: &str, to: &str, mut w: impl Write) -> Result<()> {
    let bytes = read_limited(path, 16)?;
    let s = std::str::from_utf8(&bytes)?.trim_start_matches('\u{feff}');
    // 顶层对象仍需按键排序，数组则只保留当前元素。
    if src == "json" && s.trim_start().starts_with('[') {
        match to {
            "pretty" => {
                return super::table::format_array(s, &mut serde_json::Serializer::pretty(w))
            }
            "minify" => return super::table::format_array(s, &mut serde_json::Serializer::new(w)),
            _ => (),
        }
    }
    let v: Value = match src {
        "vcf" | "ics" => records(s, src)?,
        "json" => serde_json::from_str(s)?,
        "jsonl" => Value::Array(
            s.lines()
                .filter(|l| !l.trim().is_empty())
                .map(serde_json::from_str)
                .collect::<serde_json::Result<_>>()?,
        ),
        "yaml" | "yml" => yaml_serde::from_str(s)?,
        "toml" => toml::from_str(s)?,
        "ini" => ini(s)?,
        "xml" => {
            let doc = roxmltree::Document::parse(s)?;
            let n = doc.root_element();
            json!({(n.tag_name().name()):xml(n,0)?})
        }
        _ => return Err("不支持的数据输入".into()),
    };
    match to {
        "json" | "pretty" => serde_json::to_writer_pretty(w, &v)?,
        "csv" | "tsv" => {
            let mut csv = csv::WriterBuilder::new()
                .delimiter(if to == "csv" { b',' } else { b'\t' })
                .from_writer(w);
            let rows = v.as_array().ok_or("需要记录数组")?;
            csv.write_record(rows[0].as_object().ok_or("需要对象")?.keys())?;
            for row in rows {
                csv.write_record(
                    row.as_object()
                        .ok_or("需要对象")?
                        .values()
                        .map(|v| v.as_str().unwrap_or_default()),
                )?
            }
            csv.flush()?;
        }
        "minify" => serde_json::to_writer(w, &v)?,
        "jsonl" => {
            for row in v.as_array().ok_or("JSONL 需要数组")? {
                writeln!(w, "{row}")?
            }
        }
        "yaml" | "toml" => {
            let s = if to == "yaml" {
                yaml_serde::to_string(&Portable(&v))?
            } else {
                toml::to_string_pretty(&Portable(&v))?
            };
            w.write_all(s.as_bytes())?
        }
        "ini" => write_ini(&v, w)?,
        "xml" => {
            write!(w, "<root>")?;
            write_xml(&v, &mut w)?;
            write!(w, "</root>")?;
        }
        _ => return Err("不支持的数据目标".into()),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn encodings() -> Result<()> {
        let p = tempfile::NamedTempFile::new()?;
        std::fs::write(p.path(), "中文\r\n")?;
        for enc in ["utf16", "utf16be", "gbk", "big5", "utf8bom"] {
            let mut out = vec![];
            recode(p.path(), None, enc, &mut out)?;
            assert_eq!(decode(&out, (enc == "big5").then_some(enc))?, "中文\r\n");
        }
        std::fs::write(p.path(), "\u{feff}甲\r\n\n乙\r\r\n丙")?;
        for (target, expected) in [("lf", "甲\n\n乙\n\n丙"), ("crlf", "甲\r\n\r\n乙\r\n\r\n丙")]
        {
            let mut out = vec![];
            recode(p.path(), None, target, &mut out)?;
            assert_eq!(out, expected.as_bytes());
        }
        std::fs::write(p.path(), "🍉")?;
        assert!(recode(p.path(), None, "gbk", vec![]).is_err());
        for text in [
            String::new(),
            format!("{}🍉甲{}", "a".repeat(8191), "世界Ω".repeat(3000)),
        ] {
            std::fs::write(p.path(), &text)?;
            for target in ["utf16", "utf16be"] {
                let mut actual = vec![];
                recode(p.path(), None, target, &mut actual)?;
                let expected: Vec<_> = std::iter::once(0xfeff)
                    .chain(text.encode_utf16())
                    .flat_map(|unit| {
                        if target == "utf16" {
                            unit.to_le_bytes()
                        } else {
                            unit.to_be_bytes()
                        }
                    })
                    .collect();
                assert_eq!(actual, expected);
            }
        }
        Ok(())
    }
    #[test]
    fn normalizes_adjacent_and_final_line_breaks() -> Result<()> {
        let p = tempfile::NamedTempFile::new()?;
        for (src, expected) in [
            ("", ""),
            ("\n", "\n"),
            ("\r", "\n"),
            ("\r\n", "\n"),
            ("甲\n乙\n🍉", "甲\n乙\n🍉"),
            ("\r\n\n\r丙\r\r\n", "\n\n\n丙\n\n"),
        ] {
            std::fs::write(p.path(), src)?;
            for target in ["lf", "crlf"] {
                let mut out = vec![];
                recode(p.path(), None, target, &mut out)?;
                let newline = if target == "lf" { "\n" } else { "\r\n" };
                assert_eq!(out, expected.replace('\n', newline).as_bytes());
            }
        }
        Ok(())
    }
    #[test]
    fn array_format_matches_whole_document() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        for s in [
            "[]",
            " \n [[],{},[[1,2],null],true]",
            r#"[{"z":"a\nb","a":12345678901234567890123456789,"c":1.20e-30},{"z":1,"z":2}]"#,
            r#"{"z":1,"a":[1,2,3]}"#,
            "false",
        ] {
            let value: Value = serde_json::from_str(s)?;
            std::fs::write(file.path(), format!("\u{feff}{s}"))?;
            for (target, expected) in [
                ("pretty", serde_json::to_vec_pretty(&value)?),
                ("minify", serde_json::to_vec(&value)?),
            ] {
                let mut out = Vec::new();
                convert(file.path(), "json", target, &mut out)?;
                assert_eq!(out, expected);
            }
        }
        for invalid in ["[1,2", "[1] [2]", "[1,]", "[1]x"] {
            std::fs::write(file.path(), invalid)?;
            assert!(convert(file.path(), "json", "pretty", Vec::new()).is_err());
        }
        Ok(())
    }

    #[test]
    fn escapes_once_and_borrows_plain_text() {
        assert!(matches!(escape("中文🙂"), std::borrow::Cow::Borrowed(_)));
        assert_eq!(
            escape("甲<&>\"'🙂&amp;乙"),
            "甲&lt;&amp;&gt;&quot;&apos;🙂&amp;amp;乙"
        );
    }

    #[test]
    fn configs() -> Result<()> {
        let p = tempfile::NamedTempFile::new()?;
        for format in ["yaml", "toml"] {
            std::fs::write(p.path(), r#"{"count":123}"#)?;
            let mut out = vec![];
            convert(p.path(), "json", format, &mut out)?;
            assert!(String::from_utf8(out)?.contains("123"));
        }
        for format in ["yaml", "toml", "ini", "xml"] {
            std::fs::write(p.path(), r#"{"user":{"name":"甲<&","id":"001"}}"#)?;
            let mut out = vec![];
            convert(p.path(), "json", format, &mut out)?;
            std::fs::write(p.path(), out)?;
            let mut back = vec![];
            convert(p.path(), format, "json", &mut back)?;
            let obj: Value = serde_json::from_slice(&back)?;
            assert_eq!(
                if format == "xml" {
                    &obj["root"]["user"]
                } else {
                    &obj["user"]
                },
                &json!({"name":"甲<&","id":"001"})
            );
        }
        Ok(())
    }
}

fn records(text: &str, src: &str) -> Result<Value> {
    let kind = if src == "vcf" { "VCARD" } else { "VEVENT" };
    let mut rows = vec![];
    let mut pending = None::<serde_json::Map<String, Value>>;
    let mut keys = std::collections::BTreeSet::new();
    let mut nested = 0usize;
    let text = text
        .replace("\r\n", "\n")
        .replace("\n ", "")
        .replace("\n\t", "");
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key
            .split(';')
            .next()
            .unwrap_or_default()
            .to_ascii_uppercase();
        if key == "BEGIN" && value.eq_ignore_ascii_case(kind) {
            if pending.is_some() {
                return Err("记录缺少结束标记".into());
            }
            pending = Some(Default::default());
        } else if let Some(row) = pending.as_mut() {
            if key == "BEGIN" {
                nested += 1;
                continue;
            }
            if key == "END" {
                if nested > 0 {
                    nested -= 1;
                    continue;
                }
                if !value.eq_ignore_ascii_case(kind) {
                    return Err("记录未闭合".into());
                }
                rows.push(pending.take().unwrap());
                continue;
            }
            if nested > 0 || matches!(key.as_str(), "PHOTO" | "ATTACH" | "LOGO" | "SOUND" | "KEY") {
                continue;
            }
            keys.insert(key.clone());
            let mut s = String::new();
            let mut chars = value.chars();
            while let Some(c) = chars.next() {
                if c == '\\' {
                    s.push(match chars.next() {
                        Some('n' | 'N') => '\n',
                        Some(v) => v,
                        None => '\\',
                    })
                } else {
                    s.push(c)
                }
            }
            if let Some(Value::String(previous)) = row.get_mut(&key) {
                previous.push('\n');
                previous.push_str(&s);
            } else {
                row.insert(key, Value::String(s));
            }
        }
    }
    if pending.is_some()
        || rows.is_empty()
        || keys.is_empty()
        || rows.len().saturating_mul(keys.len()) > 500_000
    {
        return Err("记录不完整、为空或超限".into());
    }
    for row in &mut rows {
        for k in &keys {
            row.entry(k.clone()).or_insert(Value::Null);
        }
    }
    Ok(Value::Array(rows.into_iter().map(Value::Object).collect()))
}
#[test]
fn vcard_calendar() -> Result<()> {
    let v = records(
        "BEGIN:VCARD\r\nFN:李\r\n 明\r\nTEL;TYPE=CELL:123\r\nTEL:456\r\nEND:VCARD",
        "vcf",
    )?;
    assert_eq!(v[0]["FN"], "李明");
    assert_eq!(v[0]["TEL"], "123\n456");
    let v = records(
        "BEGIN:VCALENDAR\nBEGIN:VEVENT\nSUMMARY:a\\,b\nDTSTART:20260315\nEND:VEVENT\nEND:VCALENDAR",
        "ics",
    )?;
    assert_eq!(v[0]["SUMMARY"], "a,b");
    Ok(())
}
