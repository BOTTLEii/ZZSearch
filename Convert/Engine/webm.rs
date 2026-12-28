use super::{transcode, vorbis_write, Apartment, Result};
use lewton::header::{read_header_ident, read_header_setup};
use oxideav_core::{CodecId, CodecParameters, Packet, StreamInfo, TimeBase};
use oxideav_vp8::encoder::{encode_keyframe, I420Frame, KeyframeParams};
use std::{fs::File, io::BufReader, path::Path, sync::OnceLock};
use windows::{
    core::{w, Interface, HSTRING},
    Win32::{
        Media::MediaFoundation::*,
        System::{
            LibraryLoader::{LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32},
            WinRT::{RoInitialize, RO_INIT_MULTITHREADED},
        },
    },
};

const MS: TimeBase = TimeBase::new(1, 1000);

fn track(index: u32, params: CodecParameters) -> StreamInfo {
    StreamInfo {
        index,
        params,
        time_base: MS,
        duration: None,
        start_time: Some(0),
    }
}

fn packet(index: u32, pts: i64, data: Vec<u8>) -> Packet {
    let mut packet = Packet::new(index, MS, data);
    packet.pts = Some(pts);
    packet.flags.keyframe = true;
    packet
}

// 复用 OGG 编码器，逐包换为 Matroska 的 Xiph 头和毫秒时间戳。
fn audio_track(
    input: &Path,
    dir: &Path,
) -> Result<(StreamInfo, impl Iterator<Item = Result<Packet>>)> {
    let wav = dir.join("audio.wav");
    let ogg = dir.join("audio.ogg");
    transcode(input, &wav, "wav")?;
    vorbis_write(&wav, &ogg)?;
    std::fs::remove_file(wav)?;
    let mut reader = ogg::reading::PacketReader::new(BufReader::new(File::open(ogg)?));
    let mut header = || -> Result<_> { Ok(reader.read_packet()?.ok_or("缺少 Vorbis 头")?.data) };
    let headers = [header()?, header()?, header()?];
    let info = read_header_ident(&headers[0])?;
    let setup = read_header_setup(
        &headers[2],
        info.audio_channels,
        (info.blocksize_0, info.blocksize_1),
    )?;
    let mut params = CodecParameters::audio(CodecId::new("vorbis"));
    params.sample_rate = Some(info.audio_sample_rate);
    params.channels = Some(info.audio_channels.into());
    params.extradata.push(2);
    for h in &headers[..2] {
        params
            .extradata
            .extend(std::iter::repeat_n(255, h.len() / 255));
        params.extradata.push((h.len() % 255) as u8);
    }
    for h in headers {
        params.extradata.extend(h);
    }
    let mut samples = 0i64;
    let mut primed = false;
    let packets = std::iter::from_fn(move || {
        let p = match reader.read_packet().transpose()? {
            Ok(p) => p,
            Err(e) => return Some(Err(e.into())),
        };
        let time = samples * 1000 / i64::from(info.audio_sample_rate);
        if primed {
            match lewton::audio::get_decoded_sample_count(&info, &setup, &p.data) {
                Ok(n) => samples += n as i64,
                Err(e) => return Some(Err(e.into())),
            }
        }
        primed = true;
        Some(Ok(packet(1, time, p.data)))
    });
    Ok((track(1, params), packets))
}

struct Foundation;
impl Drop for Foundation {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
        }
    }
}

struct Video {
    reader: IMFSourceReader,
    width: u32,
    height: u32,
    stride: usize,
    frame: Vec<u8>,
    chroma: Vec<u8>,
}
const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

impl Video {
    fn open(input: &Path) -> Result<(Self, bool)> {
        let path = HSTRING::from(std::path::absolute(input)?.as_os_str());
        // 只读本地绝对路径，要求系统解码为 NV12，避免 RGB 往返。
        unsafe {
            let reader = MFCreateSourceReaderFromURL(&path, None)?;
            let audio = reader
                .GetCurrentMediaType(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32)
                .is_ok();
            reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
            reader.SetStreamSelection(VIDEO, true)?;
            let format = MFCreateMediaType()?;
            format.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            format.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            reader.SetCurrentMediaType(VIDEO, None, &format)?;
            let actual = reader.GetCurrentMediaType(VIDEO)?;
            let size = actual.GetUINT64(&MF_MT_FRAME_SIZE)?;
            let (width, height) = ((size >> 32) as u32, size as u32);
            if !(2..=4096).contains(&width)
                || !(2..=4096).contains(&height)
                || (width | height) & 1 != 0
            {
                return Err("VP8 转码要求宽高为 2 到 4096 的偶数".into());
            }
            let pixels = (width * height) as usize;
            Ok((
                Self {
                    reader,
                    width,
                    height,
                    stride: width as usize,
                    frame: vec![0; pixels * 3 / 2],
                    chroma: vec![0; pixels / 2],
                },
                audio,
            ))
        }
    }

