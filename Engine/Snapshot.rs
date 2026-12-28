use super::invalid;
use std::{
    io::{self, Write},
    ptr::{null, null_mut},
    sync::mpsc,
    thread,
};
use windows_sys::Win32::Storage::Compression::*;

// ZZIDX004 在压缩块后增加未完成目录清单，沿用 52 字节卷头。每块独立，记录不可跨块。
// 块头为两个小端 u32，依次记录原始和存储字节数。长度相等表示原样存储。
pub(super) const MAGIC: &[u8; 8] = b"ZZIDX004";
pub(super) const BLOCK: usize = 1024 * 1024;
pub(super) const MAX: usize = BLOCK + super::Name::MAX + 36;

pub(super) struct Encoder {
    handle: COMPRESSOR_HANDLE,
    buffer: Vec<u8>,
    crc: crc32fast::Hasher,
}
impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe {
            CloseCompressor(self.handle);
        }
    }
}
impl Encoder {
    pub(super) fn new() -> io::Result<Self> {
        let mut handle = null_mut();
        if unsafe { CreateCompressor(COMPRESS_ALGORITHM_XPRESS, null(), &mut handle) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            handle,
            buffer: vec![0; MAX * 2],
            crc: crc32fast::Hasher::new(),
        })
    }
    pub(super) fn write(&mut self, out: &mut impl Write, data: &[u8]) -> io::Result<()> {
        self.crc.update(data);
        out.write_all(data)
    }
    pub(super) fn block(&mut self, out: &mut impl Write, raw: &[u8]) -> io::Result<()> {
        if raw.is_empty() {
            return Ok(());
        }
        if raw.len() > MAX {
            return Err(invalid());
        }
        let mut n = 0;
        // 输入与输出不重叠，编码器和缓冲区只在当前线程复用。
        if unsafe {
            Compress(
                self.handle,
                raw.as_ptr().cast(),
                raw.len(),
                self.buffer.as_mut_ptr().cast(),
                self.buffer.len(),
                &mut n,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let payload = if n < raw.len() && n >= raw.len().div_ceil(256) {
            &self.buffer[..n]
        } else {
            raw
        };
        let mut header = [0; 8];
        header[..4].copy_from_slice(&(raw.len() as u32).to_le_bytes());
        header[4..].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        self.crc.update(&header);
        self.crc.update(payload);
        out.write_all(&header)?;
        out.write_all(payload)
    }
    pub(super) fn finish(mut self, out: &mut impl Write) -> io::Result<()> {
        let crc = std::mem::take(&mut self.crc).finalize();
        out.write_all(&crc.to_le_bytes())
    }
}

struct Decoder(DECOMPRESSOR_HANDLE);
impl Drop for Decoder {
    fn drop(&mut self) {
        unsafe {
            CloseDecompressor(self.0);
        }
    }
}
impl Decoder {
    fn new() -> io::Result<Self> {
        let mut h = null_mut();
        if unsafe { CreateDecompressor(COMPRESS_ALGORITHM_XPRESS, null(), &mut h) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(h))
    }
    fn unpack(&mut self, packed: &[u8], dst: &mut [u8]) -> io::Result<()> {
        if packed.len() == dst.len() {
            dst.copy_from_slice(packed);
            return Ok(());
        }
        let mut n = 0;
        let ok = unsafe {
            Decompress(
                self.0,
                packed.as_ptr().cast(),
                packed.len(),
                dst.as_mut_ptr().cast(),
                dst.len(),
                &mut n,
            )
        };
        if ok == 0 || n != dst.len() {
            return Err(invalid());
        }
        Ok(())
    }
}

pub(super) struct Blocks<'a> {
    pub(super) bytes: usize,
    parts: Vec<(usize, &'a [u8])>,
}
impl<'a> Blocks<'a> {
    pub(super) fn read(mut input: &'a [u8]) -> io::Result<Self> {
        let mut parts = Vec::new();
        let mut bytes = 0usize;
        while !input.is_empty() {
            let raw = u32::from_le_bytes(super::number(input, 0)?) as usize;
            let len = u32::from_le_bytes(super::number(input, 4)?) as usize;
            if !(21..=MAX).contains(&raw) || len > raw || len < raw.div_ceil(256) {
                return Err(invalid());
            }
            let data = input.get(8..8 + len).ok_or_else(invalid)?;
            input = &input[8 + len..];
            if !input.is_empty() && raw < BLOCK {
                return Err(invalid());
            }
            bytes = bytes.checked_add(raw).ok_or_else(invalid)?;
            parts.push((raw, data));
        }
        Ok(Self { bytes, parts })
    }
    // 大卷交错解压，按原块顺序交付建表。每路最多预读一块，避免分配整卷解压副本。
    pub(super) fn visit(self, mut consume: impl FnMut(&[u8]) -> io::Result<()>) -> io::Result<()> {
        let lanes = if self.parts.len() >= 16
            && thread::available_parallelism().is_ok_and(|n| n.get() >= 8)
        {
            2
        } else {
            1
        };
        thread::scope(|scope| {
            let mut channels = Vec::new();
            let mut jobs = Vec::new();
            for lane in 0..lanes {
                let parts = self.parts.iter().skip(lane).step_by(lanes);
                let (tx, rx) = mpsc::sync_channel(1);
                let (recycle, spare) = mpsc::channel::<Vec<u8>>();
                channels.push((rx, recycle));
                jobs.push(thread::Builder::new().spawn_scoped(
                    scope,
                    move || -> io::Result<()> {
                        let mut decoder = Decoder::new()?;
                        for &(raw, data) in parts {
                            let mut dst = spare.try_recv().unwrap_or_else(|_| vec![0; MAX]);
                            decoder.unpack(data, &mut dst[..raw])?;
                            if tx.send((dst, raw)).is_err() {
                                break;
                            }
                        }
                        Ok(())
                    },
                )?);
            }
            for i in 0..self.parts.len() {
                let (rx, recycle) = &channels[i % lanes];
                let (buf, n) = rx.recv().map_err(|_| invalid())?;
                consume(&buf[..n])?;
                let _ = recycle.send(buf);
            }
            for job in jobs {
                job.join().map_err(|_| invalid())??;
            }
            Ok(())
        })
    }
}
