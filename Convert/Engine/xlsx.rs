use crate::{
    data::escape,
    package::{attr, child, xml, Package},
    Result,
};
use roxmltree::Node;
use std::{collections::HashMap, io::Write, path::Path};

#[derive(Default, Clone, Copy)]
pub struct Format {
    pub fill: Option<[u8; 3]>,
    pub color: Option<[u8; 3]>,
    pub bold: bool,
    pub align: &'static str,
    pub pt: u32,
}
pub struct Cell {
    pub text: String,
    pub style: Format,
    pub width: u32,
    pub height: u32,
    pub rows: usize,
    pub cols: usize,
    pub top: bool,
    pub bottom: bool,
}
impl Cell {
    pub fn simple(text: String, cols: usize) -> Self {
        Self {
            text,
            style: Format::default(),
            width: cols as u32 * 10,
            height: 18,
            rows: 1,
            cols,
            top: true,
            bottom: true,
        }
    }
}

fn color(n: Node) -> Option<[u8; 3]> {
    let s = n.attribute("rgb")?;
    if !matches!(s.len(), 6 | 8) || !s.bytes().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let [_, r, g, b] = u32::from_str_radix(s, 16).ok()?.to_be_bytes();
    Some([r, g, b])
}
fn coord(s: &str) -> Option<(usize, usize)> {
    let i = s.find(|c: char| c.is_ascii_digit())?;
    let mut col = 0usize;
    for b in s[..i].bytes() {
        if !b.is_ascii_uppercase() {
            return None;
        }
        col = col * 26 + usize::from(b - b'A' + 1);
        if col > 16384 {
            return None;
        }
    }
    let row = s[i..].parse::<usize>().ok()?;
    if !(1..=1048576).contains(&row) {
        return None;
    }
    Some((row - 1, col.checked_sub(1)?))
}
fn number(n: Node, key: &str) -> usize {
    n.attribute(key).and_then(|s| s.parse().ok()).unwrap_or(0)
}
fn size(n: Node, key: &str, default: u32) -> u32 {
    n.attribute(key)
        .and_then(|s| s.parse::<f32>().ok())
        .map(|n| n.round() as u32)
        .unwrap_or(default)
}

