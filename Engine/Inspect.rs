use super::*;
use crate::query::LiveFilters;
use std::path::Path;

// 正文和重复文件只在显式请求时读取，按批归还管道。跨批只保存摘要和行号。
const MAX_BYTES: u64 = 8 * 1024 * 1024;
const LARGE_BYTES: u64 = 2 * 1024 * 1024;
const LIVE_BATCH: usize = 1024;
const LIVE_SLICE: Duration = Duration::from_millis(12);
const SAMPLE: usize = 4096;
type Identity = (u32, u64);
type Buckets = HashMap<(u64, u64), Vec<(Key, bool)>>;
#[derive(Default)]
pub(super) struct Inspection {
    groups: Buckets,
    seen: std::collections::HashSet<Identity>,
    pending: Option<Comparison>,
}
struct Comparison {
    bucket: (u64, u64),
    candidate: usize,
    offset: u64,
    id: Identity,
    modified: u64,
    other: Option<(Identity, u64)>,
}

// 缓冲区只属于当前请求。大文件之后读取小文件时只比较实际读取的前缀，不跨批保留正文。
#[derive(Default)]
struct Buffers {
    parent: Option<(PathBuf, File)>,
    name: Vec<u16>,
    loaded: Option<Key>,
    left: Vec<u8>,
    right: Vec<u8>,
}
fn buffer(bytes: &mut Vec<u8>, len: usize) -> &mut [u8] {
    if bytes.len() < len {
        if len > MAX_BYTES as usize / 2 {
            bytes.reserve_exact(len - bytes.len());
        }
        bytes.resize(len, 0);
    }
    &mut bytes[..len]
}

struct Source {
    id: Identity,
    file: File,
    len: u64,
    modified: u64,
}
fn reader(path: &Path) -> Option<Source> {
    let file = File::options()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(exact_path(path))
        .ok()?;
    // 同一打开句柄一次取得编号、大小和修改时间，跨段比对时再核查三者。
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0
        || info.dwFileAttributes
            & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_OFFLINE)
            != 0
    {
        return None;
    }
    let pair = |hi: u32, lo: u32| u64::from(hi) << 32 | u64::from(lo);
    Some(Source {
        id: (
            info.dwVolumeSerialNumber,
            pair(info.nFileIndexHigh, info.nFileIndexLow),
        ),
        file,
        len: pair(info.nFileSizeHigh, info.nFileSizeLow),
        modified: pair(
            info.ftLastWriteTime.dwHighDateTime,
            info.ftLastWriteTime.dwLowDateTime,
        ),
    })
}

// 对可能的重复文件分段逐字节确认，跨请求不持有文件句柄。
impl Comparison {
    fn compare(
        &mut self,
        index: &Index,
        key: Key,
        other: Key,
        buffers: &mut Buffers,
    ) -> Option<bool> {
        use std::os::windows::fs::FileExt;
        let open = |key: Key| reader(&key.path(index).filter(|p| visible(p))?);
        let a = open(key)?;
        let b = open(other)?;
        if a.id != self.id
            || a.id == b.id
            || a.len != self.bucket.0
            || a.len != b.len
            || a.modified != self.modified
            || *self.other.get_or_insert((b.id, b.modified)) != (b.id, b.modified)
        {
            return None;
        }
        let n = (a.len - self.offset).min(1024 * 1024) as usize;
        if n > 0 {
            // 只复用本批完整读取的候选。跨批续查或仅采样时，按当前位置重新读取。
            let left = if buffers.loaded == Some(key) {
                &buffers.left[self.offset as usize..][..n]
            } else {
                let bytes = buffer(&mut buffers.left, n);
                if a.file.seek_read(bytes, self.offset).ok()? != n {
                    return None;
                }
                &*bytes
            };
            let right = buffer(&mut buffers.right, n);
            if b.file.seek_read(right, self.offset).ok()? != n || left != right {
                return None;
            }
        }
        self.offset += n as u64;
        Some(self.offset == a.len)
    }
}

