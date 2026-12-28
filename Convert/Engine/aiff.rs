use super::{BufReader, BufWriter, File, Path, Result, Write};
use hound::{SampleFormat, WavReader, WavSpec, WavWriter};
use std::io::{Read, Seek, SeekFrom};

fn validate(spec: WavSpec) -> Result<()> {
    if !matches!(spec.bits_per_sample, 8 | 16 | 24 | 32)
        || spec.sample_format != SampleFormat::Int
        || !(1..=8).contains(&spec.channels)
        || !(1..=768000).contains(&spec.sample_rate)
    {
        return Err("AIFF 仅支持 1–8 声道、8/16/24/32 位整数 PCM".into());
    }
    Ok(())
}

pub fn read(src: &Path, dst: &Path) -> Result<()> {
    let mut input = BufReader::new(File::open(src)?);
    let mut header = [0; 12];
    input.read_exact(&mut header)?;
    let end = 8 + u64::from(u32::from_be_bytes(header[4..8].try_into()?));
    let compressed = &header[8..] == b"AIFC";
    if &header[..4] != b"FORM"
        || (!compressed && &header[8..] != b"AIFF")
        || end > input.get_ref().metadata()?.len()
    {
        return Err("无效 AIFF 文件头".into());
    }
    let mut comm = None;
    let mut data = None;
    while input.stream_position()? + 8 <= end {
        let mut chunk = [0; 8];
        input.read_exact(&mut chunk)?;
        let size = u64::from(u32::from_be_bytes(chunk[4..].try_into()?));
        let start = input.stream_position()?;
        if start + size > end {
            return Err("AIFF 块被截断".into());
        }
        match &chunk[..4] {
            b"COMM" => {
                let mut buf = [0; 22];
                let n = if compressed { 22 } else { 18 };
                if size < n as u64 {
                    return Err("COMM 过短".into());
                }
                input.read_exact(&mut buf[..n])?;
                let little = compressed && &buf[18..] == b"sowt";
                if compressed && !little && &buf[18..] != b"NONE" && &buf[18..] != b"twos" {
                    return Err("不支持该 AIFC 编码".into());
                }
                // 80 位扩展浮点数的尾数显式包含最高有效位。
                let exp = u16::from_be_bytes(buf[8..10].try_into()?);
                let mantissa = u64::from_be_bytes(buf[10..18].try_into()?);
                if !(16383..=16402).contains(&exp) || mantissa >> 63 != 1 {
                    return Err("无效采样率".into());
                }
                let rate = mantissa as f64 * 2f64.powi(i32::from(exp) - 16383 - 63);
                let spec = WavSpec {
                    channels: u16::from_be_bytes(buf[..2].try_into()?),
                    bits_per_sample: u16::from_be_bytes(buf[6..8].try_into()?),
                    sample_rate: rate.round() as u32,
                    sample_format: SampleFormat::Int,
                };
                validate(spec)?;
                comm = Some((spec, u32::from_be_bytes(buf[2..6].try_into()?), little));
            }
            b"SSND" if size >= 8 => {
                let mut bytes = [0; 4];
                input.read_exact(&mut bytes)?;
                let skip = 8 + u64::from(u32::from_be_bytes(bytes));
                if skip > size {
                    return Err("无效音频偏移".into());
                }
                data = Some((start + skip, size - skip));
            }
            _ => (),
        }
        if comm.is_some() && data.is_some() {
            break;
        }
        input.seek(SeekFrom::Start(start + size + size % 2))?;
    }
    let (spec, frames, little) = comm.ok_or("缺少 COMM")?;
    let (start, size) = data.ok_or("缺少 SSND")?;
    let bytes = usize::from(spec.bits_per_sample / 8);
    let samples = u64::from(frames) * u64::from(spec.channels);
    if frames == 0 || samples * bytes as u64 > size.min(u64::from(u32::MAX) - 128) {
        return Err("音频长度无效".into());
    }
    input.seek(SeekFrom::Start(start))?;
    let mut out = WavWriter::create(dst, spec)?;
    for _ in 0..samples {
        let mut sample = [0; 4];
        input.read_exact(&mut sample[..bytes])?;
        if little {
            sample[..bytes].reverse()
        }
        out.write_sample(i32::from_be_bytes(sample) >> (32 - spec.bits_per_sample))?;
    }
    out.finalize()?;
    Ok(())
}

pub fn write(src: &Path, dst: &Path) -> Result<()> {
    let mut wav = WavReader::open(src)?;
    let spec = wav.spec();
    validate(spec)?;
    let bytes = usize::from(spec.bits_per_sample / 8);
    let size = wav
        .len()
        .checked_mul(bytes as u32)
        .filter(|&n| n > 0 && n < u32::MAX - 48)
        .ok_or("音频长度无效")?;
    let mut out = BufWriter::new(File::create(dst)?);
    out.write_all(b"FORM")?;
    out.write_all(&(46 + size + size % 2).to_be_bytes())?;
    out.write_all(b"AIFFCOMM\0\0\0\x12")?;
    out.write_all(&spec.channels.to_be_bytes())?;
    out.write_all(&wav.duration().to_be_bytes())?;
    out.write_all(&spec.bits_per_sample.to_be_bytes())?;
    let exp = spec.sample_rate.ilog2();
    out.write_all(&(16383 + exp as u16).to_be_bytes())?;
    out.write_all(&(u64::from(spec.sample_rate) << (63 - exp)).to_be_bytes())?;
    out.write_all(b"SSND")?;
    out.write_all(&(size + 8).to_be_bytes())?;
    out.write_all(&[0; 8])?;
    for v in wav.samples::<i32>() {
        out.write_all(&v?.to_be_bytes()[4 - bytes..])?
    }
    if size % 2 == 1 {
        out.write_all(&[0])?
    }
    out.flush()?;
    Ok(())
}
