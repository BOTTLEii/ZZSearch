use super::Result;
use serde::de::{
    Deserialize, DeserializeSeed, Deserializer, Error as _, MapAccess, SeqAccess, Visitor,
};
use serde_json::Value;
use std::{
    collections::HashMap,
    fs::File,
    io::{BufRead, BufReader, Read, Write},
    path::Path,
    rc::Rc,
};

fn delimiter(ext: &str) -> u8 {
    if ext == "csv" {
        b','
    } else {
        b'\t'
    }
}

pub fn write(input: &Path, source: &str, target: &str, mut out: impl Write) -> Result<()> {
    let file = File::open(input)?;
    if matches!(source, "csv" | "tsv") {
        return from_csv(file, source, target, out);
    }
    if !matches!(target, "csv" | "tsv") {
        let array = target == "json";
        let mut first = true;
        if array {
            out.write_all(b"[")?;
        }
        json_rows(
            file,
            source,
            values(|row| {
                if array && !first {
                    out.write_all(b",")?;
                }
                first = false;
                serde_json::to_writer(&mut out, row)?;
                if !array {
                    out.write_all(b"\n")?;
                }
                Ok(())
            }),
        )?;
        if array {
            out.write_all(b"]")?;
        }
        return Ok(());
    }
    let mut writer = csv::WriterBuilder::new()
        .delimiter(delimiter(target))
        .from_writer(out);
    json_fields(file, source, |field| {
        match field {
            Some(text) => writer.write_field(text)?,
            None => writer.write_record(None::<&[u8]>)?,
        }
        Ok(())
    })?;
    writer.flush()?;
    Ok(())
}

pub type EmitRow<'a> = dyn FnMut(&csv::StringRecord) -> Result<()> + 'a;

pub fn json_records(file: File, source: &str, emit: &mut EmitRow) -> Result<()> {
    let mut record = csv::StringRecord::new();
    json_fields(file, source, |field| {
        if let Some(text) = field {
            record.push_field(text);
        } else {
            emit(&record)?;
            record.clear();
        }
        Ok(())
    })
}

// None 表示行尾，JSON 的 null 仍输出空字段。CSV 可直接写字段，只有工作簿需要组装整行。
fn json_fields(
    file: File,
    source: &str,
    emit: impl FnMut(Option<&str>) -> Result<()>,
) -> Result<()> {
    json_rows(
        file,
        source,
        TableRows {
            header: vec![],
            columns: HashMap::new(),
            fields: vec![],
            key: String::new(),
            emit,
        },
    )
}

struct TableRows<F> {
    header: Vec<Rc<str>>,
    columns: HashMap<Rc<str>, usize>,
    fields: Vec<(Value, bool)>,
    key: String,
    emit: F,
}

// 首行确定列顺序。后续行复用列名缓冲和列位置，避免为每行创建有序映射。
impl<'de, F: FnMut(Option<&str>) -> Result<()>> DeserializeSeed<'de> for &mut TableRows<F> {
    type Value = ();
    fn deserialize<D: Deserializer<'de>>(self, de: D) -> std::result::Result<(), D::Error> {
        if self.header.is_empty() {
            let Value::Object(fields) = Value::deserialize(de)? else {
                return Err(D::Error::custom("需要由非空对象组成的数据行"));
            };
            if fields.is_empty() || fields.keys().any(|key| key.trim().is_empty()) {
                return Err(D::Error::custom("表头和列名不能为空"));
            }
            self.header.reserve(fields.len());
            self.fields.reserve(fields.len());
            for (name, value) in fields {
                (self.emit)(Some(&name)).map_err(D::Error::custom)?;
                self.header.push(name.into());
                self.fields.push((value, true));
            }
            (self.emit)(None).map_err(D::Error::custom)?;
        } else {
            // 表头已确定，后续首键也是列名，不能重新解释为任意精度数字的内部标记。
            de.deserialize_map(&mut *self)?;
        }
        for (value, present) in &mut self.fields {
            if !std::mem::take(present) {
                return Err(D::Error::custom("各行字段不一致"));
            }
            let text = match value {
                Value::String(s) => s.as_str(),
                Value::Null => "",
                Value::Bool(true) => "true",
                Value::Bool(false) => "false",
                Value::Number(n) => n.as_str(),
                _ => return Err(D::Error::custom("表格不支持嵌套对象或数组")),
            };
            (self.emit)(Some(text)).map_err(D::Error::custom)?;
        }
        (self.emit)(None).map_err(D::Error::custom)
    }
}

