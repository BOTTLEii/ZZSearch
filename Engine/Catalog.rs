use super::*;
use std::{
    collections::HashSet,
    mem::{offset_of, size_of},
    os::windows::io::FromRawHandle,
};
use windows_sys::Win32::{
    Foundation::{ERROR_NO_MORE_FILES, INVALID_HANDLE_VALUE},
    Storage::FileSystem::*,
};

// 大小通常不满 4 GiB。保留完整的 64 位修改时间，超出范围的大小按槽位单独保存。
#[derive(Default, Debug, PartialEq)]
pub(super) struct Attributes {
    rows: Vec<(u32, [u8; 8])>,
    large: HashMap<usize, i64>,
    segments: std::sync::OnceLock<Vec<u64>>,
}
impl Attributes {
    // 仅在第一次筛选大小或修改时间后跟踪变更，不增加装载快照的逐行开销。
    pub(super) fn segments(&self) -> &[u64] {
        self.segments
            .get_or_init(|| vec![0; self.rows.len().div_ceil(query::LOCATION_SEGMENT)])
    }
    pub fn try_reserve(&mut self, count: usize) -> Result<(), std::collections::TryReserveError> {
        self.rows.try_reserve(count)
    }
    pub fn get(&self, slot: usize) -> (i64, u64) {
        let (size, time) = self.rows[slot];
        let size = if size == u32::MAX {
            self.large.get(&slot).copied().unwrap_or(-1)
        } else {
            i64::from(size)
        };
        (size, u64::from_le_bytes(time))
    }
    #[inline]
    fn pack(&mut self, slot: usize, (size, time): (i64, u64)) -> (u32, [u8; 8]) {
        let small = u32::try_from(size).unwrap_or(u32::MAX);
        if small == u32::MAX && size != -1 {
            self.large.insert(slot, size);
        } else if self.rows.get(slot).is_some_and(|row| row.0 == u32::MAX) {
            self.large.remove(&slot);
        }
        if let Some(parts) = self.segments.get_mut() {
            let i = slot / query::LOCATION_SEGMENT;
            if parts.len() <= i {
                parts.resize(i + 1, 0);
            }
            parts[i] += 1;
        }
        (small, time.to_le_bytes())
    }
    pub fn set(&mut self, slot: usize, attrs: (i64, u64)) {
        self.rows[slot] = self.pack(slot, attrs);
    }
    // 只用于加载期间。查询分段尚未建立，大文件表中的槽号随整块行一起移动。
    pub(super) fn append_loaded(&mut self, other: &mut Self) {
        debug_assert!(self.segments.get().is_none() && other.segments.get().is_none());
        let base = self.rows.len();
        self.rows.append(&mut other.rows);
        self.large.extend(
            other
                .large
                .drain()
                .map(|(slot, value)| (base + slot, value)),
        );
    }
    pub fn push(&mut self, attrs: (i64, u64)) {
        let item = self.pack(self.rows.len(), attrs);
        append_record(&mut self.rows, item);
    }
}
#[cfg(test)]
impl FromIterator<(i64, u64)> for Attributes {
    fn from_iter<T: IntoIterator<Item = (i64, u64)>>(items: T) -> Self {
        let mut attrs = Self::default();
        for item in items {
            attrs.push(item);
        }
        attrs
    }
}

// 同一个 NTFS 文件号下的各路径分别参与搜索和权限核验。保留原有主槽，额外槽只占少数。
#[derive(Default)]
pub(super) struct Catalog {
    pub links: HashMap<u64, Vec<usize>>,
    pub attrs: Attributes,
    pub pending: Vec<u64>,
    // 仅首次补扫可在页边界暂停。目录仍在队尾，句柄保存下一页的位置。
    resume: Option<(u64, File)>,
    // 仅在首次枚举与日志回放之间保留，目录发生变化后要重新核查。
    pub(super) verified: HashSet<u64>,
    pub complete: bool,
    pub missed: HashMap<u64, (i32, bool)>,
    pub retry_dirs: Option<Instant>,
    pub paused: Option<(Instant, String)>,
    pub repaired: bool,
    pub changes: HashSet<(u64, u64)>,
    pub dirty: Vec<u64>,
    pub recheck: std::sync::Mutex<Vec<u64>>,
    retry: HashSet<u64>,
    retry_at: Option<Instant>,
    pub updates: u64,
}

