use super::*;
use std::collections::HashMap;

type Bounds = [f32; 4];
fn pt(n: Node, key: &str) -> f32 {
    number(n.attribute(key), 0.) / 12700.
}
fn bounds(n: Node) -> Option<Bounds> {
    let transform = find(n, "xfrm")?;
    let off = child(transform, "off")?;
    let ext = child(transform, "ext")?;
    Some([pt(off, "x"), pt(off, "y"), pt(ext, "cx"), pt(ext, "cy")])
}
fn placeholder(n: Node) -> Option<String> {
    let ph = find(n, "ph")?;
    Some(ph.attribute("idx").unwrap_or("0").to_owned())
}

fn color(n: Node) -> Option<String> {
    if let Some(value) = find(n, "srgbClr")
        .and_then(|c| c.attribute("val"))
        .filter(|v| v.len() == 6 && v.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Some(format!("#{value}"));
    }
    let key = find(n, "schemeClr")?.attribute("val")?;
    let rgb = match key {
        "lt1" | "bg1" => "FFFFFF",
        "dk1" | "tx1" => "000000",
        "lt2" | "bg2" => "EEECE1",
        "dk2" | "tx2" => "1F497D",
        "accent1" => "4F81BD",
        "accent2" => "C0504D",
        "accent3" => "9BBB59",
        "accent4" => "8064A2",
        "accent5" => "4BACC6",
        "accent6" => "F79646",
        _ => return None,
    };
    Some(format!("#{rgb}"))
}
fn fill(n: Node) -> Option<String> {
    child(n, "solidFill").and_then(color)
}
fn run_text(n: Node) -> String {
    let mut text = String::new();
    for c in n.descendants() {
        match c.tag_name().name() {
            "t" => text.push_str(c.text().unwrap_or("")),
            "br" => text.push('\n'),
            _ => (),
        }
    }
    text
}
fn paragraph(page: &mut Page, p: Node, rect: Bounds, default: f32, top: &mut f32) -> Result<()> {
    let [x, _, w, _] = rect;
    let text = run_text(p);
    if !text.is_empty() {
        writeln!(page.text, "{text}")?
    }
    let style = find(p, "rPr").or_else(|| find(p, "defRPr"));
    let pt = (number(style.and_then(|n| n.attribute("sz")), default * 100.) / 100.).clamp(4., 180.);
    let weight = if style.is_some_and(|n| matches!(n.attribute("b"), Some("1" | "true"))) {
        "bold"
    } else {
        "normal"
    };
    let fg = style.and_then(fill).unwrap_or_else(|| "black".into());
    let (start, anchor) = match child(p, "pPr").and_then(|n| n.attribute("algn")) {
        Some("ctr") => (x + w / 2., "middle"),
        Some("r") => (x + w - 5., "end"),
        _ => (x + 5., "start"),
    };
    let mut line = String::new();
    let mut width = 0.;
    for c in text.chars().chain(['\n']) {
        let cw = if c.is_ascii() { 0.54 * pt } else { pt };
        if c == '\n' || (width + cw > w - 10. && !line.is_empty()) {
            *top += pt;
            write!(
                page.svg,
                r#"<text x="{start}" y="{top}" text-anchor="{anchor}" font-size="{pt}" font-weight="{weight}" fill="{fg}">{}</text>"#,
                escape(&line)
            )?;
            *top += pt * 0.22;
            line.clear();
            width = 0.;
        }
        if c != '\n' {
            line.push(c);
            width += cw
        }
    }
    Ok(())
}