// 直接借用分块输入中的列名。转义或跨块读取无法借用时，复用行解析器的缓冲。
struct Key<'a>(&'a mut String);
impl<'a, 'de: 'a> DeserializeSeed<'de> for Key<'a> {
    type Value = &'a str;
    fn deserialize<D: Deserializer<'de>>(
        self,
        de: D,
    ) -> std::result::Result<Self::Value, D::Error> {
        de.deserialize_str(self)
    }
}
impl<'a, 'de: 'a> Visitor<'de> for Key<'a> {
    type Value = &'a str;
    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("JSON 字段名")
    }
    fn visit_borrowed_str<E>(self, key: &'de str) -> std::result::Result<Self::Value, E> {
        Ok(key)
    }
    fn visit_str<E>(self, key: &str) -> std::result::Result<Self::Value, E> {
        key.clone_into(self.0);
        Ok(self.0)
    }
}

impl<'de, F> Visitor<'de> for &mut TableRows<F> {
    type Value = ();
    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("非空 JSON 对象")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<(), A::Error> {
        let mut pos = 0;
        while let Some(key) = map.next_key_seed(Key(&mut self.key))? {
            if self.header.get(pos).is_none_or(|name| name.as_ref() != key) {
                // 仅为换序的宽表建立索引。共享表头字符串，避免复制长列名。
                if self.columns.is_empty() && self.header.len() > 16 {
                    self.columns = self
                        .header
                        .iter()
                        .cloned()
                        .enumerate()
                        .map(|(i, name)| (name, i))
                        .collect();
                }
                pos = if self.columns.is_empty() {
                    self.header
                        .binary_search_by(|name| name.as_ref().cmp(key))
                        .ok()
                } else {
                    self.columns.get(key).copied()
                }
                .ok_or_else(|| A::Error::custom("各行字段不一致"))?;
            }
            // 保持重复键取最后一个值的语义，null 与缺失字段分开处理。
            let (value, present) = &mut self.fields[pos];
            map.next_value_seed(Field(value, None))?;
            *present = true;
            pos += 1;
        }
        Ok(())
    }
}

// 连续行的字符串值直接写入上次的缓冲。大数和嵌套结构仍由 serde_json 解码。
struct Field<'a>(&'a mut Value, Option<&'a mut Properties>);
impl<'de> DeserializeSeed<'de> for Field<'_> {
    type Value = ();
    fn deserialize<D: Deserializer<'de>>(self, de: D) -> std::result::Result<(), D::Error> {
        de.deserialize_any(self)
    }
}
impl<'de> Visitor<'de> for Field<'_> {
    type Value = ();
    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("JSON 值")
    }
    fn visit_str<E>(self, value: &str) -> std::result::Result<(), E> {
        if let Value::String(s) = self.0 {
            value.clone_into(s);
        } else {
            *self.0 = Value::String(value.to_owned());
        }
        Ok(())
    }
    fn visit_unit<E>(self) -> std::result::Result<(), E> {
        *self.0 = Value::Null;
        Ok(())
    }
    fn visit_bool<E>(self, value: bool) -> std::result::Result<(), E> {
        *self.0 = Value::Bool(value);
        Ok(())
    }
    fn visit_i64<E>(self, value: i64) -> std::result::Result<(), E> {
        *self.0 = value.into();
        Ok(())
    }
    fn visit_u64<E>(self, value: u64) -> std::result::Result<(), E> {
        *self.0 = value.into();
        Ok(())
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<(), A::Error> {
        use serde::de::value::MapAccessDeserializer;
        if let Some(object) = self.1 {
            let scratch = &mut object.key;
            let mut first = true;
            while let Some(key) = map.next_key_seed(Key(scratch))? {
                // 任意精度数字也可能以映射的形式交给访问器。交还首键，保留库的解释规则。
                if first && key.starts_with('$') {
                    match Value::deserialize(MapAccessDeserializer::new(WithFirstKey(
                        Some(key),
                        map,
                    )))? {
                        Value::Object(fields) => {
                            object.fields =
                                fields.into_iter().map(|(k, v)| (k, (v, false))).collect();
                            object.active = true;
                        }
                        value => *self.0 = value,
                    }
                    return Ok(());
                }
                let (value, seen) = match object.fields.get_mut(key) {
                    Some(slot) => slot,
                    None => object.fields.entry(key.to_owned()).or_default(),
                };
                map.next_value_seed(Field(value, None))?;
                *seen = true;
                first = false;
            }
            // 同名键始终写入同一槽，保留最后一个值。
            object
                .fields
                .retain(|_, (_, present)| std::mem::take(present));
            object.active = true;
        } else {
            *self.0 = Value::deserialize(MapAccessDeserializer::new(map))?;
        }
        Ok(())
    }
    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> std::result::Result<(), A::Error> {
        *self.0 = Value::deserialize(serde::de::value::SeqAccessDeserializer::new(seq))?;
        Ok(())
    }
}

