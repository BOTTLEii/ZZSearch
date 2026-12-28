use super::{animation::Animation, extension, read_limited, Result};
use image::{
    codecs::{jpeg::JpegEncoder, png::PngDecoder, webp::WebPDecoder},
    DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits, RgbImage,
};
use std::{
    io::{Seek, Write},
    path::Path,
};
const MAX_SIDE: u32 = 16384;
pub(crate) const MAX_TOTAL_PIXELS: u64 = 500_000_000;
pub(crate) const MAX_FRAMES: u32 = 10_000;

pub(super) fn check(w: u32, h: u32) -> Result<()> {
    if w == 0 || h == 0 || w > MAX_SIDE || h > MAX_SIDE || u64::from(w) * u64::from(h) > 40_000_000
    {
        return Err("图片尺寸无效或超过限制".into());
    }
    Ok(())
}

fn svg(path: &Path) -> Result<DynamicImage> {
    use resvg::usvg;
    use std::io::Read;
    let mut bytes = read_limited(path, 16)?;
    if bytes.starts_with(&[31, 139]) {
        let mut data = Vec::new();
        let max = 16 * 1024 * 1024;
        flate2::read::GzDecoder::new(bytes.as_slice())
            .take(max + 1)
            .read_to_end(&mut data)?;
        if data.len() as u64 > max {
            return Err("SVG 解压超过 16 MiB".into());
        }
        bytes = data;
    }
    let mut opts = usvg::Options::default();
    // 禁止 SVG 引用本机文件。
    opts.image_href_resolver.resolve_string = Box::new(|_, _| None);
    let xml = std::str::from_utf8(&bytes)?;
    let doc = roxmltree::Document::parse_with_options(
        xml,
        roxmltree::ParsingOptions {
            allow_dtd: true,
            ..Default::default()
        },
    )?;
    if doc.descendants().any(|n| n.has_tag_name("text")) {
        use std::sync::{Arc, OnceLock};
        static FONTS: OnceLock<Arc<usvg::fontdb::Database>> = OnceLock::new();
        opts.fontdb = FONTS
            .get_or_init(|| {
                let mut db = usvg::fontdb::Database::new();
                db.load_system_fonts();
                Arc::new(db)
            })
            .clone();
    }
    let tree = usvg::Tree::from_xmltree(&doc, &opts)?;
    drop(doc);
    raster_svg(tree)
}
pub(super) fn render_svg(xml: &str, opts: &resvg::usvg::Options) -> Result<DynamicImage> {
    raster_svg(resvg::usvg::Tree::from_str(xml, opts)?)
}
fn raster_svg(tree: resvg::usvg::Tree) -> Result<DynamicImage> {
    use resvg::tiny_skia;
    let size = tree.size().to_int_size();
    let (w, h) = (size.width(), size.height());
    check(w, h)?;
    let mut pix = tiny_skia::Pixmap::new(w, h).ok_or("无法创建画布")?;
    resvg::render(&tree, tiny_skia::Transform::identity(), &mut pix.as_mut());
    let mut data = pix.take();
    for px in data.chunks_exact_mut(4) {
        let a = u16::from(px[3]);
        if a > 0 && a < 255 {
            for v in &mut px[..3] {
                *v = ((u16::from(*v) * 255 + a / 2) / a) as u8;
            }
        }
    }
    Ok(DynamicImage::ImageRgba8(
        image::RgbaImage::from_raw(w, h, data).ok_or("无效画布")?,
    ))
}
pub(super) enum Source {
    Still(DynamicImage),
    Animated(Animation),
}
pub fn decode(path: &Path) -> Result<DynamicImage> {
    let ext = extension(path);
    if ext == "dds" {
        let mut decoder = dds::Decoder::new(std::fs::File::open(path)?)?;
        let size = decoder.main_size();
        check(size.width, size.height)?;
        let mut rgba = image::RgbaImage::new(size.width, size.height);
        decoder.read_surface(
            dds::ImageViewMut::new(&mut rgba, size, dds::ColorFormat::RGBA_U8)
                .ok_or("无效 DDS 尺寸")?,
        )?;
        return Ok(DynamicImage::ImageRgba8(rgba));
    }
    if matches!(ext.as_str(), "heic" | "heif" | "avif") {
        let data = read_limited(path, 64)?;
        let (w, h, rgba) = if ext == "avif" {
            let info = oxideav_avif::info(&data)?;
            check(info.width, info.height)?;
            let img = oxideav_avif::decode(&data)?;
            (img.width(), img.height(), img.try_to_rgba8()?)
        } else {
            let img = heic_decoder::decode(&data)?;
            check(img.width.try_into()?, img.height.try_into()?)?;
            let rgb = img.to_rgba8()?;
            (rgb.width.try_into()?, rgb.height.try_into()?, rgb.data)
        };
        return Ok(DynamicImage::ImageRgba8(
            image::RgbaImage::from_raw(w, h, rgba).ok_or("图片数据长度不符")?,
        ));
    }
    if matches!(ext.as_str(), "svg" | "svgz") {
        return svg(path);
    }
    if ext == "psd" {
        let psd = psd(path)?;
        return Ok(DynamicImage::ImageRgba8(
            image::RgbaImage::from_raw(psd.width(), psd.height(), psd.rgba())
                .ok_or("无效 PSD 像素")?,
        ));
    }
    match read_common(path, false)? {
        Source::Still(img) => Ok(img),
        Source::Animated(mut anim) => Ok(DynamicImage::ImageRgba8(
            anim.next().ok_or("没有动画帧")??.into_buffer(),
        )),
    }
}