    fn read(&mut self) -> Result<Option<(i64, i64)>> {
        let mut time = 0;
        // Media Foundation 可能返回带行填充的二维缓冲，优先取紧密排列的副本。
        unsafe {
            loop {
                let mut flags = 0;
                let mut sample = None;
                self.reader.ReadSample(
                    VIDEO,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut time),
                    Some(&mut sample),
                )?;
                if flags & MF_SOURCE_READERF_ERROR.0 as u32 != 0 {
                    return Err("视频解码失败".into());
                }
                if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0 {
                    let actual = self.reader.GetCurrentMediaType(VIDEO)?;
                    let size = actual.GetUINT64(&MF_MT_FRAME_SIZE)?;
                    // H.264 解码器可在首帧把存储尺寸补齐到 16 的倍数，输出保持可见尺寸。
                    let (w, h) = ((size >> 32) as u32, size as u32);
                    if !(w == self.width || w == self.width.next_multiple_of(16))
                        || !(h == self.height || h == self.height.next_multiple_of(16))
                        || actual.GetGUID(&MF_MT_SUBTYPE)? != MFVideoFormat_NV12
                    {
                        return Err(format!(
                            "帧格式发生变化 {}x{} -> {}x{}",
                            self.width,
                            self.height,
                            size >> 32,
                            size as u32
                        )
                        .into());
                    }
                    self.stride = w as usize;
                    self.frame.resize((w * h) as usize * 3 / 2, 0);
                    self.chroma.resize((w * h) as usize / 2, 0);
                }
                if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                    return Ok(None);
                }
                let Some(sample) = sample else { continue };
                let buf = sample.ConvertToContiguousBuffer()?;
                if let Ok(surface) = buf.cast::<IMF2DBuffer>() {
                    if surface.GetContiguousLength()? as usize != self.frame.len() {
                        return Err(format!(
                            "NV12 图像尺寸不匹配 {} / {}",
                            surface.GetContiguousLength()?,
                            self.frame.len()
                        )
                        .into());
                    }
                    surface.ContiguousCopyTo(&mut self.frame)?;
                } else {
                    let mut ptr = std::ptr::null_mut();
                    let mut len = 0;
                    buf.Lock(&mut ptr, None, Some(&mut len))?;
                    let valid = len as usize == self.frame.len() && !ptr.is_null();
                    if valid {
                        self.frame
                            .copy_from_slice(std::slice::from_raw_parts(ptr, len as usize));
                    }
                    buf.Unlock()?;
                    if !valid {
                        return Err("NV12 缓冲长度不匹配".into());
                    }
                }
                return Ok(Some((
                    time.max(0) / 10000,
                    (sample.GetSampleDuration().unwrap_or(400000) / 10000).max(1),
                )));
            }
        }
    }
    fn next(&mut self) -> Result<Option<Packet>> {
        let Some((time, _)) = self.read()? else {
            return Ok(None);
        };
        let (y, uv) = self.frame.split_at(self.chroma.len() * 2);
        let (u, v) = self.chroma.split_at_mut(uv.len() / 2);
        for (i, c) in uv.chunks_exact(2).enumerate() {
            u[i] = c[0];
            v[i] = c[1];
        }
        let frame = I420Frame {
            width: self.width,
            height: self.height,
            y,
            u,
            v,
            y_stride: self.stride,
            uv_stride: self.stride / 2,
        };
        let bytes = encode_keyframe(
            &frame,
            &KeyframeParams {
                y_ac_qi: 28,
                ..Default::default()
            },
        )
        .map_err(|e| format!("VP8 编码失败 {e:?}"))?;
        Ok(Some(packet(0, time, bytes)))
    }
}