struct WithFirstKey<'a, A>(Option<&'a str>, A);
impl<'de, A: MapAccess<'de>> MapAccess<'de> for WithFirstKey<'_, A> {
    type Error = A::Error;
    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> std::result::Result<Option<K::Value>, A::Error> {
        if let Some(name) = self.0.take() {
            seed.deserialize(serde::de::value::StrDeserializer::new(name))
                .map(Some)
        } else {
            self.1.next_key_seed(seed)
        }
    }
    fn next_value_seed<V: DeserializeSeed<'de>>(
        &mut self,
        seed: V,
    ) -> std::result::Result<V::Value, A::Error> {
        self.1.next_value_seed(seed)
    }
}

#[derive(Default)]
struct Properties {
    // 逐行复用有序映射。标记区分本行出现的 null 与上行残留的字段。
    key: String,
    fields: std::collections::BTreeMap<String, (Value, bool)>,
    active: bool,
}

#[derive(Default)]
struct Row {
    value: Value,
    object: Properties,
}
impl serde::Serialize for Row {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        if self.object.active {
            s.collect_map(self.object.fields.iter().map(|(k, (v, _))| (k, v)))
        } else {
            self.value.serialize(s)
        }
    }
}
struct Values<F> {
    row: Row,
    emit: F,
}
fn values<F: FnMut(&Row) -> Result<()>>(emit: F) -> Values<F> {
    Values {
        row: Row::default(),
        emit,
    }
}
impl<'de, F: FnMut(&Row) -> Result<()>> DeserializeSeed<'de> for &mut Values<F> {
    type Value = ();
    fn deserialize<D: Deserializer<'de>>(self, de: D) -> std::result::Result<(), D::Error> {
        self.row.object.active = false;
        Field(&mut self.row.value, Some(&mut self.row.object)).deserialize(de)?;
        if self.row.object.active {
            self.row.value = Value::Null;
        } else {
            self.row.object.fields.clear();
        }
        (self.emit)(&self.row).map_err(D::Error::custom)
    }
}

// 数组需要按元素访问；流式反序列化多个顶层值会错误地接受相邻数组。
struct ArrayRows<'a, S>(&'a mut S);
impl<'de, S> Visitor<'de> for ArrayRows<'_, S>
where
    for<'a> &'a mut S: DeserializeSeed<'de, Value = ()>,
{
    type Value = bool;
    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("JSON 数组")
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<bool, A::Error> {
        let mut empty = true;
        while seq.next_element_seed(&mut *self.0)?.is_some() {
            empty = false;
        }
        Ok(empty)
    }
}

// 复用表格的逐元素解析。由同一个序列化器维护嵌套缩进和逗号，包括空数组。
pub fn format_array(
    input: &str,
    serializer: impl serde::Serializer<Ok = (), Error = serde_json::Error>,
) -> Result<()> {
    use serde::ser::SerializeSeq;
    let mut seq = serializer.serialize_seq(None)?;
    let mut de = serde_json::Deserializer::from_str(input);
    de.deserialize_seq(ArrayRows(&mut values(|value| {
        seq.serialize_element(value)?;
        Ok(())
    })))?;
    de.end()?;
    seq.end()?;
    Ok(())
}

