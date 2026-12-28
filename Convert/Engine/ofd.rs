use super::*;
use crate::package::resolve;
use std::collections::HashMap;

const MM: f32 = 72. / 25.4;
fn values(text: &str) -> impl Iterator<Item = f32> + '_ {
    text.split_ascii_whitespace().map(|v| number(Some(v), 0.))
}
fn bounds(text: &str) -> Option<[f32; 4]> {
    let mut n = values(text);
    Some([n.next()?, n.next()?, n.next()?, n.next()?])
}
fn area(node: Node) -> Option<[f32; 4]> {
    bounds(find(node, "PhysicalBox")?.text()?)
}
fn color(node: Node, key: &str) -> Option<String> {
    let s = child(node, key)?.attribute("Value")?;
    let mut parts = s.split_ascii_whitespace().filter_map(|v| {
        if let Some(hex) = v.strip_prefix('#') {
            u8::from_str_radix(hex, 16).ok()
        } else {
            v.parse::<u8>().ok()
        }
    });
    let r = parts.next()?;
    let g = parts.next().unwrap_or(r);
    let b = parts.next().unwrap_or(r);
    Some(format!("#{r:02x}{g:02x}{b:02x}"))
}
fn offsets(text: Option<&str>, start: f32, count: usize) -> String {
    let mut cursor = start;
    let mut pos = cursor.to_string();
    let mut tokens = text.unwrap_or("").split_ascii_whitespace();
    let mut left = count.saturating_sub(1);
    while let Some(s) = tokens.next() {
        if left == 0 {
            break;
        }
        let (repeats, delta) = if s.eq_ignore_ascii_case("g") {
            let times = tokens
                .next()
                .and_then(|n| n.parse::<usize>().ok())
                .unwrap_or(0);
            (times.min(left), number(tokens.next(), 0.))
        } else {
            (1, number(Some(s), 0.))
        };
        for _ in 0..repeats {
            cursor += delta;
            pos.push(' ');
            pos.push_str(&cursor.to_string());
        }
        left -= repeats;
    }
    pos
}

