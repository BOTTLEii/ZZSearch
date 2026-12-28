#[path = "Cache.rs"]
pub mod cache;
#[path = "Catalog.rs"]
mod catalog;
#[path = "Pipe.rs"]
pub mod pipe;
#[path = "Query.rs"]
mod query;
#[path = "Scope.rs"]
mod scope;
#[path = "Watch.rs"]
mod watch;
use memchr::memmem::Finder;
use query::Query;
use std::{
    collections::HashMap,
    fs::{self, File},
    io,
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::PathBuf,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives},
    System::{Ioctl::*, IO::DeviceIoControl},
};

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "卷记录无效或日志已失效，请刷新")
}
// 匹配和权限核验复用 Windows 工作线程，所有回调结束后才能返回。
fn run_workers(lanes: usize, run: impl Fn() -> io::Result<()> + Sync) -> io::Result<()> {
    use windows_sys::Win32::System::Threading::{
        CloseThreadpoolWork, CreateThreadpoolWork, SubmitThreadpoolWork,
        WaitForThreadpoolWorkCallbacks, PTP_CALLBACK_INSTANCE, PTP_WORK,
    };
    struct Batch<'a> {
        run: &'a (dyn Fn() -> io::Result<()> + Sync),
        error: std::sync::Mutex<Option<io::Error>>,
    }
    unsafe extern "system" fn check(
        _: PTP_CALLBACK_INSTANCE,
        context: *mut std::ffi::c_void,
        _: PTP_WORK,
    ) {
        // 提交方在所有回调退出后才释放共享借用，回调不把指针传给其他线程。
        let batch = unsafe { &*context.cast::<Batch<'_>>() };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(batch.run))
            .unwrap_or_else(|_| Err(invalid()));
        if let Err(error) = result {
            *batch.error.lock().unwrap() = Some(error);
        }
    }
    let batch = Batch {
        run: &run,
        error: std::sync::Mutex::new(None),
    };
    let ptr = std::ptr::from_ref(&batch).cast_mut().cast();
    // 提交与等待之间不执行可能提前返回的 Rust 操作，等待时不取消排队的回调。
    unsafe {
        let work = CreateThreadpoolWork(Some(check), ptr, std::ptr::null());
        if work == 0 {
            return Err(io::Error::last_os_error());
        }
        for _ in 0..lanes {
            SubmitThreadpoolWork(work);
        }
        WaitForThreadpoolWorkCallbacks(work, 0);
        CloseThreadpoolWork(work);
    }
    batch
        .error
        .into_inner()
        .map_err(|_| invalid())?
        .map_or(Ok(()), Err)
}

// 专用线程只接收查询分块和短批核验。闲时休眠，限制同时参与的逻辑处理器数量。
fn interactive_team() -> Option<&'static rayon_core::ThreadPool> {
    use rayon_core::{ThreadPool, ThreadPoolBuilder};
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
    };
    static TEAM: std::sync::OnceLock<Option<ThreadPool>> = std::sync::OnceLock::new();
    TEAM.get_or_init(|| {
        let size = std::thread::available_parallelism().map_or(0, |n| (n.get() / 3).min(5));
        if size < 2 {
            return None;
        }
        ThreadPoolBuilder::new()
            .num_threads(size)
            .thread_name(|_| "ZZSearch-Compute".into())
            .start_handler(|_| {
                // 仅提升专用计算线程一级。设置失败时保留普通调度，不改变进程和系统线程池。
                if unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL) }
                    == 0
                {
                    eprintln!("计算线程使用默认优先级：{}", io::Error::last_os_error());
                }
            })
            .build()
            .map_err(|e| eprintln!("使用系统工作线程：{e}"))
            .ok()
    })
    .as_ref()
}

fn run_interactive(lanes: usize, run: impl Fn() -> io::Result<()> + Sync) -> io::Result<()> {
    if lanes == 0 {
        return Ok(());
    }
    let Some(team) = interactive_team() else {
        return run_workers(lanes, run);
    };
    let error = std::sync::Mutex::new(None);
    // 外层等待所有任务归还借用。单路错误不能中止其他线程的清理或调用者令牌恢复。
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        team.in_place_scope(|scope| {
            for _ in 0..lanes.min(team.current_num_threads()) {
                scope.spawn(|_| {
                    if let Err(e) = run() {
                        *error.lock().unwrap() = Some(e);
                    }
                });
            }
        });
    }))
    .map_err(|_| invalid())?;
    error
        .into_inner()
        .map_err(|_| invalid())?
        .map_or(Ok(()), Err)
}

fn distribute<T>(
    workers: usize,
    items: impl ExactSizeIterator<Item = T> + Send,
    job: impl Fn(T) + Sync,
) -> io::Result<()> {
    split_work(workers, items, job, false)
}

fn compute<T>(
    workers: usize,
    items: impl ExactSizeIterator<Item = T> + Send,
    job: impl Fn(T) + Sync,
) -> io::Result<()> {
    split_work(workers, items, job, true)
}

fn split_work<T>(
    workers: usize,
    items: impl ExactSizeIterator<Item = T> + Send,
    job: impl Fn(T) + Sync,
    interactive: bool,
) -> io::Result<()> {
    if workers <= 1 || items.len() < 2 {
        items.for_each(job);
        return Ok(());
    }
    let lanes = workers.min(items.len());
    let work = std::sync::Mutex::new(items);
    let run = || loop {
        let Some(item) = work.lock().map_err(|_| invalid())?.next() else {
            return Ok(());
        };
        job(item);
    };
    if interactive {
        run_interactive(lanes, run)
    } else {
        run_workers(lanes, run)
    }
}

fn locked(error: &io::Error) -> bool {
    use windows_sys::Win32::Foundation::{ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION};
    matches!(
        error.raw_os_error().map(|code| code as u32),
        Some(ERROR_LOCK_VIOLATION | ERROR_SHARING_VIOLATION)
    )
}
fn number<const N: usize>(b: &[u8], i: usize) -> io::Result<[u8; N]> {
    b.get(i..i + N)
        .and_then(|a| a.try_into().ok())
        .ok_or_else(invalid)
}
fn u64at(b: &[u8], i: usize) -> io::Result<u64> {
    Ok(u64::from_le_bytes(number(b, i)?))
}
fn control<'a>(file: &File, code: u32, input: &[u8], output: &'a mut [u8]) -> io::Result<&'a [u8]> {
    let mut count = 0;
    // 同步调用，输入和输出缓冲区在返回前一直有效。
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            code,
            if input.is_empty() {
                std::ptr::null()
            } else {
                input.as_ptr().cast()
            },
            input.len() as u32,
            output.as_mut_ptr().cast(),
            output.len() as u32,
            &mut count,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    output.get(..count as usize).ok_or_else(invalid)
}
fn open(letter: char) -> io::Result<File> {
    File::options()
        .read(true)
        .share_mode(7)
        .open(format!(r"\\.\{letter}:"))
}
fn journal(f: &File) -> io::Result<(u64, u64, u64)> {
    let mut buf = [0; 128];
    let b = control(f, FSCTL_QUERY_USN_JOURNAL, &[], &mut buf)?;
    Ok((u64at(b, 0)?, u64at(b, 8)?.max(u64at(b, 24)?), u64at(b, 16)?))
}
fn check_cursor((id, pos): (u64, u64), (now, first, end): (u64, u64, u64)) -> io::Result<()> {
    if id != now || pos < first || pos > end {
        return Err(invalid());
    }
    Ok(())
}
struct Node {
    parent: u64,
    name: Box<str>,
}
// 名称集中保留一份 UTF-8 原文。低 15 位是字节数，另两位分别标记需要折叠及包含非 ASCII 字符。
#[derive(Clone, Copy, Default)]
struct Name(u64);
impl Name {
    const MAX: usize = 0x7fff;
    const POOL_LIMIT: usize = 1 << 47;
    fn rebase(&mut self, bytes: usize) {
        debug_assert!(self.offset() + bytes < Self::POOL_LIMIT);
        self.0 += (bytes as u64) << 17;
    }
    fn push(pool: &mut String, value: &str) -> Self {
        assert!(value.len() <= Self::MAX && pool.len() < Self::POOL_LIMIT);
        let non_ascii = !value.is_ascii();
        let fold = non_ascii
            && value
                .chars()
                .any(|c| !c.is_ascii() && c.to_lowercase().ne([c]));
        let bits = ((pool.len() as u64) << 17)
            | ((non_ascii as u64) << 16)
            | ((fold as u64) << 15)
            | value.len() as u64;
        // 大型快照回放超过预留空间时，限制单次扩容，避免新增少量名称使整个池翻倍。
        if pool.len() >= 1024 * 1024 && pool.capacity() - pool.len() < value.len() {
            pool.reserve_exact(pool.len() / 16);
        }
        pool.push_str(value);
        Self(bits)
    }
    // 仅展开会改变的非 ASCII 字符。调用方对 ASCII 继续按字节忽略大小写。
    #[inline]
    fn folded(self, pool: &str) -> std::borrow::Cow<'_, str> {
        let text = self.get(pool);
        if !self.needs_fold() {
            text.into()
        } else {
            text.chars()
                .flat_map(char::to_lowercase)
                .collect::<String>()
                .into()
        }
    }
    fn len(self) -> usize {
        self.0 as usize & Self::MAX
    }
    fn needs_fold(self) -> bool {
        self.0 & 0x8000 != 0
    }
    fn is_ascii(self) -> bool {
        self.0 & 0x10000 == 0
    }
    fn offset(self) -> usize {
        (self.0 >> 17) as usize
    }
    fn range(self) -> std::ops::Range<usize> {
        let start = self.offset();
        start..start + self.len()
    }
    fn get(self, pool: &str) -> &str {
        &pool[self.range()]
    }
}
struct Entry {
    parent: u64,
    name: Name,
}
// 仅保存分页期间失效的文件名引用，不复制路径或保留访问权。分两批轮换，限制长期驻留的开销。
#[derive(Default)]
struct PreviousPaths {
    recent: HashMap<u64, (Entry, u64)>,
    older: HashMap<u64, (Entry, u64)>,
}
impl Entry {
    fn new(pool: &mut String, node: Node) -> Self {
        Self {
            parent: node.parent,
            name: Name::push(pool, &node.name),
        }
    }
}

