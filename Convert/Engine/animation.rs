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
    out: &mut (impl Write + Seek + Send),
) -> Result<()> {
    let loops = anim.loops;
    let count = if ext == "apng" {
        frame_count(path, anim.remaining)?
    } else {
        0
    };
    let first = anim.next().ok_or("没有动画帧")??;
    let size = first.buffer().as_raw().len();
    let mut frames = std::iter::once(Ok(first)).chain(anim);
    // 小图不承担线程开销，大图避免额外保留一整帧。无缓冲通道只让解码领先一帧。
    if count != 1 && (64 * 1024..=8 * 1024 * 1024).contains(&size) {
        let parallel = std::thread::scope(|scope| {
            let (tx, rx) = std::sync::mpsc::sync_channel::<std::result::Result<Frame, String>>(0);
            let sink = &mut *out;
            let task = std::thread::Builder::new().spawn_scoped(scope, move || {
                let input = rx.into_iter().map(|f| f.map_err(Into::into));
                encode(input, loops, count, ext, sink).map_err(|e| e.to_string())
            });
            // 创建线程失败时尚未读取队列或写入输出，可直接回到串行路径。
            let Ok(task) = task else { return None };
            for frame in &mut frames {
                let failed = frame.is_err();
                if tx.send(frame.map_err(|e| e.to_string())).is_err() || failed {
                    break;
                }
            }
            drop(tx);
            Some(
                task.join()
                    .unwrap_or_else(|_| Err("动画编码线程异常".into())),
            )
        });
        if let Some(result) = parallel {
            return result.map_err(Into::into);
        }
    }
    encode(frames, loops, count, ext, out)
}

fn encode(
    mut anim: impl Iterator<Item = Result<Frame>>,
    loops: u32,
    count: u32,
    ext: &str,
    out: &mut (impl Write + Seek),
) -> Result<()> {
    let first = anim.next().ok_or("没有动画帧")??;
    let (w, h) = first.buffer().dimensions();
    let frames = std::iter::once(Ok(first)).chain(anim);
    if ext == "gif" {
        let mut encoder = GifEncoder::new_with_speed(out, 10);
        encoder.set_repeat(if loops == 0 {
            Repeat::Infinite
        } else {
            Repeat::Finite(loops.try_into()?)
        })?;
        for f in frames {
            encoder.encode_frame(f?)?;
        }
    } else if ext == "apng" {
        let mut enc = png::Encoder::new(out, w, h);
        enc.set_color(png::ColorType::Rgba);
        enc.set_animated(count, loops)?;
        enc.validate_sequence(true);
        let mut writer = enc.write_header()?;
        for frame in frames {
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
        out.write_all(b"RIFF\0\0\0\0WEBPVP8X\x0a\0\0\0\x12\0\0\0")?;
        out.write_all(&(w - 1).to_le_bytes()[..3])?;
        out.write_all(&(h - 1).to_le_bytes()[..3])?;
        out.write_all(b"ANIM\x06\0\0\0\0\0\0\0")?;
        out.write_all(&u16::try_from(loops)?.to_le_bytes())?;
        let mut buf = Vec::new();
        for frame in frames {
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
fn overlapping_frames_keep_order_and_propagate_both_errors() -> Result<()> {
    use std::io::Cursor;
    let dir = tempfile::tempdir()?;
    let input = dir.path().join("frames.gif");
    let mut gif = GifEncoder::new(std::fs::File::create(&input)?);
    for i in 1..=4 {
        let pixels = image::RgbaImage::from_pixel(160, 128, image::Rgba([i, 20, 30, 255]));
        let delay = image::Delay::from_numer_denom_ms(30 * u32::from(i), 1);
        gif.encode_frame(Frame::from_parts(pixels, 0, 0, delay))?;
    }
    drop(gif);
    for target in ["gif", "apng", "webp"] {
        let mut output = Cursor::new(Vec::new());
        let mut reference = Cursor::new(Vec::new());
        let source = open(&input)?.unwrap();
        let loops = source.loops;
        encode(source, loops, 4, target, &mut reference)?;
        write(&input, open(&input)?.unwrap(), target, &mut output)?;
        assert_eq!(reference.into_inner(), output.into_inner());
    }
    // 解码器在首帧之后拒绝继续，或编码器写满有限输出时，另一端也必须退出。
    let mut source = open(&input)?.unwrap();
    source.remaining = 1;
    assert!(write(&input, source, "webp", &mut Cursor::new(Vec::new())).is_err());
    let mut limited = Cursor::new([0u8; 8]);
    assert!(write(&input, open(&input)?.unwrap(), "webp", &mut limited).is_err());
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
