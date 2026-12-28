use super::{picture, Result};
use image::{
    codecs::{
        gif::{GifEncoder, Repeat},
        webp::WebPEncoder,
    },
    metadata::LoopCount,
    AnimationDecoder, Frame, Frames, ImageEncoder,
};
use std::{
    io::{Seek, SeekFrom, Write},
    path::Path,
};

pub struct Animation {
    frames: Frames<'static>,
    loops: u32,
    remaining: u32,
}

impl Animation {
    pub(super) fn new(
        (w, h): (u32, u32),
        decoder: impl AnimationDecoder<'static> + 'static,
    ) -> Result<Self> {
        picture::check(w, h)?;
        let loops = match decoder.loop_count() {
            LoopCount::Finite(n) => n.get(),
            LoopCount::Infinite => 0,
        };
        Ok(Self {
            frames: decoder.into_frames(),
            loops,
            remaining: ((picture::MAX_TOTAL_PIXELS / u64::from(w * h)) as u32)
                .min(picture::MAX_FRAMES),
        })
    }
}

impl Iterator for Animation {
    type Item = Result<Frame>;
    fn next(&mut self) -> Option<Self::Item> {
        let frame = self.frames.next()?;
        if self.remaining == 0 {
            return Some(Err("动画超过 5 亿像素或一万帧".into()));
        }
        self.remaining -= 1;
        Some(frame.map_err(Into::into))
    }
}
pub fn open(path: &Path) -> Result<Option<Animation>> {
    Ok(match picture::read_common(path, true)? {
        picture::Source::Still(_) => None,
        picture::Source::Animated(anim) => Some(anim),
    })
}

pub fn millis(frame: &Frame) -> u32 {
    let (n, d) = frame.delay().numer_denom_ms();
    ((u64::from(n) + u64::from(d) / 2) / u64::from(d)) as u32
}
// acTL 必须先写帧数。按文件内容读容器元数据，像素只在正式编码时解码一次。
fn frame_count(path: &Path, limit: u32) -> Result<u32> {
    use image::{ImageFormat, ImageReader};
    let reader = ImageReader::open(path)?.with_guessed_format()?;
    let count = match reader.format() {
        Some(ImageFormat::Gif) => {
            let mut options = gif::DecodeOptions::new();
            options.skip_frame_decoding(true);
            let mut gif = options.read_info(reader.into_inner())?;
            let mut count = 0;
            while count <= limit && gif.next_frame_info()?.is_some() {
                count += 1;
            }
            count
        }
        Some(ImageFormat::WebP) => image_webp::WebPDecoder::new(reader.into_inner())?.num_frames(),
        Some(ImageFormat::Png) => {
            png::Decoder::new(reader.into_inner())
                .read_info()?
                .info()
                .animation_control
                .ok_or("动画已变化")?
                .num_frames
        }
        _ => return Err("动画已变化".into()),
    };
    if count > limit {
        return Err("动画超过 5 亿像素或一万帧".into());
    }
    Ok(count)
}

pub fn write(
    path: &Path,
    mut anim: Animation,
    ext: &str,
    out: &mut (impl Write + Seek),
) -> Result<()> {
    let loops = anim.loops;
    if ext == "gif" {
        let mut encoder = GifEncoder::new_with_speed(out, 10);
        encoder.set_repeat(if loops == 0 {
            Repeat::Infinite
        } else {
            Repeat::Finite(loops.try_into()?)
        })?;
        let mut empty = true;
        for f in anim {
            encoder.encode_frame(f?)?;
            empty = false
        }
        if empty {
            return Err("没有动画帧".into());
        }
    } else if ext == "apng" {
        let count = frame_count(path, anim.remaining)?;
        let first = anim.next().ok_or("没有动画帧")??;
        let (w, h) = first.buffer().dimensions();
        let mut enc = png::Encoder::new(out, w, h);
        enc.set_color(png::ColorType::Rgba);
        enc.set_animated(count, loops)?;
        enc.validate_sequence(true);
        let mut writer = enc.write_header()?;
        for frame in std::iter::once(Ok(first)).chain(anim) {
            let frame = frame?;
            let ms = millis(&frame);
            let scale = if ms <= 65535 {
                1000
            } else if ms <= 655350 {
                100
            } else if ms <= 6553500 {
                10
            } else {
                1
            };
            writer.set_frame_delay(ms.div_ceil(1000 / scale).try_into()?, scale as u16)?;
            writer.write_image_data(frame.buffer())?;
        }
        writer.finish()?;
    } else {
        let first = anim.next().ok_or("没有动画帧")??;
        let (w, h) = first.buffer().dimensions();
        out.write_all(b"RIFF\0\0\0\0WEBPVP8X\x0a\0\0\0\x12\0\0\0")?;
        out.write_all(&(w - 1).to_le_bytes()[..3])?;
        out.write_all(&(h - 1).to_le_bytes()[..3])?;
        out.write_all(b"ANIM\x06\0\0\0\0\0\0\0")?;
        out.write_all(&u16::try_from(loops)?.to_le_bytes())?;
        let mut buf = Vec::new();
        for frame in std::iter::once(Ok(first)).chain(anim) {
            let frame = frame?;
            let ms = millis(&frame);
            if ms > 0xffffff {
                return Err("WebP 帧延时过长".into());
            }
            buf.clear();
            WebPEncoder::new_lossless(&mut buf).write_image(
                frame.buffer(),
                w,
                h,
                image::ExtendedColorType::Rgba8,
            )?;
            if buf.get(12..16) != Some(b"VP8L") {
                return Err("无效 WebP 帧".into());
            }
            // 嵌套无损图像块，整幅替换，透明区域也覆盖上一帧。
            out.write_all(b"ANMF")?;
            out.write_all(&u32::try_from(buf.len() + 4)?.to_le_bytes())?;
            out.write_all(&[0; 6])?;
            out.write_all(&(w - 1).to_le_bytes()[..3])?;
            out.write_all(&(h - 1).to_le_bytes()[..3])?;
            out.write_all(&ms.to_le_bytes()[..3])?;
            out.write_all(&[2])?;
            out.write_all(&buf[12..])?;
        }
        let end = out.stream_position()?;
        out.seek(SeekFrom::Start(4))?;
        out.write_all(&u32::try_from(end - 8)?.to_le_bytes())?;
        out.seek(SeekFrom::Start(end))?;
    }
    Ok(())
}

#[test]
fn counts_metadata_and_preserves_animation() -> Result<()> {
    use std::io::Cursor;
    let dir = tempfile::tempdir()?;
    let input = dir.path().join("sample.gif");
    let mut gif = GifEncoder::new(std::fs::File::create(&input)?);
    for color in [0, 125, 255] {
        gif.encode_frame(Frame::new(image::RgbaImage::from_pixel(
            8,
            6,
            image::Rgba([color, 20, 30, 255]),
        )))?;
    }
    drop(gif);
    assert!(frame_count(&input, 2).is_err());
    for ext in ["webp", "apng", "apng"] {
        assert_eq!(frame_count(&input, 3)?, 3);
        let mut buf = Cursor::new(Vec::new());
        write(&input, open(&input)?.unwrap(), ext, &mut buf)?;
        std::fs::write(&input, buf.into_inner())?;
    }
    let colors = open(&input)?
        .unwrap()
        .map(|f| Ok(f?.buffer().get_pixel(0, 0)[0]))
        .collect::<Result<Vec<_>>>()?;
    assert_eq!(colors, [0, 125, 255]);
    Ok(())
}
