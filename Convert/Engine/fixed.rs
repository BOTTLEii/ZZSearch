use super::{
    data::escape,
    document,
    package::{attr, child, xml, Package},
    pdf::RasterPdf,
    picture, publish_group, Result, Success,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use roxmltree::Node;
use std::{
    fmt::Write as _,
    fs::File,
    io::{BufWriter, Write},
    path::{Path, PathBuf},
};
#[path = "ofd.rs"]
mod ofd;
#[path = "pptx.rs"]
mod pptx;

fn find<'a, 'b>(node: Node<'a, 'b>, name: &str) -> Option<Node<'a, 'b>> {
    node.descendants().find(|n| n.tag_name().name() == name)
}
fn number(s: Option<&str>, default: f32) -> f32 {
    s.and_then(|v| v.parse::<f32>().ok())
        .filter(|v| v.is_finite() && v.abs() <= 1.0e9)
        .unwrap_or(default)
}

struct Page {
    w: f32,
    h: f32,
    svg: String,
    text: String,
}
impl Page {
    fn new(w: f32, h: f32) -> Result<Self> {
        if !(1.0..=8192.).contains(&w) || !(1.0..=8192.).contains(&h) {
            return Err("页面尺寸无效".into());
        }
        Ok(Self {
            w,
            h,
            svg: String::new(),
            text: String::new(),
        })
    }
    fn image(&mut self, bytes: &[u8], x: f32, y: f32, w: f32, h: f32) -> Result<()> {
        let media = if bytes.starts_with(b"\x89PNG") {
            "png"
        } else if bytes.starts_with(&[255, 216, 255]) {
            "jpeg"
        } else {
            return Ok(());
        };
        let (iw, ih) = image::ImageReader::new(std::io::Cursor::new(bytes))
            .with_guessed_format()?
            .into_dimensions()?;
        picture::check(iw, ih)?;
        if self.svg.len() + bytes.len() * 2 > 64 * 1024 * 1024 {
            return Err("页面资源超过 64 MiB".into());
        }
        write!(
            self.svg,
            r#"<image x="{x}" y="{y}" width="{w}" height="{h}" preserveAspectRatio="none" xlink:href="data:image/{media};base64,{}"/>"#,
            STANDARD.encode(bytes)
        )?;
        Ok(())
    }
}
struct Output<'a> {
    stage: &'a Path,
    target: &'a str,
    quality: u8,
    text: String,
    pdf: RasterPdf,
    files: Vec<PathBuf>,
    opts: resvg::usvg::Options<'static>,
    count: usize,
    pixels: u64,
}
impl Output<'_> {
    fn is_text(&self) -> bool {
        matches!(self.target, "txt" | "md" | "docx")
    }
    fn push(&mut self, mut page: Page) -> Result<()> {
        self.count += 1;
        if self.count > 10000 {
            return Err("超过一万页".into());
        }
        if self.is_text() {
            if page.text.trim().is_empty() {
                return Ok(());
            }
            if self.target == "md" {
                writeln!(self.text, "## 第 {} 页\n", self.count)?
            }
            self.text.push_str(&page.text);
            self.text.push('\n');
            if self.text.len() > 16 * 1024 * 1024 {
                return Err("正文超过 16 MiB".into());
            }
            return Ok(());
        }
        let (w, h) = (page.w, page.h);
        let (width, height) = ((w * 1.5).round() as u32, (h * 1.5).round() as u32);
        self.pixels += u64::from(width) * u64::from(height);
        if self.pixels > 500_000_000 || page.svg.len() > 64 * 1024 * 1024 {
            return Err("文档超过 5 亿像素或页面内容过大".into());
        }
        if page.svg.is_empty() {
            return Err("页面没有可渲染的内容".into());
        }
        let mut svg = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="{width}" height="{height}" viewBox="0 0 {w} {h}" font-family="Microsoft YaHei, SimSun, Arial" xml:space="preserve"><rect width="100%" height="100%" fill="white"/>"#
        );
        svg.push_str(&std::mem::take(&mut page.svg));
        svg.push_str("</svg>");
        if svg.contains("<text ") && self.opts.fontdb.faces().next().is_none() {
            let fonts = PathBuf::from(std::env::var_os("WINDIR").ok_or("缺少 Windows 字体目录")?)
                .join("Fonts");
            for name in [
                "msyh.ttc",
                "msyhbd.ttc",
                "simsun.ttc",
                "arial.ttf",
                "arialbd.ttf",
            ] {
                let path = fonts.join(name);
                if path.is_file() {
                    self.opts.fontdb_mut().load_font_file(path)?
                }
            }
        }
        let img = picture::render_svg(&svg, &self.opts)?;
        match self.target {
            "pdf" => self.pdf.push(picture::white_background(img), w, h)?,
            ext => {
                let file = self.stage.join(format!("page-{:04}.{ext}", self.count));
                let mut out = BufWriter::new(File::create(&file)?);
                if ext == "jpg" {
                    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, self.quality)
                        .encode_image(&picture::white_background(img))?
                } else {
                    img.write_to(&mut out, image::ImageFormat::Png)?
                }
                out.flush()?;
                self.files.push(file)
            }
        }
        Ok(())
    }
}

pub fn convert(
    src: &Path,
    target: &str,
    folder: &Path,
    stem: &str,
    quality: u8,
) -> Result<Success> {
    let mut package = Package::new(src)?;
    let stage = tempfile::tempdir_in(folder)?;
    let mut out = Output {
        stage: stage.path(),
        target,
        quality,
        text: String::new(),
        pdf: RasterPdf::new(),
        files: vec![],
        opts: Default::default(),
        count: 0,
        pixels: 0,
    };
    out.opts.image_href_resolver.resolve_string = Box::new(|_, _| None);
    if crate::extension(src) == "ofd" {
        ofd::read(&mut package, &mut out)?
    } else {
        pptx::read(&mut package, &mut out)?
    }
    let dest = stage.path().join(format!("result.{target}"));
    let notice = if out.is_text() {
        if out.text.trim().is_empty() {
            return Err("没有可提取的正文，图片需要 OCR".into());
        }
        let mut writer = BufWriter::new(File::create(&dest)?);
        if target == "docx" {
            document::write_package(&out.text, target, stem, &mut writer)?
        } else {
            writer.write_all(out.text.as_bytes())?
        }
        writer.flush()?;
        out.files.push(dest);
        "按页提取正文，未做 OCR，不包含图片和版式。"
    } else {
        if target == "pdf" {
            let mut writer = BufWriter::new(File::create(&dest)?);
            out.pdf.save(&mut writer)?;
            writer.flush()?;
            out.files.push(dest);
        }
        "按页近似渲染，PDF 为图片页。母版、图表、特效和签章可能缺失，不验证签名。"
    };
    let result = Success {
        outputs: out.files,
        notice: notice.into(),
    };
    publish_group(stage, folder, stem, target, result)
}