fn startup() -> Result<(Foundation, Apartment)> {
    // 延迟导入的系统库只加载一次，保留到进程退出。
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    if !AVAILABLE.get_or_init(|| unsafe {
        [w!("mfplat.dll"), w!("mfreadwrite.dll")]
            .iter()
            .all(|dll| LoadLibraryExW(*dll, None, LOAD_LIBRARY_SEARCH_SYSTEM32).is_ok())
    }) {
        return Err("系统缺少 Windows 媒体组件".into());
    }
    unsafe { RoInitialize(RO_INIT_MULTITHREADED)? };
    let _apt = Apartment;
    unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL)? };
    Ok((Foundation, _apt))
}
pub(super) fn encode(input: &Path, output: &Path) -> Result<()> {
    let (_mf, _apt) = startup()?;
    let (mut video, has_audio) = Video::open(input)?;
    let mut params = CodecParameters::video(CodecId::new("vp8"));
    params.width = Some(video.width);
    params.height = Some(video.height);
    let mut tracks = vec![track(0, params)];
    let mut audio = None;
    if has_audio {
        let (stream, packets) = audio_track(input, output.parent().ok_or("缺少临时目录")?)?;
        tracks.push(stream);
        audio = Some(packets);
    }
    let mut packets = audio.into_iter().flatten();
    let mut next = packets.next().transpose()?;
    let mut mux = oxideav_mkv::mux::open_webm(Box::new(File::create(output)?), &tracks)?;
    mux.write_header()?;
    let mut count = 0;
    while let Some(frame) = video.next()? {
        while let Some(p) = next.take_if(|p| p.pts <= frame.pts) {
            mux.write_packet(&p)?;
            next = packets.next().transpose()?;
        }
        mux.write_packet(&frame)?;
        count += 1;
    }
    if count == 0 {
        return Err("没有可编码的视频帧".into());
    }
    if let Some(p) = next {
        mux.write_packet(&p)?
    }
    for p in packets {
        mux.write_packet(&p?)?
    }
    mux.write_trailer()?;
    Ok(())
}

pub(super) fn gif(input: &Path, output: &Path) -> Result<()> {
    use image::{
        codecs::gif::{GifEncoder, Repeat},
        Delay, Frame, Rgba, RgbaImage,
    };
    use std::io::{BufWriter, Write};
    let (_mf, _apt) = startup()?;
    let (mut video, _) = Video::open(input)?;
    let scale = video.width.max(video.height).max(720);
    let (w, h) = (
        (video.width * 720 / scale).max(1),
        (video.height * 720 / scale).max(1),
    );
    let mut file = BufWriter::new(File::create(output)?);
    let mut enc = GifEncoder::new_with_speed(&mut file, 20);
    enc.set_repeat(Repeat::Infinite)?;
    let mut prev = None;
    let mut next = 0;
    let mut end = 0;
    let mut count = 0;
    let mut emit = |pixels, ms: i64| -> Result<()> {
        enc.encode_frame(Frame::from_parts(
            pixels,
            0,
            0,
            Delay::from_numer_denom_ms(ms.clamp(10, 655350) as u32, 1),
        ))?;
        Ok(())
    };
    while let Some((time, duration)) = video.read()? {
        end = time + duration;
        if time < next {
            continue;
        }
        count += 1;
        if u64::from(w * h) * count > crate::picture::MAX_TOTAL_PIXELS
            || count > u64::from(crate::picture::MAX_FRAMES)
        {
            return Err("视频过长，请截取短片再转 GIF".into());
        }
        if let Some((t, pixels)) = prev.take() {
            emit(pixels, ((time + 5) / 10 - (t + 5) / 10) * 10)?
        }
        let (y, uv) = video.frame.split_at(video.chroma.len() * 2);
        let rgba = RgbaImage::from_fn(w, h, |x, row| {
            let x = (x * video.width / w) as usize;
            let row = (row * video.height / h) as usize;
            let i = (row / 2) * video.stride + (x & !1);
            let l = 298 * (i32::from(y[row * video.stride + x]) - 16);
            let u = i32::from(uv[i]) - 128;
            let v = i32::from(uv[i + 1]) - 128;
            let c = |z: i32| ((l + z + 128) >> 8).clamp(0, 255) as u8;
            Rgba([c(409 * v), c(-100 * u - 208 * v), c(516 * u), 255])
        });
        prev = Some((time, rgba));
        next = time + 80;
    }
    let (time, pixels) = prev.ok_or("视频没有可用帧")?;
    emit(pixels, end - time)?;
    drop(enc);
    file.flush()?;
    Ok(())
}

fn yuv(img: image::RgbaImage, w: u32, h: u32) -> Vec<u8> {
    let rgb = crate::picture::white_background(image::DynamicImage::ImageRgba8(img));
    let size = (w * h) as usize;
    let mut data = vec![0; size * 3 / 2];
    for row in (0..h).step_by(2) {
        for col in (0..w).step_by(2) {
            let mut u = 0;
            let mut v = 0;
            for y in row..row + 2 {
                for x in col..col + 2 {
                    let [r, g, b] = rgb
                        .get_pixel(x.min(rgb.width() - 1), y.min(rgb.height() - 1))
                        .0
                        .map(i32::from);
                    data[(y * w + x) as usize] =
                        (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16) as u8;
                    u += -38 * r - 74 * g + 112 * b;
                    v += 112 * r - 94 * g - 18 * b;
                }
            }
            let i = ((row * w) / 4 + col / 2) as usize;
            data[size + i] = (((u + 512) >> 10) + 128) as u8;
            data[size + size / 4 + i] = (((v + 512) >> 10) + 128) as u8;
        }
    }
    data
}

