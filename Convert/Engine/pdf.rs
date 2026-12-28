use super::{picture, publish_group, Result, Success};
use lopdf::{dictionary, Document, Object, Stream};
use std::{
    fs::File,
    io::{BufWriter, Write},
    path::{Path, PathBuf},
};
#[path = "pdf_table.rs"]
pub(super) mod table;
#[path = "pdf_tools.rs"]
pub(super) mod tools;

pub fn extract(path: &Path) -> Result<String> {
    if path.metadata()?.len() > 64 * 1024 * 1024 {
        return Err("PDF 超过 64 MiB".into());
    }
    let doc = Document::load(path)?;
    if doc.is_encrypted() {
        return Err("不支持加密 PDF".into());
    }
    let pages: Vec<_> = doc.get_pages().into_keys().collect();
    let text = doc.extract_text_with_limit(&pages, 16 * 1024 * 1024)?;
    if text.trim().is_empty() {
        return Err("未找到文字层，扫描件需要 OCR".into());
    }
    Ok(text)
}

fn finish(
    d: &mut Document,
    pages: lopdf::ObjectId,
    kids: Vec<Object>,
    out: &mut impl Write,
) -> Result<()> {
    if kids.is_empty() {
        return Err("空 PDF".into());
    }
    d.objects.insert(
        pages,
        dictionary! {"Type"=>"Pages","Count"=>kids.len() as i64,"Kids"=>kids}.into(),
    );
    let catalog = d.add_object(dictionary! {"Type"=>"Catalog","Pages"=>pages});
    d.trailer.set("Root", catalog);
    d.save_to(out)?;
    Ok(())
}

fn add_image(d: &mut Document, rgb: image::RgbImage, total: &mut usize) -> Result<lopdf::ObjectId> {
    let (w, h) = rgb.dimensions();
    let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    z.write_all(&rgb)?;
    let bytes = z.finish()?;
    *total += bytes.len();
    if *total > 128 * 1024 * 1024 {
        return Err("合并的图片数据超过 128 MiB，请分批处理".into());
    }
    Ok(d.add_object(Stream::new(dictionary!{"Type"=>"XObject","Subtype"=>"Image","Width"=>w,"Height"=>h,"ColorSpace"=>"DeviceRGB","BitsPerComponent"=>8,"Filter"=>"FlateDecode"},bytes)))
}

pub(super) struct RasterPdf {
    doc: Document,
    pages: lopdf::ObjectId,
    kids: Vec<Object>,
    total: usize,
}
impl RasterPdf {
    pub fn new() -> Self {
        let mut doc = Document::with_version("1.5");
        let pages = doc.new_object_id();
        Self {
            doc,
            pages,
            kids: vec![],
            total: 0,
        }
    }
    pub fn push(&mut self, rgb: image::RgbImage, w: f32, h: f32) -> Result<()> {
        let d = &mut self.doc;
        let img = add_image(d, rgb, &mut self.total)?;
        let content = d.add_object(Stream::new(
            dictionary! {},
            format!("q {w} 0 0 {h} 0 0 cm /Im Do Q").into_bytes(),
        ));
        let page=d.add_object(dictionary!{"Type"=>"Page","Parent"=>self.pages,"MediaBox"=>vec![0.into(),0.into(),w.into(),h.into()],"Resources"=>dictionary!{"XObject"=>dictionary!{"Im"=>img}},"Contents"=>content});
        self.kids.push(page.into());
        Ok(())
    }
    pub fn save(mut self, out: &mut impl Write) -> Result<()> {
        finish(&mut self.doc, self.pages, self.kids, out)
    }
}
pub fn images(paths: &[PathBuf], out: &mut impl Write) -> Result<()> {
    let mut pdf = RasterPdf::new();
    for p in paths {
        let rgb = picture::white_background(picture::decode(p)?);
        let (w, h) = rgb.dimensions();
        pdf.push(rgb, w as f32, h as f32)?;
    }
    pdf.save(out)
}

