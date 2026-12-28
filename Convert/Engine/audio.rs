use super::{transcode, BufReader, BufWriter, File, Path, Result, Write};
use ogg::{
    reading::PacketReader,
    writing::{PacketWriteEndInfo, PacketWriter},
};
use opus::{Application, Channels, Decoder, Encoder};

pub fn ape_read(input: &Path, output: &Path) -> Result<()> {
    let mut decoder = ape_decoder::ApeDecoder::new(BufReader::new(File::open(input)?))?;
    let info = decoder.info();
    let size = info
        .total_samples
        .checked_mul(u64::from(info.block_align))
        .ok_or("APE 过大")?;
    if !(1..=2).contains(&info.channels)
        || !(1..=768000).contains(&info.sample_rate)
        || !matches!(info.bits_per_sample, 8 | 16 | 24 | 32)
        || info.is_big_endian
        || info.is_signed_8bit
        || info.is_floating_point
        || size == 0
        || size > u64::from(u32::MAX) - 36
        || info.blocks_per_frame > 2_000_000
    {
        return Err("仅支持可写入标准 WAV 的单声道或立体声整数 APE".into());
    }
    let mut wav = BufWriter::new(File::create(output)?);
    wav.write_all(&info.generate_wav_header())?;
    let mut count = 0;
    for block in decoder.frames() {
        let bytes = block?;
        count += bytes.len() as u64;
        wav.write_all(&bytes)?;
    }
    if count != size {
        return Err("APE 解码长度不符".into());
    }
    wav.flush()?;
    Ok(())
}

fn channels(n: u16) -> Result<Channels> {
    match n {
        1 => Ok(Channels::Mono),
        2 => Ok(Channels::Stereo),
        _ => Err("Opus 仅支持单声道和立体声".into()),
    }
}

pub fn opus_read(src: &Path, dst: &Path) -> Result<()> {
    let mut reader = PacketReader::new(BufReader::new(File::open(src)?));
    let header = reader.read_packet_expected()?;
    let serial = header.stream_serial();
    let head = &header.data;
    if head.len() < 19 || !head.starts_with(b"OpusHead") || head[8] > 15 || head[18] != 0 {
        return Err("不支持该 Opus 流".into());
    }
    let ch = u16::from(head[9]);
    let skip = u64::from(u16::from_le_bytes(head[10..12].try_into()?));
    let mut dec = Decoder::new(48000, channels(ch)?)?;
    dec.set_gain(i32::from(i16::from_le_bytes(head[16..18].try_into()?)))?;
    let tags = reader.read_packet_expected()?;
    if tags.stream_serial() != serial || !tags.data.starts_with(b"OpusTags") {
        return Err("缺少 OpusTags".into());
    }
    let mut wav = hound::WavWriter::create(
        dst,
        hound::WavSpec {
            channels: ch,
            sample_rate: 48000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        },
    )?;
    let mut samples = vec![0i16; 5760 * usize::from(ch)];
    let mut pos = 0u64;
    loop {
        let packet = reader.read_packet_expected()?;
        if packet.stream_serial() != serial || packet.data.is_empty() {
            return Err("Opus 流错误".into());
        }
        let n = dec.decode(&packet.data, &mut samples, false)? as u64;
        let stop = if packet.last_in_stream() {
            packet.absgp_page().min(pos + n)
        } else {
            pos + n
        };
        let start = pos.max(skip);
        if start < stop {
            if (stop - skip) * u64::from(ch) > 2_147_483_580 {
                return Err("音频超过 WAV 长度限制".into());
            }
            for sample in &samples
                [(start - pos) as usize * usize::from(ch)..(stop - pos) as usize * usize::from(ch)]
            {
                wav.write_sample(*sample)?
            }
        }
        pos += n;
        if packet.last_in_stream() {
            if stop <= skip || reader.read_packet()?.is_some() {
                return Err("空音频或串联 Opus 流".into());
            }
            break;
        }
    }
    wav.finalize()?;
    Ok(())
}

pub fn opus_write(src: &Path, dst: &Path) -> Result<()> {
    let mut wav = hound::WavReader::open(src)?;
    let spec = wav.spec();
    let mode = channels(spec.channels)?;
    let channels = usize::from(spec.channels);
    if !matches!(spec.sample_rate, 8000 | 12000 | 16000 | 24000 | 48000)
        || spec.bits_per_sample != 16
        || spec.sample_format != hound::SampleFormat::Int
    {
        drop(wav);
        let tmp = dst.with_file_name("resampled.wav");
        transcode(src, &tmp, if channels == 1 { "mono48" } else { "stereo48" })?;
        wav = hound::WavReader::open(tmp)?;
        let s = wav.spec();
        if s.channels != spec.channels || s.sample_rate != 48000 || s.bits_per_sample != 16 {
            return Err("重采样失败".into());
        }
    }
    let rate = wav.spec().sample_rate;
    let mut encoder = Encoder::new(rate, mode, Application::Audio)?;
    let scale = 48000 / rate;
    let skip = u16::try_from(encoder.get_lookahead()? as u32 * scale)?;
    let mut header = b"OpusHead\x01".to_vec();
    header.push(channels as u8);
    header.extend(skip.to_le_bytes());
    header.extend(spec.sample_rate.to_le_bytes());
    header.extend([0; 3]);
    let mut stream = PacketWriter::new(BufWriter::new(File::create(dst)?));
    let serial = 0x5a5a;
    use PacketWriteEndInfo::*;
    stream.write_packet(header.into_boxed_slice(), serial, EndPage, 0)?;
    stream.write_packet(
        Box::new(*b"OpusTags\x09\0\0\0ZZConvert\0\0\0\0"),
        serial,
        EndPage,
        0,
    )?;
    if wav.duration() == 0 {
        return Err("空音频".into());
    }
    // Ogg Opus 的时间戳始终以 48 kHz 计数，尾包补零，由末页标记裁掉编码延迟。
    let end = u64::from(wav.duration()) * u64::from(scale) + u64::from(skip);
    let mut pcm = vec![0i16; rate as usize / 50 * channels];
    let mut buf = [0; 4000];
    let mut samples = wav.samples::<i16>();
    for i in 1..=end.div_ceil(960) {
        for s in &mut pcm {
            *s = samples.next().transpose()?.unwrap_or(0)
        }
        let n = encoder.encode(&pcm, &mut buf)?;
        let pos = (960 * i).min(end);
        stream.write_packet(
            buf[..n].into(),
            serial,
            if pos == end {
                EndStream
            } else if i % 50 == 0 {
                EndPage
            } else {
                NormalPacket
            },
            pos,
        )?;
    }
    stream.into_inner().flush()?;
    Ok(())
}