fn mp4_writer(output: &Path, w: u32, h: u32) -> Result<(IMFSinkWriter, u32)> {
    // 输入为紧密排列的 I420 平面，样本的时间和持续时长由动图给出。
    unsafe {
        let path = HSTRING::from(std::path::absolute(output)?.as_os_str());
        let writer = MFCreateSinkWriterFromURL(&path, None, None)?;
        let format = |codec| -> Result<IMFMediaType> {
            let t = MFCreateMediaType()?;
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            t.SetGUID(&MF_MT_SUBTYPE, &codec)?;
            t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            t.SetUINT64(&MF_MT_FRAME_SIZE, (u64::from(w) << 32) | u64::from(h))?;
            t.SetUINT64(&MF_MT_FRAME_RATE, (25u64 << 32) | 1)?;
            t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
            Ok(t)
        };
        let target = format(MFVideoFormat_H264)?;
        target.SetUINT32(&MF_MT_AVG_BITRATE, (w * h * 5).clamp(500_000, 16_000_000))?;
        let index = writer.AddStream(&target)?;
        writer.SetInputMediaType(index, &format(MFVideoFormat_IYUV)?, None)?;
        writer.BeginWriting()?;
        Ok((writer, index))
    }
}

pub(super) fn from_gif(input: &Path, output: &Path, mp4: bool) -> Result<()> {
    let mut anim = crate::animation::open(input)?.ok_or("文件缺少动画")?;
    let first = anim.next().ok_or("无动画帧")??;
    let (w, h) = first.buffer().dimensions();
    if w > 4096 || h > 4096 {
        return Err("动图视频宽高不能超过 4096".into());
    }
    let (w, h) = (w.next_multiple_of(2), h.next_multiple_of(2));
    let _runtime = if mp4 { Some(startup()?) } else { None };
    let mut sink = None;
    let mut webm = None;
    if mp4 {
        sink = Some(mp4_writer(output, w, h)?)
    } else {
        let mut params = CodecParameters::video(CodecId::new("vp8"));
        params.width = Some(w);
        params.height = Some(h);
        let mut mux =
            oxideav_mkv::mux::open_webm(Box::new(File::create(output)?), &[track(0, params)])?;
        mux.write_header()?;
        webm = Some(mux);
    }
    let mut pts = 0;
    for frame in std::iter::once(Ok(first)).chain(anim) {
        let frame = frame?;
        let duration = match crate::animation::millis(&frame) {
            0 => 100,
            d => i64::from(d),
        };
        let data = yuv(frame.into_buffer(), w, h);
        if let Some((writer, index)) = &sink {
            // 分配与平面长度相同的 MF 缓冲，只在锁定期间复制。
            unsafe {
                let buf = MFCreateMemoryBuffer(data.len() as u32)?;
                let mut ptr = std::ptr::null_mut();
                buf.Lock(&mut ptr, None, None)?;
                std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
                buf.Unlock()?;
                buf.SetCurrentLength(data.len() as u32)?;
                let sample = MFCreateSample()?;
                sample.AddBuffer(&buf)?;
                sample.SetSampleTime(pts * 10000)?;
                sample.SetSampleDuration(duration * 10000)?;
                writer.WriteSample(*index, &sample)?;
            }
        } else if let Some(mux) = webm.as_mut() {
            let (y, uv) = data.split_at((w * h) as usize);
            let (u, v) = uv.split_at(uv.len() / 2);
            let frame = I420Frame {
                width: w,
                height: h,
                y,
                u,
                v,
                y_stride: w as usize,
                uv_stride: w as usize / 2,
            };
            let encoded = encode_keyframe(
                &frame,
                &KeyframeParams {
                    y_ac_qi: 28,
                    ..Default::default()
                },
            )
            .map_err(|e| format!("VP8 编码失败 {e:?}"))?;
            let mut p = packet(0, pts, encoded);
            p.duration = Some(duration);
            mux.write_packet(&p)?;
        }
        pts += duration;
    }
    if let Some((writer, _)) = sink {
        unsafe { writer.Finalize()? }
    }
    if let Some(mut mux) = webm {
        mux.write_trailer()?
    }
    Ok(())
}