// 一次判断八个起点。只对需要忽略大小写的英文字母设置折叠位。
struct ByteMask {
    value: u64,
    fold: u64,
}
impl ByteMask {
    fn new(byte: u8, ignore_case: bool) -> Self {
        let fold = if ignore_case && byte.is_ascii_alphabetic() {
            0x20
        } else {
            0
        };
        Self {
            value: u64::from_le_bytes([byte | fold; 8]),
            fold: u64::from_le_bytes([fold; 8]),
        }
    }
    #[inline]
    fn candidates(&self, block: &[u8; 8]) -> u64 {
        let diff = (u64::from_le_bytes(*block) | self.fold) ^ self.value;
        // 零字节的最高位会置一。减法借位可能额外标记后续字节，不影响第一个位置。
        diff.wrapping_sub(0x0101_0101_0101_0101) & !diff & 0x8080_8080_8080_8080
    }
}

// 每个字节对应一位。ASCII 字母统一转小写，其他字节保持原值，UTF-8 多字节字符不受影响。
#[cfg(target_arch = "x86_64")]
struct BytePositions([std::arch::x86_64::__m256i; 2]);
#[cfg(target_arch = "x86_64")]
impl BytePositions {
    #[inline]
    #[target_feature(enable = "avx2")]
    fn load(bytes: &[u8; 64]) -> Self {
        use std::arch::x86_64::*;
        let fold = |x| {
            // 把 A..Z 平移到有符号字节的最小端，只需比较一次。
            let shifted = _mm256_add_epi8(x, _mm256_set1_epi8(i8::MIN.wrapping_sub(b'A' as i8)));
            let upper = _mm256_cmpgt_epi8(_mm256_set1_epi8(i8::MIN + 26), shifted);
            _mm256_or_si256(x, _mm256_and_si256(upper, _mm256_set1_epi8(32)))
        };
        // 按值转换，长度完全相同，任意位模式均有效，不要求名称池地址对齐。
        let raw = unsafe { std::mem::transmute::<[u8; 64], [__m256i; 2]>(*bytes) };
        Self(raw.map(fold))
    }
    #[inline]
    #[target_feature(enable = "avx2")]
    fn hits(&self, q: u8) -> u64 {
        use std::arch::x86_64::*;
        let hits =
            |x| _mm256_movemask_epi8(_mm256_cmpeq_epi8(x, _mm256_set1_epi8(q as i8))) as u32 as u64;
        hits(self.0[0]) | (hits(self.0[1]) << 32)
    }
}

struct Matcher {
    finder: Finder<'static>,
    #[cfg(target_arch = "x86_64")]
    short: bool,
    letter: Option<usize>,
    first: ByteMask,
    last: ByteMask,
}
// 各接口共用相同的有序分桶，游标高位保存等级，桶内保持稳定的卷和槽位顺序。
const PREFIX: usize = 3;
const CONTAINS: usize = 4;
const PHONETIC: usize = 5;
const EDIT: usize = 6;
const NEAR: usize = 7;
const DISTANT: usize = 8;
const RANKS: usize = DISTANT + 1;

impl Matcher {
    fn new(key: &str) -> Self {
        let key = key.as_bytes();
        let letter = key.iter().position(u8::is_ascii_lowercase);
        let mask =
            |byte: Option<&u8>| ByteMask::new(byte.copied().unwrap_or_default(), letter.is_some());
        Self {
            finder: Finder::new(key).into_owned(),
            #[cfg(target_arch = "x86_64")]
            short: !key.is_empty()
                && !key.iter().any(u8::is_ascii_uppercase)
                && std::arch::is_x86_feature_detected!("avx2"),
            first: mask(key.first()),
            last: mask(key.last()),
            letter,
        }
    }
    // 只在已检测到 AVX2 的机器上从同一个只读池借用完整块。末尾不足一块时回退。
    // 一个块可能跨过当前名称，所有匹配均须先按当前名称长度截断位图。
    #[cfg(target_arch = "x86_64")]
    #[inline]
    fn short_window<'a>(&self, name: Name, pool: &'a str) -> Option<&'a [u8; 64]> {
        if !self.short || name.len() > 64 {
            return None;
        }
        pool.as_bytes()[name.offset()..].first_chunk()
    }
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    fn short_rank(&self, name: &[u8], window: &[u8; 64]) -> Option<usize> {
        self.in_block(name, &BytePositions::load(window))
    }
    #[cfg(target_arch = "x86_64")]
    #[inline]
    #[target_feature(enable = "avx2")]
    fn in_block(&self, name: &[u8], block: &BytePositions) -> Option<usize> {
        let candidates = self.block_hits(name, block);
        if candidates == 0 {
            return None;
        }
        Some(self.rank_at(name, candidates.trailing_zeros() as usize))
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    fn short_hits(&self, name: &[u8], window: &[u8; 64]) -> u64 {
        self.block_hits(name, &BytePositions::load(window))
    }
    #[cfg(target_arch = "x86_64")]
    #[inline]
    #[target_feature(enable = "avx2")]
    fn block_hits(&self, name: &[u8], block: &BytePositions) -> u64 {
        debug_assert!(self.short);
        let key = self.finder.needle();
        let Some(span) = name.len().checked_sub(key.len()) else {
            return 0;
        };
        // 只保留能容纳完整查询词的起点，逐字节对齐求交集。
        let valid = u64::MAX >> (63 - span);
        let mut candidates = block.hits(key[0]) & valid;
        for (i, &q) in key.iter().enumerate().skip(1) {
            if candidates == 0 {
                return 0;
            }
            candidates &= block.hits(q) >> i;
        }
        candidates
    }

    // 只对非空的 ASCII 字面量使用。整词边界不满足时仍须尝试重叠的下一处。
    #[inline]
    fn any_position(&self, name: Name, pool: &str, accept: impl Fn(usize) -> bool) -> bool {
        debug_assert!(name.is_ascii() && !self.finder.needle().is_empty());
        let bytes = &pool.as_bytes()[name.range()];
        #[cfg(target_arch = "x86_64")]
        if let Some(window) = self.short_window(name, pool) {
            let mut hits = unsafe { self.short_hits(bytes, window) };
            while hits != 0 {
                if accept(hits.trailing_zeros() as usize) {
                    return true;
                }
                hits &= hits - 1;
            }
            return false;
        }
        let mut offset = 0;
        while let Some(pos) = self.find_bytes(&bytes[offset..]) {
            let at = offset + pos;
            if accept(at) {
                return true;
            }
            offset = at + 1;
        }
        false
    }

    #[inline]
    fn rank(&self, name: Name, pool: &str) -> Option<usize> {
        if name.needs_fold() {
            return self.rank_bytes(name.folded(pool).as_bytes());
        }
        let bytes = &pool.as_bytes()[name.range()];
        #[cfg(target_arch = "x86_64")]
        if let Some(window) = self.short_window(name, pool) {
            return unsafe { self.short_rank(bytes, window) };
        }
        self.rank_bytes(bytes)
    }
    #[inline]
    fn find_bytes(&self, bytes: &[u8]) -> Option<usize> {
        let key = self.finder.needle();
        let span = bytes.len().checked_sub(key.len())?;
        if span >= 7 && (key.len() == 1 || self.letter.is_some()) {
            let mut base = 0;
            let last = key.len() - 1;
            loop {
                let mut mask = self.first.candidates(bytes[base..].first_chunk()?);
                if last == 0 {
                    if mask != 0 {
                        return Some(base + mask.trailing_zeros() as usize / 8);
                    }
                } else {
                    // 只把首尾同时命中的位置送去完整比较，排除借位及中间字节不符的候选。
                    mask &= self.last.candidates(bytes[base + last..].first_chunk()?);
                    while mask != 0 {
                        let at = base + mask.trailing_zeros() as usize / 8;
                        if bytes[at..at + key.len()].eq_ignore_ascii_case(key) {
                            return Some(at);
                        }
                        mask &= mask - 1;
                    }
                }
                if base + 8 > span {
                    return None;
                }
                // 尾部不足八个起点时与前一组重叠，始终在名称范围内读取。
                base = (base + 8).min(span - 7);
            }
        }
        let pos = if let Some(i) = self.letter {
            // 首个英文字母定位候选起点，其余字节只在命中后比较。
            let c = key[i];
            let window = &bytes[i..=span + i];
            if key.len() == 1 {
                memchr::memchr2(c, c.to_ascii_uppercase(), window)?
            } else {
                memchr::memchr2_iter(c, c.to_ascii_uppercase(), window)
                    .find(|&p| bytes[p..p + key.len()].eq_ignore_ascii_case(key))?
            }
        } else if key.len() == 1 {
            memchr::memchr(key[0], bytes)?
        } else {
            self.finder.find(bytes)?
        };
        Some(pos)
    }
    #[inline]
    fn rank_bytes(&self, bytes: &[u8]) -> Option<usize> {
        let pos = self.find_bytes(bytes)?;
        Some(self.rank_at(bytes, pos))
    }
    #[inline]
    fn rank_at(&self, bytes: &[u8], pos: usize) -> usize {
        if pos != 0 {
            return CONTAINS;
        }
        let key = self.finder.needle();
        let tail = &bytes[key.len()..];
        if tail.is_empty() {
            0
        } else if tail.starts_with(b".") && tail.len() > 1 && !tail[1..].contains(&b'.') {
            if tail.eq_ignore_ascii_case(b".exe") || tail.eq_ignore_ascii_case(b".lnk") {
                1
            } else {
                2
            }
        } else {
            PREFIX
        }
    }
}
// 查询键的 56 位版本中，低 40 位标识路径，另外 16 位记录同一路径的属性变化。
const ROW_ID_MASK: u64 = (1 << 40) - 1;
fn new_revision() -> u64 {
    use std::cell::Cell;
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    // 各卷并行恢复时分段领取唯一版本号，避免每解码一条记录就争用同一计数器。
    thread_local! { static RANGE: Cell<(u64,u64)> = const { Cell::new((0,0)) }; }
    RANGE.with(|range| {
        let (mut n, mut end) = range.get();
        if n == end {
            n = NEXT.fetch_add(4096, Ordering::Relaxed);
            assert!(n + 4095 <= ROW_ID_MASK);
            end = n + 4096;
        }
        range.set((n + 1, end));
        n
    })
}
struct Row {
    revision: u64,
    node: Entry,
}
impl Row {
    fn attributes_changed(&mut self) {
        // 计数用尽时保守地让旧页失效，不能回绕复用旧属性或权限。
        self.revision += ROW_ID_MASK + 1;
        if self.revision >= 1 << 56 {
            self.revision = new_revision();
        }
    }
}
// 日志回放可能一次增加几万条记录。只对较大的常驻数组限制增长比例。
fn append_record<T>(rows: &mut Vec<T>, item: T) {
    if rows.len() >= 65536 && rows.len() == rows.capacity() {
        rows.reserve_exact(rows.len() / 16);
    }
    rows.push(item);
}
// 仅用于卷内文件号和内部槽号，不对路径、查询或其他外部字符串使用。
#[derive(Default)]
struct FileIdHasher(u64);
impl std::hash::Hasher for FileIdHasher {
    fn write_u32(&mut self, slot: u32) {
        self.write_u64(u64::from(slot));
    }
    fn write_u64(&mut self, id: u64) {
        // 混合高位序列号和低位记录号，使同一槽位重用后仍分布到不同桶。
        let n = (id ^ (id >> 32)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        self.0 = n ^ (n >> 32);
    }
    fn write(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.write_u64(self.0 ^ u64::from(*b));
        }
    }
    fn finish(&self) -> u64 {
        self.0
    }
}
type FileSlots = HashMap<u64, usize, std::hash::BuildHasherDefault<FileIdHasher>>;