// 预览只通过管道收发字节，既不重复打开源路径，也不落盘文档副本。
pub fn preview(mut input: impl std::io::Read, output: impl Write) -> Result<()> {
    use hayro::{hayro_syntax::Pdf, PixmapSettings, RenderCache};
    use image::ImageEncoder;
    let mut len = [0; 4];
    input.read_exact(&mut len)?;
    let size = u32::from_le_bytes(len);
    if size > 24 * 1024 * 1024 {
        return Err("预览文件过大".into());
    }
    let mut bytes = vec![0; size as usize];
    input.read_exact(&mut bytes)?;
    let pdf = Pdf::new(bytes).map_err(|e| format!("PDF 读取失败 {e:?}"))?;
    let page = pdf.pages().first().ok_or("PDF 没有页面")?;
    let (w, h) = page.render_dimensions();
    if !((1.0..=16384.).contains(&w) && (1.0..=16384.).contains(&h)) {
        return Err("PDF 页面尺寸超限".into());
    }
    let scale = (1280. / w.max(h)).min(2.);
    let frame = hayro::render(
        page,
        &RenderCache::new(),
        &Default::default(),
        &Default::default(),
        &PixmapSettings {
            x_scale: scale,
            y_scale: scale,
            bg_color: hayro::vello_cpu::color::palette::css::WHITE,
        },
    );
    image::codecs::png::PngEncoder::new(output).write_image(
        frame.data_as_u8_slice(),
        frame.width().into(),
        frame.height().into(),
        image::ExtendedColorType::Rgba8,
    )?;
    Ok(())
}

pub fn render(input: &Path, folder: &Path, stem: &str, ext: &str, quality: u8) -> Result<Success> {
    use hayro::{
        hayro_interpret::InterpreterSettings, hayro_syntax::Pdf, PixmapSettings, RenderCache,
        RenderSettings,
    };
    let pdf =
        Pdf::new(super::read_limited(input, 64)?).map_err(|e| format!("PDF 读取失败 {e:?}"))?;
    let stage = tempfile::tempdir_in(folder)?;
    let mut result = Success {
        outputs: vec![],
        notice: "每页一张，未嵌入的字体或特殊色彩请核对。".into(),
    };
    let settings = InterpreterSettings::default();
    let pix = PixmapSettings {
        bg_color: hayro::vello_cpu::color::palette::css::WHITE,
        ..Default::default()
    };
    let mut pixels = 0.;
    for (i, page) in pdf.pages().iter().enumerate() {
        let (w, h) = page.render_dimensions();
        if !((1.0..=16384.).contains(&w) && (1.0..=16384.).contains(&h)) || w * h > 16_000_000. {
            return Err("PDF 页面尺寸超限".into());
        }
        pixels += w * h;
        if pixels > 500_000_000. || i >= 10000 {
            return Err("页面导出超过 5 亿像素或一万页".into());
        }
        let path = stage.path().join(format!("page-{:04}.{ext}", i + 1));
        let frame = hayro::render(
            page,
            &RenderCache::new(),
            &settings,
            &RenderSettings::default(),
            &pix,
        );
        let mut out = BufWriter::new(File::create(&path)?);
        let (w, h) = (u32::from(frame.width()), u32::from(frame.height()));
        let rgba = frame.data_as_u8_slice();
        if ext == "jpg" {
            let rgb: Vec<_> = rgba
                .chunks_exact(4)
                .flat_map(|px| px[..3].iter().copied())
                .collect();
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality).encode(
                &rgb,
                w,
                h,
                image::ExtendedColorType::Rgb8,
            )?;
        } else {
            use image::ImageEncoder;
            image::codecs::png::PngEncoder::new(&mut out).write_image(
                rgba,
                w,
                h,
                image::ExtendedColorType::Rgba8,
            )?;
        }
        out.flush()?;
        result.outputs.push(path)
    }
    publish_group(stage, folder, stem, ext, result)
}
#[test]
fn merge_and_render() -> Result<()> {
    let root = tempfile::tempdir()?;
    let img = root.path().join("甲.png");
    image::RgbImage::new(120, 60).save(&img)?;
    let pdf = root.path().join("文件.pdf");
    images(&[img.clone(), img], &mut File::create(&pdf)?)?;
    let data = std::fs::read(&pdf)?;
    let mut source = (data.len() as u32).to_le_bytes().to_vec();
    source.extend(data);
    let mut cover = Vec::new();
    preview(&source[..], &mut cover)?;
    let thumb = image::load_from_memory(&cover)?;
    assert_eq!(thumb.width(), 2 * thumb.height());
    assert!(preview(&u32::MAX.to_le_bytes()[..], Vec::new()).is_err());
    let pages = render(&pdf, root.path(), "页", "png", 85)?;
    assert_eq!(pages.outputs.len(), 2);
    for page in pages.outputs {
        let (w, h) = image::image_dimensions(page)?;
        assert_eq!(w, 2 * h)
    }
    assert!(extract(&pdf).is_err());
    Ok(())
}