pub(super) fn read_common(path: &Path, animate_gif: bool) -> Result<Source> {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    limits.max_alloc = Some(256 * 1024 * 1024);
    let mut reader = ImageReader::open(path)?.with_guessed_format()?;
    let mut decoder: Box<dyn ImageDecoder> = match reader.format() {
        Some(ImageFormat::Png) => {
            let png = PngDecoder::with_limits(reader.into_inner(), limits)?;
            if png.is_apng()? {
                return Ok(Source::Animated(Animation::new(
                    png.dimensions(),
                    png.apng()?,
                )?));
            }
            Box::new(png)
        }
        Some(ImageFormat::WebP) => {
            let mut webp = WebPDecoder::new(reader.into_inner())?;
            webp.set_limits(limits)?;
            if webp.has_animation() {
                return Ok(Source::Animated(Animation::new(webp.dimensions(), webp)?));
            }
            Box::new(webp)
        }
        Some(ImageFormat::Gif) if animate_gif => {
            let mut gif = image::codecs::gif::GifDecoder::new(reader.into_inner())?;
            gif.set_limits(limits)?;
            return Ok(Source::Animated(Animation::new(gif.dimensions(), gif)?));
        }
        Some(
            ImageFormat::Jpeg
            | ImageFormat::Bmp
            | ImageFormat::Gif
            | ImageFormat::Tiff
            | ImageFormat::Ico
            | ImageFormat::Tga
            | ImageFormat::Hdr
            | ImageFormat::OpenExr
            | ImageFormat::Qoi,
        ) => {
            reader.limits(limits);
            Box::new(reader.into_decoder()?)
        }
        _ => return Err("无法识别静态图片".into()),
    };
    let (width, height) = decoder.dimensions();
    check(width, height)?;
    let orientation = decoder.orientation()?;
    let mut image = DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);
    Ok(Source::Still(image))
}

pub fn white_background(image: DynamicImage) -> RgbImage {
    if !image.color().has_alpha() {
        return image.into_rgb8();
    }
    let rgba = image.into_rgba8();
    let (w, h) = rgba.dimensions();
    let mut bytes = rgba.into_raw();
    // 每次先读完 16 个像素再原地缩为 RGB，写入不会覆盖下一组。透明区按 8 像素批量混色。
    let blend = |c: u8, alpha: u8| 255 - (((255 - c) as u16 * alpha as u16 + 127) / 255) as u8;
    let full = bytes.len() / 64;
    for i in 0..full {
        let mut pixels: [u8; 64] = bytes[i * 64..][..64].try_into().unwrap();
        let dst = i * 48;
        if pixels.chunks_exact(4).fold(u8::MAX, |a, p| a & p[3]) == 255 {
            for j in 0..16 {
                pixels.copy_within(4 * j..4 * j + 3, 3 * j);
            }
            bytes[dst..dst + 48].copy_from_slice(&pixels[..48]);
        } else {
            for (k, group) in pixels.chunks_exact_mut(32).enumerate() {
                for j in 0..8 {
                    let alpha = group[4 * j + 3];
                    for c in 0..3 {
                        group[3 * j + c] = blend(group[4 * j + c], alpha);
                    }
                }
                let start = dst + 24 * k;
                bytes[start..start + 24].copy_from_slice(&group[..24]);
            }
        }
    }
    let mut dst = full * 48;
    for src in (full * 64..bytes.len()).step_by(4) {
        let alpha = bytes[src + 3];
        for c in 0..3 {
            bytes[dst + c] = blend(bytes[src + c], alpha);
        }
        dst += 3;
    }
    bytes.truncate(dst);
    RgbImage::from_raw(w, h, bytes).expect("每个像素已写入三个通道")
}