// NTFS 编号低 48 位是记录号，高 16 位是复用序列。密集卷按记录号定位，
// 每项只存序列和行号。超出范围、同记录号的不同序列仍按完整编号查表。
#[derive(Default)]
struct FileRecords {
    dense: Vec<[u16; 3]>,
    used: usize,
    other: FileSlots,
}
impl FileRecords {
    fn record(id: u64) -> usize {
        (id & 0xffff_ffff_ffff) as usize
    }
    fn new(ids: impl ExactSizeIterator<Item = u64>) -> io::Result<Self> {
        let n = ids.len();
        let mut table = Self::default();
        // 容量取决于已验证的行数，不能让单个异常编号决定分配大小。
        if n >= 4096 {
            let limit = n.saturating_mul(5) / 2;
            let mut count = 0;
            let mut end = 0;
            for i in ids.map(Self::record).filter(|&i| i < limit) {
                count += 1;
                end = end.max(i + 1);
            }
            if count >= n - n / 10 {
                table.dense.try_reserve_exact(end).map_err(|_| invalid())?;
                table.dense.resize(end, [0; 3]);
                return Ok(table);
            }
        }
        Ok(table)
    }
    fn len(&self) -> usize {
        self.used + self.other.len()
    }
    // 初建按已读文件数限制扩展。过于稀疏的编号留在散列表，后续扩容也能按完整编号找回。
    fn grow_for_mft(&mut self, id: u64) -> io::Result<()> {
        let end = Self::record(id).saturating_add(1);
        if end > self.dense.len() && end <= self.len().max(4096).saturating_mul(5) / 2 {
            self.dense
                .try_reserve(end - self.dense.len())
                .map_err(|_| invalid())?;
            self.dense.resize(end, [0; 3]);
        }
        Ok(())
    }
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn unpack([low, high, _]: [u16; 3]) -> Option<usize> {
        ((low as usize) | ((high as usize) << 16)).checked_sub(1)
    }
    fn get(&self, id: u64) -> Option<usize> {
        if let Some(&item) = self.dense.get(Self::record(id)) {
            if item[2] == (id >> 48) as u16 {
                if let Some(slot) = Self::unpack(item) {
                    return Some(slot);
                }
            }
        }
        self.other.get(&id).copied()
    }
    fn item(slot: usize, sequence: u16) -> [u16; 3] {
        debug_assert!(slot < u32::MAX as usize);
        let value = slot + 1;
        [value as u16, (value >> 16) as u16, sequence]
    }
    // 固定容量表按行装载。相同编号只保留第一个槽位，其他名称交给调用方登记。
    fn insert_initial(&mut self, id: u64, slot: usize) -> Option<usize> {
        if let Some(item) = self.dense.get_mut(Self::record(id)) {
            let sequence = (id >> 48) as u16;
            match Self::unpack(*item) {
                Some(first) if item[2] == sequence => return Some(first),
                None if slot < u32::MAX as usize => {
                    *item = Self::item(slot, sequence);
                    self.used += 1;
                    return None;
                }
                _ => {}
            }
        }
        use std::collections::hash_map::Entry;
        match self.other.entry(id) {
            Entry::Occupied(item) => Some(*item.get()),
            Entry::Vacant(item) => {
                item.insert(slot);
                None
            }
        }
    }
    fn insert(&mut self, id: u64, slot: usize) {
        // 零值表示空记录，无法无损编码的行号保留在表外。
        if slot >= u32::MAX as usize {
            self.remove(id);
            self.other.insert(id, slot);
            return;
        }
        if let Some(item) = self.dense.get_mut(Self::record(id)) {
            let sequence = (id >> 48) as u16;
            let empty = Self::unpack(*item).is_none();
            if empty || item[2] == sequence {
                if empty {
                    self.other.remove(&id);
                    self.used += 1;
                }
                *item = Self::item(slot, sequence);
                return;
            }
        }
        self.other.insert(id, slot);
    }
    fn remove(&mut self, id: u64) -> Option<usize> {
        if let Some(item) = self.dense.get_mut(Self::record(id)) {
            if item[2] == (id >> 48) as u16 {
                if let Some(slot) = Self::unpack(*item) {
                    *item = [0; 3];
                    self.used -= 1;
                    return Some(slot);
                }
            }
        }
        self.other.remove(&id)
    }
    fn iter(&self) -> impl Iterator<Item = (u64, usize)> + '_ {
        self.dense
            .iter()
            .enumerate()
            .filter_map(|(i, &item)| {
                Some((i as u64 | ((item[2] as u64) << 48), Self::unpack(item)?))
            })
            .chain(self.other.iter().map(|(&id, &i)| (id, i)))
    }
}

// 每次装载分配独立代号。换盘、重新读取快照或改变索引范围都可能保留相同的日志位置和行数。
struct Generation(u64);
impl Default for Generation {
    fn default() -> Self {
        Self(new_revision())
    }
}

