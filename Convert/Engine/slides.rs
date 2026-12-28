use crate::{pdf, sheet::part, Result};
use std::{
    io::{Seek, Write},
    path::Path,
};
use zip::{write::SimpleFileOptions, ZipWriter};

const REL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const NS: &str = r#"xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships""#;
const GROUP: &str =
    r#"<p:nvGrpSpPr><p:cNvPr id="1" name=""/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr><p:grpSpPr/>"#;
fn rels(z: &mut ZipWriter<impl Write + Seek>, path: &str, links: &[(&str, &str)]) -> Result<()> {
    let mut xml = String::from(
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">"#,
    );
    for (i, (ty, dst)) in links.iter().enumerate() {
        xml.push_str(&format!(
            r#"<Relationship Id="rId{}" Type="{REL}/{ty}" Target="{dst}"/>"#,
            i + 1
        ))
    }
    xml.push_str("</Relationships>");
    part(z, path, &xml)
}

fn theme() -> String {
    let mut colors = String::new();
    for (name, rgb) in [
        ("dk1", "000000"),
        ("lt1", "FFFFFF"),
        ("dk2", "222222"),
        ("lt2", "EEEEEE"),
        ("accent1", "3366AA"),
        ("accent2", "AA6633"),
        ("accent3", "339955"),
        ("accent4", "5588BB"),
        ("accent5", "AA88BB"),
        ("accent6", "EEAA22"),
        ("hlink", "0000EE"),
        ("folHlink", "660088"),
    ] {
        colors.push_str(&format!(r#"<a:{name}><a:srgbClr val="{rgb}"/></a:{name}>"#))
    }
    let fonts =
        r#"<a:latin typeface="Arial"/><a:ea typeface="Microsoft YaHei"/><a:cs typeface="Arial"/>"#;
    let fill = r#"<a:solidFill><a:schemeClr val="phClr"/></a:solidFill>"#;
    let line = format!("<a:ln>{fill}</a:ln>").repeat(3);
    let fill = fill.repeat(3);
    let effect = "<a:effectStyle><a:effectLst/></a:effectStyle>".repeat(3);
    format!(
        r#"<a:theme {NS} name="Standard"><a:themeElements><a:clrScheme name="Standard">{colors}</a:clrScheme><a:fontScheme name="Standard"><a:majorFont>{fonts}</a:majorFont><a:minorFont>{fonts}</a:minorFont></a:fontScheme><a:fmtScheme name="Standard"><a:fillStyleLst>{fill}</a:fillStyleLst><a:lnStyleLst>{line}</a:lnStyleLst><a:effectStyleLst>{effect}</a:effectStyleLst><a:bgFillStyleLst>{fill}</a:bgFillStyleLst></a:fmtScheme></a:themeElements></a:theme>"#
    )
}

pub fn from_pdf(input: &Path, w: &mut (impl Write + Seek)) -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let rendered = pdf::render(input, tmp.path(), "slides", "png", 85)?;
    let images = rendered.outputs;
    let mut z = ZipWriter::new(w);
    let mut types = String::from(
        r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Default Extension="png" ContentType="image/png"/>"#,
    );
    for (file, kind) in [
        ("presentation", "presentationml.presentation.main"),
        ("slideMasters/slideMaster1", "presentationml.slideMaster"),
        ("slideLayouts/slideLayout1", "presentationml.slideLayout"),
        ("theme/theme1", "theme"),
    ] {
        types.push_str(&format!(r#"<Override PartName="/ppt/{file}.xml" ContentType="application/vnd.openxmlformats-officedocument.{kind}+xml"/>"#));
    }
    rels(
        &mut z,
        "_rels/.rels",
        &[("officeDocument", "ppt/presentation.xml")],
    )?;
    rels(
        &mut z,
        "ppt/slideMasters/_rels/slideMaster1.xml.rels",
        &[
            ("slideLayout", "../slideLayouts/slideLayout1.xml"),
            ("theme", "../theme/theme1.xml"),
        ],
    )?;
    rels(
        &mut z,
        "ppt/slideLayouts/_rels/slideLayout1.xml.rels",
        &[("slideMaster", "../slideMasters/slideMaster1.xml")],
    )?;
    part(&mut z, "ppt/theme/theme1.xml", &theme())?;
    part(
        &mut z,
        "ppt/slideMasters/slideMaster1.xml",
        &format!(
            r#"<p:sldMaster {NS}><p:cSld><p:spTree>{GROUP}</p:spTree></p:cSld><p:clrMap bg1="lt1" tx1="dk1" bg2="lt2" tx2="dk2" accent1="accent1" accent2="accent2" accent3="accent3" accent4="accent4" accent5="accent5" accent6="accent6" hlink="hlink" folHlink="folHlink"/><p:sldLayoutIdLst><p:sldLayoutId id="2147483649" r:id="rId1"/></p:sldLayoutIdLst></p:sldMaster>"#
        ),
    )?;
    part(
        &mut z,
        "ppt/slideLayouts/slideLayout1.xml",
        &format!(
            r#"<p:sldLayout {NS} type="blank"><p:cSld name="Blank"><p:spTree>{GROUP}</p:spTree></p:cSld></p:sldLayout>"#
        ),
    )?;
    let (w, h) = image::image_dimensions(&images[0])?;
    let units = 9_144_000. / w.max(h) as f64;
    let size = |v: u32| (v as f64 * units).round().max(914400.) as u32;
    let (cx, cy) = (size(w), size(h));
    let mut body = String::new();
    let mut files = vec![];
    for (idx, image) in images.iter().enumerate() {
        let n = idx + 1;
        let (w, h) = image::image_dimensions(image)?;
        let scale = (cx as f64 / w as f64).min(cy as f64 / h as f64);
        let (dx, dy) = (
            (scale * w as f64).round() as u32,
            (scale * h as f64).round() as u32,
        );
        let (x, y) = ((cx - dx) / 2, (cy - dy) / 2);
        files.push(format!("slides/slide{n}.xml"));
        types.push_str(&format!(r#"<Override PartName="/ppt/slides/slide{n}.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.slide+xml"/>"#));
        body.push_str(&format!(
            r#"<p:sldId id="{}" r:id="rId{}"/>"#,
            255 + n,
            n + 1
        ));
        rels(
            &mut z,
            &format!("ppt/slides/_rels/slide{n}.xml.rels"),
            &[
                ("slideLayout", "../slideLayouts/slideLayout1.xml"),
                ("image", &format!("../media/page{n}.png")),
            ],
        )?;
        part(
            &mut z,
            &format!("ppt/slides/slide{n}.xml"),
            &format!(
                r#"<p:sld {NS}><p:cSld><p:spTree>{GROUP}<p:pic><p:nvPicPr><p:cNvPr id="2" name="Page {n}"/><p:cNvPicPr/><p:nvPr/></p:nvPicPr><p:blipFill><a:blip r:embed="rId2"/><a:stretch><a:fillRect/></a:stretch></p:blipFill><p:spPr><a:xfrm><a:off x="{x}" y="{y}"/><a:ext cx="{dx}" cy="{dy}"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom></p:spPr></p:pic></p:spTree></p:cSld></p:sld>"#
            ),
        )?;
        z.start_file(
            format!("ppt/media/page{n}.png"),
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored),
        )?;
        std::io::copy(&mut std::fs::File::open(image)?, &mut z)?;
    }
    let mut links = vec![("slideMaster", "slideMasters/slideMaster1.xml")];
    links.extend(files.iter().map(|s| ("slide", s.as_str())));
    rels(&mut z, "ppt/_rels/presentation.xml.rels", &links)?;
    part(
        &mut z,
        "ppt/presentation.xml",
        &format!(
            r#"<p:presentation {NS}><p:sldMasterIdLst><p:sldMasterId id="2147483648" r:id="rId1"/></p:sldMasterIdLst><p:sldIdLst>{body}</p:sldIdLst><p:sldSz cx="{cx}" cy="{cy}" type="custom"/><p:notesSz cx="6858000" cy="9144000"/></p:presentation>"#
        ),
    )?;
    types.push_str("</Types>");
    part(&mut z, "[Content_Types].xml", &types)?;
    z.finish()?.flush()?;
    Ok(())
}