pub struct Styles {
    package: Package,
    names: HashMap<String, String>,
    styles: Vec<Format>,
}
impl Styles {
    pub fn open(path: &Path) -> Result<Self> {
        let mut package = Package::new(path)?;
        let links = package.links("xl/workbook.xml")?;
        let workbook = package.text("xl/workbook.xml")?;
        let names = xml(&workbook)?
            .descendants()
            .filter(|n| n.tag_name().name() == "sheet")
            .filter_map(|n| {
                Some((
                    n.attribute("name")?.to_owned(),
                    links.get(attr(n, "id")?)?.clone(),
                ))
            })
            .collect();
        let mut styles = vec![];
        if package.has("xl/styles.xml") {
            let data = package.text("xl/styles.xml")?;
            let doc = xml(&data)?;
            let elements = |key: &str| {
                child(doc.root_element(), key)
                    .into_iter()
                    .flat_map(|n| n.children().filter(Node::is_element))
                    .collect::<Vec<_>>()
            };
            let fonts = elements("fonts");
            let fills = elements("fills");
            for xf in elements("cellXfs") {
                let mut f = Format::default();
                if let Some(font) = fonts.get(number(xf, "fontId")) {
                    f.bold = child(*font, "b")
                        .is_some_and(|b| !matches!(b.attribute("val"), Some("0" | "false")));
                    f.color = child(*font, "color").and_then(color);
                    f.pt = child(*font, "sz")
                        .map_or(10, |n| size(n, "val", 10))
                        .clamp(6, 24);
                }
                if let Some(fill) = fills.get(number(xf, "fillId")) {
                    f.fill = child(*fill, "patternFill")
                        .and_then(|n| child(n, "fgColor"))
                        .and_then(color);
                }
                f.align = match child(xf, "alignment").and_then(|n| n.attribute("horizontal")) {
                    Some("center") => "center",
                    Some("right") => "right",
                    _ => "left",
                };
                styles.push(f)
            }
        }
        Ok(Self {
            package,
            names,
            styles,
        })
    }
    pub fn sheet(&mut self, name: &str, start: (u32, u32)) -> Result<Sheet> {
        let mut layout = Sheet {
            row: start.0 as usize,
            col: start.1 as usize,
            ..Default::default()
        };
        let Some(path) = self.names.get(name) else {
            return Ok(layout);
        };
        let data = self.package.text(path)?;
        let mut work = 0usize;
        for n in xml(&data)?.descendants().filter(Node::is_element) {
            match n.tag_name().name() {
                "row" if n.has_attribute("ht") => {
                    layout.heights.insert(
                        number(n, "r").saturating_sub(1),
                        size(n, "ht", 18).clamp(14, 180),
                    );
                }
                "col" => {
                    let l = number(n, "min").saturating_sub(1);
                    let r = number(n, "max").min(16384);
                    work += r.saturating_sub(l);
                    if work > 1_000_000 {
                        return Err("列样式过多".into());
                    }
                    for c in l..r {
                        layout.widths.insert(c, size(n, "width", 10).clamp(5, 48));
                    }
                }
                "c" if n.has_attribute("s") => {
                    if let (Some(key), Some(style)) = (
                        n.attribute("r").and_then(coord),
                        self.styles.get(number(n, "s")),
                    ) {
                        layout.cells.insert(key, *style);
                    }
                }
                "mergeCell" => {
                    if let Some((a, b)) = n.attribute("ref").and_then(|s| s.split_once(':')) {
                        if let (Some((top, left)), Some((bottom, right))) = (coord(a), coord(b)) {
                            if bottom < top || right < left {
                                continue;
                            }
                            let area = (bottom - top + 1) * (right - left + 1);
                            work += area;
                            if work > 1_000_000 {
                                return Err("合并区域过大".into());
                            }
                            layout.extra = layout.extra.max(right + 1);
                            for r in top..=bottom {
                                for c in left..=right {
                                    layout.merges.insert((r, c), [top, left, bottom, right]);
                                }
                            }
                        }
                    }
                }
                _ => (),
            }
        }
        Ok(layout)
    }
}
#[derive(Default)]
pub struct Sheet {
    row: usize,
    col: usize,
    extra: usize,
    widths: HashMap<usize, u32>,
    heights: HashMap<usize, u32>,
    cells: HashMap<(usize, usize), Format>,
    merges: HashMap<(usize, usize), [usize; 4]>,
}
impl Sheet {
    pub fn columns(&self, n: usize) -> usize {
        n.max(self.extra.saturating_sub(self.col))
    }
    fn width(&self, c: usize) -> u32 {
        self.widths.get(&c).copied().unwrap_or(10)
    }
    pub fn line(&self, row: &csv::StringRecord, i: usize, from: usize, end: usize) -> Vec<Cell> {
        let r = i + self.row;
        let mut cells = vec![];
        let mut j = from;
        while j < end {
            let c = j + self.col;
            let [top, left, bottom, right] =
                self.merges.get(&(r, c)).copied().unwrap_or([r, c, r, c]);
            let cols = (right + 1 - c).min(end - j);
            let mut cell = Cell::simple(row.get(j).unwrap_or("").to_owned(), cols);
            cell.width = (c..c + cols).map(|n| self.width(n)).sum();
            cell.height = self.heights.get(&r).copied().unwrap_or(18);
            cell.style = self.cells.get(&(top, left)).copied().unwrap_or_default();
            cell.rows = bottom - top + 1;
            cell.top = r == top;
            cell.bottom = r == bottom;
            cells.push(cell);
            j += cols;
        }
        cells
    }
    pub fn html(&self, next: &mut crate::table::NextRow, mut out: impl Write) -> Result<()> {
        write!(out,"<!doctype html><meta charset=\"utf-8\"><style>table{{border-collapse:collapse}}td{{white-space:pre-wrap;border:1px solid #aaa;padding:3pt}}</style><table>")?;
        let mut row = csv::StringRecord::new();
        let mut i = 0;
        while next(&mut row)? {
            let cols = self.columns(row.len());
            if (i + 1) * cols > crate::sheet::MAX_CELLS {
                return Err("表格超过 400 万格".into());
            }
            if i == 0 {
                for c in self.col..self.col + cols {
                    write!(out, "<col style=\"width:{}ch\">", self.width(c))?
                }
            }
            write!(out, "<tr>")?;
            for cell in self.line(&row, i, 0, cols).into_iter().filter(|c| c.top) {
                let f = cell.style;
                let align = if f.align.is_empty() { "left" } else { f.align };
                write!(
                    out,
                    "<td colspan=\"{}\" rowspan=\"{}\" style=\"height:{}pt;text-align:{align};",
                    cell.cols, cell.rows, cell.height
                )?;
                if f.pt > 0 {
                    write!(out, "font-size:{}pt;", f.pt)?
                }
                if f.bold {
                    write!(out, "font-weight:bold;")?
                }
                for (name, color) in [("background-color", f.fill), ("color", f.color)] {
                    if let Some([r, g, b]) = color {
                        write!(out, "{name}:#{r:02X}{g:02X}{b:02X};")?
                    }
                }
                write!(out, "\">{}</td>", escape(&cell.text))?;
            }
            write!(out, "</tr>")?;
            i += 1;
        }
        write!(out, "</table>")?;
        out.flush()?;
        Ok(())
    }
}