#[derive(Default)]
struct Volume {
    generation: Generation,
    location_changes: std::sync::OnceLock<query::LocationChanges>,
    previous: std::sync::OnceLock<PreviousPaths>,
    letter: char,
    catalog: catalog::Catalog,
    mask: Option<scope::Mask>,
    changed_dirs: Vec<u64>,
    security_dirs: Vec<u64>,
    dirs: FileSlots,
    folders: Vec<Row>,
    free_dirs: Vec<usize>,
    rows: Vec<Row>,
    slots: FileRecords,
    names: String,
    cursor: Option<(u64, u64)>,
    // 只由普通扫描的活动监听器赋值。快照恢复、重建和监听失效时禁止跨查询复用权限。
    scan_access: u64,
    // 普通扫描遇到共享冲突时只暂存目录槽位和路径版本，不写入快照。
    scan_locked: std::collections::VecDeque<(Instant, u64, u64)>,
    scan_links: watch::ScanLinks,
    skipped: usize,
    mode: String,
    save_error: String,
    dead: usize,
    free: Vec<usize>,
}
impl Volume {
    fn is_scan(&self) -> bool {
        self.cursor.is_none() && self.slots.is_empty() && self.catalog.complete
    }
    fn parent_version(&self, parent: u64) -> Option<u64> {
        if parent & 0xffff_ffff_ffff == 5 {
            return Some(0);
        }
        Some(self.folders[*self.dirs.get(&parent)?].revision & ROW_ID_MASK)
    }
    fn remember_path(&mut self, slot: usize) {
        if self.previous.get().is_none() {
            return;
        }
        let row = &self.rows[slot];
        let Some(version) = self.parent_version(row.node.parent) else {
            return;
        };
        let paths = self.previous.get_mut().unwrap();
        if paths.recent.len() >= 8192 {
            paths.older.clear();
            std::mem::swap(&mut paths.older, &mut paths.recent);
        }
        let entry = Entry {
            parent: row.node.parent,
            name: row.node.name,
        };
        paths
            .recent
            .insert(row.revision & ROW_ID_MASK, (entry, version));
    }
    fn previous_path(&self, revision: u64) -> Option<&Entry> {
        let paths = self.previous.get()?;
        let id = revision & ROW_ID_MASK;
        let (entry, version) = paths.recent.get(&id).or_else(|| paths.older.get(&id))?;
        (self.parent_version(entry.parent)? == *version).then_some(entry)
    }
    fn directory(&self, id: u64) -> Option<&Entry> {
        Some(&self.folders[*self.dirs.get(&id)?].node)
    }
    fn row(&self, slot: u32) -> Option<&Row> {
        if slot & FOLDER != 0 {
            self.folders.get((slot ^ FOLDER) as usize)
        } else {
            self.rows.get(slot as usize)
        }
    }
    fn put_dir(&mut self, id: u64, node: Node) {
        self.put_dir_name(id, node.parent, &node.name);
    }
    fn put_dir_name(&mut self, id: u64, parent: u64, name: &str) {
        let row = Row {
            node: Entry {
                parent,
                name: Name::push(&mut self.names, name),
            },
            revision: new_revision(),
        };
        if let Some(&slot) = self.dirs.get(&id) {
            self.dead += self.folders[slot].node.name.len();
            self.folders[slot] = row;
        } else if let Some(slot) = self.free_dirs.pop() {
            self.folders[slot] = row;
            self.dirs.insert(id, slot);
        } else {
            self.dirs.insert(id, self.folders.len());
            append_record(&mut self.folders, row);
        }
        if self.location_changes.get().is_some() || self.mask.is_some() {
            let slot = self.dirs[&id];
            self.directory_changed(slot);
            if let Some(mask) = &mut self.mask {
                mask.pending.push(slot);
            }
        }
    }
    fn put(&mut self, id: Option<u64>, node: Node) {
        self.put_name(id, node.parent, &node.name);
    }
    fn put_name(&mut self, id: Option<u64>, parent: u64, name: &str) {
        let row = Row {
            revision: new_revision(),
            node: Entry {
                parent,
                name: Name::push(&mut self.names, name),
            },
        };
        if let Some(id) = id {
            if let Some(slot) = self.slots.get(id) {
                self.remember_path(slot);
                self.dead += self.rows[slot].node.name.len();
                self.rows[slot] = row;
                self.location_changed(slot);
                self.catalog.attrs.set(slot, (0, 0));
                return;
            }
            if let Some(i) = self.free.pop() {
                self.slots.insert(id, i);
                self.rows[i] = row;
                self.location_changed(i);
                self.catalog.attrs.set(i, (0, 0));
                return;
            }
            self.slots.insert(id, self.rows.len());
        }
        append_record(&mut self.rows, row);
        self.location_changed(self.rows.len() - 1);
        self.catalog.attrs.push((0, 0));
    }
    fn records(&mut self, b: &[u8], delta: bool) -> io::Result<()> {
        self.ingest(b, delta, |_| {})
    }
    fn ingest(
        &mut self,
        mut b: &[u8],
        delta: bool,
        mut directory: impl FnMut(u64),
    ) -> io::Result<()> {
        let mut name = String::new();
        while !b.is_empty() {
            let size = u32::from_le_bytes(number(b, 0)?) as usize;
            if size < 60 || size > b.len() || u16::from_le_bytes(number(b, 4)?) != 2 {
                return Err(invalid());
            }
            let r = &b[..size];
            b = &b[size..];
            let id = u64at(r, 8)?;
            let parent = u64at(r, 16)?;
            let reason = u32::from_le_bytes(number(r, 40)?);
            let dir = u32::from_le_bytes(number(r, 52)?) & 16 != 0;
            let n = u16::from_le_bytes(number(r, 56)?) as usize;
            let offset = u16::from_le_bytes(number(r, 58)?) as usize;
            if offset < 60 || n == 0 || n > 510 || !n.is_multiple_of(2) || offset + n > size {
                return Err(invalid());
            }
            // NTFS 的根目录是第 5 条记录，保留自己的根标记。
            if id & 0xffff_ffff_ffff == 5 {
                continue;
            }
            // 新建和移除空目录不影响已有文件。日志可能多次报告同一目录。
            if delta && dir && reason & (0x800 | 0x2000) != 0 && self.dirs.contains_key(&id) {
                if reason & 0x2000 != 0 {
                    self.changed_dirs.push(id);
                } else {
                    self.security_dirs.push(id);
                }
            }
            if delta && dir && reason & 0x8000 != 0 {
                if let Some(&slot) = self.dirs.get(&id) {
                    self.folders[slot].attributes_changed();
                }
            }
            // 初建期间预读的父目录只代表枚举时刻。日志回放发现变化后，再按当前内容核查。
            if delta && !self.catalog.verified.is_empty() {
                self.catalog.verified.remove(&parent);
            }
            // 子项创建、删除或改名也会改变父目录时间，不能继续沿用旧版本的排序值。
            if delta && reason & (0x100 | 0x200 | 0x1000 | 0x2000 | 0x10000) != 0 {
                if let Some(&slot) = self.dirs.get(&parent) {
                    self.folders[slot].attributes_changed();
                }
            }
            // 旧名和新名可能分属两次回放。保留原别名到新名到达，再完整枚举相关父目录。
            let reconcile = delta
                && !dir
                && (reason & 0x10000 != 0
                    || (reason & 0x2000 != 0 && self.catalog.links.contains_key(&id)));
            if delta
                && !dir
                && reason & (0x8007 | 0x100 | 0x2000) != 0
                && self.catalog.dirty.last() != Some(&id)
            {
                self.catalog.dirty.push(id);
            }
            if delta && !dir && (reconcile || reason & (0x800 | 0x8007) != 0) {
                if reconcile {
                    self.catalog.changes.insert((id, parent));
                }
                if let Some(first) = self.slots.get(id) {
                    if reason & 0x800 != 0 {
                        let slots: Vec<_> = self.paths(id).collect();
                        for slot in slots {
                            self.remember_path(slot);
                        }
                    }
                    for i in std::iter::once(first)
                        .chain(self.catalog.links.get(&id).into_iter().flatten().copied())
                    {
                        if reason & 0x800 != 0 {
                            self.rows[i].revision = new_revision();
                        } else if reason & 0x8007 != 0 {
                            self.rows[i].attributes_changed();
                        }
                        if reason & 0x8007 != 0 {
                            self.catalog.attrs.set(i, (0, 0));
                        }
                        if reconcile {
                            self.catalog.changes.insert((id, self.rows[i].node.parent));
                        }
                    }
                }
            }
            if delta && reason & 0x200 != 0 {
                if dir {
                    self.catalog.repaired |= self.catalog.missed.remove(&id).is_some();
                    if let Some(slot) = self.dirs.remove(&id) {
                        self.directory_changed(slot);
                        let old = &mut self.folders[slot];
                        self.dead += old.node.name.len();
                        old.node.name = Name::default();
                        old.revision = new_revision();
                        self.free_dirs.push(slot);
                        if let Some(mask) = &mut self.mask {
                            mask.pending.push(slot);
                        }
                    }
                } else {
                    while let Some(i) = self.slots.get(id) {
                        self.unlink(id, i);
                    }
                }
                continue;
            }
            if delta
                && (reason & (0x100 | 0x2000) == 0
                    || (reason & 0x1000 != 0 && reason & 0x2000 == 0))
            {
                continue;
            }
            let units = r[offset..offset + n]
                .chunks_exact(2)
                .map(|a| u16::from_le_bytes([a[0], a[1]]));
            name.clear();
            if char::decode_utf16(units)
                .try_for_each(|c| c.map(|c| name.push(c)))
                .is_err()
            {
                self.skipped += 1;
                continue;
            }
            if name.contains(['\\', '/', '\0', ':']) || name == "." || name == ".." {
                self.skipped += 1;
                continue;
            }
            if dir {
                self.put_dir_name(id, parent, &name);
                directory(id);
            } else if delta
                && (reconcile
                    || self.catalog.links.contains_key(&id)
                    || self.slots.get(id).is_some_and(|slot| {
                        // 日志可能再次报告已收录的创建事件。同一文件编号、父目录和名称只重验属性。
                        let old = &self.rows[slot].node;
                        old.parent == parent && old.name.get(&self.names) == name
                    }))
            {
                let node = Node {
                    parent,
                    name: std::mem::take(&mut name).into_boxed_str(),
                };
                self.remember(id, node, (0, 0));
            } else {
                if !delta {
                    self.slots.grow_for_mft(id)?;
                }
                self.put_name(Some(id), parent, &name)
            }
        }
        Ok(())
    }
    // 每段两块缓冲。回收端只在消费线程持有，解析失败时一并释放，唤醒所有读线程。
    fn stream_mft(
        readers: &mut [impl FnMut(&mut [u8]) -> io::Result<Option<usize>> + Send],
        mut consume: impl FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        use std::sync::mpsc::sync_channel;
        const BUFFER: usize = 512 * 1024;
        let started = std::thread::scope(|scope| -> io::Result<usize> {
            let (send, ready) = sync_channel(2);
            let mut workers = Vec::new();
            let mut buffers = Vec::new();
            for (part, read) in readers.iter_mut().enumerate() {
                let (recycle, free) = sync_channel(2);
                for _ in 0..2 {
                    recycle.send(vec![0u8; BUFFER]).unwrap();
                }
                let send = send.clone();
                let reader =
                    std::thread::Builder::new().spawn_scoped(scope, move || -> io::Result<()> {
                        while let Ok(mut buf) = free.recv() {
                            let Some(len) = read(&mut buf)? else { break };
                            if send.send((part, buf, len)).is_err() {
                                break;
                            }
                        }
                        Ok(())
                    });
                let Ok(reader) = reader else { break };
                workers.push(reader);
                buffers.push(recycle);
            }
            drop(send);
            for (part, buf, len) in ready {
                consume(buf.get(..len).ok_or_else(invalid)?)?;
                let _ = buffers[part].send(buf);
            }
            for worker in workers {
                worker.join().map_err(|_| invalid())??;
            }
            Ok(buffers.len())
        })?;
        // 线程不足时只同步补读尚未启动的段。
        for read in &mut readers[started..] {
            let mut buf = vec![0u8; BUFFER];
            while let Some(len) = read(&mut buf)? {
                consume(buf.get(..len).ok_or_else(invalid)?)?;
            }
        }
        Ok(())
    }
    // 只用卷信息估算分界，不把估算长度作为终点。末段始终读到系统报告结束。
    fn mft_split(&self, f: &File) -> Option<(u64, File)> {
        use std::mem::offset_of;
        let (id, _) = self.cursor?;
        if std::thread::available_parallelism().ok()?.get() < 4 {
            return None;
        }
        let mut data = [0; std::mem::size_of::<NTFS_VOLUME_DATA_BUFFER>()];
        let b = control(f, FSCTL_GET_NTFS_VOLUME_DATA, &[], &mut data).ok()?;
        let bytes = u64at(b, offset_of!(NTFS_VOLUME_DATA_BUFFER, MftValidDataLength)).ok()?;
        let size = u32::from_le_bytes(
            number(
                b,
                offset_of!(NTFS_VOLUME_DATA_BUFFER, BytesPerFileRecordSegment),
            )
            .ok()?,
        );
        let split = bytes.checked_div(u64::from(size))? / 2;
        if !(100_000..1 << 48).contains(&split) {
            return None;
        }
        let file = open(self.letter).ok()?;
        (journal(&file).ok()?.0 == id).then_some((split, file))
    }
    // 分界页可能包含下一段的记录。比较低 48 位记录号，不能把复用序列号计入位置。
    fn mft_prefix(mut entries: &[u8], end: u64) -> io::Result<usize> {
        let mut n = 0;
        while !entries.is_empty() {
            let len = u32::from_le_bytes(number(entries, 0)?) as usize;
            if len < 60 || len > entries.len() {
                return Err(invalid());
            }
            if u64at(entries, 8)? & 0xffff_ffff_ffff >= end {
                break;
            }
            entries = &entries[len..];
            n += len;
        }
        Ok(n)
    }
    fn read_mft(
        &mut self,
        f: &File,
        mut batch: impl FnMut(&mut Self, &[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        let split = self.mft_split(f);
        let parts = match &split {
            Some((mid, other)) => vec![(f, 0, *mid), (other, *mid, u64::MAX)],
            None => vec![(f, 0, u64::MAX)],
        };
        let mut readers = parts
            .into_iter()
            .map(|(file, mut start, end)| {
                let mut request = [0; 24];
                request[16..].copy_from_slice(&i64::MAX.to_le_bytes());
                move |buf: &mut [u8]| {
                    if start >= end {
                        return Ok(None);
                    }
                    request[..8].copy_from_slice(&start.to_le_bytes());
                    let b = match control(file, FSCTL_ENUM_USN_DATA, &request, buf) {
                        Err(e) if e.raw_os_error() == Some(38) => return Ok(None),
                        result => result?,
                    };
                    let next = u64at(b, 0)?;
                    if next <= start {
                        return Err(invalid());
                    }
                    start = next;
                    if next > end {
                        return Ok(Some(8 + Self::mft_prefix(&b[8..], end)?));
                    }
                    Ok(Some(b.len()))
                }
            })
            .collect::<Vec<_>>();
        Self::stream_mft(&mut readers, |b| batch(self, &b[8..]))
    }
    fn mft(letter: char) -> io::Result<Self> {
        let f = open(letter)?;
        let mut v = Self {
            letter,
            ..Default::default()
        };
        v.cursor = journal(&f).ok().map(|(id, _, next)| (id, next));
        if v.cursor.is_some() {
            v.read_mft_with_catalog(&f)?;
        } else {
            v.read_mft(&f, |v, b| v.records(b, false))?;
        }
        if v.rows.is_empty() && v.dirs.is_empty() {
            return Err(invalid());
        }
        v.replay(false)?;
        v.mode = if v.cursor.is_some() {
            "MFT + USN"
        } else {
            "MFT 快照，无可用日志"
        }
        .into();
        Ok(v)
    }
    fn invalidate_subtrees(&mut self) {
        // 权限变化要作废访问记录，但路径未变。改名必须另行作废整个子树的路径身份。
        for renamed in [false, true] {
            let dirs = if renamed {
                &mut self.changed_dirs
            } else {
                &mut self.security_dirs
            };
            if !dirs.is_empty() {
                let changes = std::mem::take(dirs);
                self.invalidate_descendants(changes, renamed);
            }
        }
    }
    fn invalidate_descendants(&mut self, changes: Vec<u64>, renamed: bool) {
        let invalidate = |row: &mut Row| {
            if renamed {
                row.revision = new_revision();
            } else {
                row.attributes_changed();
            }
        };
        if self.folders.is_empty() {
            return;
        }
        // 目录槽位在本次回放中固定。以单字节缓存祖先判断，不再为全卷重建目录散列表。
        let mut state = vec![0u8; self.folders.len()];
        for id in changes {
            if let Some(&slot) = self.dirs.get(&id) {
                state[slot] = 2;
            }
        }
        if !state.contains(&2) {
            return;
        }
        let mut chain = Vec::new();
        for i in 0..self.folders.len() {
            if state[i] != 0 || self.folders[i].node.name.len() == 0 {
                continue;
            }
            let mut at = i;
            let affected = loop {
                if state[at] != 0 {
                    break state[at] == 2;
                }
                // 1 同时作为正在访问的标记，使异常父链环也能结束。
                state[at] = 1;
                chain.push(at);
                let Some(&parent) = self.dirs.get(&self.folders[at].node.parent) else {
                    break false;
                };
                at = parent;
            };
            if affected {
                for &slot in &chain {
                    state[slot] = 2;
                }
            }
            chain.clear();
        }
        let mut parents = Vec::new();
        for (&id, &slot) in &self.dirs {
            if state[slot] == 2 {
                invalidate(&mut self.folders[slot]);
                if let Some(mask) = &mut self.mask {
                    mask.pending.push(slot);
                }
                parents.push(id);
            }
        }
        parents.sort_unstable();
        for row in &mut self.rows {
            if row.node.name.len() != 0 && parents.binary_search(&row.node.parent).is_ok() {
                invalidate(row);
            }
        }
    }
    fn sync(&mut self) -> io::Result<()> {
        self.replay(true)
    }
    fn sync_for_query(&mut self) -> io::Result<()> {
        self.sync()?;
        // 建库或迁移仍在枚举目录时，也要优先处理日志中新建和改写的文件。
        if self.cursor.is_some() && !self.catalog.dirty.is_empty() {
            self.refresh_attrs(&open(self.letter)?);
        }
        Ok(())
    }
    fn replay(&mut self, active: bool) -> io::Result<()> {
        let Some((id, mut pos)) = self.cursor else {
            return Ok(());
        };
        let f = open(self.letter)?;
        let range = journal(&f)?;
        check_cursor((id, pos), range)?;
        let end = range.2;
        if pos == end {
            return Ok(());
        }
        let mut buf = vec![0; 256 * 1024];
        // READ_USN_JOURNAL_DATA_V0，读取名称、权限、内容、时间和硬链接变更，不阻塞等候。
        let mut req = [0; 40];
        req[8..12].copy_from_slice(&0x1bb07u32.to_le_bytes());
        req[32..].copy_from_slice(&id.to_le_bytes());
        let initial = pos;
        while pos < end {
            req[..8].copy_from_slice(&pos.to_le_bytes());
            let b = control(&f, FSCTL_READ_USN_JOURNAL, &req, &mut buf)?;
            let next = u64at(b, 0)?;
            if next <= pos {
                return Err(invalid());
            }
            self.records(&b[8..], true)?;
            pos = next;
        }
        // 多批回放期间日志可能被截断或重建。确认整段仍有效后再提交游标。
        let after = journal(&f)?;
        check_cursor((id, initial), after)?;
        check_cursor((id, pos), after)?;
        self.cursor = Some((id, pos));
        self.reconcile(&f);
        // 首次加载的行都有全新版本，尚未被任何会话引用，不必再遍历整卷刷新版本。
        if active {
            self.invalidate_subtrees()
        } else {
            self.changed_dirs.clear();
            self.security_dirs.clear();
        }
        if self.dead > self.names.len() / 4 && self.dead > 1024 * 1024 {
            self.compact_names();
        }
        Ok(())
    }
    fn scan(letter: char, mode: String) -> Self {
        Self::walk(letter, format!("{letter}:\\").into(), mode)
    }
    fn retry_locked_scan(&mut self, parent: u64) {
        if let Some(version) = self.parent_version(parent) {
            self.scan_locked
                .push_back((Instant::now() + Duration::from_secs(1), parent, version));
        }
    }
    fn scan_batch(path: PathBuf, buffer: &mut [u64]) -> io::Result<ScanBatch> {
        const PREFETCH: usize = 256;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_LIST_DIRECTORY,
        };
        // 只在整段预读成功后采用原生枚举。文件系统不提供编号时，回退到标准库。
        if let Ok(dir) = File::options()
            .access_mode(FILE_LIST_DIRECTORY)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(exact_path(&path))
        {
            let mut first = Vec::new();
            if let Ok(done) =
                Self::scan_records(&path, &dir, buffer, PREFETCH, |item| first.push(item))
            {
                return Ok(ScanBatch {
                    first,
                    rest: (!done).then_some(ScanRest::Native(path, dir)),
                });
            }
        }

        fs::read_dir(exact_path(&path)).map(|entries| {
            let mut entries = entries.fuse();
            let first = entries
                .by_ref()
                .take(PREFETCH)
                .map(scan_entry)
                .collect::<Vec<_>>();
            let rest = (first.len() == PREFETCH).then(|| ScanRest::Standard(Box::new(entries)));
            ScanBatch { first, rest }
        })
    }
    fn scan_records(
        path: &std::path::Path,
        dir: &File,
        buffer: &mut [u64],
        limit: usize,
        mut accept: impl FnMut(Option<(String, ScanKind)>),
    ) -> io::Result<bool> {
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        Self::directory_records(
            dir,
            buffer,
            |rec, units| {
                let item = (|| {
                    let directory = scan_attributes(rec.FileAttributes)?;
                    let name = Self::record_name(units)?;
                    let kind = if directory {
                        ScanKind::Directory(path.join(&name))
                    } else {
                        ScanKind::File(
                            rec.EndOfFile,
                            rec.LastWriteTime as u64,
                            if rec.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                                0
                            } else {
                                rec.FileId as u64
                            },
                        )
                    };
                    Some((name, kind))
                })();
                accept(item);
                true
            },
            |n| n >= limit,
        )
    }
    // NTFS 可能只刷新本次写入所用名称的目录项。仅在同一编号的记录不一致时，
    // 逐个打开冲突路径并核对编号，不把同一文件的其他名称视为已获访问权限。
    fn fix_scan_links(&mut self, root: &std::path::Path, ids: &[u64]) {
        // 先用与卷索引相同的紧凑表。表太稀疏或无法整块分配时用完整编号散列表。
        let mut first = FileRecords::new(ids.iter().copied()).unwrap_or_default();
        let mut conflicts = std::collections::HashSet::new();
        for (slot, &id) in ids.iter().enumerate() {
            if id == 0 {
                continue;
            }
            if let Some(other) = first.insert_initial(id, slot) {
                self.scan_links.join(other as u32, slot as u32);
                if self.catalog.attrs.get(slot) != self.catalog.attrs.get(other) {
                    conflicts.insert(id);
                }
            }
        }
        if conflicts.is_empty() {
            return;
        }
        drop(first);
        let prefix = format!("{}:\\", self.letter);
        for (slot, &id) in ids.iter().enumerate() {
            if !conflicts.contains(&id) {
                continue;
            }
            let Some(path) = self.path(&self.rows[slot].node) else {
                continue;
            };
            let Ok(relative) = path.strip_prefix(&prefix) else {
                continue;
            };
            let Ok(file) = pipe::open_child(&root.join(relative)) else {
                continue;
            };
            let Some((check, size, modified)) = Self::file_identity(&file) else {
                continue;
            };
            if check == id {
                self.catalog.attrs.set(slot, (size, modified));
            }
        }
    }
    fn walk(letter: char, root: PathBuf, mode: String) -> Self {
        let mut v = Self {
            letter,
            mode,
            ..Default::default()
        };
        // 每卷最多 128 个目录在途。大目录预读到第 256 项所在页，尾部复用原句柄续读。
        // 将相邻的小目录成组交接，减少每个目录单独创建通道的开销。
        const GROUP: usize = 4;
        const BUFFER: usize = 2048;
        let mut stack = vec![(5, root.clone())];
        let mut ids = Vec::new();
        let workers = std::thread::available_parallelism().map_or(2, |n| n.get().min(10));
        let (send, work) =
            std::sync::mpsc::channel::<(Vec<(u64, PathBuf)>, std::sync::mpsc::Sender<_>)>();
        let work = std::sync::Mutex::new(work);
        std::thread::scope(|scope| {
            // 生产端必须在作用域等待工作线程之前释放，包括错误展开时。
            let submit = send;
            let mut parallel = false;
            for _ in 0..workers {
                let work = &work;
                let Ok(_) = std::thread::Builder::new().spawn_scoped(scope, move || {
                    let mut buffer = vec![0; BUFFER];
                    loop {
                        let Ok((jobs, reply)) = work.lock().unwrap().recv() else {
                            break;
                        };
                        if reply
                            .send(
                                jobs.into_iter()
                                    .map(|(parent, path)| {
                                        (parent, Self::scan_batch(path, &mut buffer))
                                    })
                                    .collect::<Vec<_>>(),
                            )
                            .is_err()
                        {
                            break;
                        }
                    }
                }) else {
                    break;
                };
                parallel = true;
            }
            let mut buffer = vec![0; BUFFER];
            let mut queue = std::collections::VecDeque::new();
            loop {
                while queue.len() < 128 / GROUP && parallel && !stack.is_empty() {
                    let jobs = stack
                        .drain(stack.len().saturating_sub(GROUP)..)
                        .rev()
                        .collect::<Vec<_>>();
                    let (reply, result) = std::sync::mpsc::channel();
                    submit.send((jobs, reply)).unwrap();
                    queue.push_back(result);
                }
                let group = if let Some(result) = queue.pop_front() {
                    result.recv().unwrap()
                } else if let Some((parent, path)) = stack.pop() {
                    vec![(parent, Self::scan_batch(path, &mut buffer))]
                } else {
                    break;
                };
                for (parent, result) in group {
                    let ScanBatch { first, rest } = match result {
                        Ok(entries) => entries,
                        Err(e) => {
                            if locked(&e) {
                                v.retry_locked_scan(parent);
                            }
                            v.skipped += 1;
                            continue;
                        }
                    };
                    // 初建时按批扩容，减少大数组在逐项合并时被反复复制，结束后归还预留空间。
                    if v.rows.len() >= 65536 && v.rows.len() + first.len() > v.rows.capacity() {
                        v.rows.reserve_exact(v.rows.len() / 3);
                    }
                    if v.names.len() >= 1024 * 1024
                        && v.names.len() + first.len() * 32 > v.names.capacity()
                    {
                        v.names.reserve_exact(v.names.len() / 3);
                    }
                    let mut accept = |item: Option<(String, ScanKind)>| {
                        let Some((name, kind)) = item else {
                            v.skipped += 1;
                            return;
                        };
                        match kind {
                            ScanKind::Directory(path) => {
                                let next = v.folders.len() as u64 + 6;
                                v.put_dir_name(next, parent, &name);
                                stack.push((next, path));
                            }
                            ScanKind::File(size, time, id) => {
                                ids.push(id);
                                v.put_name(None, parent, &name);
                                v.catalog.attrs.set(v.rows.len() - 1, (size, time));
                            }
                        }
                    };
                    first.into_iter().for_each(&mut accept);
                    match rest {
                        Some(ScanRest::Standard(entries)) => {
                            entries.map(scan_entry).for_each(accept)
                        }
                        Some(ScanRest::Native(path, dir)) => {
                            if let Err(e) =
                                Self::scan_records(&path, &dir, &mut buffer, usize::MAX, accept)
                            {
                                if locked(&e) {
                                    v.retry_locked_scan(parent);
                                }
                                v.skipped += 1;
                            }
                        }
                        None => {}
                    }
                }
            }
        });
        v.rows.shrink_to_fit();
        v.names.shrink_to_fit();
        // 文件编号仅用于本次属性校对。普通扫描仍用合成目录编号，不能按 NTFS 编号补扫。
        v.fix_scan_links(&root, &ids);
        v.catalog.complete = true;
        v
    }
    fn compact_names(&mut self) {
        // 旧名称偏移即将失效，后续分页继续记录新的变动。
        if let Some(paths) = self.previous.get_mut() {
            *paths = PreviousPaths::default();
        }
        let mut names = String::with_capacity(self.names.len() - self.dead + self.names.len() / 64);
        for entry in self
            .folders
            .iter_mut()
            .chain(&mut self.rows)
            .map(|r| &mut r.node)
        {
            entry.name = Name::push(&mut names, entry.name.get(&self.names));
        }
        self.names = names;
        // 压缩会重新分配所有名称偏移，依赖旧偏移的排序缓存必须一起作废。
        self.generation = Generation::default();
        self.location_changes.take();
        self.dead = 0;
    }
    fn path(&self, node: &Entry) -> Option<PathBuf> {
        let mut path = String::new();
        self.write_path(
            node.parent,
            Some(node.name),
            &mut Vec::with_capacity(12),
            &mut path,
        )?;
        Some(path.into())
    }
    // 依次收集末级名称和各级父目录。只判断目录偏好时无需拼接完整路径。
    fn path_parts<'a>(
        &'a self,
        mut parent: u64,
        leaf: Option<Name>,
        parts: &mut Vec<&'a str>,
    ) -> Option<()> {
        parts.clear();
        let limit = self.dirs.len().min(PARENT_LIMIT) + usize::from(leaf.is_some());
        if let Some(name) = leaf {
            parts.push(name.get(&self.names));
        }
        while parent & 0xffff_ffff_ffff != 5 {
            if parts.len() >= limit {
                return None;
            }
            let dir = self.directory(parent)?;
            parts.push(dir.name.get(&self.names));
            parent = dir.parent;
        }
        Some(())
    }
    // 逐项核验时由工作线程复用两块缓冲区。没有末级名称时只构造父目录路径。
    fn write_path<'a>(
        &'a self,
        parent: u64,
        leaf: Option<Name>,
        parts: &mut Vec<&'a str>,
        path: &mut String,
    ) -> Option<()> {
        path.clear();
        self.path_parts(parent, leaf, parts)?;
        if path.capacity() == 0 {
            path.reserve_exact(3 + parts.iter().map(|s| s.len() + 1).sum::<usize>());
        }
        path.push(self.letter);
        path.push(':');
        if parts.is_empty() {
            path.push('\\');
        }
        for part in parts.iter().rev() {
            path.push('\\');
            path.push_str(part);
        }
        Some(())
    }
}

