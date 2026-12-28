use super::{publish, Result, Success};
use std::{
    fs::File,
    io::{BufReader, BufWriter, Write},
    path::Path,
};
use vorbis_rs::{VorbisDecoder, VorbisEncoderBuilder};
use windows::{
    core::HSTRING,
    Media::{
        MediaProperties::{
            AudioEncodingProperties, AudioEncodingQuality as Audio,
            MediaEncodingProfile as Profile, MediaEncodingSubtypes, VideoEncodingQuality as Video,
        },
        Transcoding::MediaTranscoder,
    },
    Storage::StorageFile,
    Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED},
};

#[path = "aiff.rs"]
mod aiff;
#[path = "audio.rs"]
mod audio;
#[path = "webm.rs"]
mod webm;

struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { RoUninitialize() }
    }
}
fn storage(path: &Path) -> Result<StorageFile> {
    Ok(
        StorageFile::GetFileFromPathAsync(&HSTRING::from(std::path::absolute(path)?.as_os_str()))?
            .get()?,
    )
}
fn transcode(input: &Path, output: &Path, to: &str) -> Result<()> {
    // 绑定当前工作线程，保证所有 WinRT 对象先于线程环境释放。
    unsafe { RoInitialize(RO_INIT_MULTITHREADED)? };
    let _apt = Apartment;
    let source = storage(input)?;
    let profile = match to {
        "mp3" => Profile::CreateMp3(Audio::High)?,
        "wav" => Profile::CreateWav(Audio::High)?,
        "mono48" | "stereo48" => {
            let p = Profile::CreateWav(Audio::High)?;
            p.SetAudio(&AudioEncodingProperties::CreatePcm(
                48000,
                if to == "mono48" { 1 } else { 2 },
                16,
            )?)?;
            p
        }
        "flac" => Profile::CreateFlac(Audio::High)?,
        "m4a" => Profile::CreateM4a(Audio::High)?,
        "aac" => {
            let p = Profile::CreateM4a(Audio::High)?;
            p.Container()?
                .SetSubtype(&MediaEncodingSubtypes::AacAdts()?)?;
            p.SetAudio(&AudioEncodingProperties::CreateAacAdts(44100, 2, 128000)?)?;
            p
        }
        "mp4" | "avi" => {
            let p = if to == "mp4" {
                Profile::CreateMp4(Video::HD720p)?
            } else {
                Profile::CreateAvi(Video::HD720p)?
            };
            let original = Profile::CreateFromFileAsync(&source)?.get()?;
            let v = original.Video()?;
            let (w, h) = (v.Width()?, v.Height()?);
            if w < 2 || h < 2 || w > 8192 || h > 8192 {
                return Err("视频尺寸超限".into());
            }
            let output = p.Video()?;
            output.SetWidth(w & !1)?;
            output.SetHeight(h & !1)?;
            let rate = v.FrameRate()?;
            if rate.Denominator()? > 0 && rate.Numerator()? > 0 {
                output.FrameRate()?.SetNumerator(rate.Numerator()?)?;
                output.FrameRate()?.SetDenominator(rate.Denominator()?)?;
            }
            if original.Audio().is_err() {
                p.SetAudio(None)?;
            }
            p
        }
        _ => return Err("未知媒体目标".into()),
    };
    File::create(output)?;
    let sink = storage(output)?;
    let transcoder = MediaTranscoder::new()?;
    let job = transcoder
        .PrepareFileTranscodeAsync(&source, &sink, &profile)?
        .get()?;
    if !job.CanTranscode()? {
        return Err(format!(
            "Windows 不支持此流或容器，错误码 {}",
            job.FailureReason()?.0
        )
        .into());
    }
    job.TranscodeAsync()?.get()?;
    if output.metadata()?.len() == 0 {
        return Err("媒体编码未生成内容".into());
    }
    Ok(())
}
fn vorbis_read(input: &Path, output: &Path) -> Result<()> {
    let mut d = VorbisDecoder::<BufReader<File>>::new(BufReader::new(File::open(input)?))?;
    let channels = d.channels().get();
    let spec = hound::WavSpec {
        channels: channels.into(),
        sample_rate: d.sampling_frequency().get(),
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut wav = hound::WavWriter::create(output, spec)?;
    while let Some(block) = d.decode_audio_block()? {
        let data = block.samples();
        for i in 0..data[0].len() {
            for ch in data {
                wav.write_sample((ch[i].clamp(-1., 1.) * 32767.).round() as i16)?
            }
        }
    }
    wav.finalize()?;
    Ok(())
}
fn vorbis_write(input: &Path, output: &Path) -> Result<()> {
    let mut wav = hound::WavReader::open(input)?;
    let spec = wav.spec();
    let channels = usize::from(spec.channels);
    if !(1..=2).contains(&channels) {
        return Err("仅支持单声道和立体声 OGG".into());
    }
    let mut enc = VorbisEncoderBuilder::new(
        spec.sample_rate.try_into()?,
        (channels as u8).try_into()?,
        BufWriter::new(File::create(output)?),
    )?
    .build()?;
    let mut block = vec![Vec::with_capacity(4096); channels];
    let mut samples: Box<dyn Iterator<Item = hound::Result<f32>>> = match spec.sample_format {
        hound::SampleFormat::Float => Box::new(wav.samples::<f32>()),
        _ => {
            let scale = 2f32.powi(i32::from(spec.bits_per_sample) - 1);
            Box::new(
                wav.samples::<i32>()
                    .map(move |s| s.map(|x| x as f32 / scale)),
            )
        }
    };
    loop {
        for ch in &mut block {
            ch.clear()
        }
        for (i, sample) in samples.by_ref().take(4096 * channels).enumerate() {
            block[i % channels].push(sample?)
        }
        if block[0].is_empty() {
            break;
        }
        enc.encode_audio_block(&block)?;
    }
    enc.finish()?.flush()?;
    Ok(())
}
pub fn convert(path: &Path, src: &str, to: &str, folder: &Path, stem: &str) -> Result<Success> {
    let stage = tempfile::tempdir_in(folder)?;
    let tmp = stage.path().join("audio.wav");
    let output = stage.path().join(format!("result.{to}"));
    let decoded = if to == "wav" { &output } else { &tmp };
    match src {
        "ogg" => {
            // 扩展名只标识容器。先检查首包，避免把 Opus 送给 Vorbis 解码器。
            let head = ogg::reading::PacketReader::new(BufReader::new(File::open(path)?))
                .read_packet_expected()?;
            if head.data.starts_with(b"OpusHead") {
                audio::opus_read(path, decoded)?
            } else {
                vorbis_read(path, decoded)?
            }
        }
        "opus" => audio::opus_read(path, decoded)?,
        "ape" => audio::ape_read(path, decoded)?,
        "aiff" | "aif" | "aifc" => aiff::read(path, decoded)?,
        _ => (),
    };
    let prepared = matches!(src, "ape" | "opus" | "ogg" | "aiff" | "aif" | "aifc");
    let source = if prepared { decoded.as_path() } else { path };
    let mut encoded = false;
    if to == "gif" {
        webm::gif(path, &output)?
    } else if src == "gif" {
        webm::from_gif(path, &output, to == "mp4")?
    } else if to == "webm" && matches!(src, "avi" | "wmv") {
        webm::encode(path, &output)?;
        encoded = true;
    } else if matches!(to, "mov" | "mkv" | "webm") {
        if matches!(src, "avi" | "wmv") || (to == "mov" && matches!(src, "mkv" | "webm")) {
            let mid = stage.path().join("video.mp4");
            transcode(path, &mid, "mp4")?;
            remux(&mid, "mp4", to, &output)?;
        } else {
            encoded = remux(path, src, to, &output)?;
        }
    } else if matches!(to, "opus" | "ogg" | "aiff") {
        let pcm = if prepared || src == "wav" {
            source
        } else {
            transcode(source, &tmp, "wav")?;
            &tmp
        };
        if to == "opus" {
            audio::opus_write(pcm, &output)?
        } else if to == "ogg" {
            vorbis_write(pcm, &output)?
        } else {
            aiff::write(pcm, &output)?
        }
    } else if !(prepared && to == "wav") {
        if src == "webm" && to == "avi" {
            let mid = stage.path().join("video.mp4");
            transcode(path, &mid, "mp4")?;
            transcode(&mid, &output, to)?;
        } else {
            transcode(source, &output, to)?;
        }
    }
    let mut result = Success::single(publish(
        folder,
        stem,
        to,
        tempfile::TempPath::try_from_path(output)?,
    )?);
    result.notice = if to == "gif" {
        "视频无声导出，最长边 720 像素，约每秒 12 帧。"
    } else if src == "gif" {
        "按动图时序输出无声视频，透明区域铺白。"
    } else if encoded {
        "已转为逐帧 VP8，主音轨转 Vorbis。文件可能较大。"
    } else {
        "仅处理主音视频流，请核对音轨、采样率和画质。"
    }
    .into();
    Ok(result)
}

#[test]
fn audio_codecs() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let p = dir.path().join("音频.wav");
    let mut w = hound::WavWriter::create(
        &p,
        hound::WavSpec {
            channels: 1,
            sample_rate: 44100,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        },
    )?;
    for i in 0..44100 {
        w.write_sample(((i as f32 * 0.1).sin() * 4000.) as i16)?
    }
    w.finalize()?;
    for to in ["ogg", "mp3", "flac", "m4a", "aac"] {
        let a = convert(&p, "wav", to, dir.path(), "file").map_err(|e| format!("wav→{to} {e}"))?;
        let b = convert(&a.outputs[0], to, "wav", dir.path(), "back")
            .map_err(|e| format!("{to}→wav {e}"))?;
        let wav = hound::WavReader::open(&b.outputs[0])?;
        assert!(wav.duration() > wav.spec().sample_rate / 2);
    }
    Ok(())
}