type CatalogEntry = (u64, Node, (i64, u64));

fn by_id(volume: &File, id: u64, access: u32) -> io::Result<File> {
    let descriptor = FILE_ID_DESCRIPTOR {
        dwSize: size_of::<FILE_ID_DESCRIPTOR>() as u32,
        Type: FileIdType,
        Anonymous: FILE_ID_DESCRIPTOR_0 { FileId: id as i64 },
    };
    let handle = unsafe {
        OpenFileById(
            volume.as_raw_handle(),
            &descriptor,
            access,
            7,
            std::ptr::null(),
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_handle(handle) })
}

// MFT 枚举可能返回 $Extend 或 $Extend\$Deleted 下的项，但不返回其父记录。
// $Deleted 的编号因卷而异，只认可按文件编号实际打开并确认的 NTFS 元数据目录。
fn metadata_directory(dir: &File) -> bool {
    let mut buf = [0u16; 260];
    let n = unsafe {
        GetFinalPathNameByHandleW(dir.as_raw_handle(), buf.as_mut_ptr(), buf.len() as u32, 0)
    } as usize;
    if n == 0 || n >= buf.len() {
        return false;
    }
    let path = String::from_utf16_lossy(&buf[..n]);
    path.strip_prefix(r"\\?\")
        .and_then(|p| p.get(1..))
        .is_some_and(|p| p == r":\$Extend" || p.starts_with(r":\$Extend\"))
}

pub(super) fn metadata_parent(letter: char, id: u64) -> bool {
    open(letter)
        .and_then(|disk| by_id(&disk, id, FILE_READ_ATTRIBUTES))
        .is_ok_and(|dir| metadata_directory(&dir))
}

pub(super) fn directory_exists(volume: &File, id: u64) -> bool {
    by_id(volume, id, FILE_READ_ATTRIBUTES)
        .is_ok_and(|f| f.metadata().is_ok_and(|m| m.is_dir()) && !metadata_directory(&f))
}

#[test]
#[ignore = "只读核查实际 NTFS 目录枚举错误，汇总错误码和重解析点，不输出路径"]
fn audit_directories() -> io::Result<()> {
    for letter in ['C', 'D'] {
        let mut v = Volume::mft(letter)?;
        let disk = open(letter)?;
        v.schedule_catalog();
        let mut errors = std::collections::BTreeMap::new();
        let mut buffer = vec![0u64; 8192];
        while let Some(id) = v.catalog.pending.pop() {
            if let Err(e) = v.read_children(&disk, id, &mut buffer, None) {
                let link = by_id(&disk, id, FILE_READ_ATTRIBUTES)
                    .and_then(|f| f.metadata())
                    .ok()
                    .map(|m| m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0);
                *errors.entry((e.raw_os_error(), link)).or_insert(0usize) += 1;
            }
        }
        println!("audit,{letter},dirs={},errors={errors:?}", v.dirs.len());
    }
    Ok(())
}
impl Volume {
    pub(super) fn file_identity(file: &File) -> Option<(u64, i64, u64)> {
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0
            || info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0
        {
            return None;
        }
        let pair = |hi: u32, lo: u32| (u64::from(hi) << 32) | u64::from(lo);
        Some((
            pair(info.nFileIndexHigh, info.nFileIndexLow),
            pair(info.nFileSizeHigh, info.nFileSizeLow) as i64,
            pair(
                info.ftLastWriteTime.dwHighDateTime,
                info.ftLastWriteTime.dwLowDateTime,
            ),
        ))
    }
    // 长期开着的写句柄可能让目录枚举和快照保留旧属性。复用访问核验的句柄找出差异。
    // 这里只登记已知的卷内编号，实际属性由服务按编号重读，不信任客户端路径解析的结果。
    pub(super) fn checked_file_attrs(&self, slot: usize, file: &File) -> Option<(i64, u64)> {
        if self.cursor.is_none() || !self.catalog.complete {
            return None;
        }
        let (id, size, modified) = Self::file_identity(file)?;
        if self.catalog.attrs.get(slot) != (size, modified) && self.paths(id).any(|p| p == slot) {
            self.catalog.recheck.lock().unwrap().push(id);
        }
        Some((size, modified))
    }
    // 独占写入期间属性可能暂时无法读取。等待后再尝试，避免空闲循环反复打开同一文件。
    pub(super) fn attrs_pending(&mut self) -> bool {
        if self
            .catalog
            .retry_at
            .is_some_and(|due| Instant::now() >= due)
        {
            self.catalog.retry_at = None;
            self.catalog
                .recheck
                .get_mut()
                .unwrap()
                .extend(self.catalog.retry.drain());
        }
        !self.catalog.dirty.is_empty() || !self.catalog.recheck.get_mut().unwrap().is_empty()
    }
    // 读文件内容或时间发生变化的编号。缺失时由可见行按需读取，避免依赖旧属性。
    pub(super) fn refresh_attrs(&mut self, volume: &File) {
        let start = Instant::now();
        for _ in 0..512 {
            let force = self.catalog.recheck.get_mut().unwrap().pop();
            let Some(id) = force.or_else(|| self.catalog.dirty.pop()) else {
                break;
            };
            let Some(first) = self.slots.get(id) else {
                continue;
            };
            if force.is_none()
                && self.catalog.attrs.get(first).1 != 0
                && !self.catalog.links.contains_key(&id)
            {
                continue;
            }
            let result = by_id(volume, id, FILE_READ_ATTRIBUTES).and_then(|f| f.metadata());
            self.apply_attrs(id, first, result);
            if start.elapsed() >= Duration::from_millis(3) {
                break;
            }
        }
    }
    // 仅前台属性查询遇到大量改写时并行读取。同一编号可对应多条日志和多个硬链接。
    pub(super) fn refresh_filter_attrs(&mut self, volume: &File) -> io::Result<()> {
        let len = self.catalog.dirty.len();
        if len < 128 {
            self.refresh_attrs(volume);
            return Ok(());
        }
        let start = len.saturating_sub(1024);
        let mut ids = self.catalog.dirty[start..].to_vec();
        ids.sort_unstable();
        ids.dedup();
        let mut reads = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(first) = self.slots.get(id) {
                if self.catalog.attrs.get(first).1 == 0 || self.catalog.links.contains_key(&id) {
                    reads.push((id, first, None));
                }
            }
        }
        let workers = std::thread::available_parallelism()
            .map_or(4, usize::from)
            .min(8);
        distribute(workers, reads.chunks_mut(16), |chunk| {
            for (id, _, result) in chunk {
                *result = Some(by_id(volume, *id, FILE_READ_ATTRIBUTES).and_then(|f| f.metadata()));
            }
        })?;
        // 并行读取完成后再移除队列，线程池失败时仍能从原批次重试。
        self.catalog.dirty.truncate(start);
        for (id, first, result) in reads {
            self.apply_attrs(id, first, result.ok_or_else(invalid)?);
        }
        Ok(())
    }
    fn apply_attrs(&mut self, id: u64, first: usize, result: io::Result<fs::Metadata>) {
        if let Ok(m) = result {
            for i in std::iter::once(first)
                .chain(self.catalog.links.get(&id).into_iter().flatten().copied())
            {
                let attr = (m.len() as i64, m.last_write_time());
                let old = self.catalog.attrs.get(i);
                if old != attr {
                    if old.1 != 0 {
                        self.rows[i].attributes_changed();
                    }
                    self.catalog.attrs.set(i, attr);
                    self.catalog.updates += 1;
                }
            }
        } else if result.as_ref().is_err_and(locked) {
            self.catalog.retry.insert(id);
            self.catalog
                .retry_at
                .get_or_insert_with(|| Instant::now() + Duration::from_secs(5));
        }
    }
    pub(super) fn paths(&self, id: u64) -> impl Iterator<Item = usize> + '_ {
        self.slots
            .get(id)
            .into_iter()
            .chain(self.catalog.links.get(&id).into_iter().flatten().copied())
    }
    pub(super) fn remember(&mut self, id: u64, node: Node, attrs: (i64, u64)) -> usize {
        let existing = self.paths(id).find(|&i| {
            let old = &self.rows[i].node;
            old.parent == node.parent && old.name.get(&self.names) == node.name.as_ref()
        });
        let i = if let Some(i) = existing {
            i
        } else {
            let primary = self.slots.remove(id);
            self.put(Some(id), node);
            let added = self.slots.get(id).unwrap();
            if let Some(first) = primary {
                self.slots.insert(id, first);
                self.catalog.links.entry(id).or_default().push(added);
            }
            added
        };
        let old = self.catalog.attrs.get(i);
        if old != attrs {
            if old.1 != 0 {
                self.rows[i].attributes_changed();
            }
            self.catalog.attrs.set(i, attrs);
            self.catalog.updates += 1;
        }
        i
    }
    pub(super) fn unlink(&mut self, id: u64, i: usize) {
        self.remember_path(i);
        if self.slots.get(id) == Some(i) {
            self.slots.remove(id);
            if let Some(next) = self.catalog.links.get_mut(&id).and_then(Vec::pop) {
                self.slots.insert(id, next);
            }
        } else if let Some(others) = self.catalog.links.get_mut(&id) {
            others.retain(|&slot| slot != i);
        }
        if self.catalog.links.get(&id).is_some_and(Vec::is_empty) {
            self.catalog.links.remove(&id);
        }
        let r = &mut self.rows[i];
        self.dead += r.node.name.len();
        r.revision = new_revision();
        r.node.name = Name::default();
        self.catalog.attrs.set(i, (0, 0));
        self.free.push(i);
    }
    pub(super) fn schedule_catalog(&mut self) {
        if self.catalog.complete || !self.catalog.pending.is_empty() {
            return;
        }
        let verified = std::mem::take(&mut self.catalog.verified);
        let mut ids = self
            .dirs
            .keys()
            .filter(|id| !verified.contains(id))
            .copied()
            .collect::<Vec<_>>();
        if let Some(root) = self
            .rows
            .iter()
            .map(|r| r.node.parent)
            .chain(self.folders.iter().map(|d| d.node.parent))
            .find(|id| id & 0xffff_ffff_ffff == 5)
        {
            ids.push(root)
        }
        ids.sort_unstable_by_key(|n| std::cmp::Reverse(n & 0xffff_ffff_ffff));
        self.catalog.pending = ids;
    }
    pub(super) fn record_name(units: &[u16]) -> Option<String> {
        let name = String::from_utf16(units).ok()?;
        if name
            .bytes()
            .fold(false, |bad, c| bad | matches!(c, b'\\' | b'/' | b':' | 0))
        {
            return None;
        }
        Some(name)
    }
    // 日志补扫和普通扫描共用分页与边界检查。只有消费完一页才允许从同一句柄继续。
    pub(super) fn directory_records(
        dir: &File,
        buffer: &mut [u64],
        mut visit: impl FnMut(&FILE_ID_BOTH_DIR_INFO, &[u16]) -> bool,
        mut pause: impl FnMut(usize) -> bool,
    ) -> io::Result<bool> {
        let mut seen = 0;
        let capacity = std::mem::size_of_val(buffer);
        loop {
            let ok = unsafe {
                GetFileInformationByHandleEx(
                    dir.as_raw_handle(),
                    FileIdBothDirectoryInfo,
                    buffer.as_mut_ptr().cast(),
                    capacity as u32,
                )
            };
            if ok == 0 {
                let e = io::Error::last_os_error();
                if e.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                    break;
                }
                return Err(e);
            }
            let mut offset = 0;
            loop {
                if offset + size_of::<FILE_ID_BOTH_DIR_INFO>() > capacity
                    || !offset.is_multiple_of(8)
                {
                    return Err(invalid());
                }
                let rec = unsafe {
                    &*buffer
                        .as_ptr()
                        .add(offset / 8)
                        .cast::<FILE_ID_BOTH_DIR_INFO>()
                };
                let len = rec.FileNameLength as usize;
                if len == 0
                    || !len.is_multiple_of(2)
                    || offset + offset_of!(FILE_ID_BOTH_DIR_INFO, FileName) + len > capacity
                {
                    return Err(invalid());
                }
                if rec.NextEntryOffset != 0
                    && (rec.NextEntryOffset as usize)
                        < offset_of!(FILE_ID_BOTH_DIR_INFO, FileName) + len
                {
                    return Err(invalid());
                }
                let units = unsafe {
                    std::slice::from_raw_parts(
                        buffer
                            .as_ptr()
                            .cast::<u8>()
                            .add(offset + offset_of!(FILE_ID_BOTH_DIR_INFO, FileName))
                            .cast::<u16>(),
                        len / 2,
                    )
                };
                seen += 1;
                if units != [b'.' as u16] && units != [b'.' as u16; 2] && !visit(rec, units) {
                    return Ok(false);
                }
                if rec.NextEntryOffset == 0 {
                    break;
                }
                offset += rec.NextEntryOffset as usize;
            }
            // 系统已经推进到下一页，当前页必须消费完才可让出管道。
            if pause(seen) {
                return Ok(false);
            }
        }
        Ok(true)
    }
    // 按卷内目录编号打开，不通过用户可变的路径解析目录联接。
    // 大目录允许调用方提前停止，改用逐项合并，避免为整个目录保留临时副本。
    fn enumerate_children(
        dir: &File,
        parent: u64,
        buffer: &mut [u64],
        only: Option<&HashSet<u64>>,
        deadline: Option<Instant>,
        mut visit: impl FnMut(u64, Node, (i64, u64)) -> bool,
    ) -> io::Result<bool> {
        Self::directory_records(
            dir,
            buffer,
            |rec, units| {
                let id = rec.FileId as u64;
                if rec.FileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0
                    && only.is_none_or(|ids| ids.contains(&id))
                {
                    if let Some(name) = Self::record_name(units) {
                        return visit(
                            id,
                            Node {
                                parent,
                                name: name.into(),
                            },
                            (rec.EndOfFile, rec.LastWriteTime as u64),
                        );
                    }
                }
                true
            },
            |_| deadline.is_some_and(|end| Instant::now() >= end),
        )
    }
    fn read_initial(
        &mut self,
        volume: &File,
        parent: u64,
        buffer: &mut [u64],
        deadline: Instant,
    ) -> io::Result<()> {
        let dir = match self.catalog.resume.take() {
            Some((id, dir)) if id == parent => dir,
            _ => by_id(volume, parent, FILE_LIST_DIRECTORY)?,
        };
        let done = Self::enumerate_children(
            &dir,
            parent,
            buffer,
            None,
            Some(deadline),
            |id, node, attrs| {
                if self.slots.get(id).is_some() {
                    self.remember(id, node, attrs);
                }
                true
            },
        )?;
        if !done {
            self.catalog.resume = Some((parent, dir));
        }
        Ok(())
    }
    fn read_children(
        &mut self,
        volume: &File,
        parent: u64,
        buffer: &mut [u64],
        only: Option<&HashSet<u64>>,
    ) -> io::Result<()> {
        let mut stale = HashMap::new();
        let mut track = |id| {
            for i in self.paths(id) {
                if self.rows[i].node.parent == parent {
                    stale.insert(i, id);
                }
            }
        };
        if let Some(ids) = only {
            ids.iter().copied().for_each(track);
        } else if self.catalog.complete && self.catalog.missed.contains_key(&parent) {
            // 先前目录不可读时保留了旧别名。重试成功后核对该目录，不能误删其他目录中的链接。
            for &id in self.catalog.links.keys() {
                track(id);
            }
        }
        let dir = by_id(volume, parent, FILE_LIST_DIRECTORY)?;
        Self::enumerate_children(&dir, parent, buffer, only, None, |id, node, attrs| {
            if only.is_some() || self.slots.get(id).is_some() {
                let i = self.remember(id, node, attrs);
                stale.remove(&i);
            }
            true
        })?;
        // 整个目录读取成功后才移除已经消失的别名。
        for (i, id) in stale {
            self.unlink(id, i);
            self.catalog.updates += 1;
        }
        Ok(())
    }
    // 不跟随联接点，不调整调用权限。按目录编号去重，只在完整枚举成功后解除缺失标记。
    fn record_failure(&mut self, volume: &File, parent: u64, error: io::Error) {
        let link = by_id(volume, parent, FILE_READ_ATTRIBUTES)
            .and_then(|f| f.metadata())
            .is_ok_and(|m| m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0);
        let issue = (error.raw_os_error().unwrap_or(-1), link);
        self.catalog.repaired |= self.catalog.missed.insert(parent, issue) != Some(issue);
        self.catalog
            .retry_dirs
            .get_or_insert(Instant::now() + Duration::from_secs(60));
    }
    pub(super) fn retry_catalog(&mut self) -> bool {
        if self.catalog.complete
            && self.catalog.pending.is_empty()
            && self
                .catalog
                .retry_dirs
                .is_some_and(|due| due <= Instant::now())
        {
            self.catalog.retry_dirs = None;
            self.catalog
                .pending
                .extend(self.catalog.missed.keys().copied());
        }
        !self.catalog.pending.is_empty()
    }
    // 枚举 MFT 时同步投递已知目录。只跳过完整读完并合并的目录，其余交给正常补扫。
    pub(super) fn read_mft_with_catalog(&mut self, volume: &File) -> io::Result<()> {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            mpsc::sync_channel,
            Mutex,
        };
        // 队列同时限制目录数和文件数。遇到超大卷时放弃预读机会，后续仍逐目录核查。
        let queued = AtomicUsize::new(0);
        let mut name_bytes = 0;
        let (push, work) = sync_channel::<Vec<u64>>(256);
        let work = Mutex::new(work);
        let (send, results) = sync_channel(1536);

        let mut later = Vec::new();
        let workers =
            std::thread::available_parallelism().map_or(2, |n| n.get().div_ceil(2).min(6));
        std::thread::scope(|scope| -> io::Result<()> {
            for _ in 0..workers {
                let work = &work;
                let queued = &queued;
                let send = send.clone();
                let started = std::thread::Builder::new().spawn_scoped(scope, move || {
                    // 预读以小目录为主。页满时继续枚举，超过预读上限的目录仍走完整补扫。
                    let mut buf = vec![0u64; 1024];
                    loop {
                        let Ok(jobs) = work.lock().unwrap().recv() else {
                            break;
                        };
                        for parent in jobs {
                            if let Some(items) =
                                Self::read_small_directory(volume, parent, &mut buf, 2048)
                            {
                                if queued.load(Ordering::Relaxed) >= 65536 {
                                    continue;
                                }
                                queued.fetch_add(items.len(), Ordering::Relaxed);
                                if send.send((parent, items)).is_err() {
                                    return;
                                }
                            }
                        }
                    }
                });
                // 线程不足时降低并发，没有读到的目录仍会留在待核查列表。
                if started.is_err() {
                    break;
                }
            }
            drop(send);
            let mut batch = Vec::new();
            let mut merge = |v: &mut Self, (parent, items): (u64, Vec<CatalogEntry>)| {
                queued.fetch_sub(items.len(), Ordering::Relaxed);
                let mut complete = true;
                for (id, node, attrs) in items {
                    if v.slots.get(id).is_some() {
                        v.remember(id, node, attrs);
                    } else if later.len() < 524288
                        && name_bytes + node.name.len() <= 24 * 1024 * 1024
                    {
                        name_bytes += node.name.len();
                        later.push((id, node, attrs));
                    } else {
                        complete = false;
                    }
                }
                if complete {
                    v.catalog.verified.insert(parent);
                }
            };
            let read = self.read_mft(volume, |v, b| {
                v.ingest(b, false, |id| {
                    batch.push(id);
                    // 队列满时不能阻塞枚举线程，它还要消费结果。
                    if batch.len() == 16 {
                        let _ = push.try_send(std::mem::take(&mut batch));
                    }
                })?;
                for result in results.try_iter() {
                    merge(v, result);
                }
                Ok(())
            });
            drop(push);
            for result in results {
                merge(self, result);
            }
            read
        })?;
        // 子项可能先于对应的 MFT 记录出现，只合并最终有完整编号的项。
        for (id, node, attrs) in later {
            if self.slots.get(id).is_some() {
                self.remember(id, node, attrs);
            } else {
                self.catalog.verified.remove(&node.parent);
            }
        }
        Ok(())
    }
    fn read_small_directory(
        volume: &File,
        parent: u64,
        buffer: &mut [u64],
        max: usize,
    ) -> Option<Vec<CatalogEntry>> {
        let mut entries = Vec::new();
        let dir = by_id(volume, parent, FILE_LIST_DIRECTORY).ok()?;
        let read = Self::enumerate_children(&dir, parent, buffer, None, None, |id, node, attrs| {
            if entries.len() >= max {
                return false;
            }
            entries.push((id, node, attrs));
            true
        });
        matches!(read, Ok(true)).then_some(entries)
    }
    // 预读只用于首次补扫。工作线程不修改索引，按待核查队列原顺序返回。
    fn prefetch_children(
        &self,
        volume: &File,
        count: usize,
        deadline: Instant,
    ) -> Vec<(u64, Option<Vec<CatalogEntry>>)> {
        let mut results = self
            .catalog
            .pending
            .iter()
            .rev()
            .take(count)
            .map(|&parent| (parent, None))
            .collect::<Vec<_>>();
        let dirs = &self.dirs;
        let result = distribute(8, results.chunks_mut(8), |chunk| {
            let mut buffer = vec![0u64; 8192];
            for (parent, slot) in chunk {
                if Instant::now() >= deadline {
                    break;
                }
                if *parent & 0xffff_ffff_ffff != 5 && !dirs.contains_key(parent) {
                    continue;
                }
                *slot = Self::read_small_directory(volume, *parent, &mut buffer, 1024);
            }
        });
        if result.is_err() {
            results.clear();
        }
        results
    }
    pub(super) fn catalog_step(&mut self, volume: &File, limit: usize) {
        self.catalog_until(volume, limit, Instant::now() + Duration::from_millis(9));
    }
    pub(super) fn catalog_until(&mut self, volume: &File, limit: usize, deadline: Instant) {
        let mut buffer = vec![0u64; 8192];
        let mut prefetched = Vec::new().into_iter();
        for left in (1..=limit).rev() {
            if prefetched.len() == 0 && !self.catalog.complete && self.catalog.resume.is_none() {
                let count = left.min(self.catalog.pending.len()).min(128);
                if count >= 64 {
                    prefetched = self.prefetch_children(volume, count, deadline).into_iter();
                }
            }
            let Some(parent) = self.catalog.pending.pop() else {
                break;
            };
            let children = prefetched.next().and_then(|(id, entries)| {
                debug_assert_eq!(id, parent);
                entries
            });
            if parent & 0xffff_ffff_ffff != 5 && !self.dirs.contains_key(&parent) {
                self.catalog.resume = None;
                self.catalog.repaired |= self.catalog.missed.remove(&parent).is_some();
                continue;
            }
            let result = if let Some(entries) = children {
                for (id, node, attrs) in entries {
                    if self.slots.get(id).is_some() {
                        self.remember(id, node, attrs);
                    }
                }
                Ok(())
            } else if !self.catalog.complete {
                let result = self.read_initial(volume, parent, &mut buffer, deadline);
                if self.catalog.resume.is_some() {
                    self.catalog.pending.push(parent);
                    break;
                }
                result
            } else {
                // 重试要在整目录成功后清理消失的硬链接，不能分段提交。
                self.read_children(volume, parent, &mut buffer, None)
            };
            match result {
                Ok(()) => self.catalog.repaired |= self.catalog.missed.remove(&parent).is_some(),
                Err(err) => self.record_failure(volume, parent, err),
            }
            // 已读完的相邻目录先合并，避免下批重复读取。耗时较长的串行回退留到下一批。
            if Instant::now() >= deadline
                && !matches!(prefetched.as_slice().first(), Some((_, Some(_))))
            {
                break;
            }
        }
        if self.catalog.pending.is_empty() && !self.catalog.complete {
            self.catalog.complete = true;
            // 首次补扫会收集整卷目录编号，后续只需重试少量遗漏目录。
            self.catalog.pending = Vec::new();
            // 父目录无法列出时，仍可尝试按文件编号补齐已知项的属性。
            if !self.catalog.missed.is_empty() {
                self.catalog.dirty.extend(
                    self.slots.iter().filter_map(|(id, slot)| {
                        (self.catalog.attrs.get(slot).1 == 0).then_some(id)
                    }),
                );
            }
        }
    }
    pub(super) fn reconcile(&mut self, f: &File) {
        if self.catalog.changes.is_empty() {
            return;
        }
        // 同批日志可能涉及同一目录下的大量硬链接，只枚举一次该目录。
        let mut parents: HashMap<u64, HashSet<u64>> = HashMap::new();
        for (id, parent) in std::mem::take(&mut self.catalog.changes) {
            if self.slots.get(id).is_some() {
                parents.entry(parent).or_default().insert(id);
            }
        }
        let mut buffer = vec![0u64; 8192];
        for (parent, ids) in parents {
            if let Err(err) = self.read_children(f, parent, &mut buffer, Some(&ids)) {
                if parent & 0xffff_ffff_ffff == 5 || self.dirs.contains_key(&parent) {
                    self.record_failure(f, parent, err);
                }
            }
        }
    }
}