#[test]
fn matte_reuses_rgba_and_preserves_rounding() {
    let input = image::RgbaImage::from_fn(256, 256, |x, y| {
        image::Rgba([x as u8, 255 - x as u8, 128, y as u8])
    });
    let original = input.as_ptr();
    let result = white_background(DynamicImage::ImageRgba8(input));
    assert_eq!(result.as_ptr(), original);
    for (x, y, pixel) in result.enumerate_pixels() {
        assert_eq!(
            pixel.0,
            [x, 255 - x, 128].map(|v| ((v * y + 255 * (255 - y) + 127) / 255) as u8)
        );
    }
    // 覆盖非整组尾部、完全不透明的一组和组内夹杂一个半透明像素。
    for width in 1..49 {
        let image = image::RgbaImage::from_fn(width, 1, |x, _| {
            image::Rgba([x as u8, 32, 201, if x == 23 { 128 } else { 255 }])
        });
        let rgb = white_background(DynamicImage::ImageRgba8(image));
        for (x, _, pixel) in rgb.enumerate_pixels() {
            let a = if x == 23 { 128 } else { 255 };
            assert_eq!(
                pixel.0,
                [x, 32, 201].map(|v| ((v * a + 255 * (255 - a) + 127) / 255) as u8)
            );
        }
    }
}

pub fn write(path: &Path, ext: &str, quality: u8, mut out: impl Write + Seek) -> Result<()> {
    let img = if matches!(ext, "gif" | "webp" | "apng")
        && matches!(extension(path).as_str(), "gif" | "webp" | "apng" | "png")
    {
        match read_common(path, true)? {
            Source::Animated(animation) => {
                return super::animation::write(path, animation, ext, &mut out)
            }
            Source::Still(_) if ext == "apng" => return Err("输入没有动画帧".into()),
            Source::Still(img) => img,
        }
    } else {
        decode(path)?
    };
    match ext {
        "dds" => {
            dds::header::Header::new_image(img.width(), img.height(), dds::Format::R8G8B8A8_UNORM)
                .write(&mut out)?;
            out.write_all(&img.into_rgba8())?;
        }
        "avif" => {
            let rgba = img.into_rgba8();
            let bytes = oxideav_avif::encode_rgba8(
                rgba.width(),
                rgba.height(),
                &rgba,
                &oxideav_avif::EncodeOptions::default().with_quality(80),
            )?;
            out.write_all(&bytes)?;
        }
        "jpg" | "jfif" => {
            JpegEncoder::new_with_quality(&mut out, quality).encode_image(&white_background(img))?
        }
        "bmp" => white_background(img).write_to(&mut out, ImageFormat::Bmp)?,
        "ico" => {
            let small = if img.width().max(img.height()) > 256 {
                img.thumbnail(256, 256)
            } else {
                img
            };
            small.into_rgba8().write_to(&mut out, ImageFormat::Ico)?;
        }
        "hdr" => img.into_rgb32f().write_to(&mut out, ImageFormat::Hdr)?,
        "exr" => img
            .into_rgba32f()
            .write_to(&mut out, ImageFormat::OpenExr)?,
        "qoi" | "tga" | "gif" => img.into_rgba8().write_to(
            &mut out,
            ImageFormat::from_extension(ext).ok_or("未知图片格式")?,
        )?,
        _ => img.write_to(
            &mut out,
            ImageFormat::from_extension(ext).ok_or("未知图片格式")?,
        )?,
    }
    Ok(())
}

fn psd(path: &Path) -> Result<psd::Psd> {
    let data = read_limited(path, 128)?;
    if data.len() < 26 || !data.starts_with(b"8BPS") {
        return Err("无效 PSD".into());
    }
    let size = |i: usize| u32::from_be_bytes(data[i..i + 4].try_into().unwrap());
    check(size(18), size(14))?;
    let psd = psd::Psd::from_bytes(&data)?;
    Ok(psd)
}