fn table(page: &mut Page, node: Node, [x, y, w, h]: Bounds) -> Result<()> {
    let rows: Vec<_> = node
        .children()
        .filter(|n| n.tag_name().name() == "tr")
        .collect();
    let cols: Vec<_> = node
        .descendants()
        .filter(|n| n.tag_name().name() == "gridCol")
        .map(|n| pt(n, "w"))
        .collect();
    let mut top = y;
    for row in &rows {
        let rh = pt(*row, "h").max(h / rows.len() as f32);
        let mut left = x;
        for (i, cell) in row
            .children()
            .filter(|n| n.tag_name().name() == "tc")
            .enumerate()
        {
            let cw = cols.get(i).copied().unwrap_or(w / cols.len().max(1) as f32);
            let bg = child(cell, "tcPr")
                .and_then(fill)
                .unwrap_or_else(|| "white".into());
            write!(
                page.svg,
                r#"<rect x="{left}" y="{top}" width="{cw}" height="{rh}" fill="{bg}" stroke="gray"/>"#
            )?;
            let mut t = top + 2.;
            for p in cell.descendants().filter(|n| n.tag_name().name() == "p") {
                paragraph(page, p, [left, top, cw, rh], 12., &mut t)?;
            }
            left += cw;
        }
        top += rh;
    }
    Ok(())
}
struct Slide<'a> {
    package: &'a mut Package,
    links: HashMap<String, String>,
    placeholders: HashMap<String, Bounds>,
    text_only: bool,
}
impl Slide<'_> {
    fn shapes(&mut self, page: &mut Page, tree: Node, depth: u32) -> Result<()> {
        if depth > 24 {
            return Err("幻灯片分组嵌套过深".into());
        }
        for n in tree.children().filter(Node::is_element) {
            let kind = n.tag_name().name();
            if !matches!(kind, "sp" | "pic" | "graphicFrame" | "cxnSp" | "grpSp") {
                continue;
            }
            if self.text_only {
                for p in n.descendants().filter(|c| c.tag_name().name() == "p") {
                    let s = run_text(p);
                    if !s.is_empty() {
                        writeln!(page.text, "{s}")?
                    }
                }
                continue;
            }
            let title = find(n, "ph")
                .is_some_and(|ph| matches!(ph.attribute("type"), Some("title" | "ctrTitle")));
            let rect = bounds(n)
                .or_else(|| placeholder(n).and_then(|k| self.placeholders.get(&k).copied()))
                .unwrap_or([
                    20.,
                    if title { 12. } else { 88. },
                    page.w - 40.,
                    page.h - 90.,
                ]);
            let [x, y, w, h] = rect;
            if kind == "grpSp" {
                if let Some(t) = find(n, "xfrm") {
                    if let (Some(o), Some(e)) = (child(t, "chOff"), child(t, "chExt")) {
                        let (sx, sy) = (w / pt(e, "cx").max(0.01), h / pt(e, "cy").max(0.01));
                        write!(
                            page.svg,
                            r#"<g transform="translate({x} {y}) scale({sx} {sy}) translate({} {})">"#,
                            -pt(o, "x"),
                            -pt(o, "y")
                        )?;
                        self.shapes(page, n, depth + 1)?;
                        page.svg.push_str("</g>");
                        continue;
                    }
                }
                self.shapes(page, n, depth + 1)?;
                continue;
            }
            let angle = number(find(n, "xfrm").and_then(|t| t.attribute("rot")), 0.) / 60000.;
            if angle != 0. {
                write!(
                    page.svg,
                    r#"<g transform="rotate({angle} {} {})">"#,
                    x + w / 2.,
                    y + h / 2.
                )?
            }
            if kind == "pic" {
                if let Some(target) = find(n, "blip")
                    .and_then(|b| attr(b, "embed"))
                    .and_then(|id| self.links.get(id))
                {
                    page.image(&self.package.bytes(target)?, x, y, w, h)?;
                }
            } else if let Some(tbl) = find(n, "tbl") {
                table(page, tbl, rect)?
            } else {
                if let Some(props) = child(n, "spPr") {
                    let shape = child(props, "prstGeom")
                        .and_then(|n| n.attribute("prst"))
                        .unwrap_or("");
                    let bg = fill(props)
                        .or_else(|| {
                            if child(props, "noFill").is_some() || shape.is_empty() {
                                None
                            } else {
                                find(n, "fillRef").and_then(color)
                            }
                        })
                        .unwrap_or_else(|| "none".into());
                    let stroke = child(props, "ln")
                        .and_then(fill)
                        .unwrap_or_else(|| if kind == "cxnSp" { "black" } else { "none" }.into());
                    if bg != "none" || stroke != "none" {
                        match shape {
                            "ellipse" => write!(
                                page.svg,
                                r#"<ellipse cx="{}" cy="{}" rx="{}" ry="{}" fill="{bg}" stroke="{stroke}"/>"#,
                                x + w / 2.,
                                y + h / 2.,
                                w / 2.,
                                h / 2.
                            )?,
                            "line" | "straightConnector1" => write!(
                                page.svg,
                                r#"<line x1="{x}" y1="{y}" x2="{}" y2="{}" stroke="{stroke}"/>"#,
                                x + w,
                                y + h
                            )?,
                            _ => write!(
                                page.svg,
                                r#"<rect x="{x}" y="{y}" width="{w}" height="{h}" fill="{bg}" stroke="{stroke}"/>"#
                            )?,
                        }
                    }
                }
                let mut top = y + 2.;
                if let Some(body) = child(n, "txBody") {
                    for p in body.children().filter(|p| p.tag_name().name() == "p") {
                        paragraph(page, p, rect, if title { 32. } else { 18. }, &mut top)?;
                    }
                }
            }
            if angle != 0. {
                page.svg.push_str("</g>")
            }
        }
        Ok(())
    }
}

