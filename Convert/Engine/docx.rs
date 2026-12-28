use super::{
    escape,
    pdf::{self, Block, Style},
    File, Path, Read, Result, Write, ZipArchive,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use roxmltree::Node;
use std::{collections::HashMap, fmt::Write as _};

fn attr<'a>(node: Node<'a, '_>, name: &str) -> Option<&'a str> {
    node.attributes()
        .find(|a| a.name() == name)
        .map(|a| a.value())
}

fn prop<'a>(node: Node<'a, '_>, path: &[&str]) -> Option<&'a str> {
    let mut n = node;
    for name in path {
        n = n.children().find(|c| c.tag_name().name() == *name)?;
    }
    Some(attr(n, "val").unwrap_or("1"))
}

fn chain<'a>(
    node: Node<'a, 'a>,
    id: Option<&str>,
    styles: &HashMap<&str, Node<'a, 'a>>,
) -> Vec<Node<'a, 'a>> {
    let mut result = vec![node];
    let mut name = id;
    while let Some(style) = name.and_then(|key| styles.get(key).copied()) {
        if result.len() >= 16 || result.contains(&style) {
            break;
        }
        result.push(style);
        name = prop(style, &["basedOn"]);
    }
    result
}
fn inherited<'a>(nodes: &[Node<'a, 'a>], path: &[&str]) -> Option<&'a str> {
    nodes.iter().find_map(|n| prop(*n, path))
}
fn spacing(nodes: &[Node], key: &str, name: &str) -> i32 {
    nodes
        .iter()
        .find_map(|n| {
            let props = n.children().find(|c| c.tag_name().name() == "pPr")?;
            let pair = props.children().find(|c| c.tag_name().name() == key)?;
            attr(pair, name)?.parse::<i32>().ok()
        })
        .unwrap_or(0)
        / 20
}
fn enabled(value: Option<&str>) -> bool {
    !matches!(value, None | Some("0" | "false" | "off" | "none"))
}
fn optional(zip: &mut ZipArchive<File>, name: &str, left: &mut u64) -> Result<Vec<u8>> {
    if zip.index_for_name(name).is_some() {
        part(zip, name, left)
    } else {
        Ok(b"<root/>".to_vec())
    }
}

fn part(zip: &mut ZipArchive<File>, name: &str, left: &mut u64) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    zip.by_name(name)?.take(*left + 1).read_to_end(&mut data)?;
    *left = left
        .checked_sub(data.len() as u64)
        .ok_or("DOCX 解压超过 32 MiB")?;
    Ok(data)
}

struct Word<'a> {
    zip: ZipArchive<File>,
    left: u64,
    styles: HashMap<&'a str, Node<'a, 'a>>,
    lists: HashMap<&'a str, &'a str>,
    levels: HashMap<(&'a str, &'a str), (&'a str, u32)>,
    counters: HashMap<(String, u32), u32>,
    media: HashMap<&'a str, &'a str>,
    html: String,
    blocks: Vec<Block>,
    to: &'a str,
    content: bool,
}