// 每段 128 字节按有符号数取较小值。全为 1..=127 时没有零字节，
// 且每个字符都是单字节。第一段需要常规校验的起点必在字符边界。
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
fn after_ascii_blocks(mut bytes: &[u8]) -> &[u8] {
    use std::arch::x86_64::*;
    while let Some((block, rest)) = bytes.split_first_chunk::<128>() {
        // 完整的 128 字节按值读取，无对齐要求，所有位模式均有效。
        let [a, b, c, d] = unsafe { std::mem::transmute::<[u8; 128], [__m256i; 4]>(*block) };
        let smallest = _mm256_min_epi8(_mm256_min_epi8(a, b), _mm256_min_epi8(c, d));
        if _mm256_movemask_epi8(_mm256_cmpgt_epi8(smallest, _mm256_setzero_si256())) != -1 {
            break;
        }
        bytes = rest;
    }
    bytes
}

fn text_matches(bytes: &[u8], re: &regex::bytes::Regex, scratch: &mut Vec<u8>) -> bool {
    use windows_sys::Win32::Globalization::{WideCharToMultiByte, CP_UTF8, WC_ERR_INVALID_CHARS};
    if let Some(utf16) = bytes
        .strip_prefix(&[0xff, 0xfe])
        .or_else(|| bytes.strip_prefix(&[0xfe, 0xff]))
    {
        if utf16.len() > MAX_BYTES as usize || !utf16.len().is_multiple_of(2) {
            return false;
        }
        if utf16.is_empty() {
            return re.is_match(b"");
        }
        // u16 的任意位模式都有效。仅在对齐的中段覆盖全部输入并且字节序相同时借用。
        let (before, aligned, after) = unsafe { utf16.align_to::<u16>() };
        let swap;
        let units: &[u16] = if (bytes[0] == 0xff) == cfg!(target_endian = "little")
            && before.is_empty()
            && after.is_empty()
        {
            aligned
        } else {
            swap = utf16
                .as_chunks::<2>()
                .0
                .iter()
                .copied()
                .map(if bytes[0] == 0xff {
                    u16::from_le_bytes
                } else {
                    u16::from_be_bytes
                })
                .collect::<Vec<_>>();
            &swap
        };
        // 一个 UTF-16 单元至多输出三个字节。输入受 8 MiB 限制，长度均可传给 Win32。
        // 传显式长度以保留内嵌零字符；整篇转换成功后再匹配，拒绝未配对的代理项。
        let text = buffer(scratch, units.len() * 3);
        let n = unsafe {
            WideCharToMultiByte(
                CP_UTF8,
                WC_ERR_INVALID_CHARS,
                units.as_ptr(),
                units.len() as i32,
                text.as_mut_ptr(),
                text.len() as i32,
                std::ptr::null(),
                std::ptr::null_mut(),
            )
        };
        // CP_UTF8 严格转换已校验完整输入，Unicode 字面量可直接在有效字节区间匹配。
        return n > 0 && re.is_match(&text[..n as usize]);
    }
    // 仅缩小零字节和 UTF-8 校验范围。关键词仍在完整文件内匹配，未命中时免去编码校验。
    #[cfg(target_arch = "x86_64")]
    let pending = if bytes.len() >= 128 && std::arch::is_x86_feature_detected!("avx2") {
        unsafe { after_ascii_blocks(bytes) }
    } else {
        bytes
    };
    #[cfg(not(target_arch = "x86_64"))]
    let pending = bytes;
    memchr::memchr(0, pending).is_none()
        && re.is_match(bytes)
        && simdutf8::compat::from_utf8(pending).is_ok()
}