// 每个字节对应一位。只定位数组的分块边界，语法和字段仍由同一个 JSON 反序列化器检查。
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,popcnt")]
fn array_break_blocks(bytes: &[u8]) -> Option<usize> {
    use std::arch::x86_64::*;
    let mut split = None;
    let mut quoted = 0u32;
    let mut depth = 0i32;
    let mut escaped = false;
    for (i, chunk) in bytes.chunks_exact(32).enumerate() {
        // 按值读取完整的 32 字节，向量允许任意位模式，不要求输入地址对齐。
        let x = unsafe { std::mem::transmute::<[u8; 32], __m256i>(chunk.try_into().unwrap()) };
        let mask = |data, c| {
            _mm256_movemask_epi8(_mm256_cmpeq_epi8(data, _mm256_set1_epi8(c as i8))) as u32
        };
        let mut quotes = mask(x, b'"');
        let mut slashes = mask(x, b'\\');
        // 每个未转义的反斜杠使下一字节失效，末位的影响延续到下一块。
        if escaped {
            quotes &= !1;
            slashes &= !1;
            escaped = false;
        }
        while slashes != 0 {
            let n = slashes.trailing_zeros();
            slashes &= slashes - 1;
            if n == 31 {
                escaped = true;
                break;
            }
            let next = 2u32 << n;
            slashes &= !next;
            quotes &= !next;
        }
        // 引号的前缀异或标记字符串内部。方括号和花括号只相差 0x20。
        let mut inside = quotes;
        for shift in [1, 2, 4, 8, 16] {
            inside ^= inside << shift;
        }
        inside ^= quoted;
        quoted = ((inside as i32) >> 31) as u32;
        let folded = _mm256_or_si256(x, _mm256_set1_epi8(32));
        let open = mask(folded, b'{') & !inside;
        let close = mask(folded, b'}') & !inside;
        let nesting =
            |bits: u32| (open & bits).count_ones() as i32 - (close & bits).count_ones() as i32;
        // 只在后半段从右往左找第一层的逗号，前半段只累计深度。
        if i >= bytes.len() / 64 {
            let mut commas = mask(x, b',') & !inside;
            while commas != 0 {
                let bit = 31 - commas.leading_zeros();
                let earlier = (1u32 << bit) - 1;
                if depth + nesting(earlier) == 1 {
                    split = Some(i * 32 + bit as usize);
                    break;
                }
                commas &= earlier;
            }
        }
        depth += nesting(u32::MAX);
    }
    split
}

fn array_break(bytes: &[u8]) -> Option<usize> {
    #[cfg(target_arch = "x86_64")]
    if bytes.len().is_multiple_of(64)
        && std::arch::is_x86_feature_detected!("avx2")
        && std::arch::is_x86_feature_detected!("popcnt")
    {
        return unsafe { array_break_blocks(bytes) };
    }
    array_break_scalar(bytes)
}

fn array_break_scalar(bytes: &[u8]) -> Option<usize> {
    let mut depth = 0usize;
    let mut quoted = false;
    let mut escaped = false;
    let mut split = None;
    for (i, &c) in bytes.iter().enumerate() {
        if quoted {
            if escaped {
                escaped = false;
            } else if c == b'\\' {
                escaped = true;
            } else if c == b'"' {
                quoted = false;
            }
        } else {
            match c {
                b'"' => quoted = true,
                b'[' | b'{' => depth += 1,
                b']' | b'}' => depth = depth.checked_sub(1)?,
                b',' if depth == 1 => split = Some(i),
                _ => (),
            }
        }
    }
    split.filter(|&i| i >= bytes.len() / 2)
}

const JSON_BLOCK: usize = 128 * 1024;

