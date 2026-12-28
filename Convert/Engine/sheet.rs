use super::{publish_group, table, Result, Success};
use calamine::{Data, DataRef, Reader, Sheets, Xlsx, XlsxError};
use std::{
    fs::File,
    io::{BufWriter, Read, Seek, Write},
    path::Path,
};
use table::{EmitRow, NextRow};
use zip::{write::SimpleFileOptions, ZipWriter};

pub fn part(zip: &mut ZipWriter<impl Write + Seek>, name: &str, data: &str) -> Result<()> {
    let mut opts = SimpleFileOptions::default();
    if name == "mimetype" {
        opts = opts.compression_method(zip::CompressionMethod::Stored)
    }
    zip.start_file(name, opts)?;
    zip.write_all(data.as_bytes())?;
    Ok(())
}

pub(super) fn book(next: &mut NextRow, to: &str, w: impl Write + Seek) -> Result<()> {
    write_book(to, w, |emit| {
        let mut row = csv::StringRecord::new();
        while next(&mut row)? {
            emit(&row)?;
        }
        Ok(())
    })
}

fn write_book(
    to: &str,
    w: impl Write + Seek,
    produce: impl FnOnce(&mut EmitRow) -> Result<()>,
) -> Result<()> {
    if to == "html" {
        return rows(produce, to, w);
    }
    let mut z = ZipWriter::new(w);
    if to == "xlsx" {
        part(
            &mut z,
            "[Content_Types].xml",
            r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/></Types>"#,
        )?;
        part(
            &mut z,
            "_rels/.rels",
            r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#,
        )?;
        part(
            &mut z,
            "xl/workbook.xml",
            r#"<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Sheet1" sheetId="1" r:id="rId1"/></sheets></workbook>"#,
        )?;
        part(
            &mut z,
            "xl/_rels/workbook.xml.rels",
            r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#,
        )?;
        part(
            &mut z,
            "xl/worksheets/sheet1.xml",
            r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData>"#,
        )?;
    } else {
        part(
            &mut z,
            "mimetype",
            "application/vnd.oasis.opendocument.spreadsheet",
        )?;
        part(
            &mut z,
            "META-INF/manifest.xml",
            r#"<manifest:manifest xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0" manifest:version="1.2"><manifest:file-entry manifest:full-path="/" manifest:media-type="application/vnd.oasis.opendocument.spreadsheet"/><manifest:file-entry manifest:full-path="content.xml" manifest:media-type="text/xml"/></manifest:manifest>"#,
        )?;
        part(
            &mut z,
            "content.xml",
            r#"<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0" office:version="1.2"><office:body><office:spreadsheet><table:table table:name="Sheet1">"#,
        )?;
    }
    rows(produce, to, BufWriter::new(&mut z))?;
    z.finish()?.flush()?;
    Ok(())
}
fn rows(
    produce: impl FnOnce(&mut EmitRow) -> Result<()>,
    to: &str,
    mut out: impl Write,
) -> Result<()> {
    let (open, close, start_cell, end_cell, end) = match to {
        "xlsx" => (
            "<row>",
            "</row>",
            r#"<c t="inlineStr"><is><t xml:space="preserve">"#,
            "</t></is></c>",
            "</sheetData></worksheet>",
        ),
        "ods" => (
            "<table:table-row>",
            "</table:table-row>",
            r#"<table:table-cell office:value-type="string"><text:p>"#,
            "</text:p></table:table-cell>",
            "</table:table></office:spreadsheet></office:body></office:document-content>",
        ),
        _ => {
            write!(out, "<!doctype html><meta charset=\"utf-8\"><table>")?;
            ("<tr>", "</tr>", "<td>", "</td>", "</table>")
        }
    };
    let mut count = 0;
    let mut escaped = String::new();
    produce(&mut |r| {
        count += 1;
        if count > 1048576 || r.len() > 16384 {
            return Err("工作表行列超限".into());
        }
        out.write_all(open.as_bytes())?;
        for field in r {
            super::data::check_xml(field)?;
            // UTF-16 码元数不会超过 UTF-8 字节数。
            if field.len() > 32767 && field.encode_utf16().count() > 32767 {
                return Err("单元格过长或包含非法字符".into());
            }
            // 编号、长数字和以等号开头的内容都按字符串写入。
            let value = if super::data::escape_into(field, &mut escaped) {
                &escaped
            } else {
                field
            };
            out.write_all(start_cell.as_bytes())?;
            out.write_all(value.as_bytes())?;
            out.write_all(end_cell.as_bytes())?;
        }
        out.write_all(close.as_bytes())?;
        Ok(())
    })?;
    if count == 0 {
        return Err("空表格".into());
    }
    out.write_all(end.as_bytes())?;
    out.flush()?;
    Ok(())
}
fn print_table(
    next: &mut NextRow,
    layout: &crate::xlsx::Sheet,
    writer: &mut impl Write,
) -> Result<()> {
    use crate::pdf::{self, Block, Style};
    let mut rows = Vec::new();
    let mut chars = 0;
    loop {
        let mut row = csv::StringRecord::new();
        if !next(&mut row)? {
            break;
        }
        chars += row.as_slice().len();
        if chars > 2 * 1024 * 1024 || (rows.len() + 1) * row.len() > 500_000 {
            return Err("打印表格超过 2 MiB 正文或 50 万格，请分批转换".into());
        }
        rows.push(row);
    }
    let cols = rows.first().ok_or("未找到可打印的数据")?.len();
    let cols = layout.columns(cols);
    if rows.len() * cols > 500_000 {
        return Err("合并后表格超过 50 万格".into());
    }
    let mut blocks = Vec::new();
    // 宽表按列分区换页，避免把同一行的不同列混在下一个数据行里。
    for i in (0..cols).step_by(8) {
        let end = (i + 8).min(cols);
        if cols > 8 {
            blocks.push(Block::Text(
                format!(
                    "{}第 {} - {} 列",
                    if i == 0 { "" } else { "\x0c" },
                    i + 1,
                    end
                ),
                Style {
                    pt: 12,
                    bold: true,
                    align: "left",
                    ..Default::default()
                },
            ));
        }
        for (idx, row) in rows.iter().enumerate() {
            blocks.push(Block::Row(layout.line(row, idx, i, end)))
        }
    }
    drop(rows);
    pdf::layout(blocks, writer)
}

