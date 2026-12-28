use super::{
    data::{decode, escape},
    pdf, read_limited,
    sheet::part,
    Result,
};
use pulldown_cmark::{Event, Parser, TagEnd};
use std::{
    fs::File,
    io::{Read, Seek, Write},
    path::Path,
};
use zip::{ZipArchive, ZipWriter};

#[path = "docx.rs"]
mod docx;

fn xml_text(xml: &str, kind: &str) -> Result<String> {
    let doc = roxmltree::Document::parse(xml)?;
    let mut out = String::new();
    for p in doc
        .descendants()
        .filter(|n| n.is_element() && matches!(n.tag_name().name(), "p" | "h"))
    {
        for n in p.descendants() {
            if n.is_text()
                && (kind != "docx"
                    || n.parent_element()
                        .is_some_and(|e| e.tag_name().name() == "t"))
            {
                out.push_str(n.text().unwrap_or_default())
            } else if n.is_element() {
                match n.tag_name().name() {
                    "tab" => out.push('\t'),
                    "br" if n
                        .attributes()
                        .any(|a| a.name() == "type" && a.value() == "page") =>
                    {
                        out.push('\x0c')
                    }
                    "br" | "line-break" => out.push('\n'),
                    "s" => out.push(' '),
                    _ => (),
                }
            }
        }
        out.push('\n')
    }
    Ok(out)
}
fn package(path: &Path, src: &str) -> Result<String> {
    let mut zip = ZipArchive::new(File::open(path)?)?;
    let mut left = 32 * 1024 * 1024;
    let mut read = |name: &str| -> Result<String> {
        let mut s = String::new();
        zip.by_name(name)?.take(left + 1).read_to_string(&mut s)?;
        left = left
            .checked_sub(s.len() as u64)
            .ok_or("文档解压超过 32 MiB")?;
        Ok(s)
    };
    match src {
        "docx" => xml_text(&read("word/document.xml")?, src),
        "odt" => xml_text(&read("content.xml")?, src),
        _ => {
            let container = read("META-INF/container.xml")?;
            let manifest = roxmltree::Document::parse(&container)?;
            let index = manifest
                .descendants()
                .find_map(|n| n.attribute("full-path"))
                .ok_or("EPUB 缺少目录")?;
            let opf = read(index)?;
            let doc = roxmltree::Document::parse(&opf)?;
            let items: std::collections::HashMap<_, _> = doc
                .descendants()
                .filter_map(|n| Some((n.attribute("id")?, n.attribute("href")?)))
                .collect();
            let base = index
                .rsplit_once('/')
                .map_or("", |(s, _)| &index[..s.len() + 1]);
            let mut out = String::new();
            for id in doc.descendants().filter_map(|n| n.attribute("idref")) {
                let href = items.get(id).ok_or("EPUB 章节引用不存在")?;
                out.push_str(&htmd::convert(read(&format!("{base}{href}"))?.as_str())?);
                out.push_str("\n\n");
            }
            Ok(out)
        }
    }
}