fn array_stream<S>(reader: &mut impl Read, seed: &mut S) -> Result<bool>
where
    for<'a, 'de> &'a mut S: DeserializeSeed<'de, Value = ()>,
{
    let mut data = Vec::with_capacity(JSON_BLOCK + 1);
    loop {
        let rest = JSON_BLOCK - data.len();
        reader.take(rest as u64).read_to_end(&mut data)?;
        let last = data.len() < JSON_BLOCK;
        let split = if last {
            data.len()
        } else if let Some(i) = array_break(&data) {
            data[i] = b']';
            i + 1
        } else {
            // 单行过大时用原有的流式解析，避免按文件长度扩充缓冲。
            let mut de = serde_json::Deserializer::from_reader(data.as_slice().chain(reader));
            let empty = de.deserialize_seq(ArrayRows(seed))?;
            de.end()?;
            return Ok(empty);
        };
        let mut de = serde_json::Deserializer::from_slice(&data[..split]);
        let empty = de.deserialize_seq(ArrayRows(seed))?;
        de.end()?;
        // 每段都必须非空，防止分隔处的前导或尾随逗号变成合法空数组。
        if empty || last {
            return Ok(empty);
        }
        data.copy_within(split - 1.., 0);
        data.truncate(data.len() - split + 1);
        data[0] = b'[';
    }
}

fn json_rows<S>(file: File, source: &str, mut seed: S) -> Result<()>
where
    for<'a, 'de> &'a mut S: DeserializeSeed<'de, Value = ()>,
{
    let (file, _) = super::limited_reader(file, 16)?;
    let mut reader = BufReader::with_capacity(JSON_BLOCK, file);
    while reader.fill_buf()?.starts_with(b"\xef\xbb\xbf") {
        reader.consume(3);
    }
    let mut empty = true;
    if source == "jsonl" {
        // 完整的行直接借用读取缓冲，只有跨块的行才需要拼接。最后一行可以没有换行符。
        let mut tail = Vec::new();
        let mut parse = |bytes: &[u8]| -> Result<()> {
            let line = std::str::from_utf8(bytes)?;
            if !line.trim().is_empty() {
                let mut de = serde_json::Deserializer::from_str(line);
                (&mut seed).deserialize(&mut de)?;
                de.end()?;
                empty = false;
            }
            Ok(())
        };
        loop {
            let buf = reader.fill_buf()?;
            if buf.is_empty() {
                break;
            }
            let mut start = 0;
            for end in memchr::memchr_iter(b'\n', buf) {
                if tail.is_empty() {
                    parse(&buf[start..=end])?;
                } else {
                    tail.extend_from_slice(&buf[start..=end]);
                    parse(&tail)?;
                    tail.clear();
                }
                start = end + 1;
            }
            tail.extend_from_slice(&buf[start..]);
            let len = buf.len();
            reader.consume(len);
        }
        if !tail.is_empty() {
            parse(&tail)?;
        }
    } else {
        empty = array_stream(&mut reader, &mut seed)?;
    }
    if reader.get_ref().limit() == 0 {
        return Err(super::ConversionError::InputTooLarge(16).into());
    }
    if empty {
        return Err("没有可转换的数据行".into());
    }
    Ok(())
}

pub type NextRow<'a> = dyn FnMut(&mut csv::StringRecord) -> Result<bool> + 'a;

pub fn csv_rows(
    file: impl Read,
    source: &str,
) -> impl FnMut(&mut csv::StringRecord) -> Result<bool> {
    let mut reader = csv::ReaderBuilder::new()
        .has_headers(false)
        .delimiter(delimiter(source))
        .from_reader(file);
    move |row| Ok(reader.read_record(row)?)
}

fn from_csv(file: impl Read, source: &str, target: &str, out: impl Write) -> Result<()> {
    from_rows(&mut csv_rows(file, source), target, out)
}

