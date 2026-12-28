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

fn concurrency() -> usize {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessAffinityMask};
    let available = thread::available_parallelism().map_or(1, usize::from);
    // Windows 的处理器计数可能忽略进程亲和性。只在取得有效掩码时进一步限制并发。
    let (mut process, mut system) = (0, 0);
    if unsafe { GetProcessAffinityMask(GetCurrentProcess(), &mut process, &mut system) } != 0
        && process != 0
    {
        available.min(process.count_ones() as usize)
    } else {
        available
    }
}

// 压缩器只在所属线程使用。单块直接写出压缩结果，并行时才回填到交付的向量中。
struct Compressor {
    handle: COMPRESSOR_HANDLE,
    buffer: Vec<u8>,
}
impl Drop for Compressor {
    fn drop(&mut self) {
        unsafe {
            CloseCompressor(self.handle);
        }
    }
}
impl Compressor {
    fn new() -> io::Result<Self> {
        let mut handle = null_mut();
        if unsafe { CreateCompressor(COMPRESS_ALGORITHM_XPRESS, null(), &mut handle) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            handle,
            buffer: vec![0; MAX * 2],
        })
    }
    fn pack(&mut self, raw: &[u8]) -> io::Result<Option<&[u8]>> {
        let size = raw.len();
        if size == 0 {
            return Ok(None);
        }
        if size > MAX {
            return Err(invalid());
        }
        let mut n = 0;
        // 输入和输出不重叠。无法缩小或超过解压比例限制的块按原样写出。
        if unsafe {
            Compress(
                self.handle,
                raw.as_ptr().cast(),
                size,
                self.buffer.as_mut_ptr().cast(),
                self.buffer.len(),
                &mut n,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        if n < size && n >= size.div_ceil(256) {
            Ok(Some(&self.buffer[..n]))
        } else {
            Ok(None)
        }
    }
}

#[derive(Default)]
pub(super) struct Encoder {
    crc: crc32fast::Hasher,
}
impl Encoder {
    pub(super) fn write(&mut self, out: &mut impl Write, data: &[u8]) -> io::Result<()> {
        self.crc.update(data);
        out.write_all(data)
    }
    fn block(&mut self, out: &mut impl Write, size: usize, data: &[u8]) -> io::Result<()> {
        if size == 0 {
            return Ok(());
        }
        let mut header = [0; 8];
        header[..4].copy_from_slice(&(size as u32).to_le_bytes());
        header[4..].copy_from_slice(&(data.len() as u32).to_le_bytes());
        self.write(out, &header)?;
        self.write(out, data)
    }

    pub(super) fn records(
        &mut self,
        out: &mut impl Write,
        estimated_bytes: usize,
        produce: impl FnOnce(&mut dyn FnMut(&mut Vec<u8>) -> io::Result<()>) -> io::Result<()>,
    ) -> io::Result<()> {
        let blocks = estimated_bytes.div_ceil(BLOCK);
        let lanes = if blocks <= 1 {
            0
        } else {
            blocks.min(match concurrency() {
                12.. => 7,
                8.. => 6,
                6.. => 5,
                n @ 2.. => n.min(4),
                _ => 0,
            })
        };
        if lanes == 0 {
            let mut c = Compressor::new()?;
            return produce(&mut |raw| self.block(out, raw.len(), c.pack(raw)?.unwrap_or(raw)));
        }
        // 每路最多一个未写出的块。主线程按提交顺序写块头、内容和校验，回收原向量。
        thread::scope(|scope| {
            let mut jobs = std::collections::VecDeque::with_capacity(lanes);
            for _ in 0..lanes {
                let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(1);
                let (send, done) = mpsc::sync_channel(1);
                jobs.push_back((tx, done));
                thread::Builder::new().spawn_scoped(scope, move || {
                    let mut compressor = Compressor::new();
                    for mut raw in rx {
                        let result = match compressor {
                            Ok(ref mut c) => c.pack(&raw).map(|packed| {
                                let size = raw.len();
                                if let Some(data) = packed {
                                    raw.clear();
                                    raw.extend_from_slice(data);
                                }
                                (size, raw)
                            }),
                            Err(e) => {
                                let _ = send.send(Err(e));
                                break;
                            }
                        };
                        if send.send(result).is_err() {
                            break;
                        }
                    }
                })?;
            }
            let mut take = |rx: &mpsc::Receiver<io::Result<(usize, Vec<u8>)>>| {
                let (size, data) = rx.recv().map_err(|_| invalid())??;
                self.block(out, size, &data)?;
                Ok::<_, io::Error>(data)
            };
            // 队首是下一条空闲通道，全部用满后则是最早提交的一块。
            let mut remaining = lanes;
            produce(&mut |buf| {
                if buf.is_empty() {
                    return Ok(());
                }
                let (tx, done) = &jobs[0];
                let spare = if remaining == 0 {
                    take(done)?
                } else {
                    remaining -= 1;
                    Vec::with_capacity(MAX)
                };
                tx.send(std::mem::replace(buf, spare))
                    .map_err(|_| invalid())?;
                jobs.rotate_left(1);
                Ok(())
            })?;
            // 若总块数少于通道数，队首仍有未接过任务的线程。
            for (_, done) in jobs.into_iter().skip(remaining) {
                take(&done)?;
            }
            Ok(())
        })
    }
    pub(super) fn finish(self, out: &mut impl Write) -> io::Result<()> {
        out.write_all(&self.crc.finalize().to_le_bytes())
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
    lanes: usize,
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
        // 零路在当前线程完成。单路只把解压交给工作线程。大卷可按块并行解析文件。
        // 启动时两个卷可能同时恢复，因此按可用处理器数限制每个卷的线程数。
        let lanes = if parts.len() <= 1 {
            0
        } else {
            match concurrency() {
                8.. if parts.len() >= 16 => 4,
                4.. if parts.len() >= 5 => 3,
                3.. => 2,
                2 => 1,
                _ => 0,
            }
        };
        Ok(Self {
            bytes,
            parts,
            lanes,
        })
    }
    pub(super) fn parallel(&self) -> bool {
        self.lanes > 1
    }
    // 解压线程只处理独立块。缓冲区和解析状态随块一起交付，调用线程按原顺序回收。
    pub(super) fn visit<T: Default + Send>(
        self,
        prepare: impl Fn(&[u8], &mut T) -> io::Result<()> + Sync,
        mut consume: impl FnMut(&[u8], &mut T) -> io::Result<()>,
    ) -> io::Result<()> {
        if self.parts.is_empty() {
            return Ok(());
        }
        if self.lanes == 0 {
            let mut decoder = Decoder::new()?;
            let mut buffer = Vec::new();
            let mut state = T::default();
            for (size, data) in self.parts {
                let bytes = if size == data.len() {
                    data
                } else {
                    if size > buffer.len() {
                        buffer = vec![0; size];
                    }
                    decoder.unpack(data, &mut buffer[..size])?;
                    &buffer[..size]
                };
                prepare(bytes, &mut state)?;
                consume(bytes, &mut state)?;
            }
            return Ok(());
        }
        let lanes = self.lanes;
        thread::scope(|scope| {
            let mut channels = Vec::with_capacity(lanes);
            let mut jobs = Vec::with_capacity(lanes);
            for lane in 0..lanes {
                let parts = self.parts.iter().skip(lane).step_by(lanes);
                let (tx, rx) = mpsc::sync_channel(1);
                let (recycle, spare) = mpsc::channel::<(Vec<u8>, T)>();
                let prepare = &prepare;
                channels.push((rx, recycle));
                jobs.push(thread::Builder::new().spawn_scoped(
                    scope,
                    move || -> io::Result<()> {
                        let mut decoder = Decoder::new()?;
                        let mut dst = vec![0; MAX];
                        let mut parsed = T::default();
                        let count = parts.len();
                        for (index, &(raw, data)) in parts.enumerate() {
                            decoder.unpack(data, &mut dst[..raw])?;
                            prepare(&dst[..raw], &mut parsed)?;
                            if tx.send((dst, raw, parsed)).is_err() || index + 1 == count {
                                break;
                            }
                            // 并行解析时各路只保留一块。单路解压时允许提前解压下一块。
                            if lanes > 1 {
                                let Ok(block) = spare.recv() else {
                                    break;
                                };
                                (dst, parsed) = block;
                            } else {
                                (dst, parsed) = spare
                                    .try_recv()
                                    .unwrap_or_else(|_| (vec![0; MAX], T::default()));
                            }
                        }
                        Ok(())
                    },
                )?);
            }
            for i in 0..self.parts.len() {
                let lane = i % lanes;
                let (rx, recycle) = &channels[lane];
                let Ok((buf, n, mut parsed)) = rx.recv() else {
                    // 线程提前退出时保留解压或解析的原始错误。
                    jobs.swap_remove(lane).join().map_err(|_| invalid())??;
                    return Err(invalid());
                };
                consume(&buf[..n], &mut parsed)?;
                let _ = recycle.send((buf, parsed));
            }
            for job in jobs {
                job.join().map_err(|_| invalid())??;
            }
            Ok(())
        })
    }
}

#[test]
fn parallel_blocks_preserve_order_and_propagate_errors() {
    // 强制使用三路，覆盖低核机器上通常不会走到的回收和提前退出。
    let data: Vec<_> = (0u8..13).map(|i| [i; 32]).collect();
    let blocks = || Blocks {
        bytes: data.len() * 32,
        parts: data
            .iter()
            .map(|part| (part.len(), part.as_slice()))
            .collect(),
        lanes: 3,
    };
    for worker in [true, false] {
        let mut received = Vec::new();
        let err = blocks()
            .visit(
                |raw, value: &mut u8| {
                    if worker && raw[0] == 7 {
                        return Err(io::ErrorKind::UnexpectedEof.into());
                    }
                    *value = raw[0];
                    Ok(())
                },
                |raw, value| {
                    if !worker && raw[0] == 7 {
                        return Err(io::ErrorKind::Interrupted.into());
                    }
                    assert_eq!(raw[0], *value);
                    received.push(*value);
                    Ok(())
                },
            )
            .unwrap_err();
        assert_eq!(received, (0..7).collect::<Vec<_>>());
        assert_eq!(
            err.kind(),
            if worker {
                io::ErrorKind::UnexpectedEof
            } else {
                io::ErrorKind::Interrupted
            }
        );
    }
}