fn plain(md: &str) -> String {
    let mut out = String::new();
    for e in Parser::new(md) {
        match e {
            Event::Text(s) | Event::Code(s) => out.push_str(&s),
            Event::SoftBreak
            | Event::HardBreak
            | Event::End(
                TagEnd::Paragraph | TagEnd::Heading(_) | TagEnd::Item | TagEnd::CodeBlock,
            ) => out.push('\n'),
            _ => (),
        }
    }
    out
}
fn read(path: &Path, src: &str) -> Result<String> {
    match src {
        "docx" | "odt" | "epub" => package(path, src),
        "pdf" => pdf::extract(path),
        _ => {
            let bytes = read_limited(path, 16)?;
            match src {
                "rtf" => Ok(rtf_parser_tt::RtfDocument::from_bytes(&bytes)?.get_text()),
                "fb2" => xml_text(&decode(&bytes, None)?, src),
                "eml" => {
                    let m = mail_parser::MessageParser::default()
                        .parse(&bytes)
                        .ok_or("无效邮件")?;
                    Ok(format!(
                        "{}\n\n{}",
                        m.subject().unwrap_or_default(),
                        m.body_text(0).ok_or("无邮件正文")?
                    ))
                }
                "mobi" => {
                    let mut book = mobi::Mobi::new(&bytes)?;
                    if book.encryption() != mobi::headers::Encryption::No {
                        return Err("不支持加密 MOBI".into());
                    }
                    let count = usize::from(book.metadata.palmdoc.record_count);
                    let records = &mut book.metadata.records.records;
                    if count == 0
                        || count >= records.len()
                        || book.metadata.palmdoc.text_length > 32 * 1024 * 1024
                        || records.iter().any(|r| r.offset as usize > bytes.len())
                    {
                        return Err("MOBI 记录范围无效或正文过大".into());
                    }
                    // mobi 0.8 的 RawRecords::range 将排他上界再次减一，并截到末记录索引。
                    // 使用 PalmDOC 正文记录数定位，避免零索引下溢或遗漏最后一段。
                    if records.len() == count + 1 {
                        records.push(mobi::record::PdbRecord {
                            offset: bytes.len().try_into()?,
                            id: 0,
                        });
                    }
                    book.metadata.mobi.first_content_record = 1;
                    book.metadata.mobi.first_non_book_index = (count + 2).try_into()?;
                    Ok(htmd::convert(book.content_as_string()?.as_str())?)
                }
                "html" | "htm" => Ok(htmd::convert(decode(&bytes, None)?.as_str())?),
                _ => decode(&bytes, None),
            }
        }
    }
}

pub fn convert(path: &Path, src: &str, to: &str, mut w: impl Write + Seek) -> Result<()> {
    if src == "docx" && matches!(to, "html" | "md" | "pdf") {
        return docx::convert(path, to, &mut w);
    }
    let mut source = read(path, src)?;
    if to != "pdf" && source.contains('\x0c') {
        source = source.replace('\x0c', "\n")
    }
    let markdown = matches!(src, "html" | "htm" | "md" | "markdown" | "epub" | "mobi");
    if to == "md" && markdown && !source.trim().is_empty() {
        w.write_all(source.as_bytes())?;
        return Ok(());
    }
    let body;
    let text = if markdown {
        body = plain(&source);
        body.as_str()
    } else {
        source.as_str()
    };
    if text.trim().is_empty() {
        return Err("未找到正文".into());
    }
    if matches!(to, "docx" | "odt" | "epub" | "fb2") {
        super::data::check_xml(text)?;
    }
    match to {
        "txt" | "md" => w.write_all(text.as_bytes())?,
        "html" => {
            write!(w, "<!doctype html><meta charset=\"utf-8\"><meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'\">")?;
            if markdown {
                let parser = Parser::new(&source)
                    .filter(|e| !matches!(e, Event::Html(_) | Event::InlineHtml(_)));
                pulldown_cmark::html::write_html_io(w, parser)?;
            } else {
                write!(w, "<pre>{}</pre>", escape(text))?
            }
        }
        "pdf" => pdf::text(text, &mut w)?,
        "rtf" => {
            write!(w, "{{\\rtf1\\ansi\\uc1 ")?;
            for u in text.encode_utf16() {
                match u {
                    10 => write!(w, "\\par ")?,
                    13 => (),
                    _ => write!(w, "\\u{}?", u as i16)?,
                }
            }
            write!(w, "}}")?;
        }
        "fb2" => {
            write!(
                w,
                r#"<FictionBook xmlns="http://www.gribuser.ru/xml/fictionbook/2.0"><description><title-info><genre>other</genre><author><nickname>Unknown</nickname></author><book-title>Text</book-title><lang>zh</lang></title-info></description><body><section>"#
            )?;
            for line in text.lines() {
                write!(w, "<p>{}</p>", escape(line))?
            }
            write!(w, "</section></body></FictionBook>")?;
        }
        _ => write_package(
            text,
            to,
            path.file_stem().and_then(|v| v.to_str()).unwrap_or("Text"),
            w,
        )?,
    }
    Ok(())
}

