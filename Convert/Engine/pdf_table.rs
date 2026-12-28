use super::{Document, Object, Path, Result};
use lopdf::content::Content;
use std::io::{Seek, Write};

#[derive(Clone, Copy)]
struct Matrix([f32; 6]);
const ID: Matrix = Matrix([1., 0., 0., 1., 0., 0.]);
impl Matrix {
    fn apply(self, x: f32, y: f32) -> (f32, f32) {
        let [a, b, c, d, e, f] = self.0;
        (x * a + y * c + e, x * b + y * d + f)
    }
    fn compose(self, other: Self) -> Self {
        let [a, b, c, d, _, _] = self.0;
        let [g, h, i, j, k, l] = other.0;
        let (x, y) = self.apply(k, l);
        Self([
            a * g + c * h,
            b * g + d * h,
            a * i + c * j,
            b * i + d * j,
            x,
            y,
        ])
    }
    fn read(args: &[Object]) -> Result<Self> {
        let mut values = [0.; 6];
        if args.len() != 6 {
            return Err("无效 PDF 坐标".into());
        }
        for (n, v) in values.iter_mut().zip(args) {
            *n = v.as_float()?
        }
        Ok(Self(values))
    }
}

struct Cell {
    x: f32,
    y: f32,
    text: String,
}
fn page(doc: &Document, id: lopdf::ObjectId) -> Result<Vec<Vec<String>>> {
    const LIMIT: usize = 16 * 1024 * 1024;
    let fonts = doc.get_page_fonts(id)?;
    let mut encodings = std::collections::BTreeMap::new();
    for (name, font) in fonts {
        encodings.insert(name, font.get_font_encoding_with_limit(doc, LIMIT)?);
    }
    let mut font = None;
    let mut stack = vec![];
    let mut ctm = ID;
    let mut line = ID;
    let mut leading = 0.;
    let mut advance = 0.;
    let mut size = 12.;
    let mut cells = vec![];
    for op in Content::decode(&doc.get_page_content_with_limit(id, LIMIT)?)?.operations {
        let args = &op.operands;
        let name = op.operator.as_str();
        match name {
            "q" => stack.push((ctm, font, size, leading)),
            "Q" => {
                if let Some(state) = stack.pop() {
                    (ctm, font, size, leading) = state
                }
            }
            "cm" => ctm = ctm.compose(Matrix::read(args)?),
            "BT" => {
                line = ID;
                advance = 0.
            }
            "Tm" => {
                line = Matrix::read(args)?;
                advance = 0.
            }
            "Td" | "TD" if args.len() == 2 => {
                let dy = args[1].as_float()?;
                if name == "TD" {
                    leading = -dy
                }
                line = line.compose(Matrix([1., 0., 0., 1., args[0].as_float()?, dy]));
                advance = 0.;
            }
            "TL" if !args.is_empty() => leading = args[0].as_float()?,
            "Tf" if args.len() == 2 => {
                font = encodings.get(args[0].as_name()?);
                size = args[1].as_float()?.abs()
            }
            "T*" | "'" | "\"" | "Tj" | "TJ" => {
                if matches!(name, "T*" | "'" | "\"") {
                    line = line.compose(Matrix([1., 0., 0., 1., 0., -leading]));
                    advance = 0.;
                }
                let Some(encoding) = font else { continue };
                let parts = match args.last() {
                    Some(Object::Array(parts)) => parts.as_slice(),
                    Some(s) => std::slice::from_ref(s),
                    None => continue,
                };
                let matrix = ctm.compose(line);
                let mut text = String::new();
                let mut start = advance;
                for part in parts {
                    if let Ok(bytes) = part.as_str() {
                        let s = Document::decode_text(encoding, bytes)?;
                        advance += s
                            .chars()
                            .map(|c| if c.is_ascii() { 0.5 } else { 1. })
                            .sum::<f32>()
                            * size;
                        text.push_str(&s);
                    } else if let Ok(amount) = part.as_float() {
                        advance -= amount * size / 1000.;
                        if amount < -850. && !text.is_empty() {
                            let (x, y) = matrix.apply(start, 0.);
                            cells.push(Cell {
                                x,
                                y,
                                text: std::mem::take(&mut text),
                            });
                            start = advance;
                        } else if amount < -200. {
                            text.push(' ')
                        }
                    }
                }
                if !text.trim().is_empty() {
                    let (x, y) = matrix.apply(start, 0.);
                    cells.push(Cell { x, y, text });
                }
                if cells.len() > 200_000 {
                    return Err("PDF 单页文字块过多".into());
                }
            }
            _ => (),
        }
    }
    // 先按基线聚行，选列数最多的一行作为位置参照，缺少的单元格留空。
    cells.sort_by(|a, b| b.y.total_cmp(&a.y));
    let mut rows: Vec<Vec<Cell>> = vec![];
    for cell in cells {
        if rows
            .last()
            .is_none_or(|row| (row[0].y - cell.y).abs() > 2.5)
        {
            rows.push(vec![])
        }
        rows.last_mut().unwrap().push(cell)
    }
    for row in &mut rows {
        row.sort_by(|a, b| a.x.total_cmp(&b.x));
        let mut merged: Vec<Cell> = vec![];
        for cell in row.drain(..) {
            if let Some(prev) = merged.last_mut().filter(|prev| cell.x - prev.x < 10.) {
                prev.text.push_str(&cell.text)
            } else {
                merged.push(cell)
            }
        }
        *row = merged;
    }
    let columns: Vec<_> = rows
        .iter()
        .max_by_key(|r| r.len())
        .into_iter()
        .flatten()
        .map(|c| c.x)
        .collect();
    if columns.len() > 256 || columns.len() * rows.len() > 500_000 {
        return Err("PDF 表格过大或列位置不规则".into());
    }
    let mut result = vec![];
    for row in rows {
        let mut record = vec![String::new(); columns.len()];
        let mut next = 0;
        let mut remaining = row.len();
        for cell in row {
            let mut pos = next;
            while pos + remaining < columns.len()
                && cell.x > (columns[pos] + columns[pos + 1]) * 0.5
            {
                pos += 1
            }
            record[pos] = cell.text.trim().to_owned();
            next = pos + 1;
            remaining -= 1;
        }
        result.push(record)
    }
    Ok(result)
}

pub fn convert(path: &Path, w: impl Write + Seek + Send) -> Result<()> {
    if path.metadata()?.len() > 64 * 1024 * 1024 {
        return Err("PDF 超过 64 MiB".into());
    }
    let doc = Document::load(path)?;
    if doc.is_encrypted() {
        return Err("不支持加密 PDF".into());
    }
    let mut rows = vec![];
    let mut cols = 0;
    for id in doc.get_pages().into_values() {
        let records = page(&doc, id)?;
        if records.is_empty() {
            continue;
        }
        cols = cols.max(records[0].len());
        if !rows.is_empty() {
            rows.push(vec![])
        }
        rows.extend(records);
        if rows.len() * cols > 500000 {
            return Err("PDF 表格超过 50 万格".into());
        }
    }
    if cols == 0 {
        return Err("未找到文字层，扫描件需要 OCR".into());
    }
    let mut rows = rows.into_iter();
    crate::sheet::book(
        &mut |record| {
            let Some(mut row) = rows.next() else {
                return Ok(false);
            };
            row.resize(cols, String::new());
            *record = csv::StringRecord::from(row);
            Ok(true)
        },
        "xlsx",
        w,
    )
}