impl Inspection {
    fn inspect(
        &mut self,
        index: &Index,
        key: Key,
        filters: &LiveFilters,
        buffers: &mut Buffers,
        claim_large: impl FnOnce() -> bool,
    ) -> Option<Option<Key>> {
        let path = key.path(index)?;
        let folder = path.parent()?;
        // 父目录句柄仅供本批的同一读取线程使用，子项失败时仍走完整路径复核。
        if buffers.parent.as_ref().is_none_or(|(p, _)| p != folder) {
            buffers.parent = Some((folder.to_path_buf(), open_parent(folder).ok()?));
        }
        let dir = &buffers.parent.as_ref()?.1;
        let stat = stat_relative(dir, path.file_name()?.to_str()?, &mut buffers.name);
        let (attrs, creation, access, identity) = match stat {
            Some(info) => (
                info.FileAttributes,
                info.CreationTime as u64,
                info.LastAccessTime as u64,
                Some(info.FileId as u64),
            ),
            None => {
                let meta = accessible(&path)?.metadata().ok()?;
                (
                    meta.file_attributes(),
                    meta.creation_time(),
                    meta.last_access_time(),
                    None,
                )
            }
        };
        if (attrs & FILE_ATTRIBUTE_DIRECTORY != 0) != key.folder()
            || attrs & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_OFFLINE) != 0
        {
            return None;
        }
        for (created, range) in &filters.dates {
            let stamp = if *created { creation } else { access };
            if stamp == 0 || !range.contains(&stamp) {
                return None;
            }
        }
        if filters.empty && fs::read_dir(exact_path(&path)).ok()?.next().is_some() {
            return None;
        }
        if filters.content.is_none() && !filters.duplicates {
            return Some(None);
        }
        let Source {
            id,
            mut file,
            len,
            modified,
        } = reader(&path)?;
        if identity.is_some_and(|n| n != id.1) {
            return None;
        }
        // 同一文件的其他硬链接已通过筛选，当前路径仍先核对句柄和文件编号。
        if filters.duplicates && self.seen.contains(&id) {
            return None;
        }
        if filters.content.is_some() && len > MAX_BYTES {
            return None;
        }
        let length = if filters.content.is_some() || len <= 2 * SAMPLE as u64 {
            len
        } else {
            len.min(SAMPLE as u64)
        };
        if length > LARGE_BYTES && !claim_large() {
            return None;
        }
        buffers.loaded = None;
        let bytes = buffer(&mut buffers.left, length as usize);
        file.read_exact(bytes).ok()?;
        if filters
            .content
            .as_ref()
            .is_some_and(|re| !text_matches(bytes, re, &mut buffers.right))
        {
            return None;
        }
        if !filters.duplicates {
            return Some(None);
        }
        // 同头同长的文件常见于模板和导出文件。再取末尾的不重叠部分，仍逐字节确认重复项。
        let head = &bytes[..bytes.len().min(SAMPLE)];
        let tail = (len - head.len() as u64).min(SAMPLE as u64) as usize;
        let last = if length == len {
            &bytes[bytes.len() - tail..]
        } else {
            use std::os::windows::fs::FileExt;
            let last = buffer(&mut buffers.right, tail);
            if tail != 0 && file.seek_read(last, len - tail as u64).ok()? != tail {
                return None;
            }
            &*last
        };
        self.seen.insert(id);
        buffers.loaded = (length == len).then_some(key);
        let bucket = (len, digest((head, last)));
        self.pending = Some(Comparison {
            bucket,
            candidate: 0,
            offset: 0,
            id,
            modified,
            other: None,
        });
        self.resume(index, key, buffers)
    }
    fn resume(&mut self, index: &Index, key: Key, buffers: &mut Buffers) -> Option<Option<Key>> {
        let work = self.pending.as_mut()?;
        let bucket = self.groups.entry(work.bucket).or_default();
        let Some((first, emitted)) = bucket.get_mut(work.candidate) else {
            bucket.push((key, false));
            self.pending = None;
            return None;
        };
        match work.compare(index, key, *first, buffers) {
            Some(true) => {
                self.pending = None;
                Some((!std::mem::replace(emitted, true)).then_some(*first))
            }
            Some(false) => None,
            None => {
                work.candidate += 1;
                work.offset = 0;
                work.other = None;
                None
            }
        }
    }
}