#[derive(Clone, Copy, Default)]
pub(super) struct Style {
    pub left: u32,
    pub right: u32,
    pub first: i32,
    pub before: u32,
    pub after: u32,
    pub color: Option<[u8; 3]>,
    pub pt: u16,
    pub bold: bool,
    pub align: &'static str,
}

pub(super) enum Block {
    Text(String, Style),
    Row(Vec<crate::xlsx::Cell>),
    Image(Vec<u8>, Option<u32>),
}

pub fn text(s: &str, out: &mut impl Write) -> Result<()> {
    if s.len() > 2 * 1024 * 1024 {
        return Err("文字排版限 2 MiB".into());
    }
    layout(
        vec![Block::Text(
            s.into(),
            Style {
                pt: 12,
                bold: false,
                align: "left",
                ..Default::default()
            },
        )],
        out,
    )
}

#[derive(Default)]
struct Page {
    body: String,
    images: lopdf::Dictionary,
    used: u32,
}

fn reserve(sheets: &mut Vec<Page>, height: u32) -> Result<&mut Page> {
    if sheets.last().is_none_or(|p| p.used + height > 756) {
        if sheets.len() >= 10000 {
            return Err("排版页数超过一万".into());
        }
        sheets.push(Page::default());
    }
    let page = sheets.last_mut().ok_or("无法分页")?;
    page.used += height;
    Ok(page)
}