#[derive(Default)]
struct Resources {
    images: HashMap<String, String>,
    pens: HashMap<String, (Option<String>, Option<String>)>,
    templates: HashMap<String, String>,
}
impl Resources {
    fn load(package: &mut Package, base: &str, doc: Node) -> Result<Self> {
        let mut res = Self::default();
        for n in doc.descendants() {
            match n.tag_name().name() {
                "PublicRes" | "DocumentRes" => {
                    let path = resolve(base, n.text().unwrap_or("").trim())?;
                    let data = package.text(&path)?;
                    let xml = xml(&data)?;
                    let dir = xml.root_element().attribute("BaseLoc").unwrap_or("");
                    for item in xml.descendants() {
                        let Some(id) = item.attribute("ID") else {
                            continue;
                        };
                        match item.tag_name().name() {
                            "MultiMedia" => {
                                if let Some(name) = child(item, "MediaFile").and_then(|n| n.text())
                                {
                                    let relative = if dir.is_empty() || name.starts_with('/') {
                                        name.trim().into()
                                    } else {
                                        format!("{dir}/{}", name.trim())
                                    };
                                    res.images.insert(id.to_owned(), resolve(&path, &relative)?);
                                }
                            }
                            "DrawParam" => {
                                res.pens.insert(
                                    id.into(),
                                    (color(item, "FillColor"), color(item, "StrokeColor")),
                                );
                            }
                            _ => (),
                        }
                    }
                }
                "TemplatePage" => {
                    if let (Some(id), Some(target)) = (n.attribute("ID"), n.attribute("BaseLoc")) {
                        res.templates.insert(id.into(), resolve(base, target)?);
                    }
                }
                _ => (),
            }
        }
        Ok(res)
    }
    fn draw(
        &self,
        package: &mut Package,
        root: Node,
        page: &mut Page,
        text_only: bool,
    ) -> Result<()> {
        for n in root.descendants().filter(|n| {
            matches!(
                n.tag_name().name(),
                "TextObject" | "PathObject" | "ImageObject"
            )
        }) {
            if n.attribute("Visible") == Some("false") {
                continue;
            }
            let [x, y, w, h] = bounds(n.attribute("Boundary").unwrap_or("")).unwrap_or([0.; 4]);
            let matrix = n.attribute("CTM").and_then(|s| {
                let mut v = values(s);
                Some(format!(
                    "matrix({} {} {} {} {} {})",
                    v.next()?,
                    v.next()?,
                    v.next()?,
                    v.next()?,
                    v.next()?,
                    v.next()?
                ))
            });
            let pen = n.attribute("DrawParam").and_then(|id| self.pens.get(id));
            let fill = color(n, "FillColor")
                .or_else(|| pen.and_then(|p| p.0.clone()))
                .unwrap_or_else(|| "black".into());
            let stroke = color(n, "StrokeColor")
                .or_else(|| pen.and_then(|p| p.1.clone()))
                .unwrap_or_else(|| "black".into());
            let opacity = number(n.attribute("Alpha"), 255.).clamp(0., 255.) / 255.;
            let mut commands = String::new();
            match n.tag_name().name() {
                "TextObject" => {
                    let size = number(n.attribute("Size"), 3.5).clamp(0.1, 500.);
                    let weight = number(n.attribute("Weight"), 400.).clamp(100., 900.);
                    let mut x = 0.;
                    let mut y = size;
                    for code in n.children().filter(|c| c.tag_name().name() == "TextCode") {
                        let text = code.text().unwrap_or("");
                        x = number(code.attribute("X"), x);
                        y = number(code.attribute("Y"), y);
                        page.text.push_str(text);
                        if !text_only {
                            let count = text.chars().count();
                            let xs = offsets(code.attribute("DeltaX"), x, count);
                            let ys = offsets(code.attribute("DeltaY"), y, count);
                            write!(
                                commands,
                                r#"<text x="{xs}" y="{ys}" font-size="{size}" font-weight="{weight}" fill="{fill}">{}</text>"#,
                                escape(text)
                            )?;
                            x += size * count as f32;
                        }
                    }
                    page.text.push('\n');
                }
                "PathObject" if !text_only => {
                    if let Some(text) = child(n, "AbbreviatedData").and_then(|c| c.text()) {
                        // OFD 使用 B 表示三次曲线，C 则表示闭合路径。
                        let mut d = String::new();
                        for token in text.split_ascii_whitespace() {
                            match token {
                                "M" | "L" | "Q" | "A" => d.push_str(token),
                                "B" => d.push('C'),
                                "C" => d.push('Z'),
                                _ => write!(d, "{} ", number(Some(token), 0.))?,
                            }
                        }
                        let fill = if matches!(n.attribute("Fill"), Some("true" | "1")) {
                            &fill
                        } else {
                            "none"
                        };
                        let stroke = if matches!(n.attribute("Stroke"), Some("false" | "0")) {
                            "none"
                        } else {
                            &stroke
                        };
                        let width = number(n.attribute("LineWidth"), 0.35).clamp(0., 100.);
                        write!(
                            commands,
                            r#"<path d="{d}" fill="{fill}" stroke="{stroke}" stroke-width="{width}"/>"#
                        )?;
                    }
                }
                "ImageObject" if !text_only => {
                    let name = n
                        .attribute("ResourceID")
                        .and_then(|k| self.images.get(k))
                        .ok_or("缺少 OFD 图片资源")?;
                    let (iw, ih) = if matrix.is_some() { (1., 1.) } else { (w, h) };
                    let start = page.svg.len();
                    page.image(&package.bytes(name)?, 0., 0., iw, ih)?;
                    commands = page.svg.split_off(start);
                }
                _ => (),
            }
            if !commands.is_empty() {
                write!(
                    page.svg,
                    r#"<g transform="translate({x} {y}) {}" opacity="{opacity}">{commands}</g>"#,
                    matrix.unwrap_or_default()
                )?;
            }
        }
        Ok(())
    }
}

pub(super) fn read(package: &mut Package, out: &mut Output) -> Result<()> {
    let contents = package.text("OFD.xml")?;
    for docroot in xml(&contents)?
        .descendants()
        .filter(|n| n.tag_name().name() == "DocRoot")
    {
        let path = resolve("OFD.xml", docroot.text().ok_or("缺少 OFD 文档入口")?.trim())?;
        let document = package.text(&path)?;
        let doc = xml(&document)?;
        let root = doc.root_element();
        let default = area(root);
        let res = if out.is_text() {
            Resources::default()
        } else {
            Resources::load(package, &path, root)?
        };
        let pages = child(root, "Pages").ok_or("OFD 缺少页面列表")?;
        for item in pages.children().filter(|n| n.tag_name().name() == "Page") {
            let name = resolve(&path, item.attribute("BaseLoc").ok_or("缺少 OFD 页面路径")?)?;
            let data = package.text(&name)?;
            let content = xml(&data)?;
            let node = content.root_element();
            let [x, y, w, h] = area(node).or(default).ok_or("OFD 缺少页面尺寸")?;
            let mut page = Page::new(w * MM, h * MM)?;
            for foreground in [false, true] {
                for template in node
                    .children()
                    .filter(|n| n.tag_name().name() == "Template")
                {
                    if (template.attribute("ZOrder") == Some("Foreground")) != foreground {
                        continue;
                    }
                    if let Some(path) = template
                        .attribute("TemplateID")
                        .and_then(|k| res.templates.get(k))
                    {
                        let text = package.text(path)?;
                        res.draw(package, xml(&text)?.root_element(), &mut page, false)?;
                    }
                }
                if !foreground {
                    res.draw(package, node, &mut page, out.is_text())?
                }
            }
            if !page.svg.is_empty() {
                page.svg = format!(
                    r#"<g transform="scale({MM}) translate({} {})">{}</g>"#,
                    -x, -y, page.svg
                )
            }
            out.push(page)?;
        }
    }
    Ok(())
}