pub(super) fn write_package(text: &str, to: &str, title: &str, w: impl Write + Seek) -> Result<()> {
    let mut z = ZipWriter::new(w);
    let (start, end, tail) = match to {
        "docx" => {
            part(
                &mut z,
                "[Content_Types].xml",
                r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#,
            )?;
            part(
                &mut z,
                "_rels/.rels",
                r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>"#,
            )?;
            part(
                &mut z,
                "word/document.xml",
                r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>"#,
            )?;
            (
                r#"<w:p><w:r><w:t xml:space="preserve">"#,
                "</w:t></w:r></w:p>",
                "</w:body></w:document>",
            )
        }
        "odt" => {
            part(
                &mut z,
                "mimetype",
                "application/vnd.oasis.opendocument.text",
            )?;
            part(
                &mut z,
                "META-INF/manifest.xml",
                r#"<manifest:manifest xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0" manifest:version="1.2"><manifest:file-entry manifest:full-path="/" manifest:media-type="application/vnd.oasis.opendocument.text"/><manifest:file-entry manifest:full-path="content.xml" manifest:media-type="text/xml"/></manifest:manifest>"#,
            )?;
            part(
                &mut z,
                "content.xml",
                r#"<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0" office:version="1.2"><office:body><office:text>"#,
            )?;
            (
                "<text:p>",
                "</text:p>",
                "</office:text></office:body></office:document-content>",
            )
        }
        "epub" => {
            part(&mut z, "mimetype", "application/epub+zip")?;
            part(
                &mut z,
                "META-INF/container.xml",
                r#"<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="book.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#,
            )?;
            use std::hash::{Hash, Hasher};
            let mut hash = std::hash::DefaultHasher::new();
            text.hash(&mut hash);
            let id = hash.finish();
            let title = escape(title);
            let now = unsafe { windows::Win32::System::SystemInformation::GetSystemTime() };
            let date = format!(
                "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
                now.wYear, now.wMonth, now.wDay, now.wHour, now.wMinute, now.wSecond
            );
            part(
                &mut z,
                "book.opf",
                &format!(
                    r#"<package xmlns="http://www.idpf.org/2007/opf" version="3.0" unique-identifier="id"><metadata xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:title>{title}</dc:title><dc:language>zh</dc:language><dc:identifier id="id">urn:zzconvert:{id:016x}</dc:identifier><meta property="dcterms:modified">{date}</meta></metadata><manifest><item id="main" href="body.xhtml" media-type="application/xhtml+xml"/><item id="nav" href="nav.xhtml" properties="nav" media-type="application/xhtml+xml"/></manifest><spine><itemref idref="main"/></spine></package>"#
                ),
            )?;
            part(
                &mut z,
                "nav.xhtml",
                r#"<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops"><head><title>目录</title></head><body><nav epub:type="toc"><ol><li><a href="body.xhtml">正文</a></li></ol></nav></body></html>"#,
            )?;
            part(
                &mut z,
                "body.xhtml",
                r#"<html xmlns="http://www.w3.org/1999/xhtml"><head><title>Text</title></head><body>"#,
            )?;
            ("<p>", "</p>", "</body></html>")
        }
        _ => return Err("未知文档目标".into()),
    };
    for line in text.lines() {
        write!(z, "{start}{}{end}", escape(line))?
    }
    write!(z, "{tail}")?;
    z.finish()?.flush()?;
    Ok(())
}

#[test]
fn document_roundtrips() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let src = dir.path().join("输入.txt");
    std::fs::write(&src, "中文 001\nSecond line")?;
    for to in ["docx", "odt", "epub", "fb2", "rtf"] {
        let path = src.with_extension(to);
        convert(&src, "txt", to, File::create(&path)?)?;
        let back = read(&path, to)?;
        assert!(
            back.contains("中文 001") && back.contains("Second line"),
            "{to} {back}"
        );
    }
    Ok(())
}