// 索引保存盘符绝对路径。仅在访问磁盘时保留各级末尾的点和空格，防止 Win32 打开同名的其他项。
fn exact_path(path: &std::path::Path) -> std::borrow::Cow<'_, std::path::Path> {
    let bytes = path.as_os_str().as_encoded_bytes();
    if bytes.get(1..3) == Some(b":\\")
        && bytes[0].is_ascii_alphabetic()
        && bytes[3..]
            .split(|&b| b == b'\\')
            .any(|part| matches!(part.last(), Some(b'.' | b' ')) && !matches!(part, b"." | b".."))
    {
        let mut raw = std::ffi::OsString::from(r"\\?\");
        raw.push(path);
        return std::borrow::Cow::Owned(raw.into());
    }
    std::borrow::Cow::Borrowed(path)
}

// 符号链接的 is_dir 和 is_file 都可能为假。按链接本身的属性收录文件，跳过目录重解析点。
fn scan_directory(meta: &fs::Metadata) -> Option<bool> {
    scan_attributes(meta.file_attributes())
}
fn scan_attributes(attrs: u32) -> Option<bool> {
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
    };
    let directory = attrs & FILE_ATTRIBUTE_DIRECTORY != 0;
    (!directory || attrs & FILE_ATTRIBUTE_REPARSE_POINT == 0).then_some(directory)
}