pub fn extract(path: &Path, folder: &Path, stem: &str, mode: &str) -> Result<super::Success> {
    use std::fs::File;
    let stage = tempfile::tempdir_in(folder)?;
    let mut outputs = Vec::new();
    let mut pixels = 0u64;
    let mut emit = |image: DynamicImage, label: &str| -> Result<()> {
        pixels += u64::from(image.width()) * u64::from(image.height());
        if pixels > MAX_TOTAL_PIXELS || outputs.len() >= MAX_FRAMES as usize {
            return Err("导出超过 5 亿像素或一万张图".into());
        }
        let name = format!("{:05}-{label}.png", outputs.len() + 1);
        let dest = stage.path().join(name);
        let mut writer = std::io::BufWriter::new(File::create(&dest)?);
        image.write_to(&mut writer, ImageFormat::Png)?;
        writer.flush()?;
        outputs.push(dest);
        Ok(())
    };
    let notice = match mode {
        "frames" => {
            let frames = super::animation::open(path)?.ok_or("输入没有动画帧")?;
            for frame in frames {
                let frame = frame?;
                let (n, d) = frame.delay().numer_denom_ms();
                emit(
                    DynamicImage::ImageRgba8(frame.into_buffer()),
                    &format!("{}ms", n / d),
                )?;
            }
            "按播放顺序导出合成帧，文件名标注帧延时。"
        }
        "layers" => {
            let doc = psd(path)?;
            for layer in doc.layers() {
                if layer.width() == 0 || layer.height() == 0 {
                    continue;
                }
                let data = image::RgbaImage::from_raw(doc.width(), doc.height(), layer.rgba())
                    .ok_or("PSD 图层尺寸错误")?;
                let name: String = layer
                    .name()
                    .chars()
                    .take(48)
                    .map(|c| {
                        if c.is_control() || r#"<>:"/\|?*"#.contains(c) {
                            '_'
                        } else {
                            c
                        }
                    })
                    .collect();
                emit(DynamicImage::ImageRgba8(data), &name)?;
            }
            "按画布导出像素图层，含隐藏层，不计算混合效果、调整层或智能对象。"
        }
        "pages" => {
            tiff_pages(path, |img| emit(img, "page"))?;
            "按 TIFF 页序导出，支持 8/16 位灰度、RGB 和透明通道。"
        }
        _ => return Err("未知图片拆分方式".into()),
    };
    super::publish_group(
        stage,
        folder,
        stem,
        "png",
        super::Success {
            outputs,
            notice: notice.into(),
        },
    )
}

fn tiff_pages(path: &Path, mut emit: impl FnMut(DynamicImage) -> Result<()>) -> Result<()> {
    use tiff::{
        decoder::{Decoder, DecodingResult},
        tags::Tag,
        ColorType,
    };
    let mut tiff = Decoder::new(std::io::BufReader::new(std::fs::File::open(path)?))?;
    loop {
        let (w, h) = tiff.dimensions()?;
        check(w, h)?;
        let color = tiff.colortype()?;
        let orientation = tiff.find_tag_unsigned::<u8>(Tag::Orientation)?.unwrap_or(1);
        macro_rules! pixels {
            ($kind:ident,$buf:expr) => {
                DynamicImage::$kind(
                    image::ImageBuffer::from_raw(w, h, $buf).ok_or("TIFF 像素长度错误")?,
                )
            };
        }
        let mut page = match (color, tiff.read_image()?) {
            (ColorType::Gray(8), DecodingResult::U8(v)) => pixels!(ImageLuma8, v),
            (ColorType::GrayA(8), DecodingResult::U8(v)) => pixels!(ImageLumaA8, v),
            (ColorType::RGB(8), DecodingResult::U8(v)) => pixels!(ImageRgb8, v),
            (ColorType::RGBA(8), DecodingResult::U8(v)) => pixels!(ImageRgba8, v),
            (ColorType::Gray(16), DecodingResult::U16(v)) => pixels!(ImageLuma16, v),
            (ColorType::GrayA(16), DecodingResult::U16(v)) => pixels!(ImageLumaA16, v),
            (ColorType::RGB(16), DecodingResult::U16(v)) => pixels!(ImageRgb16, v),
            (ColorType::RGBA(16), DecodingResult::U16(v)) => pixels!(ImageRgba16, v),
            _ => return Err(format!("暂不支持逐页导出 {color:?}").into()),
        };
        if let Some(o) = image::metadata::Orientation::from_exif(orientation) {
            page.apply_orientation(o);
        }
        emit(page)?;
        if !tiff.more_images() {
            break;
        }
        tiff.next_image()?;
    }
    Ok(())
}

#[test]
fn multiple_images() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("多页.tiff");
    {
        let mut enc = tiff::encoder::TiffEncoder::new(std::fs::File::create(&path)?)?;
        enc.write_image::<tiff::encoder::colortype::Gray16>(2, 1, &[1, 60000])?;
        enc.write_image::<tiff::encoder::colortype::RGB8>(1, 1, &[0, 100, 200])?;
    }
    let pages = extract(&path, dir.path(), "结果", "pages")?.outputs;
    assert_eq!(pages.len(), 2);
    assert_eq!(decode(&pages[0])?.into_luma16().get_pixel(1, 0)[0], 60000);
    assert_eq!(
        decode(&pages[1])?.into_rgb8().get_pixel(0, 0).0,
        [0, 100, 200]
    );
    Ok(())
}