// 独立 Index 调用直接沿用当前进程的访问权限。
pub(crate) fn preview_live(index: &Index, query: &Query) -> io::Result<Vec<PathBuf>> {
    let keys = index.filter_candidates(
        query,
        None,
        workers(),
        Vec::new(),
        |v, pos, rev| Key::new(v.letter as u8, pos as u32, rev),
        |_| true,
    )?;
    let mut scan = Inspection::default();
    let mut paths = Vec::new();
    let mut buffers = Buffers::default();
    for key in keys {
        let mut result = scan.inspect(index, key, &query.1, &mut buffers, || true);
        while scan.pending.is_some() {
            result = scan.resume(index, key, &mut buffers);
        }
        if let Some(first) = result {
            for k in first.into_iter().chain([key]) {
                if let Some(p) = k.path(index).filter(|p| visible(p)) {
                    paths.push(p);
                }
                if paths.len() == 50 {
                    return Ok(paths);
                }
            }
        }
    }
    Ok(paths)
}

#[test]
fn trailing_dot_and_space_keep_distinct_paths() -> io::Result<()> {
    let root = std::env::temp_dir().join(format!("ZZExact-{}", std::process::id()));
    fs::create_dir(&root)?;
    let raw = root.canonicalize()?;
    let result = (|| -> io::Result<()> {
        // 用扩展路径独立创建同名对照，普通路径误开其他项也会被检测出来。
        for (name, data) in [("目录", "a"), ("目录.", "bb"), ("目录 ", "ccc")] {
            let dir = raw.join(name);
            fs::create_dir(&dir)?;
            fs::write(dir.join("item"), data)?;
            fs::write(dir.join("item."), "other")?;
        }
        for (name, size) in [("目录", 1), ("目录.", 2), ("目录 ", 3)] {
            let dir = root.join(name);
            let path = dir.join("item");
            assert!(visible(&dir));
            assert_eq!(inspect(&path).unwrap().0, size);
            assert_eq!(reader(&path).unwrap().len, size as u64);
            assert_eq!(inspect(&dir.join("item.")).unwrap().0, 5);
            assert!(!visible(&dir.join("item ")));
        }
        let v = Volume::walk('C', root.clone(), String::new());
        assert_eq!((v.folders.len(), v.rows.len(), v.skipped), (3, 6, 0));
        Ok(())
    })();
    fs::remove_dir_all(raw)?;
    result
}