pub(crate) const MAX_CELLS: usize = 4_000_000;

// 只保留有值的单元格，按实际坐标检查边界。声明的 dimension 可能过大或过小。
fn xlsx_rows(
    book: &mut Xlsx<impl Read + Seek>,
    name: &str,
    emit: impl FnOnce((u32, u32), &mut NextRow) -> Result<()>,
) -> Result<()> {
    let mut reader = match book.worksheet_cells_reader(name) {
        Ok(reader) => reader,
        Err(XlsxError::NotAWorksheet(_)) => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    let mut cells = Vec::new();
    let (mut top, mut left) = (u32::MAX, u32::MAX);
    let (mut bottom, mut right) = (0, 0);
    while let Some(cell) = reader.next_cell()? {
        if matches!(cell.get_value(), DataRef::Empty) {
            continue;
        }
        let (r, c) = cell.get_position();
        if r >= 1048576 || c >= 16384 {
            return Err("工作表行列超限".into());
        }
        top = top.min(r);
        left = left.min(c);
        bottom = bottom.max(r);
        right = right.max(c);
        if cells.len() >= MAX_CELLS
            || (bottom - top + 1) as usize * (right - left + 1) as usize > MAX_CELLS
        {
            return Err("工作表超过 400 万单元格".into());
        }
        cells.push(cell);
    }
    if cells.is_empty() {
        return Ok(());
    }
    if !cells.is_sorted_by_key(|c| c.get_position()) {
        cells.sort_by_key(|c| c.get_position());
    }
    // 与原 Range 行为一致，同一坐标以后出现的值为准。
    let mut cells = cells.into_iter().peekable();
    let mut r = top;
    emit((top, left), &mut |row| {
        if r > bottom {
            return Ok(false);
        }
        row.clear();
        for c in left..=right {
            let mut value = None;
            while cells
                .peek()
                .is_some_and(|cell| cell.get_position() == (r, c))
            {
                value = cells.next();
            }
            match value.as_ref().map(|cell| cell.get_value()) {
                None => row.push_field(""),
                Some(DataRef::String(s)) => row.push_field(s),
                Some(DataRef::SharedString(s)) => row.push_field(s),
                Some(v) => row.push_field(&Data::from(v.clone()).to_string()),
            }
        }
        r += 1;
        Ok(true)
    })
}

pub fn convert(path: &Path, src: &str, to: &str, folder: &Path, stem: &str) -> Result<Success> {
    let stage = tempfile::tempdir_in(folder)?;
    let mut result = Success {
        outputs: vec![],
        notice: "每张非空工作表单独导出，仅读取缓存值，按文本写入，不保留样式或公式。".into(),
    };
    if to == "pdf" {
        result.notice = "每张非空表独立生成 PDF，按缓存值排版，每组最多 8 列。".into()
    }
    let mut styles = if src == "xlsx" && matches!(to, "pdf" | "html") {
        result.notice =
            "每张非空表单独导出，保留常见合并、字体颜色和填充。公式只取缓存值，跨页版式可能变化。"
                .into();
        Some(crate::xlsx::Styles::open(path)?)
    } else {
        None
    };
    let mut emit =
        |next: &mut NextRow, index: usize, layout: Option<crate::xlsx::Sheet>| -> Result<()> {
            let dest = stage.path().join(format!("sheet-{index:03}.{to}"));
            let out = BufWriter::new(File::create(&dest)?);
            if to == "pdf" {
                let mut out = out;
                print_table(next, &layout.unwrap_or_default(), &mut out)?;
                out.flush()?;
            } else if let Some(layout) = layout {
                layout.html(next, out)?;
            } else if matches!(to, "xlsx" | "ods" | "html") {
                book(next, to, out)?
            } else {
                let mut out = out;
                table::from_rows(next, to, &mut out)?;
                out.flush()?
            }
            result.outputs.push(dest);
            Ok(())
        };
    match src {
        "csv" | "tsv" => emit(&mut table::csv_rows(File::open(path)?, src), 1, None)?,
        "json" | "jsonl" => {
            let dest = stage.path().join(format!("sheet-001.{to}"));
            let out = BufWriter::new(File::create(&dest)?);
            write_book(to, out, |emit| {
                table::json_records(File::open(path)?, src, emit)
            })?;
            result.outputs.push(dest);
        }
        _ => {
            if path.metadata()?.len() > 64 * 1024 * 1024 {
                return Err("工作簿超过 64 MiB".into());
            }
            let mut wb = calamine::open_workbook_auto(path)?;
            for (i, name) in wb.sheet_names().into_iter().enumerate() {
                if let Sheets::Xlsx(book) = &mut wb {
                    xlsx_rows(book, &name, |start, next| {
                        let layout = styles.as_mut().map(|s| s.sheet(&name, start)).transpose()?;
                        emit(next, i + 1, layout)
                    })?;
                    continue;
                }
                let range = wb.worksheet_range(&name)?;
                if range.is_empty() {
                    continue;
                }
                if range.cells().len() > MAX_CELLS {
                    return Err("工作表超过 400 万单元格".into());
                }
                let mut rows = range.rows();
                emit(
                    &mut |record| {
                        let Some(row) = rows.next() else {
                            return Ok(false);
                        };
                        record.clear();
                        for cell in row {
                            record.push_field(&cell.to_string());
                        }
                        Ok(true)
                    },
                    i + 1,
                    None,
                )?;
            }
        }
    }
    publish_group(stage, folder, stem, to, result)
}

#[test]
fn workbook_roundtrips() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let input = dir.path().join("明细.csv");
    let s = "编号,内容\n001,=1+2\n002,甲&乙\n";
    std::fs::write(&input, s)?;
    for ext in ["xlsx", "ods"] {
        let b = convert(&input, "csv", ext, dir.path(), "表")?;
        let back = convert(&b.outputs[0], ext, "csv", dir.path(), "明细")?;
        assert_eq!(std::fs::read_to_string(&back.outputs[0])?, s);
    }
    Ok(())
}