pub(super) fn read(package: &mut Package, out: &mut Output) -> Result<()> {
    let presentation = "ppt/presentation.xml";
    let data = package.text(presentation)?;
    let doc = xml(&data)?;
    let size = find(doc.root_element(), "sldSz").ok_or("缺少幻灯片尺寸")?;
    let links = package.links(presentation)?;
    let mut layouts = HashMap::new();
    for slide in doc.descendants().filter(|n| n.tag_name().name() == "sldId") {
        let id = slide
            .attributes()
            .find(|a| a.name() == "id" && a.namespace().is_some())
            .ok_or("缺少幻灯片关系")?
            .value();
        let name = links.get(id).ok_or("找不到幻灯片")?;
        let data = package.text(name)?;
        let doc = xml(&data)?;
        let mut page = Page::new(pt(size, "cx"), pt(size, "cy"))?;
        let links = package.links(name)?;
        let mut placeholders = HashMap::new();
        if !out.is_text() {
            if let Some(layout) = links.values().find(|s| s.starts_with("ppt/slideLayouts/")) {
                if !layouts.contains_key(layout) {
                    let data = package.text(layout)?;
                    let items: HashMap<_, _> = xml(&data)?
                        .descendants()
                        .filter(|n| n.tag_name().name() == "sp")
                        .filter_map(|n| Some((placeholder(n)?, bounds(n)?)))
                        .collect();
                    layouts.insert(layout.clone(), items);
                }
                placeholders = layouts[layout].clone();
            }
            if let Some(bg) = find(doc.root_element(), "bgPr").and_then(fill) {
                write!(
                    page.svg,
                    r#"<rect width="100%" height="100%" fill="{bg}"/>"#
                )?
            }
        }
        let tree = find(doc.root_element(), "spTree").ok_or("幻灯片缺少图形树")?;
        Slide {
            package,
            links,
            placeholders,
            text_only: out.is_text(),
        }
        .shapes(&mut page, tree, 0)?;
        if page.svg.is_empty()
            && !tree
                .children()
                .any(|n| matches!(n.tag_name().name(), "graphicFrame" | "pic"))
        {
            page.svg.push_str("<g/>")
        }
        out.push(page)?;
    }
    Ok(())
}
