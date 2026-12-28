use super::{read_limited, Result};
use std::{io::Write, path::Path};

pub fn convert(input: &Path, src: &str, to: &str, mut out: impl Write) -> Result<()> {
    let data = read_limited(input, 32)?;
    let sfnt = if matches!(src, "woff" | "woff2") {
        let size = u32::from_be_bytes(data.get(16..20).ok_or("字体头损坏")?.try_into()?);
        if !(12..=64 * 1024 * 1024).contains(&size) {
            return Err("字体解压大小异常".into());
        }
        if src == "woff" {
            woff::version1::decompress(&data)
        } else {
            woff::version2::decompress(&data)
        }
        .ok_or("无法解压字体")?
    } else {
        data
    };
    ttf_parser::Face::parse(&sfnt, 0)?;
    let flavor = match sfnt.get(..4) {
        Some(b"OTTO") => "otf",
        Some(b"\x00\x01\x00\x00" | b"true") => "ttf",
        _ => return Err("只接受独立的 TrueType 或 OpenType 字体".into()),
    };
    match to {
        "woff" => out.write_all(&woff::version1::compress(&sfnt, 1, 0).ok_or("WOFF 编码失败")?)?,
        "woff2" => {
            out.write_all(&woff::version2::compress(&sfnt, "", 5, true).ok_or("WOFF2 编码失败")?)?
        }
        _ if to == flavor => out.write_all(&sfnt)?,
        _ => return Err(format!("字体实际轮廓为 {flavor}，请选择该格式").into()),
    }
    Ok(())
}
#[test]
fn web_fonts() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let src = Path::new("C:/Windows/Fonts/arial.ttf");
    let count = ttf_parser::Face::parse(&std::fs::read(src)?, 0)?.number_of_glyphs();
    for to in ["woff", "woff2"] {
        let file = dir.path().join(to);
        convert(src, "ttf", to, std::fs::File::create(&file)?)?;
        let mut bytes = vec![];
        convert(&file, to, "ttf", &mut bytes)?;
        assert_eq!(
            ttf_parser::Face::parse(&bytes, 0)?.number_of_glyphs(),
            count
        );
        assert!(convert(&file, to, "otf", vec![]).is_err());
    }
    Ok(())
}