fn remux(path: &Path, src: &str, to: &str, output: &Path) -> Result<bool> {
    use oxideav_core::{Error, NullCodecResolver};
    let reader = Box::new(BufReader::new(File::open(path)?));
    let mut demux = match src {
        "mp4" | "m4v" | "mov" => oxideav_mp4::demux::open(reader, &NullCodecResolver)?,
        "mkv" | "webm" => oxideav_mkv::demux::open(reader, &NullCodecResolver)?,
        _ => return Err("封装转换不支持此输入".into()),
    };
    let streams = demux.streams();
    if streams.is_empty() {
        return Err("未发现可用媒体流".into());
    }
    if to == "mov" {
        // 保留原 moov 中的音频块偏移、编辑列表和 B 帧合成时间表。
        // 通用写入器重新生成采样表会丢失 ctts，兼容流只重建 QuickTime 文件类型盒。
        if !streams
            .iter()
            .any(|s| s.params.media_type == oxideav_core::MediaType::Video)
            || streams
                .iter()
                .any(|s| !matches!(s.params.codec_id.as_str(), "h264" | "hevc" | "h265" | "aac"))
        {
            return Err("MOV 重封装仅支持 H.264 / HEVC 视频和 AAC 音频".into());
        }
        use std::io::{Read, Seek, SeekFrom};
        let mut file = File::open(path)?;
        let mut header = [0; 8];
        file.read_exact(&mut header)?;
        let size = u32::from_be_bytes(header[..4].try_into()?);
        if &header[4..] != b"ftyp"
            || size < 16
            || size % 4 != 0
            || size > 65536
            || u64::from(size) >= file.metadata()?.len()
        {
            return Err("无法保留该文件的 QuickTime 采样偏移".into());
        }
        let mut out = BufWriter::new(File::create(output)?);
        let len = if size == 24 { 24 } else { size.min(20) };
        out.write_all(&len.to_be_bytes())?;
        out.write_all(b"ftypqt  \0\0\0\0")?;
        if len >= 20 {
            out.write_all(b"qt  ")?
        }
        if len == 24 {
            out.write_all(b"isom")?
        }
        if size > len {
            out.write_all(&(size - len).to_be_bytes())?;
            out.write_all(b"free")?;
            out.write_all(&vec![0; (size - len - 8) as usize])?;
        }
        file.seek(SeekFrom::Start(size.into()))?;
        std::io::copy(&mut file, &mut out)?;
        out.flush()?;
        return Ok(false);
    }
    if to == "webm"
        && streams.iter().any(|s| {
            !matches!(
                s.params.codec_id.as_str(),
                "vp8" | "vp9" | "av1" | "vorbis" | "opus"
            )
        })
    {
        drop(demux);
        webm::encode(path, output)?;
        return Ok(true);
    }
    let out = Box::new(File::create(output)?);
    let mut mux = match to {
        "mkv" => oxideav_mkv::mux::open(out, streams)?,
        "webm" => oxideav_mkv::mux::open_webm(out, streams)?,
        _ => return Err("封装转换不支持此目标".into()),
    };
    mux.write_header()?;
    let mut empty = true;
    loop {
        match demux.next_packet() {
            Ok(pkt) => {
                mux.write_packet(&pkt)?;
                empty = false;
            }
            Err(Error::Eof) => break,
            Err(e) => return Err(e.into()),
        }
    }
    if empty {
        return Err("媒体没有数据包".into());
    }
    mux.write_trailer()?;
    Ok(false)
}