impl Word<'_> {
    fn picture(&mut self, node: Node) -> Result<()> {
        if self.to == "md" {
            return Ok(());
        }
        let Some(name) = attr(node, "embed").and_then(|id| self.media.get(id)) else {
            return Ok(());
        };
        let mime = match name
            .rsplit('.')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str()
        {
            "jpg" | "jpeg" => "jpeg",
            "png" => "png",
            "gif" => "gif",
            _ => return Ok(()),
        };
        let data = part(&mut self.zip, &format!("word/{name}"), &mut self.left)?;
        let width = node
            .ancestors()
            .find(|a| matches!(a.tag_name().name(), "inline" | "anchor"))
            .and_then(|n| n.children().find(|c| c.tag_name().name() == "extent"))
            .and_then(|n| attr(n, "cx"))
            .and_then(|s| s.parse::<u32>().ok())
            .map(|v| (v / 12700).clamp(1, 2000));
        if self.to == "pdf" {
            self.blocks.push(Block::Image(data, width));
        } else {
            self.html.push_str("<img alt=\"\"");
            if let Some(pt) = width {
                write!(self.html, " style=\"width:{pt}pt\"")?;
            }
            write!(self.html, " src=\"data:image/{mime};base64,")?;
            STANDARD.encode_string(data, &mut self.html);
            self.html.push_str("\">");
        }
        self.content = true;
        Ok(())
    }

    fn paragraph(&mut self, p: Node, cell: Option<&mut String>) -> Result<()> {
        let styles = chain(
            p,
            prop(p, &["pPr", "pStyle"]).or(Some("Normal")),
            &self.styles,
        );
        let id = prop(p, &["pPr", "pStyle"])
            .unwrap_or_default()
            .to_ascii_lowercase();
        let level = match id.as_str() {
            "title" | "heading1" | "1" => 1,
            "heading2" | "2" => 2,
            "heading3" | "3" => 3,
            "heading4" | "4" => 4,
            "heading5" | "5" => 5,
            "heading6" | "6" => 6,
            _ => 0,
        };
        let tag = ["p", "h1", "h2", "h3", "h4", "h5", "h6"][level];
        let align = match inherited(&styles, &["pPr", "jc"]) {
            Some("center") => "center",
            Some("right" | "end") => "right",
            Some("both") => "justify",
            _ => "left",
        };
        let mut prefix = String::new();
        let mut left = spacing(&styles, "ind", "left").clamp(0, 200) as u32;
        if let Some(id) = inherited(&styles, &["pPr", "numPr", "numId"]).filter(|s| *s != "0") {
            let level = inherited(&styles, &["pPr", "numPr", "ilvl"]).unwrap_or("0");
            let (kind, start) = self
                .lists
                .get(id)
                .and_then(|a| self.levels.get(&(*a, level)))
                .copied()
                .unwrap_or(("decimal", 1));
            let index = level.parse::<u32>().unwrap_or(0).min(8);
            left = left.max((index + 1) * 18);
            if kind == "bullet" {
                prefix.push_str("• ")
            } else if kind != "none" {
                let count = self.counters.entry((id.into(), index)).or_insert(start);
                prefix = format!("{count}. ");
                *count = count.saturating_add(1);
            }
        }
        let page_break = enabled(inherited(&styles, &["pPr", "pageBreakBefore"]));
        let mut style = Style {
            left,
            right: spacing(&styles, "ind", "right").clamp(0, 160) as u32,
            first: (spacing(&styles, "ind", "firstLine") - spacing(&styles, "ind", "hanging"))
                .clamp(-120, 120),
            before: spacing(&styles, "spacing", "before").clamp(0, 120) as u32,
            after: spacing(&styles, "spacing", "after").clamp(0, 120) as u32,
            color: None,
            pt: [12, 22, 18, 16, 14, 13, 12][level],
            bold: level > 0,
            align,
        };
        let html = self.to != "pdf";
        let mut text = String::new();
        if html {
            let page = if page_break { "break-before:page;" } else { "" };
            write!(self.html, "<{tag} style=\"text-align:{align};margin:{}pt {}pt {}pt {}pt;text-indent:{}pt;{page}\">{prefix}",style.before,style.right,style.after,style.left,style.first)?
        } else {
            if page_break {
                text.push('\x0c')
            }
            text.push_str(&prefix);
        }
        let mut first_run = true;
        let start = self.blocks.len();
        for run in p.descendants().filter(|n| n.tag_name().name() == "r") {
            let runs = chain(run, prop(run, &["rPr", "rStyle"]), &self.styles);
            let value = |key: &str| {
                inherited(&runs, &["rPr", key]).or_else(|| inherited(&styles, &["rPr", key]))
            };
            let color =
                value("color").filter(|s| s.len() == 6 && s.bytes().all(|b| b.is_ascii_hexdigit()));
            let size = value("sz")
                .and_then(|v| v.parse::<u16>().ok())
                .map(|v| v.clamp(10, 144) / 2);
            let mut close = String::new();
            if html {
                for (key, tag) in [("b", "strong"), ("i", "em"), ("u", "u"), ("strike", "s")] {
                    if self.to == "md"
                        && level > 0
                        && key == "b"
                        && prop(run, &["rPr", "b"]).is_none()
                    {
                        continue;
                    }
                    if enabled(value(key)) {
                        write!(self.html, "<{tag}>")?;
                        close.insert_str(0, &format!("</{tag}>"));
                    }
                }
                let mut css = String::new();
                if let Some(pt) = size {
                    write!(css, "font-size:{pt}pt;")?
                }
                if let Some(color) = color {
                    write!(css, "color:#{color};")?
                }
                if !css.is_empty() {
                    write!(self.html, "<span style=\"{css}\">")?;
                    close.insert_str(0, "</span>");
                }
            } else if first_run {
                first_run = false;
                style.bold |= enabled(value("b"));
                if let Some(c) = color {
                    style.color = Some([
                        u8::from_str_radix(&c[..2], 16)?,
                        u8::from_str_radix(&c[2..4], 16)?,
                        u8::from_str_radix(&c[4..], 16)?,
                    ])
                }
                style.pt = size.unwrap_or(style.pt);
            }
            // 文本框也可能包含自己的段落。每个文本节点只交给最近的 run 处理。
            for n in run.descendants().skip(1).filter(|n| {
                n.is_element()
                    && n.ancestors().skip(1).find(|a| a.tag_name().name() == "r") == Some(run)
            }) {
                match n.tag_name().name() {
                    "t" => {
                        let s = n.text().unwrap_or_default();
                        self.content |= !s.trim().is_empty();
                        if html {
                            self.html.push_str(&escape(s))
                        } else {
                            text.push_str(s)
                        }
                    }
                    "tab" => {
                        if html {
                            self.html.push('\t')
                        } else {
                            text.push('\t')
                        }
                    }
                    "br" | "cr" => {
                        let page = attr(n, "type") == Some("page");
                        if html {
                            self.html.push_str(if page {
                                "<br style=\"break-after:page\">"
                            } else {
                                "<br>"
                            })
                        } else {
                            text.push(if page { '\x0c' } else { '\n' })
                        }
                    }
                    "blip" => {
                        if !html && cell.is_none() && !text.is_empty() {
                            self.blocks
                                .push(Block::Text(std::mem::take(&mut text), style));
                        }
                        self.picture(n)?;
                    }
                    _ => (),
                }
            }
            self.html.push_str(&close);
        }
        if html {
            write!(self.html, "</{tag}>")?
        } else if let Some(s) = cell {
            if !s.is_empty() {
                s.push('\n')
            }
            s.push_str(&text.replace('\x0c', "\n"));
        } else if !text.is_empty() || self.blocks.len() == start {
            self.blocks.push(Block::Text(text, style));
        }
        Ok(())
    }
}