#[test]
fn mixed_cells_do_not_reuse_previous_escape_output() -> Result<()> {
    let input = "甲&乙,007,<新>,,🙂,尾&\nA,B,=1+2,中,文,尾\n";
    let mut html = std::io::Cursor::new(Vec::new());
    book(
        &mut table::csv_rows(input.as_bytes(), "csv"),
        "html",
        &mut html,
    )?;
    assert_eq!(
        String::from_utf8(html.into_inner())?,
        concat!(
            "<!doctype html><meta charset=\"utf-8\"><table>",
            "<tr><td>甲&amp;乙</td><td>007</td><td>&lt;新&gt;</td><td></td><td>🙂</td><td>尾&amp;</td></tr>",
            "<tr><td>A</td><td>B</td><td>=1+2</td><td>中</td><td>文</td><td>尾</td></tr></table>"
        )
    );
    for to in ["xlsx", "ods", "html"] {
        for bad in ["ok\nx\u{1}\n".to_owned(), "🙂".repeat(16384)] {
            let mut output = std::io::Cursor::new(Vec::new());
            assert!(book(&mut table::csv_rows(bad.as_bytes(), "csv"), to, &mut output).is_err());
        }
    }
    Ok(())
}

#[test]
fn sparse_coordinates_override_declared_dimension() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let input = dir.path().join("sparse.xlsx");
    for (last, expected) in [("D4", Some("1,,\n,,\n,,2\n")), ("OK10003", None)] {
        let mut buf = std::io::Cursor::new(Vec::new());
        book(
            &mut table::csv_rows(b"x\n".as_slice(), "csv"),
            "xlsx",
            &mut buf,
        )?;
        let mut original = zip::ZipArchive::new(buf)?;
        let mut out = ZipWriter::new(File::create(&input)?);
        for i in 0..original.len() {
            let file = original.by_index(i)?;
            if file.name()? == "xl/worksheets/sheet1.xml" {
                part(
                    &mut out,
                    &file.name()?,
                    &format!(
                        r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><dimension ref="B2"/><sheetData><row r="2"><c r="B2"><v>1</v></c></row><row><c r="{last}"><v>2</v></c></row></sheetData></worksheet>"#
                    ),
                )?;
            } else {
                out.raw_copy_file(file)?;
            }
        }
        out.finish()?;
        let result = convert(&input, "xlsx", "csv", dir.path(), "sparse");
        if let Some(expected) = expected {
            assert_eq!(std::fs::read_to_string(&result?.outputs[0])?, expected);
        } else {
            assert!(result.err().unwrap().to_string().contains("400 万"));
        }
    }
    Ok(())
}

#[test]
fn json_workbooks_preserve_cells_and_discard_bad_rows() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("rows.jsonl");
    let row = r#"{"id":"001","c":"a,\"b\nc","z":12345678901234567890123}"#;
    std::fs::write(&path, row)?;
    for ext in ["xlsx", "ods"] {
        let output = convert(&path, "jsonl", ext, dir.path(), "cells")?;
        let mut wb = calamine::open_workbook_auto(&output.outputs[0])?;
        let data = wb.worksheet_range_at(0).unwrap()?;
        assert_eq!(data[(0, 0)], "c");
        assert_eq!(data[(1, 0)], "a,\"b\nc");
        assert_eq!(data[(1, 1)], "001");
        assert_eq!(data[(1, 2)], "12345678901234567890123");
    }
    std::fs::write(&path, format!("{row}\n{{\"id\":2}}"))?;
    for ext in ["xlsx", "ods", "html"] {
        assert!(convert(&path, "jsonl", ext, dir.path(), "failed").is_err());
        assert!(!dir.path().join(format!("failed.{ext}")).exists());
    }
    Ok(())
}