pub fn from_rows(next: &mut NextRow, target: &str, mut out: impl Write) -> Result<()> {
    let table = matches!(target, "csv" | "tsv");
    let mut header = csv::StringRecord::new();
    if !next(&mut header)? {
        return Err("空表格".into());
    }
    let mut row = csv::StringRecord::new();
    if table {
        let mut writer = csv::WriterBuilder::new()
            .delimiter(delimiter(target))
            .from_writer(out);
        writer.write_record(&header)?;
        while next(&mut row)? {
            writer.write_record(&row)?;
        }
        writer.flush()?;
    } else {
        // 表头只排序一次，复用每行缓冲，维持原有 JSON 字段顺序。
        let mut columns: Vec<_> = header.iter().enumerate().collect();
        columns.sort_unstable_by_key(|&(_, name)| name);
        if columns.iter().any(|(_, name)| name.trim().is_empty())
            || columns.windows(2).any(|pair| pair[0].1 == pair[1].1)
        {
            return Err("转 JSON 需要非空且唯一的表头".into());
        }
        // 将列名和分隔符一次转义到连续缓冲区，每行只需编码值。
        let mut keys = Vec::new();
        let mut fields = Vec::with_capacity(columns.len());
        for (i, name) in columns {
            let start = keys.len();
            if start != 0 {
                keys.push(b',');
            }
            serde_json::to_writer(&mut keys, name)?;
            keys.push(b':');
            fields.push((i, start..keys.len()));
        }
        drop(header);
        if target == "json" {
            out.write_all(b"[")?;
        }
        let mut first = true;
        while next(&mut row)? {
            if !first && target == "json" {
                out.write_all(b",")?;
            }
            first = false;
            // 各行已对齐表头，值保持字符串，避免编号或长数字丢失精度。
            out.write_all(b"{")?;
            for (i, key) in &fields {
                out.write_all(&keys[key.clone()])?;
                serde_json::to_writer(&mut out, &row[*i])?;
            }
            out.write_all(b"}\n")?;
        }
        if target == "json" {
            out.write_all(b"]")?;
        }
    }
    Ok(())
}

#[test]
fn sorted_columns_and_escaped_values() -> Result<()> {
    let mut out = Vec::new();
    from_csv(
        "z,a,b\n001,\"甲,\"\"乙\"\"\",7\n002,,8\n".as_bytes(),
        "csv",
        "json",
        &mut out,
    )?;
    assert_eq!(std::str::from_utf8(&out)?, "[{\"a\":\"甲,\\\"乙\\\"\",\"b\":\"7\",\"z\":\"001\"}\n,{\"a\":\"\",\"b\":\"8\",\"z\":\"002\"}\n]");
    Ok(())
}

#[test]
fn streams_rows_and_rejects_trailing_data() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("rows");
    let mut out = Vec::new();
    std::fs::write(
        &path,
        "\u{feff}\n{\"b\":true,\"a\":1.23}\r\n \n{\"a\":null,\"b\":false}",
    )?;
    write(&path, "jsonl", "tsv", &mut out)?;
    assert_eq!(out, b"a\tb\n1.23\ttrue\n\tfalse\n");
    out.clear();
    write(&path, "jsonl", "json", &mut out)?;
    assert_eq!(out, br#"[{"a":1.23,"b":true},{"a":null,"b":false}]"#);
    std::fs::write(&path, "\u{feff}[null,\n [1,2]]")?;
    out.clear();
    write(&path, "json", "jsonl", &mut out)?;
    assert_eq!(out, b"null\n[1,2]\n");
    for data in ["[]", "[1] [2]", "[1,", "{}", "[1,]"] {
        std::fs::write(&path, data)?;
        assert!(write(&path, "json", "jsonl", Vec::new()).is_err());
    }
    Ok(())
}

#[test]
fn jsonl_lines_may_split_inside_a_character_or_escaped_key() -> Result<()> {
    let file = tempfile::NamedTempFile::new()?;
    for key in ["列", r"\u5217"] {
        // 多字节列名或转义序列刚好从块末的最后一个字节开始。
        let first = "{\"列\":\"1\"}\r\n";
        let spaces = " ".repeat(JSON_BLOCK - first.len() - 3);
        let data = format!("{first}{spaces}{{\"{key}\":\"2\"}}\n\n{{\"列\":\"3\"}}");
        std::fs::write(file.path(), data)?;
        let mut output = Vec::new();
        write(file.path(), "jsonl", "csv", &mut output)?;
        assert_eq!(output, "列\n1\n2\n3\n".as_bytes());
    }
    Ok(())
}