pub(super) fn convert(path: &Path, to: &str, w: &mut impl Write) -> Result<()> {
    let mut zip = ZipArchive::new(File::open(path)?)?;
    let mut left = 32 * 1024 * 1024;
    let xml = part(&mut zip, "word/document.xml", &mut left)?;
    let parse = |s| {
        roxmltree::Document::parse_with_options(
            s,
            roxmltree::ParsingOptions {
                nodes_limit: 500_000,
                ..Default::default()
            },
        )
    };
    let doc = parse(std::str::from_utf8(&xml)?)?;
    let rels = "word/_rels/document.xml.rels";
    let bytes = if zip.index_for_name(rels).is_some() {
        part(&mut zip, rels, &mut left)?
    } else {
        b"<Relationships/>".to_vec()
    };
    let links = parse(std::str::from_utf8(&bytes)?)?;
    // 只读取包内 media 目录，排除外链、本机路径和任意关系目标。
    let media = links
        .descendants()
        .filter_map(|n| {
            if n.attribute("TargetMode").is_some_and(|s| s != "Internal") {
                return None;
            }
            let name = n.attribute("Target")?;
            let file = name.strip_prefix("media/")?;
            if file.contains(['/', '\\', ':']) {
                return None;
            }
            Some((n.attribute("Id")?, name))
        })
        .collect();
    let style_xml = optional(&mut zip, "word/styles.xml", &mut left)?;
    let style_doc = parse(std::str::from_utf8(&style_xml)?)?;
    let styles = style_doc
        .descendants()
        .filter_map(|n| Some((attr(n, "styleId")?, n)))
        .collect();
    let num_xml = optional(&mut zip, "word/numbering.xml", &mut left)?;
    let num_doc = parse(std::str::from_utf8(&num_xml)?)?;
    let lists = num_doc
        .descendants()
        .filter_map(|n| Some((attr(n, "numId")?, prop(n, &["abstractNumId"])?)))
        .collect();
    let levels = num_doc
        .descendants()
        .filter_map(|n| {
            let level = attr(n, "ilvl")?;
            let id = attr(n.parent()?, "abstractNumId")?;
            let start = prop(n, &["start"])
                .and_then(|s| s.parse().ok())
                .unwrap_or(1);
            Some(((id, level), (prop(n, &["numFmt"])?, start)))
        })
        .collect();
    let mut word = Word {
        styles,
        lists,
        levels,
        counters: HashMap::new(),
        zip,
        left,
        media,
        html: String::new(),
        blocks: Vec::new(),
        to,
        content: false,
    };
    let mut table = None;
    for n in doc
        .descendants()
        .filter(|n| matches!(n.tag_name().name(), "p" | "tr"))
    {
        let parent = n.ancestors().find(|a| a.tag_name().name() == "tbl");
        if n.tag_name().name() == "p" && parent.is_some() {
            continue;
        }
        if n.ancestors()
            .skip(1)
            .any(|a| matches!(a.tag_name().name(), "p" | "tr"))
        {
            continue;
        }
        if parent != table {
            if table.is_some() {
                word.html.push_str("</table>")
            }
            if parent.is_some() {
                word.html.push_str("<table>")
            }
            table = parent;
        }
        if parent.is_none() {
            word.paragraph(n, None)?
        } else {
            let mut row = Vec::new();
            word.html.push_str("<tr>");
            for cell in n.children().filter(|c| c.tag_name().name() == "tc") {
                let span = prop(cell, &["tcPr", "gridSpan"])
                    .and_then(|s| s.parse::<u16>().ok())
                    .unwrap_or(1)
                    .clamp(1, 128);
                write!(word.html, "<td colspan=\"{span}\">")?;
                let mut text = String::new();
                for p in cell.descendants().filter(|p| p.tag_name().name() == "p") {
                    word.paragraph(p, Some(&mut text))?;
                }
                row.push(crate::xlsx::Cell::simple(text, usize::from(span)));
                word.html.push_str("</td>");
            }
            word.html.push_str("</tr>");
            if to == "pdf" && !row.is_empty() {
                word.blocks.push(Block::Row(row))
            }
        }
    }
    if table.is_some() {
        word.html.push_str("</table>")
    }
    if !word.content {
        return Err("未找到正文或支持的内嵌图片".into());
    }
    match to {
        "pdf" => pdf::layout(word.blocks, w)?,
        "md" => w.write_all(htmd::convert(&word.html)?.as_bytes())?,
        _ => {
            w.write_all(br#"<!doctype html><meta charset="utf-8"><meta http-equiv="Content-Security-Policy" content="default-src 'none'; img-src data:; style-src 'unsafe-inline'"><style>p,h1,h2,h3,h4,h5,h6{white-space:pre-wrap}table{border-collapse:collapse}td{border:1px solid #888;padding:4pt}td p{margin:0}img{max-width:100%}</style>"#)?;
            w.write_all(word.html.as_bytes())?;
        }
    }
    Ok(())
}