#[test]
fn live_filters_and_encoding() -> io::Result<()> {
    let q = Query::new(r#"dc:today da:>=2020-01-01 content:"资料 A/b""#)?;
    assert_eq!(q.1.dates.len(), 2);
    let re = q.1.content.unwrap();
    let mut scratch = Vec::new();
    let mut matches = |bytes: &[u8]| text_matches(bytes, &re, &mut scratch);
    assert!(matches("资料 a/b".as_bytes()));
    let bytes: Vec<u8> = "\u{feff}资料 a/B"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    assert!(matches(&bytes));
    assert!(!matches(&bytes[..bytes.len() - 1]));
    let mut shifted = vec![0; bytes.len() + 1];
    let start = usize::from(shifted.as_ptr().cast::<u16>().is_aligned());
    shifted[start..start + bytes.len()].copy_from_slice(&bytes);
    assert!(matches(&shifted[start..start + bytes.len()]));
    let mut big_endian: Vec<_> = "\u{feff}📁资料 a/B"
        .encode_utf16()
        .flat_map(u16::to_be_bytes)
        .collect();
    assert!(matches(&big_endian));
    big_endian.extend([0xd8, 0]);
    assert!(!matches(&big_endian));
    assert!(!matches(&[0xff, 0xfe]));
    assert!(!matches("资料 a/b\0".as_bytes()));
    let mut broken_utf8 = "资料 a/b".as_bytes().to_vec();
    broken_utf8.push(0xff);
    assert!(!matches(&broken_utf8));
    // 跨过向量边界的完整多字节字符应当命中，命中词后的零字节和无效编码仍须拒绝。
    for offset in [63, 64, 127, 128, 255, 512, 4095] {
        let mut text = vec![b'x'; offset];
        text.extend("📁资料 a/B".as_bytes());
        assert!(matches(&text));
        for suffix in [
            &[0][..],
            &[0xc0, 0xaf],
            &[0xed, 0xa0, 0x80],
            &[0xf0, 0x9f, 0x92],
        ] {
            let mut invalid = text.clone();
            invalid.extend(suffix);
            assert!(!matches(&invalid));
        }
        text[offset - 1] = 0;
        assert!(!matches(&text));
    }
    let mut broken_utf16 = bytes.clone();
    broken_utf16.extend(0xdc00_u16.to_le_bytes());
    assert!(!matches(&broken_utf16));
    let literal = Query::new(r#"content:"K+.[图片]""#)?.1.content.unwrap();
    for (text, expected) in [
        ("前面k+.[图片]后面", true),
        ("📁K+.[图片]", true),
        ("kxxxxxxxx图", false),
        ("k+.[图片x]", false),
    ] {
        let utf16: Vec<u8> = std::iter::once(0xfeff)
            .chain(text.encode_utf16())
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(
            text_matches(text.as_bytes(), &literal, &mut scratch),
            expected
        );
        assert_eq!(text_matches(&utf16, &literal, &mut scratch), expected);
    }
    assert!(!Query::new(r#""dupe:""#)?.1.active());
    for bad in [
        "dc:bad",
        "da:2025-02-29",
        "dupe: empty:",
        "content:",
        "content:x | y",
        "content:\"abc",
    ] {
        assert!(Query::new(bad).is_err(), "{bad}");
    }
    Ok(())
}

#[test]
fn live_reads_keep_exact_lengths_and_verify_duplicate_tails() -> io::Result<()> {
    let root = std::env::current_dir()?.join(format!("ZZInspect-{}", std::process::id()));
    fs::create_dir(&root)?;
    let result = std::panic::catch_unwind(|| -> io::Result<()> {
        let path = root.to_str().unwrap();
        let mut v = Volume {
            letter: path.chars().next().unwrap(),
            ..Default::default()
        };
        v.put_dir_name(10, 5, &path[3..]);
        let mut data = vec![b'_'; 1024 * 1024 + 8192];
        data[1024 * 1024..1024 * 1024 + 6].copy_from_slice(b"needle");
        for name in ["a", "b", "c", "tail", "short", "empty", "zero"] {
            let bytes: &[u8] = match name {
                "c" => {
                    // 首尾采样一致，只有第二次逐字节核验才能识别不同。
                    data[1024 * 1024] = b'!';
                    &data
                }
                "tail" => {
                    *data.last_mut().unwrap() = b'!';
                    &data
                }
                "short" => b"_",
                "empty" | "zero" => b"",
                _ => &data,
            };
            fs::write(root.join(name), bytes)?;
            v.put_name(None, 10, name);
        }
        let index = Index {
            volumes: vec![v],
            last: Instant::now(),
        };
        for (q, expected) in [
            ("file: content:needle", vec!["a", "b"]),
            ("dupe:", vec!["a", "b", "empty", "zero"]),
            ("content:needle dupe:", vec!["a", "b"]),
        ] {
            let hits = preview_live(&index, &Query::new(q)?)?;
            assert_eq!(
                hits,
                expected.iter().map(|s| root.join(s)).collect::<Vec<_>>(),
                "{q}"
            );
        }
        // 第一段完全相同。跨批同长度改写并还原修改时间，续查必须读取磁盘上的第二段。
        let query = Query::new("content:needle dupe:")?;
        let v = &index.volumes[0];
        let key = |i: usize| Key::new(v.letter as u8, i as u32, v.rows[i].revision);
        let mut scan = Inspection::default();
        let mut buffers = Buffers::default();
        for i in 0..2 {
            assert!(scan
                .inspect(&index, key(i), &query.1, &mut buffers, || true)
                .is_none());
        }
        assert_eq!(scan.pending.as_ref().unwrap().offset, 1024 * 1024);
        let b = root.join("b");
        let modified = fs::metadata(&b)?.modified()?;
        let mut changed = fs::read(&b)?;
        changed[1024 * 1024 + 100] ^= 1;
        fs::write(&b, &changed)?;
        File::options()
            .write(true)
            .open(&b)?
            .set_modified(modified)?;
        let mut next = Buffers::default();
        while scan.pending.is_some() {
            assert!(scan.resume(&index, key(1), &mut next).is_none());
        }
        Ok(())
    });
    fs::remove_dir_all(root)?;
    result.unwrap()
}

#[test]
fn live_content_keeps_prefix_when_indexed_lengths_are_stale() -> io::Result<()> {
    let root = std::env::current_dir()?.join(format!("ZZBody-{}", std::process::id()));
    fs::create_dir(&root)?;
    let result = std::panic::catch_unwind(|| -> io::Result<()> {
        let path = root.to_str().unwrap();
        let mut v = Volume {
            letter: path.chars().next().unwrap(),
            ..Default::default()
        };
        v.put_dir_name(10, 5, &path[3..]);
        let mut data = vec![b'_'; LARGE_BYTES as usize + 1];
        let mut view = View::new(1, 1, "read".into());
        view.compiled = Query::new("content:match")?;
        let mut expected = Vec::new();
        for i in 0..12 {
            let name = format!("item{i}");
            let hit = i % 3 != 1;
            data[..5].copy_from_slice(if hit { b"MATCH" } else { b"-----" });
            fs::write(root.join(&name), &data)?;
            v.put_name(None, 10, &name);
            v.catalog.attrs.set(i, (5, 100));
            let key = Key::new(v.letter as u8, i as u32, v.rows[i].revision);
            view.ordered.push(key);
            if hit {
                expected.push(key);
            }
        }
        let index = Index {
            volumes: vec![v],
            last: Instant::now(),
        };
        let name = format!(r"\\.\pipe\ZZBody-{}-{}", std::process::id(), new_revision());
        let pipe = super::super::listen(&name)?;
        let mut client = File::options().read(true).write(true).open(name)?;
        client.write_all(&[1, 0, 0, 0, 42])?;
        assert_eq!(super::super::receive(&pipe, 32)?, [42]);
        let mut total = 0;
        loop {
            let [hits, done, checked]: [usize; 3] =
                serde_json::from_slice(&view.advance_live(&pipe, &index)?)?;
            total += checked;
            assert!(checked > 0 && total <= 12);
            assert!(view.ordered[..hits] == expected[..hits]);
            if done != 0 {
                break;
            }
        }
        assert_eq!(total, 12);
        assert!(view.ordered == expected);
        Ok(())
    });
    fs::remove_dir_all(root)?;
    result.unwrap()
}

impl View {
    // 各线程独立模拟调用者，按顺序领取单项。到期后不再发放新任务，归并时只消费已领取的连续前缀。
    fn inspect_separate(
        &mut self,
        pipe: &File,
        index: &Index,
        start: Instant,
        count: usize,
        lanes: usize,
    ) -> io::Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
        let keys = &self.ordered[self.scanned..self.scanned + count];
        let filters = &self.compiled.1;
        let mut hits = [false; LIVE_BATCH];
        let work = std::sync::Mutex::new(keys.iter().zip(&mut hits).enumerate());
        let cutoff = AtomicUsize::new(count);
        // 首个位置预留一路，避免后面的较快文件占满两路后整批都无法前进。
        let large = AtomicUsize::new(1);
        run_workers(lanes, || {
            let _caller = Caller::enter(pipe)?;
            let mut buffers = Buffers::default();
            let mut scan = Inspection::default();
            let mut reserved = false;
            loop {
                let next = {
                    let mut work = work.lock().map_err(|_| invalid())?;
                    if cutoff.load(Relaxed) < count
                        || (work.len() != count && start.elapsed() >= LIVE_SLICE)
                    {
                        break;
                    }
                    work.next()
                };
                let Some((i, (&key, hit))) = next else {
                    break;
                };
                // 缓冲区跟随线程复用，申请过的一路在本批中可以继续读取大文件。
                let claim = || {
                    if !reserved && i != 0 && large.fetch_add(1, Relaxed) >= 2 {
                        // 实际文件比索引大时收回这一项及后续结果，留给下一批。
                        cutoff.fetch_min(i, Relaxed);
                        return false;
                    }
                    reserved = true;
                    true
                };
                *hit = scan
                    .inspect(index, key, filters, &mut buffers, claim)
                    .is_some();
                if i == 0 && !reserved {
                    large.fetch_sub(1, Relaxed);
                }
            }
            Ok(())
        })?;
        let checked =
            (count - work.into_inner().map_err(|_| invalid())?.len()).min(cutoff.into_inner());
        for &hit in &hits[..checked] {
            if hit {
                self.ordered[self.matched] = self.ordered[self.scanned];
                self.matched += 1;
            }
            self.scanned += 1;
        }
        Ok(())
    }
    pub(super) fn advance_live(&mut self, pipe: &File, index: &Index) -> io::Result<Vec<u8>> {
        let timer = Instant::now();
        let start = self.scanned;
        let count = LIVE_BATCH.min(self.ordered.len() - start);
        // 目录属性只用来估算并行内存。真实大小和日期始终取自磁盘，未知或大文件少用几路。
        let mut lanes = if self.compiled.1.duplicates {
            1
        } else {
            workers().min(count.div_ceil(3))
        };
        if self.compiled.1.content.is_some() && lanes > 2 {
            let large = self.ordered[start..start + count]
                .iter()
                .filter(|&&key| {
                    let Some((v, _)) = key.get(index) else {
                        return false;
                    };
                    let (size, modified) = v.catalog.attrs.get(key.access().2);
                    modified == 0 || !(0..=LARGE_BYTES as i64).contains(&size)
                })
                .take(3)
                .count();
            if large > 2 {
                lanes = 2;
            }
        }
        // 查重需要按原始次序维护首个样本和跨批比较进度。
        if lanes > 1 {
            self.inspect_separate(pipe, index, timer, count, lanes)?;
        } else {
            let _caller = Caller::enter(pipe)?;
            let mut buffers = Buffers::default();
            while self.scanned - start < count {
                let key = self.ordered[self.scanned];
                let hit = if self.inspection.pending.is_some() {
                    self.inspection.resume(index, key, &mut buffers)
                } else {
                    self.inspection
                        .inspect(index, key, &self.compiled.1, &mut buffers, || true)
                };
                if self.inspection.pending.is_none() {
                    self.scanned += 1;
                }
                if let Some(previous) = hit {
                    if let Some(first) = previous {
                        self.ordered[self.matched] = first;
                        self.matched += 1;
                    }
                    self.ordered[self.matched] = key;
                    self.matched += 1;
                }
                if timer.elapsed() >= LIVE_SLICE {
                    break;
                }
            }
        }
        let checked = self.scanned - start;
        let done = self.scanned == self.ordered.len();
        if done {
            self.ordered.truncate(self.matched);
            self.scanned = self.matched;
            self.inspection = Inspection::default();
        }
        Ok(serde_json::to_vec(&[self.matched, done as usize, checked])?)
    }
}