enum ScanRest {
    Standard(Box<std::iter::Fuse<fs::ReadDir>>),
    Native(PathBuf, File),
}

struct ScanBatch {
    first: Vec<Option<(String, ScanKind)>>,
    rest: Option<ScanRest>,
}
enum ScanKind {
    Directory(PathBuf),
    File(i64, u64, u64),
}
fn scan_entry(entry: io::Result<fs::DirEntry>) -> Option<(String, ScanKind)> {
    let e = entry.ok()?;
    let meta = e.metadata().ok()?;
    let name = e.file_name().into_string().ok()?;
    let kind = if scan_directory(&meta)? {
        ScanKind::Directory(e.path())
    } else {
        ScanKind::File(meta.len() as i64, meta.last_write_time(), 0)
    };
    Some((name, kind))
}

pub struct Index {
    volumes: Vec<Volume>,
    last: Instant,
}
// 文件与目录分别复用槽位。标志放在卷内位置，文件数增长不会改变已有目录的游标。
const FOLDER: u32 = 1 << 31;
// 只计父目录，末级文件或目录名不占用深度。
const PARENT_LIMIT: usize = 16_384;
// 仅保留候选行的位置，不在权限检查前创建全部路径或向客户端暴露候选总数。
#[derive(Clone, Copy)]
struct Candidate<'a> {
    volume: &'a Volume,
    position: u64,
}
type PageAttrs = Vec<Option<(i64, u64)>>;
type PathHit = (PathBuf, i64, u64);
type PathPage = (u64, Vec<PathHit>);
enum ShortQuery {
    Preview,
    Page(u64),
}
enum MatchPlan {
    Interactive,
    Preview,
    Nearby(u64),
}
struct MatchedSection<'a> {
    volume: &'a Volume,
    base: u64,
    offset: usize,
    folder: bool,
    rows: &'a [Row],
    ranks: [Vec<u16>; RANKS],
}
impl Candidate<'_> {
    fn path(&self) -> Option<PathBuf> {
        self.volume
            .path(&self.volume.row(self.position as u32)?.node)
    }
}
impl Index {
    fn drives() -> io::Result<Vec<char>> {
        let mask = unsafe { GetLogicalDrives() };
        if mask == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut volumes = vec![];
        for i in 0..26 {
            if mask & (1 << i) == 0 {
                continue;
            }
            let letter = (b'A' + i) as char;

            let wide = [letter as u16, 58, 92, 0];
            if !matches!(unsafe { GetDriveTypeW(wide.as_ptr()) }, 2 | 3 | 6) {
                continue;
            }
            volumes.push(letter);
        }
        if volumes.is_empty() {
            return Err(io::Error::new(io::ErrorKind::NotFound, "未发现本地磁盘"));
        }
        Ok(volumes)
    }
    pub fn build() -> io::Result<Self> {
        let volumes = Self::drives()?
            .into_iter()
            .map(|letter| {
                Volume::mft(letter).unwrap_or_else(|e| {
                    Volume::scan(letter, format!("目录扫描，卷枚举不可用 ({e})"))
                })
            })
            .collect();
        Ok(Self {
            volumes,
            last: Instant::now(),
        })
    }
    pub fn status(&self) -> Vec<(String, usize, usize, String)> {
        self.volumes
            .iter()
            .map(|v| {
                (
                    format!("{}:", v.letter),
                    v.scoped_count(),
                    v.skipped,
                    format!(
                        "{}{}{}，{} 条额外链接，{} 个目录未补充属性（拒绝访问 {}，其中重解析点 {}），待核查 {}",
                        v.mode,
                        v.save_error,
                        v.catalog.paused.as_ref().map_or("", |(_, msg)| msg.as_str()),
                        if v.slots.is_empty() { 0 } else { v.rows.len().saturating_sub(v.free.len() + v.slots.len()) },
                        v.catalog.missed.len(),
                        v.catalog.missed.values().filter(|x| x.0 == 5).count(),
                        v.catalog.missed.values().filter(|x| x.0 == 5 && x.1).count(),
                        v.catalog.pending.len()
                    ),
                )
            })
            .collect()
    }
    pub fn sync(&mut self) -> io::Result<()> {
        if self.last.elapsed() < Duration::from_millis(250) {
            return Ok(());
        }
        for v in &mut self.volumes {
            v.sync()
                .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}，请刷新索引", v.letter)))?
        }
        self.last = Instant::now();
        Ok(())
    }
    // 独立测速入口没有服务的后台目录补全循环，首次属性查询时再准备。
    pub fn prepare_properties(&mut self) -> io::Result<()> {
        for v in &mut self.volumes {
            if v.slots.is_empty() {
                continue;
            }
            let f = open(v.letter)?;
            v.schedule_catalog();
            while !v.catalog.pending.is_empty() {
                v.catalog_step(&f, 1024);
            }
            while !v.catalog.dirty.is_empty() {
                v.refresh_attrs(&f);
            }
        }
        Ok(())
    }
    #[cfg(test)]
    fn candidates(
        &self,
        query: &str,
        cursor: u64,
        workers: usize,
    ) -> io::Result<Vec<Candidate<'_>>> {
        self.query_candidates(&Query::new(query)?, cursor, workers)
    }
    fn query_candidates(
        &self,
        query: &Query,
        cursor: u64,
        workers: usize,
    ) -> io::Result<Vec<Candidate<'_>>> {
        self.filter_candidates(
            query,
            None,
            workers,
            Vec::new(),
            |volume, position, _| Candidate { volume, position },
            |candidate| candidate.position >= cursor,
        )
    }
    // 每段只读取一次文件名，同时分出完整、前缀和子串匹配。按原始段序合并以保持分页稳定。
    fn match_sections<'a>(
        &'a self,
        query: &Query,
        cache: Option<&mut Vec<query::NameCache>>,
        workers: usize,
        plan: MatchPlan,
        keep: impl Fn(&'a Volume, u64, u64) -> bool + Sync,
    ) -> io::Result<Vec<MatchedSection<'a>>> {
        let count = self.volumes.iter().map(|v| v.rows.len()).sum::<usize>();
        let segment = count
            .div_ceil(workers * 8)
            .clamp(16_384, u16::MAX as usize + 1)
            .next_multiple_of(2);
        let mut sections = Vec::new();
        let mut hints = Vec::new();
        let mut caches = cache.map(|list| {
            list.resize_with(self.volumes.len(), Default::default);
            list.iter_mut()
        });
        for v in &self.volumes {
            let cache = caches.as_mut().and_then(Iterator::next);
            let (mut matches, locations) = match cache {
                Some(c) => (
                    c.matches.each_mut().map(Some),
                    c.locations.prepare(v, query),
                ),
                None => ([None, None], None),
            };
            let mut locations = locations.map(|parts| parts.each_mut().map(|p| p.iter_mut()));
            for (flag, items) in query.sections(v) {
                let mut parts = matches[(flag != 0) as usize]
                    .take()
                    .and_then(|c| c.prepare(v, query, flag != 0, items.len()));
                let segment = if locations.is_some() || parts.is_some() {
                    query::LOCATION_SEGMENT
                } else {
                    segment
                };
                // 续页只在游标所在的卷和类型内试读，16 个小段并行覆盖最多 131,072 行。
                let (start, items, segment) = if let MatchPlan::Nearby(cursor) = plan {
                    if (cursor >> 40) as u8 != v.letter as u8 || cursor as u32 & FOLDER != flag {
                        continue;
                    }
                    let start = (cursor as u32 & !FOLDER) as usize;
                    let Some(slice) = items.get(start..items.len().min(start + 131_072)) else {
                        continue;
                    };
                    (start, slice, 8192)
                } else {
                    (0, items, segment)
                };
                for (n, rows) in items.chunks(segment).enumerate() {
                    let location = locations
                        .as_mut()
                        .and_then(|p| p[(flag != 0) as usize].next());
                    hints.push((parts.as_mut().and_then(Iterator::next), location));
                    let offset = start + n * segment;
                    let base = ((v.letter as u64) << 40) + flag as u64 + offset as u64;
                    sections.push(MatchedSection {
                        volume: v,
                        base,
                        offset,
                        folder: flag != 0,
                        rows,
                        ranks: Default::default(),
                    });
                }
            }
        }
        // 每段最多 65536 行，只暂存段内行号，避免先写一份完整结果再复制。
        split_work(
            workers,
            sections.iter_mut().zip(hints),
            |(part, (hint, location))| {
                let mut scan = query.scan(part.volume, part.folder);
                // 只有盘符或文件类型时，绝大部分行会进入同一个等级。
                if part.volume.mask.is_none() && scan.unfiltered() {
                    part.ranks[CONTAINS].reserve_exact(part.rows.len());
                }
                scan.visit(part.rows, part.offset, hint, location, |i, r, rank| {
                    let position = ((rank as u64) << 48) | (part.base + i as u64);
                    if keep(part.volume, position, r.revision) {
                        part.ranks[rank].push(i as u16);
                    }
                });
            },
            matches!(plan, MatchPlan::Interactive),
        )?;
        Ok(sections)
    }
    fn filter_candidates<'a, T: Copy + Send>(
        &'a self,
        query: &Query,
        cache: Option<&mut Vec<query::NameCache>>,
        workers: usize,
        out: Vec<T>,
        project: impl Fn(&'a Volume, u64, u64) -> T + Sync,
        keep: impl Fn(T) -> bool + Sync,
    ) -> io::Result<Vec<T>> {
        self.ranked_candidates(query, cache, workers, out, &project, |v, pos, revision| {
            keep(project(v, pos, revision))
        })
        .map(|(rows, _)| rows)
    }
    // 合并时各等级连续。保留每段右边界，首屏精排无需重新执行名称和路径匹配。
    fn ranked_candidates<'a, T: Copy + Send>(
        &'a self,
        query: &Query,
        cache: Option<&mut Vec<query::NameCache>>,
        workers: usize,
        mut out: Vec<T>,
        project: impl Fn(&'a Volume, u64, u64) -> T + Sync,
        keep: impl Fn(&'a Volume, u64, u64) -> bool + Sync,
    ) -> io::Result<(Vec<T>, [usize; RANKS])> {
        out.clear();
        let sections = self.match_sections(query, cache, workers, MatchPlan::Interactive, keep)?;
        let len: usize = sections
            .iter()
            .flat_map(|p| p.ranks.iter())
            .map(Vec::len)
            .sum();
        // 连续换词只复用容量，不沿用命中项。小查询及时归还大缓冲，少量新增不必重新分配整表。
        if out.capacity() < len || out.capacity() / 2 > len {
            out = Vec::with_capacity(len + (len / 128).min(4096));
        }
        let mut tail = &mut out.spare_capacity_mut()[..len];
        let mut jobs = Vec::new();
        let mut ends = [0; RANKS];
        for (rank, end) in ends.iter_mut().enumerate() {
            for part in &sections {
                let hits = &part.ranks[rank];
                if hits.is_empty() {
                    continue;
                }
                let (dest, rest) = tail.split_at_mut(hits.len());
                tail = rest;
                jobs.push((
                    part.volume,
                    part.rows,
                    ((rank as u64) << 48) | part.base,
                    hits,
                    dest,
                ));
            }
            *end = len - tail.len();
        }
        let lanes = workers.min(len.div_ceil(16_384));
        compute(lanes, jobs.into_iter(), |(v, rows, base, hits, dest)| {
            for (&i, slot) in hits.iter().zip(dest) {
                slot.write(project(v, base + u64::from(i), rows[i as usize].revision));
            }
        })?;
        // 不相交的目标切片恰好覆盖 len 行，所有任务成功返回后每一行都已写入。
        unsafe { out.set_len(len) };
        Ok((out, ends))
    }

    // 预览与旧分页只需要有限条路径。并行阶段只匹配名称和索引属性，
    // 按等级和段序取行后，仍由当前调用者逐项核验，拒绝项不占页内名额。
    fn preview_sections(
        &self,
        query: &Query,
        cursor: u64,
        nearby: bool,
    ) -> io::Result<Vec<MatchedSection<'_>>> {
        let workers = std::thread::available_parallelism()
            .map_or(4, usize::from)
            .min(16);
        if nearby {
            self.match_sections(
                query,
                None,
                workers,
                MatchPlan::Nearby(cursor),
                |_, pos, _| pos >> 48 == cursor >> 48,
            )
        } else {
            self.match_sections(query, None, workers, MatchPlan::Preview, |_, pos, _| {
                pos >= cursor
            })
        }
    }
    fn short_candidates<'a, 's>(
        parts: &'s [MatchedSection<'a>],
    ) -> impl Iterator<Item = Candidate<'a>> + 's {
        (0..RANKS).flat_map(move |rank| {
            parts.iter().flat_map(move |part| {
                let base = ((rank as u64) << 48) | part.base;
                part.ranks[rank].iter().map(move |&offset| Candidate {
                    volume: part.volume,
                    position: base + u64::from(offset),
                })
            })
        })
    }
    // 游标按匹配优先级、盘符和卷内行号递增。单页限制不影响总数。
    #[cfg(test)]
    fn page(
        &self,
        query: &str,
        cursor: u64,
        mut inspect: impl FnMut(&std::path::Path) -> Option<(i64, u64)>,
    ) -> PathPage {
        self.query_page(&Query::new(query).unwrap(), cursor, |batch| {
            Ok(batch
                .iter()
                .map(|candidate| inspect(&candidate.path()?))
                .collect())
        })
        .unwrap()
    }
    fn query_page(
        &self,
        query: &Query,
        cursor: u64,
        inspect: impl FnMut(&[Candidate<'_>]) -> io::Result<PageAttrs>,
    ) -> io::Result<PathPage> {
        self.checked_page(query, ShortQuery::Page(cursor), inspect, |_, hit| hit)
    }
    fn checked_page<T>(
        &self,
        query: &Query,
        request: ShortQuery,
        mut inspect: impl FnMut(&[Candidate<'_>]) -> io::Result<PageAttrs>,
        project: impl Fn(usize, PathHit) -> T,
    ) -> io::Result<(u64, Vec<T>)> {
        let (cursor, limit) = match request {
            ShortQuery::Preview => (0, 50),
            ShortQuery::Page(0) => (0, 128),
            ShortQuery::Page(cursor) => (cursor, 1024),
        };
        let mut hits = Vec::new();
        let mut remaining = 4 * 1024 * 1024usize;
        let mut batch = Vec::with_capacity(limit);
        let mut start = cursor;
        let rank = (cursor >> 48) as usize;
        // 子串和模糊匹配常在同一卷内连续出现。先试同一等级的相邻段，候选太少则一次并行筛选全卷。
        for nearby in [true, false] {
            if nearby && (!(CONTAINS..RANKS).contains(&rank) || (cursor >> 32) as u8 != 0) {
                continue;
            }
            let sections = self.preview_sections(query, start, nearby)?;
            if nearby && sections.iter().map(|s| s.ranks[rank].len()).sum::<usize>() < limit {
                continue;
            }
            let mut candidates = Self::short_candidates(&sections);
            loop {
                // 拒绝项不占名额。剩余位置很少时也按小批检查，避免逐个切换调用者身份。
                batch.clear();
                batch.extend(candidates.by_ref().take((limit - hits.len()).max(32)));
                let Some(last) = batch.last() else { break };
                start = last.position + 1;
                let rows = inspect(&batch)?;
                if rows.len() != batch.len() {
                    return Err(invalid());
                }
                for (candidate, hit) in batch.iter().zip(rows) {
                    let Some((size, time)) = hit else {
                        continue;
                    };
                    let Some(path) = candidate.path() else {
                        continue;
                    };
                    // 为 JSON 转义和属性保留余量，避免超长路径挤爆单帧。
                    remaining = remaining.saturating_sub(64 + path.as_os_str().len() * 2);
                    hits.push(project(
                        (candidate.position >> 48) as usize,
                        (path, size, time),
                    ));
                    if hits.len() >= limit || remaining == 0 {
                        return Ok((candidate.position + 1, hits));
                    }
                }
            }
        }
        Ok((0, hits))
    }
    pub fn find(&self, query: &str) -> Vec<PathBuf> {
        let query = Query::new(query).unwrap_or_default();
        let result = if query.1.active() {
            pipe::preview_live(self, &query)
        } else {
            self.find_visible(&query, |_| true)
        };
        result.unwrap_or_else(|err| {
            eprintln!("查询预览失败：{err}");
            Vec::new()
        })
    }
    pub(crate) fn find_visible(
        &self,
        query: &Query,
        visible: impl Fn(&std::path::Path) -> bool,
    ) -> io::Result<Vec<PathBuf>> {
        Ok(self
            .ranked_preview(query, visible)?
            .into_iter()
            .map(|(_, path)| path)
            .collect())
    }
    fn ranked_preview(
        &self,
        query: &Query,
        visible: impl Fn(&std::path::Path) -> bool,
    ) -> io::Result<Vec<(usize, PathBuf)>> {
        let sections = self.preview_sections(query, 0, false)?;
        let result = Self::short_candidates(&sections)
            .filter_map(|candidate| {
                let path = candidate.path()?;
                visible(&path).then_some(((candidate.position >> 48) as usize, path))
            })
            .take(50)
            .collect();
        Ok(result)
    }
}
#[cfg(test)]
#[path = "Tests.rs"]
mod tests;