#[test]
fn array_separators_match_across_quote_and_escape_boundaries() {
    for pad in 0..64 {
        for escapes in [0, 1, 2, 15, 16, 32] {
            let text = format!("{}{}\",{{[]}}甲", " ".repeat(pad), "\\".repeat(escapes));
            let item = serde_json::json!({"x": [text, [true, false]], "y": ","});
            let bytes = format!("[{}null]", format!("{item},").repeat(10));
            for part in [64, 128, 256] {
                let prefix = &bytes.as_bytes()[..part];
                assert_eq!(array_break(prefix), array_break_scalar(prefix));
            }
        }
    }
}

#[test]
fn array_blocks_preserve_escapes_and_require_complete_items() -> Result<()> {
    let file = tempfile::NamedTempFile::new()?;
    let row = r#"{"name":"甲,\"\\[]{}乙","value":[true,{"a":1.500e4}]}"#;
    let large = format!(r#""{}""#, "甲".repeat(50_000));
    let rows = [row; 6_000].join(",\r\n");
    let input = format!("[{rows},{large},{rows}]");
    std::fs::write(file.path(), &input)?;
    let mut actual = Vec::new();
    write(file.path(), "json", "jsonl", &mut actual)?;
    let mut expected = Vec::new();
    for value in serde_json::from_str::<Vec<Value>>(&input)? {
        serde_json::to_writer(&mut expected, &value)?;
        expected.push(b'\n');
    }
    assert_eq!(actual, expected);
    // 逗号恰好在第一块末尾，不能把不完整输入拼成两个合法数组。
    let prefix = format!("[\"{}\",", "a".repeat(128 * 1024 - 4));
    for end in ["]", ",1]", "1] [2]", "", "{\"a\":]"] {
        std::fs::write(file.path(), format!("{prefix}{end}"))?;
        assert!(write(file.path(), "json", "jsonl", Vec::new()).is_err());
    }
    std::fs::write(file.path(), format!("{prefix}null]"))?;
    write(file.path(), "json", "jsonl", Vec::new())?;
    Ok(())
}

#[test]
fn reused_rows_match_individual_json_values() -> Result<()> {
    let input = r#"[{"id":"001","a":"原文"},{"id":true,"id":"新","z":false},{"$x":1,"a":[]},
        {"a":-1},123456789012345678901234567890,{"a":{"a":1}},-1.2300e+12,
        {"a":[[null],{"a":"变"}]},{},{"a":null},"原文","",42,false]"#;
    let value: Value = serde_json::from_str(input)?;
    let mut pretty = Vec::new();
    format_array(input, &mut serde_json::Serializer::pretty(&mut pretty))?;
    assert_eq!(pretty, serde_json::to_vec_pretty(&value)?);
    let file = tempfile::NamedTempFile::new()?;
    let mut lines = Vec::new();
    std::fs::write(file.path(), input)?;
    write(file.path(), "json", "jsonl", &mut lines)?;
    std::fs::write(file.path(), lines)?;
    let mut compact = Vec::new();
    write(file.path(), "jsonl", "json", &mut compact)?;
    assert_eq!(compact, serde_json::to_vec(&value)?);
    Ok(())
}

#[test]
fn aligns_escaped_and_repeated_keys_across_rows() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("rows");
    let rows = [
        r#"{"z":"甲","a":"001","b":false}"#,
        r#"{"\u0062":true,"a":null,"z":"\u4e59"}"#,
        r#"{"a":[1],"a":123456789012345678901234567890,"z":"a,\"b\"\n","b":-1.2300e+12}"#,
    ];
    for (source, input) in [
        ("json", format!("[{}]", rows.join(","))),
        ("jsonl", rows.join("\r\n")),
    ] {
        std::fs::write(&path, input)?;
        let mut out = Vec::new();
        write(&path, source, "csv", &mut out)?;
        assert_eq!(std::str::from_utf8(&out)?,
            "a,b,z\n001,false,甲\n,true,乙\n123456789012345678901234567890,-1.2300e+12,\"a,\"\"b\"\"\n\"\n");
        let mut records = Vec::new();
        json_records(File::open(&path)?, source, &mut |row| {
            records.push(row.clone());
            Ok(())
        })?;
        let csv = csv::ReaderBuilder::new()
            .has_headers(false)
            .from_reader(out.as_slice())
            .records()
            .collect::<csv::Result<Vec<_>>>()?;
        assert_eq!(records, csv);
    }
    Ok(())
}