pub(super) fn layout(blocks: Vec<Block>, out: &mut impl Write) -> Result<()> {
    use std::fmt::Write as _;
    let length: usize = blocks
        .iter()
        .map(|b| match b {
            Block::Text(s, _) => s.len(),
            Block::Row(row) => row.iter().map(|c| c.text.len()).sum(),
            _ => 0,
        })
        .sum();
    if length > 2 * 1024 * 1024 {
        return Err("文字排版限 2 MiB".into());
    }
    let dir = PathBuf::from(std::env::var_os("WINDIR").ok_or("找不到系统字体目录")?).join("Fonts");
    let data = ["simsun.ttc", "msyh.ttc", "arial.ttf"]
        .iter()
        .find_map(|name| std::fs::read(dir.join(name)).ok())
        .ok_or("缺少宋体、微软雅黑或 Arial")?;
    let face = ttf_parser::Face::parse(&data, 0)?;
    if !face.is_subsetting_allowed()
        || !face.is_outline_embedding_allowed()
        || matches!(
            face.permissions(),
            None | Some(ttf_parser::Permissions::Restricted)
        )
    {
        return Err("当前字体不允许嵌入子集".into());
    }
    let mut map = subsetter::GlyphRemapper::new();
    let mut chars = std::collections::BTreeMap::new();
    let mut widths = vec![Object::Integer(1000)];
    let mut d = Document::with_version("1.5");
    let pages = d.new_object_id();
    let mut kids = vec![];
    let mut sheets = Vec::<Page>::new();
    let mut total = 0;
    // 字宽统一使用千分之一磅，避免逐字取整带来的换行误差。
    let mut wrap = |line: &str, pt: u32, limit: u32| -> Result<Vec<(String, u32)>> {
        let mut lines = Vec::new();
        let mut buf = String::new();
        let mut width = 0;
        for c in line.replace('\t', "    ").chars() {
            let glyph = face
                .glyph_index(c)
                .ok_or_else(|| format!("当前字体缺少字符 U+{:04X}", c as u32))?;
            let id = map.remap(glyph.0);
            let advance = u32::from(face.glyph_hor_advance(glyph).unwrap_or(face.units_per_em()))
                * 1000
                / u32::from(face.units_per_em());
            if chars.insert(id, c).is_none() {
                widths.push(advance.into())
            }
            if width + advance * pt > limit * 1000 && !buf.is_empty() {
                lines.push((std::mem::take(&mut buf), width / 1000));
                width = 0;
            }
            write!(buf, "{id:04X}")?;
            width += advance * pt;
        }
        lines.push((buf, width / 1000));
        Ok(lines)
    };
    for block in blocks {
        match block {
            Block::Text(s, style) => {
                let pt = u32::from(style.pt);
                for (i, section) in s.split('\x0c').enumerate() {
                    if i > 0 {
                        if let Some(page) = sheets.last_mut() {
                            page.used = 756
                        }
                    }
                    if section.is_empty() && !s.is_empty() {
                        continue;
                    }
                    if style.before > 0 {
                        reserve(&mut sheets, style.before)?;
                    }
                    let mut first = true;
                    let indent = (style.left as i32 + style.first).clamp(0, 240) as u32;
                    let limit = 492 - style.left.max(indent) - style.right;
                    for line in section.lines().chain(s.is_empty().then_some("")) {
                        for (hex, width) in wrap(line, pt, limit)? {
                            let page = reserve(&mut sheets, pt + 6)?;
                            let gap = limit.saturating_sub(width);
                            let x = 48
                                + if first { indent } else { style.left }
                                + match style.align {
                                    "center" => gap / 2,
                                    "right" => gap,
                                    _ => 0,
                                };
                            first = false;
                            let y = 803 - page.used;
                            if let Some([r, g, b]) = style.color {
                                writeln!(
                                    page.body,
                                    "q {:.8} {:.8} {:.8} rg {:.8} {:.8} {:.8} RG",
                                    r as f32 / 255.,
                                    g as f32 / 255.,
                                    b as f32 / 255.,
                                    r as f32 / 255.,
                                    g as f32 / 255.,
                                    b as f32 / 255.
                                )?;
                            }
                            let mode = if style.bold { 2 } else { 0 };
                            writeln!(
                                page.body,
                                "0.4 w BT /F {pt} Tf {mode} Tr {x} {y} Td <{hex}> Tj ET"
                            )?;
                            if style.color.is_some() {
                                page.body.push_str("Q\n")
                            }
                        }
                    }
                    if let Some(page) = sheets.last_mut() {
                        page.used = (page.used + style.after).min(756);
                    }
                }
            }
            Block::Row(row) => {
                // 宽表按每组最多 20 列折行。超长单元格在同一列跨行继续。
                for cells in row.chunks(20) {
                    let weight: u32 = cells.iter().map(|c| c.width).sum();
                    let free = 492 - 20 * cells.len() as u32;
                    let mut columns = Vec::new();
                    let mut height = 1;
                    let mut x = 48;
                    let pitch = cells
                        .iter()
                        .map(|c| c.style.pt + 6)
                        .max()
                        .unwrap_or(18)
                        .max(18);
                    let page_lines = (756 / pitch) as usize;
                    for (i, cell) in cells.iter().enumerate() {
                        let span = if i + 1 == cells.len() {
                            540 - x
                        } else {
                            20 + free * cell.width / weight
                        };
                        let pt = if cell.style.pt == 0 {
                            10
                        } else {
                            cell.style.pt
                        }
                        .min(span - 6);
                        let mut lines = Vec::new();
                        for line in cell.text.split('\n') {
                            lines.extend(wrap(line, pt, span - 6)?)
                        }
                        height = height.max(lines.len());
                        columns.push((cell, x, span, pt, lines));
                        x += span;
                    }
                    let mut start = 0;
                    while start < height {
                        let count = if height <= page_lines {
                            height
                        } else {
                            (height - start).min(page_lines)
                        };
                        let h = (count as u32 * pitch)
                            .max(cells.iter().map(|c| c.height).max().unwrap_or(18));
                        let page = reserve(&mut sheets, h)?;
                        let y = 798 - page.used;
                        for (cell, x, span, pt, lines) in &columns {
                            let f = cell.style;
                            let end = x + span;
                            let top = y + h;
                            if let Some([r, g, b]) = f.fill {
                                writeln!(
                                    page.body,
                                    "q {:.8} {:.8} {:.8} rg {x} {y} {span} {h} re f Q",
                                    r as f32 / 255.,
                                    g as f32 / 255.,
                                    b as f32 / 255.
                                )?;
                            }
                            writeln!(
                                page.body,
                                "0.5 w {x} {y} m {x} {top} l {end} {y} m {end} {top} l S"
                            )?;
                            if cell.top {
                                writeln!(page.body, "{x} {top} m {end} {top} l S")?
                            }
                            if cell.bottom {
                                writeln!(page.body, "{x} {y} m {end} {y} l S")?
                            }
                            let [r, g, b] = f.color.unwrap_or_default().map(|c| c as f32 / 255.);
                            let mode = if f.bold { 2 } else { 0 };
                            for (j, (hex, width)) in
                                lines.iter().skip(start).take(count).enumerate()
                            {
                                let space = (span - 6).saturating_sub(*width);
                                let dx = match f.align {
                                    "center" => space / 2,
                                    "right" => space,
                                    _ => 0,
                                };
                                writeln!(page.body,"q {r:.8} {g:.8} {b:.8} rg {r:.8} {g:.8} {b:.8} RG BT /F {pt} Tf {mode} Tr {} {} Td <{hex}> Tj ET Q",x+3+dx,y+h-pt-3-j as u32*pitch)?;
                            }
                        }
                        start += count;
                    }
                }
            }
            Block::Image(data, width) => {
                // 复用静态图片的尺寸、方向与解码内存保护，临时文件随本次处理释放。
                let mut tmp = tempfile::NamedTempFile::new()?;
                tmp.write_all(&data)?;
                let rgb = picture::white_background(picture::decode(tmp.path())?);
                let (w, h) = rgb.dimensions();
                let scale = (width.unwrap_or(w * 3 / 4).clamp(1, 492) as f32 / w as f32)
                    .min(746. / h as f32);
                let (w, h) = (
                    (w as f32 * scale).max(1.) as u32,
                    (h as f32 * scale).max(1.) as u32,
                );
                let image = add_image(&mut d, rgb, &mut total)?;
                let page = reserve(&mut sheets, h + 6)?;
                let id = page.images.len();
                page.images.set(format!("I{id}"), image);
                writeln!(
                    page.body,
                    "q {w} 0 0 {h} 48 {} cm /I{id} Do Q",
                    803 - page.used
                )?;
            }
        }
    }
    let subset = subsetter::subset(&data, 0, &map)?;
    let file = d.add_object(Stream::new(
        dictionary! {"Length1"=>subset.len() as i64},
        subset,
    ));
    let name = "ZZCNVT+Body";
    let desc=d.add_object(dictionary!{"Type"=>"FontDescriptor","FontName"=>name,"Flags"=>4,"FontBBox"=>vec![(-500).into(),(-300).into(),1500.into(),1200.into()],"Ascent"=>900,"Descent"=>-200,"ItalicAngle"=>0,"StemV"=>80,"CapHeight"=>700,"FontFile2"=>file});
    let cid=d.add_object(dictionary!{"Type"=>"Font","Subtype"=>"CIDFontType2","BaseFont"=>name,"CIDToGIDMap"=>"Identity","W"=>vec![0.into(),widths.into()],"FontDescriptor"=>desc,"CIDSystemInfo"=>dictionary!{"Registry"=>Object::string_literal("Adobe"),"Ordering"=>Object::string_literal("Identity"),"Supplement"=>0}});
    let mut cmap=String::from("/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n/CMapName /Body-UCS def\n/CMapType 2 def\n1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n");
    for block in chars.into_iter().collect::<Vec<_>>().chunks(100) {
        writeln!(cmap, "{} beginbfchar", block.len())?;
        for (id, c) in block {
            write!(cmap, "<{id:04X}> <")?;
            for u in c.encode_utf16(&mut [0; 2]) {
                write!(cmap, "{u:04X}")?
            }
            cmap.push_str(">\n");
        }
        cmap.push_str("endbfchar\n");
    }
    cmap.push_str("endcmap\nCMapName currentdict /CMap defineresource pop\nend\nend");
    let unicode = d.add_object(Stream::new(dictionary! {}, cmap.into_bytes()));
    let font=d.add_object(dictionary!{"Type"=>"Font","Subtype"=>"Type0","BaseFont"=>name,"Encoding"=>"Identity-H","ToUnicode"=>unicode,"DescendantFonts"=>vec![cid.into()]});
    for sheet in sheets {
        let contents = d.add_object(Stream::new(dictionary! {}, sheet.body.into_bytes()));
        kids.push(d.add_object(dictionary!{"Type"=>"Page","Parent"=>pages,"MediaBox"=>vec![0.into(),0.into(),595.into(),842.into()],"Resources"=>dictionary!{"Font"=>dictionary!{"F"=>font},"XObject"=>sheet.images},"Contents"=>contents}).into());
    }
    d.compress();
    finish(&mut d, pages, kids, out)
}
#[test]
fn text_layer() -> Result<()> {
    let mut f = tempfile::NamedTempFile::new()?;
    text("中文 001\nSecond line", &mut f)?;
    let back = extract(f.path())?;
    assert!(back.contains("中文 001"), "{back}");
    Ok(())
}