#[test]
fn table_header_keys_stay_literal_when_columns_move() -> Result<()> {
    let file = tempfile::NamedTempFile::new()?;
    let first = r#"{"name":"first","$serde_json::private::Number":17}"#;
    let next = r#"{"$serde_json::private::Number":false,"name":"second"}"#;
    for (source, input) in [
        ("json", format!("[{first},{next}]")),
        ("jsonl", format!("{first}\n{next}")),
    ] {
        std::fs::write(file.path(), input)?;
        for (target, sep) in [("csv", ","), ("tsv", "\t")] {
            let mut out = Vec::new();
            write(file.path(), source, target, &mut out)?;
            assert_eq!(
                std::str::from_utf8(&out)?,
                format!("$serde_json::private::Number{sep}name\n17{sep}first\nfalse{sep}second\n")
            );
        }
    }
    Ok(())
}

#[test]
fn wide_tables_align_reordered_fields_and_reject_changed_columns() -> Result<()> {
    let file = tempfile::NamedTempFile::new()?;
    let row = |cols: &[usize]| {
        let fields: Vec<_> = cols.iter().map(|i| format!(r#""列{i:02}":{i}"#)).collect();
        format!("{{{}}}", fields.join(","))
    };
    let mut columns = (0..48).collect::<Vec<_>>();
    let first = row(&columns);
    columns.reverse();
    let second = row(&columns);
    columns.rotate_right(5);
    let third = row(&columns);
    std::fs::write(file.path(), format!("[{first},{second},{third}]"))?;
    let mut out = Vec::new();
    write(file.path(), "json", "csv", &mut out)?;
    let mut records = csv::Reader::from_reader(out.as_slice());
    let mut count = 0;
    for record in records.records() {
        let record = record?;
        assert!(record.iter().eq((0..48).map(|i| i.to_string())));
        count += 1;
    }
    assert_eq!(count, 3);
    columns[0] = 48;
    std::fs::write(file.path(), format!("[{first},{second},{}]", row(&columns)))?;
    assert!(write(file.path(), "json", "csv", Vec::new()).is_err());
    Ok(())
}

#[test]
fn rejects_incomplete_or_invalid_later_rows() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("rows");
    for bad in [
        r#"{"a":1,"a":2}"#,
        r#"{"a":1,"c":2}"#,
        r#"{"a":1,"b":2,"c":3}"#,
        r#"{"a":1,"b":[]}"#,
        r#"{"a":1,"b":{}}"#,
        "null",
        "{}",
        r#"{"a":1,"b":2} {}"#,
    ] {
        let first = r#"{"a":1,"b":2}"#;
        for (source, input) in [
            ("json", format!("[{first},{bad}]")),
            ("jsonl", format!("{first}\n{bad}")),
        ] {
            std::fs::write(&path, input)?;
            assert!(
                write(&path, source, "tsv", Vec::new()).is_err(),
                "{source} {bad}"
            );
        }
    }
    Ok(())
}

#[test]
fn escapes_json_header_once_and_preserves_empty_string_values() -> Result<()> {
    let src = "中\\文,\"a\n\"\"b\",z\r\n01,2,\r\n,3,004\r\n";
    let mut out = Vec::new();
    from_csv(src.as_bytes(), "csv", "jsonl", &mut out)?;
    let text = std::str::from_utf8(&out)?;
    assert_eq!(
        text,
        concat!(
            "{\"a\\n\\\"b\":\"2\",\"z\":\"\",\"中\\\\文\":\"01\"}\n",
            "{\"a\\n\\\"b\":\"3\",\"z\":\"004\",\"中\\\\文\":\"\"}\n",
        )
    );
    for invalid in ["a,a\n1,2", "a, \n1,2"] {
        assert!(from_csv(invalid.as_bytes(), "csv", "json", Vec::new()).is_err());
    }
    Ok(())
}
