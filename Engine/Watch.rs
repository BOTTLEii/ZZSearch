use super::*;
use std::{cell::UnsafeCell, collections::BTreeMap, path::Path, ptr::null_mut};
use windows_sys::Win32::{
    Foundation::{ERROR_IO_INCOMPLETE, ERROR_IO_PENDING},
    Storage::FileSystem::*,
    System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
};

// 普通模式没有 USN 游标。扫描开始前就订阅，扫描和写快照期间的变更也要补上。
// 每个订阅独占一个句柄，缓冲区与 OVERLAPPED 在完成或取消前始终位于同一堆地址。
// 全卷批量构建时，两次轮询之间会积压数千条长路径。
const FILE_BYTES: usize = 1024 * 1024;
// 批量修改继承权限时，安全通知也会携带整棵子树的长路径。
const SECURITY_BYTES: usize = 512 * 1024;
const SECURITY_LIMIT: usize = 2048;
struct SecurityBudget {
    left: usize,
    siblings: usize,
    initial: usize,
    started: Instant,
}
impl SecurityBudget {
    fn new(left: usize) -> Self {
        Self {
            left,
            siblings: 4096,
            initial: left,
            started: Instant::now(),
        }
    }
    // 在开下一个句柄前检查。保留小批原有的核验额度，额外工作不能长期占用管道。
    fn check(&self) -> Result<(), &'static str> {
        if self.left == 0 {
            return Err("核验项超限");
        }
        if self.initial - self.left >= 128 && self.started.elapsed() >= Duration::from_millis(80) {
            return Err("局部核验超时");
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Default)]
struct Change {
    renamed: bool,
    added: bool,
    id: Option<u64>,
}
type Changes = BTreeMap<String, Change>;

// 只有多个名称指向同一文件时才保存槽位环。它只提示哪些路径要重读，不传递属性或权限。
#[derive(Default)]
pub(super) struct ScanLinks(HashMap<u32, u32, std::hash::BuildHasherDefault<FileIdHasher>>);
impl ScanLinks {
    pub(super) fn join(&mut self, mut first: u32, mut other: u32) {
        if first == other {
            return;
        }
        if self.0.contains_key(&other) {
            if self.0.contains_key(&first) {
                return;
            }
            std::mem::swap(&mut first, &mut other);
        }
        let next = self.0.insert(first, other).unwrap_or(first);
        self.0.insert(other, next);
    }
    fn detach(&mut self, slot: u32, check: &mut Vec<u32>) {
        // 同批删除多个名称时只拆一次。核验阶段根据仍在的文件重新建立关联。
        let mut current = slot;
        while let Some(next) = self.0.remove(&current) {
            if next == slot {
                break;
            }
            check.push(next);
            current = next;
        }
    }
}

// 旧系统和部分文件系统只支持普通通知，在这些卷上保留保守的改名处理。
type ReadExtended = unsafe extern "system" fn(
    windows_sys::Win32::Foundation::HANDLE,
    *mut std::ffi::c_void,
    u32,
    i32,
    u32,
    *mut u32,
    *mut OVERLAPPED,
    windows_sys::Win32::System::IO::LPOVERLAPPED_COMPLETION_ROUTINE,
    READ_DIRECTORY_NOTIFY_INFORMATION_CLASS,
) -> i32;
fn extended_api() -> Option<ReadExtended> {
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
    unsafe {
        let module = GetModuleHandleA(c"kernel32.dll".as_ptr().cast());
        if module.is_null() {
            return None;
        }
        let entry = GetProcAddress(module, c"ReadDirectoryChangesExW".as_ptr().cast())?;
        Some(std::mem::transmute::<
            unsafe extern "system" fn() -> isize,
            ReadExtended,
        >(entry))
    }
}
pub(super) struct Watch {
    files: Subscription,
    security: Option<Subscription>,
    access_epoch: u64,
    // 只保留次数与最近一次原因，诊断中不保留路径、文件编号或用户信息。
    pub(super) rechecks: (u64, &'static str),
    permissions: Changes,
    changes: Changes,
    children: Vec<Vec<u32>>,
    check_files: Vec<u32>,
}
struct Subscription {
    dir: File,
    filter: u32,
    extended: Option<ReadExtended>,
    op: Box<UnsafeCell<OVERLAPPED>>,
    buffer: Box<[UnsafeCell<u32>]>,
    pending: bool,
}
impl Drop for Subscription {
    fn drop(&mut self) {
        if self.pending {
            let handle = self.dir.as_raw_handle();
            unsafe {
                CancelIoEx(handle, self.op.get());
                GetOverlappedResult(handle, self.op.get(), &mut 0, 1);
            }
        }
    }
}
impl Subscription {
    fn new(root: &Path, filter: u32, bytes: usize) -> io::Result<Self> {
        let dir = File::options()
            .access_mode(FILE_LIST_DIRECTORY)
            .share_mode(7)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED)
            .open(root)?;
        let mut w = Self {
            dir,
            filter,
            extended: if filter == FILE_NOTIFY_CHANGE_SECURITY {
                extended_api()
            } else {
                None
            },
            op: Box::new(UnsafeCell::new(OVERLAPPED::default())),
            buffer: (0..bytes / 4).map(|_| UnsafeCell::new(0)).collect(),
            pending: false,
        };
        if let Err(e) = w.listen() {
            if w.extended.take().is_none() {
                return Err(e);
            }
            w.listen()?;
        }
        Ok(w)
    }
    fn listen(&mut self) -> io::Result<()> {
        *self.op.get_mut() = OVERLAPPED::default();
        let dir = self.dir.as_raw_handle();
        let data = self.buffer.as_ptr().cast_mut().cast();
        let n = std::mem::size_of_val(&*self.buffer) as u32;
        let ok = unsafe {
            if let Some(read) = self.extended {
                read(
                    dir,
                    data,
                    n,
                    1,
                    self.filter,
                    null_mut(),
                    self.op.get(),
                    None,
                    ReadDirectoryNotifyExtendedInformation,
                )
            } else {
                ReadDirectoryChangesW(
                    dir,
                    data,
                    n,
                    1,
                    self.filter,
                    null_mut(),
                    self.op.get(),
                    None,
                )
            }
        };
        if ok == 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
                return Err(e);
            }
        }
        self.pending = true;
        Ok(())
    }
    fn poll(&mut self, changes: &mut Changes) -> io::Result<()> {
        // 首次完成可能只包含第一条通知。重新订阅后立即取出内核已积压的一批，
        // 不等待新写入，也不让持续写入的目录独占查询线程。
        if self.poll_batch(changes)? {
            self.poll_batch(changes)?;
        }
        Ok(())
    }
    fn poll_batch(&mut self, changes: &mut Changes) -> io::Result<bool> {
        let mut n = 0;
        if unsafe { GetOverlappedResult(self.dir.as_raw_handle(), self.op.get(), &mut n, 0) } == 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() == Some(ERROR_IO_INCOMPLETE as i32) {
                return Ok(false);
            }
            self.pending = false;
            return Err(e);
        }
        self.pending = false;
        let result = if n == 0 || n as usize > std::mem::size_of_val(&*self.buffer) {
            Err(io::Error::other("目录通知缓冲区溢出"))
        } else {
            let bytes = unsafe {
                std::slice::from_raw_parts(self.buffer.as_ptr().cast::<u8>(), n as usize)
            };
            parse(bytes, changes, self.extended.is_some())
        };
        // 安全通知溢出只需让整卷权限失效，仍可继续监听后续变更。
        self.listen()?;
        result.map(|_| true)
    }
}

// 合并同一名称的连续写入。重命名前后分别核对最终状态，不依赖两条通知恰好属于同一批。
fn parse(mut data: &[u8], changes: &mut Changes, extended: bool) -> io::Result<()> {
    let start = if extended {
        std::mem::offset_of!(FILE_NOTIFY_EXTENDED_INFORMATION, FileName)
    } else {
        std::mem::offset_of!(FILE_NOTIFY_INFORMATION, FileName)
    };
    loop {
        let offset = u32::from_le_bytes(number(data, 0)?) as usize;
        let action = u32::from_le_bytes(number(data, 4)?);
        let len = u32::from_le_bytes(number(data, start - 4)?) as usize;
        let id = if extended {
            let offset = std::mem::offset_of!(FILE_NOTIFY_EXTENDED_INFORMATION, FileId);
            Some(u64::from_le_bytes(number(data, offset)?)).filter(|&id| id != 0)
        } else {
            None
        };
        if !(1..=5).contains(&action)
            || len == 0
            || !len.is_multiple_of(2)
            || len + start > data.len()
        {
            return Err(invalid());
        }
        let words = data[start..start + len]
            .chunks_exact(2)
            .map(|a| u16::from_le_bytes([a[0], a[1]]));
        let path = char::decode_utf16(words)
            .collect::<Result<String, _>>()
            .map_err(|_| invalid())?;
        if path.contains(['/', ':', '\0']) || path.split('\\').any(|s| matches!(s, "" | "." | ".."))
        {
            return Err(invalid());
        }
        let change = changes.entry(path).or_insert(Change {
            id,
            ..Change::default()
        });
        // 只有单次新增可以先补入目录。删除、替换、移入或多次改名都按冲突处理。
        if action != FILE_ACTION_MODIFIED {
            change.added = action == FILE_ACTION_ADDED && !change.renamed;
        }
        // 同名不同对象不能合并成一次可局部处理的权限变化。
        change.renamed |= action != FILE_ACTION_MODIFIED || change.id != id;
        if changes.len() > 8192 {
            return Err(io::Error::other("目录变更积压"));
        }
        if offset == 0 {
            return Ok(());
        }
        if offset < start + len || !offset.is_multiple_of(4) {
            return Err(invalid());
        }
        data = data.get(offset..).ok_or_else(invalid)?;
    }
}

// 链接名称按卷根返回。只接受可一一对应到当前扫描范围的完整集合。
#[derive(Clone, Copy, Eq, PartialEq)]
struct Identity {
    volume: u32,
    id: u64,
    links: u32,
    folder: bool,
}
impl Identity {
    fn read(file: &File) -> Result<Self, &'static str> {
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err("对象信息不可用");
        }
        if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err("重解析点");
        }
        Ok(Self {
            volume: info.dwVolumeSerialNumber,
            id: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
            links: info.nNumberOfLinks,
            folder: info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0,
        })
    }
    fn open(path: &Path) -> Result<(File, Self), &'static str> {
        let file = File::options()
            .access_mode(0)
            .share_mode(7)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(exact_path(path))
            .map_err(|_| "对象不可访问或已移除")?;
        let info = Self::read(&file)?;
        Ok((file, info))
    }
}
fn link_names(root: &Path, path: &str, count: usize) -> Result<Vec<String>, &'static str> {
    use windows_sys::Win32::Foundation::{ERROR_HANDLE_EOF, HANDLE, INVALID_HANDLE_VALUE};
    struct Search(HANDLE);
    impl Drop for Search {
        fn drop(&mut self) {
            unsafe { FindClose(self.0) };
        }
    }
    let dir = root.to_str().ok_or("硬链接根目录无效")?;
    if dir.as_bytes().get(1..3) != Some(b":\\") || !dir.as_bytes()[0].is_ascii_alphabetic() {
        return Err("硬链接根目录无效");
    }
    let prefix = dir[2..].trim_end_matches('\\');
    let full: Vec<u16> = format!(r"\\?\{}{}\{}", &dir[..2], prefix, path)
        .encode_utf16()
        .chain([0])
        .collect();
    let mut buffer = vec![0u16; 32768];
    let mut len = buffer.len() as u32;
    let h = unsafe { FindFirstFileNameW(full.as_ptr(), 0, &mut len, buffer.as_mut_ptr()) };
    if h == INVALID_HANDLE_VALUE {
        return Err("无法枚举硬链接");
    }
    let search = Search(h);
    let mut names = Vec::with_capacity(count);
    loop {
        if names.len() >= count {
            return Err("硬链接数量变化");
        }
        let end = buffer
            .iter()
            .position(|&c| c == 0)
            .ok_or("硬链接名称无效")?;
        let name = String::from_utf16(&buffer[..end]).map_err(|_| "硬链接名称无效")?;
        let relative = name
            .strip_prefix(prefix)
            .and_then(|s| s.strip_prefix('\\'))
            .ok_or("硬链接超出扫描范围")?;
        if relative.contains(['/', ':'])
            || relative.split('\\').any(|s| matches!(s, "" | "." | ".."))
        {
            return Err("硬链接名称无效");
        }
        names.push(relative.to_owned());
        len = buffer.len() as u32;
        if unsafe { FindNextFileNameW(search.0, &mut len, buffer.as_mut_ptr()) } == 0 {
            if io::Error::last_os_error().raw_os_error() != Some(ERROR_HANDLE_EOF as i32) {
                return Err("硬链接枚举中断");
            }
            break;
        }
    }
    names.sort_unstable();
    if names.len() != count
        || !names.iter().any(|s| s == path)
        || names.windows(2).any(|p| p[0] == p[1])
    {
        return Err("硬链接集合不完整");
    }
    Ok(names)
}

// 同一个目录可能同时收到长名和 8.3 别名下的通知。只接受系统返回的目录别名，
// 目录本身不是重解析点，两个句柄也必须指向同一个对象。无法核对时保留原通知。
fn directory_alias(root: &Path, prefix: &str) -> Option<String> {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    let short = prefix.rsplit('\\').next()?;
    if prefix.contains(['*', '?']) || short.encode_utf16().count() > 12 {
        return None;
    }
    let path = root.join(prefix);
    let full: Vec<_> = format!(r"\\?\{}", path.to_str()?)
        .encode_utf16()
        .chain([0])
        .collect();
    let mut data = WIN32_FIND_DATAW::default();
    let found = unsafe { FindFirstFileW(full.as_ptr(), &mut data) };
    if found == INVALID_HANDLE_VALUE {
        return None;
    }
    unsafe { FindClose(found) };
    if scan_attributes(data.dwFileAttributes) != Some(true) {
        return None;
    }
    let text =
        |words: &[u16]| String::from_utf16(&words[..words.iter().position(|&c| c == 0)?]).ok();
    let name = text(&data.cFileName)?;
    if !text(&data.cAlternateFileName)?.eq_ignore_ascii_case(short)
        || name.contains(['\\', '/', ':'])
        || matches!(name.as_str(), "" | "." | "..")
    {
        return None;
    }
    let (handle, info) = Identity::open(&path).ok()?;
    if !info.folder || info.id == 0 {
        return None;
    }
    let (_, other) = Identity::open(&path.with_file_name(&name)).ok()?;
    (other == info && Identity::read(&handle).ok()? == info).then_some(name)
}

fn expand_notifications(root: &Path, changes: &mut Changes, permissions: &mut Changes) {
    // 一次轮询只查有限个不同的前缀，下一批必须重新核对。普通路径不分配。
    const ALIAS_LIMIT: usize = 64;
    let mut aliases = HashMap::new();
    for (security, events) in [(false, changes), (true, permissions)] {
        let paths: Vec<_> = events.keys().filter(|p| p.contains('~')).cloned().collect();
        for path in paths {
            let mut expanded = path.clone();
            let mut end = path.len();
            for part in path.rsplit('\\') {
                let start = end - part.len();
                if part.contains('~') {
                    let prefix = &path[..end];
                    if aliases.len() < ALIAS_LIMIT && !aliases.contains_key(prefix) {
                        aliases.insert(prefix.to_owned(), directory_alias(root, prefix));
                    }
                    if let Some(Some(name)) = aliases.get(prefix) {
                        expanded.replace_range(start..end, name);
                    }
                }
                end = start.saturating_sub(1);
            }
            if path == expanded {
                continue;
            }
            let mut change = events.remove(&path).unwrap();
            if security && change.id.is_none() {
                change.renamed = true;
            }
            // 若原来有字面同名的目录被删除，短名可能刚被复用。名称刷新必须同时清掉旧槽位。
            if !security && change.renamed {
                let leaf = path.rsplit('\\').next().unwrap();
                let (dir, actual) = expanded.rsplit_once('\\').unwrap_or(("", &expanded));
                if leaf != actual {
                    let old = if dir.is_empty() {
                        leaf.to_owned()
                    } else {
                        format!(r"{dir}\{leaf}")
                    };
                    events.insert(
                        old,
                        Change {
                            renamed: true,
                            ..Default::default()
                        },
                    );
                }
            }
            // 两种写法合并后不再视为单次新增，编号不同仍须整卷复查。
            events
                .entry(expanded)
                .and_modify(|old| {
                    old.renamed |= change.renamed || old.id != change.id;
                    old.added = false;
                })
                .or_insert(change);
        }
    }
}

impl Watch {
    pub(super) fn watches_permissions(&self) -> bool {
        self.security.is_some()
    }
    pub(super) fn new(root: &Path) -> io::Result<Self> {
        let files = Subscription::new(
            root,
            FILE_NOTIFY_CHANGE_FILE_NAME
                | FILE_NOTIFY_CHANGE_DIR_NAME
                | FILE_NOTIFY_CHANGE_LAST_WRITE
                | FILE_NOTIFY_CHANGE_SIZE,
            FILE_BYTES,
        )?;
        // 安全描述符变更与普通写入都会报告 MODIFIED，需独立订阅。
        let security = Subscription::new(root, FILE_NOTIFY_CHANGE_SECURITY, SECURITY_BYTES);
        if let Err(e) = &security {
            eprintln!("无法监听权限变化，查询时重新核验：{e}");
        }
        Ok(Self {
            files,
            security: security.ok(),
            access_epoch: new_revision(),
            rechecks: (0, ""),
            permissions: Changes::new(),
            changes: Changes::new(),
            children: Vec::new(),
            check_files: Vec::new(),
        })
    }
    pub(super) fn poll(&mut self) -> io::Result<()> {
        self.files.poll(&mut self.changes)?;
        self.poll_security()
    }
    fn poll_security(&mut self) -> io::Result<()> {
        if let Some(watch) = &mut self.security {
            if let Err(e) = watch.poll(&mut self.permissions) {
                self.access_epoch = new_revision();
                self.rechecks = (self.rechecks.0 + 1, "权限监听异常或溢出");
                self.permissions.clear();
                if !watch.pending && watch.extended.take().is_some() && watch.listen().is_ok() {
                    return Ok(());
                }
                if !watch.pending {
                    eprintln!("权限监听中断，查询时重新核验：{e}");
                    self.security = None;
                }
            }
        }
        // 两个订阅独立完成。权限通知可能对应第一次轮询后才创建的目录，
        // 此时再取已就绪的名称通知，仍不等待新事件或放宽身份核验。
        if !self.permissions.is_empty() {
            self.files.poll(&mut self.changes)?;
        }
        Ok(())
    }
    // 只挂在刚完成目录遍历的卷上。目录编号从 6 连续分配，根为 5，快照解码后的排序不满足这一约定。
    fn index(&mut self, v: &Volume) {
        self.children.resize_with(6 + v.folders.len(), Vec::new);
        for (i, r) in v.folders.iter().enumerate() {
            self.children[r.node.parent as usize].push(FOLDER | i as u32);
        }
        for (i, r) in v.rows.iter().enumerate() {
            self.children[r.node.parent as usize].push(i as u32);
        }
    }
    fn parent(&self, v: &Volume, dir: &str) -> Option<usize> {
        let mut at = 5;
        for part in dir.split('\\').filter(|s| !s.is_empty()) {
            let slot = *self.children[at].iter().find(|&&slot| {
                slot & FOLDER != 0
                    && v.folders[(slot ^ FOLDER) as usize].node.name.get(&v.names) == part
            })?;
            at = (slot ^ FOLDER) as usize + 6;
        }
        Some(at)
    }
    fn file_slot(&self, v: &Volume, path: &str) -> Option<u32> {
        let (dir, leaf) = path.rsplit_once('\\').unwrap_or(("", path));
        let parent = self.parent(v, dir)?;
        self.children[parent].iter().copied().find(|&s| {
            s & FOLDER == 0 && v.row(s).is_some_and(|r| r.node.name.get(&v.names) == leaf)
        })
    }
    fn remove(&mut self, v: &mut Volume, slot: u32) {
        let mut stack = vec![slot];
        while let Some(slot) = stack.pop() {
            let old = if slot & FOLDER != 0 {
                let i = (slot ^ FOLDER) as usize;
                stack.append(&mut self.children[i + 6]);
                v.dirs.remove(&(i as u64 + 6));
                v.directory_changed(i);
                v.free_dirs.push(i);
                &mut v.folders[i]
            } else {
                let i = slot as usize;
                v.scan_links.detach(slot, &mut self.check_files);
                v.free.push(i);
                &mut v.rows[i]
            };
            v.dead += old.node.name.len();
            old.node.name = Name::default();
            old.revision = new_revision();
            v.catalog.updates += 1;
        }
    }
    // 普通目录的子项没有独立的安全通知编号，仍保守处理多链接。
    fn single_entry(path: &Path) -> Result<(bool, u64), &'static str> {
        let (_, info) = Identity::open(path)?;
        if info.links != 1 {
            return Err("链接数不为一");
        }
        Ok((info.folder, info.id))
    }
    // 只处理扩展通知能定位的普通文件。固定原句柄，再按实际大小写逐一核对所有名称。
    fn invalidate_links(
        &self,
        v: &mut Volume,
        root: &Path,
        path: &str,
        original: &File,
        info: Identity,
        budget: &mut SecurityBudget,
    ) -> Result<(), &'static str> {
        let count = info.links as usize;
        if info.folder || !(2..=32).contains(&count) || info.id == 0 {
            return Err("硬链接类型或数量超限");
        }
        budget.left = budget.left.checked_sub(3).ok_or("硬链接核验超限")?;
        let names = link_names(root, path, count)?;
        let mut slots = Vec::with_capacity(count);
        for name in &names {
            budget.check()?;
            budget.left -= 1;
            if name
                .match_indices('\\')
                .map(|(i, _)| &name[..i])
                .chain([name.as_str()])
                .any(|p| self.changes.get(p).is_some_and(|c| c.renamed && !c.added))
            {
                return Err("硬链接名称冲突");
            }
            let slot = self.file_slot(v, name).ok_or("硬链接未入表")?;
            if slots.contains(&slot) || Identity::open(&root.join(name))?.1 != info {
                return Err("硬链接身份冲突");
            }
            slots.push(slot);
        }
        // 枚举过程中即使只替换了一个名称，链接数也可能不变。
        if link_names(root, path, count)? != names || Identity::read(original)? != info {
            return Err("硬链接集合变化");
        }
        for slot in slots {
            v.rows[slot as usize].attributes_changed();
            v.catalog.updates += 1;
        }
        Ok(())
    }
    fn invalidate_path(
        &self,
        v: &mut Volume,
        root: &Path,
        path: &str,
        id: Option<u64>,
        budget: &mut SecurityBudget,
    ) -> Result<(), &'static str> {
        let (dir, name) = path.rsplit_once('\\').unwrap_or(("", path));
        budget.check()?;
        if path.match_indices('\\').any(|(i, _)| {
            self.changes
                .get(&path[..i])
                .is_some_and(|c| c.renamed && (!c.added || id.is_none()))
        }) {
            return Err("祖先目录冲突");
        }
        let parent = self.parent(v, dir).ok_or("父目录未入表")?;
        let full = root.join(path);
        let (original, info) = Identity::open(&full)?;
        let (folder, current) = (info.folder, info.id);
        let conflict = self
            .changes
            .get(path)
            .is_some_and(|c| c.renamed && (id.is_none() || (folder && !c.added)));
        if id.is_some_and(|n| n != current) || conflict {
            return Err("编号或名称冲突");
        }
        if info.links != 1 {
            if id.is_none() {
                return Err("链接数不为一");
            }
            return self.invalidate_links(v, root, path, &original, info, budget);
        }
        drop(original);
        let slot = self.children[parent].iter().copied().find(|&slot| {
            v.row(slot)
                .is_some_and(|row| row.node.name.get(&v.names) == name)
        });
        let Some(slot) = slot else {
            // 新文件的安全通知可能先于名称通知。编号一致且只有一个链接时，
            // 将同目录的普通文件一并失效，涵盖大小写和短文件名别名。
            if folder || id.is_none() {
                return Err("目录或文件未入表");
            }
            // 同目录只需改内存中的版本号，无需逐项开句柄。按每 32 项扣一次预算，
            // 扩大逐项核验范围时仍单独限制同目录连带失效，避免放大后续工作量。
            budget.siblings = budget
                .siblings
                .checked_sub(self.children[parent].len())
                .ok_or("同目录项超限")?;
            let cost = self.children[parent].len().div_ceil(32).max(1);
            budget.left = budget.left.checked_sub(cost).ok_or("同目录项超限")?;
            for &child in &self.children[parent] {
                if child & FOLDER == 0 {
                    v.rows[child as usize].attributes_changed();
                    v.catalog.updates += 1;
                }
            }
            return Ok(());
        };
        if folder != (slot & FOLDER != 0) {
            return Err("类型变化");
        }
        if folder {
            let prefix = format!("{path}\\");
            if self
                .changes
                .range(prefix.clone()..)
                .take_while(|(p, _)| p.starts_with(&prefix))
                .any(|(_, c)| c.renamed && (!c.added || id.is_none()))
            {
                return Err("子树名称冲突");
            }
        }
        self.invalidate_entry(v, slot, &full, budget, 0)
    }
    // 目录权限可能影响所有后代。逐项确认小子树的类型与链接数，无法核对时回到整卷失效。
    fn invalidate_entry(
        &self,
        v: &mut Volume,
        slot: u32,
        path: &Path,
        budget: &mut SecurityBudget,
        depth: usize,
    ) -> Result<(), &'static str> {
        budget.left = budget.left.checked_sub(1).ok_or("子树超限")?;
        let folder = slot & FOLDER != 0;
        if folder {
            let i = (slot ^ FOLDER) as usize;
            let children = &self.children[i + 6];
            // 单批总量增大，递归深度仍按原先的上限控制。
            if depth >= 128 || children.len() > budget.left {
                return Err("子树超限");
            }
            v.folders[i].attributes_changed();
            for &child in children {
                let full = path.join(v.row(child).ok_or("子项未入表")?.node.name.get(&v.names));
                budget.check()?;
                if Self::single_entry(&full)?.0 != (child & FOLDER != 0) {
                    return Err("子项类型变化");
                }
                self.invalidate_entry(v, child, &full, budget, depth + 1)?;
            }
        } else {
            v.rows[slot as usize].attributes_changed();
        }
        v.catalog.updates += 1;
        Ok(())
    }
    // 每个受影响的父目录只读一次。对照枚举得到的真实大小写，避免仅改变大小写时旧名残留。
    pub(super) fn apply(&mut self, v: &mut Volume, root: &Path) -> io::Result<()> {
        if self.children.is_empty()
            && (!self.changes.is_empty()
                || !self.permissions.is_empty()
                || !v.scan_locked.is_empty())
        {
            self.index(v);
        }
        // 同一批里可能刚创建了目录和文件。先让名称和子树就位，再按安全通知的编号核对。
        // 保留名称事件用于判断祖先冲突，刷新出错时也不能继续复用旧的权限。
        expand_notifications(root, &mut self.changes, &mut self.permissions);
        let changes = std::mem::take(&mut self.changes);
        let refreshed = self.apply_changes(v, root, &changes);
        self.changes = changes;
        // 大批量修改继承权限时，限制同步打开的句柄数，直接按卷失效。
        let scoped = if refreshed.is_err() {
            Err("名称刷新失败")
        } else if self.permissions.is_empty() {
            Ok(())
        } else if self.permissions.len() > SECURITY_LIMIT {
            Err("权限通知超限")
        } else {
            let mut budget = SecurityBudget::new(SECURITY_LIMIT);
            self.permissions.iter().try_for_each(|(path, change)| {
                if change.renamed {
                    return Err("安全通知身份冲突");
                }
                self.invalidate_path(v, root, path, change.id, &mut budget)
            })
        };
        if let Err(reason) = scoped {
            self.access_epoch = new_revision();
            self.rechecks = (self.rechecks.0 + 1, reason);
        }
        self.permissions.clear();
        self.changes.clear();
        v.scan_access = if self.security.is_some() && refreshed.is_ok() {
            self.access_epoch
        } else {
            0
        };
        refreshed
    }
    fn apply_changes(&mut self, v: &mut Volume, root: &Path, changes: &Changes) -> io::Result<()> {
        let due = v
            .scan_locked
            .front()
            .is_some_and(|(at, _, _)| *at <= Instant::now());
        if changes.is_empty() && !due {
            return Ok(());
        }
        let mut parents = BTreeMap::<&str, HashMap<&str, bool>>::new();
        for (path, change) in changes {
            let (dir, name) = path.rsplit_once('\\').unwrap_or(("", path));
            parents.entry(dir).or_default().insert(name, change.renamed);
        }
        let mut new_dirs = Vec::new();
        for (&dir, names) in &parents {
            let Some(parent) = self.parent(v, dir) else {
                continue;
            };
            let path = root.join(dir);
            self.refresh(v, parent, &path, Some(names), &mut new_dirs)?;
        }
        // 独占解除不一定产生目录通知。先应用改名和删除，再补扫仍指向原目录的槽位。
        // 每次最多尝试两个目录，连续占用时按秒重试，不让一次轮询反复打开同一路径。
        if due {
            for _ in 0..2 {
                let Some(&(at, parent, version)) = v.scan_locked.front() else {
                    break;
                };
                if at > Instant::now() {
                    break;
                }
                v.scan_locked.pop_front();
                v.skipped = v.skipped.saturating_sub(1);
                if v.parent_version(parent) != Some(version) {
                    continue;
                }
                let mut parts = Vec::new();
                if v.write_path(parent, None, &mut parts, &mut String::new())
                    .is_none()
                {
                    continue;
                }
                let mut path = root.to_owned();
                let safe = parts.iter().rev().all(|name| {
                    path.push(name);
                    fs::symlink_metadata(exact_path(&path))
                        .is_ok_and(|m| scan_directory(&m) == Some(true))
                });
                if !safe {
                    v.skipped += 1;
                    continue;
                }
                self.refresh(v, parent as usize, &path, None, &mut new_dirs)?;
            }
        }
        // 整棵目录移入时，Windows 可能只通知最外层。补齐其子树，过大时改为后台重建。
        let mut budget = 4096;
        while let Some((parent, path)) = new_dirs.pop() {
            if budget == 0 {
                return Err(io::Error::other("移入目录过大"));
            }
            budget -= 1;
            self.refresh(v, parent, &path, None, &mut new_dirs)?;
        }
        self.refresh_link_attrs(v, root);
        if v.dead > 1024 * 1024 && v.dead > v.names.len() / 4 {
            v.compact_names();
        }
        Ok(())
    }
    // 普通目录通知只报告实际写入的名称，其他硬链接的目录项还可能保留旧属性。
    // 目录增删处理完后，按当前句柄核对每个已收录别名。只更新属性，不增加路径或共享权限。
    fn refresh_link_attrs(&mut self, v: &mut Volume, root: &Path) {
        let mut seen = HashMap::new();
        let mut buffer = Vec::new();
        let mut dir = String::new();
        let mut parent = None;
        let mut folder = None;
        let update = |v: &mut Volume, slot: u32, size, time| {
            let i = slot as usize;
            if v.catalog.attrs.get(i) != (size, time) {
                v.catalog.attrs.set(i, (size, time));
                v.rows[i].attributes_changed();
                v.catalog.updates += 1;
            }
        };
        // 只遍历变更项和旧链接，包含仅通知最外层目录的移入项。槽位复用后以当前名称为准。
        for slot in std::mem::take(&mut self.check_files) {
            let Some(row) = v.row(slot).filter(|r| r.node.name.len() != 0) else {
                continue;
            };
            if parent != Some(row.node.parent) {
                parent = None;
                if v.write_path(row.node.parent, None, &mut Vec::new(), &mut dir)
                    .is_none()
                {
                    continue;
                }
                folder = pipe::open_parent(&root.join(&dir[3..])).ok();
                parent = Some(row.node.parent);
            }
            let leaf = row.node.name.get(&v.names);
            if let Some(stat) = folder
                .as_ref()
                .and_then(|f| pipe::stat_relative(f, leaf, &mut buffer))
                .filter(|s| {
                    s.NumberOfLinks == 1 && s.FileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0
                })
            {
                update(v, slot, stat.EndOfFile, stat.LastWriteTime as u64);
                continue;
            }
            let path = if dir.len() == 3 {
                leaf.to_owned()
            } else {
                format!(r"{}\{leaf}", &dir[3..])
            };
            let Ok((source, info)) = Identity::open(&root.join(&path)) else {
                continue;
            };
            let Some((id, size, time)) = Volume::file_identity(&source) else {
                continue;
            };
            update(v, slot, size, time);
            if id == 0 || !(2..=1024).contains(&info.links) {
                continue;
            }
            if let Some(&first) = seen.get(&id) {
                v.scan_links.join(first, slot);
                continue;
            }
            seen.insert(id, slot);
            let Ok(names) = link_names(root, &path, info.links as usize) else {
                continue;
            };
            for name in names {
                if name == path {
                    continue;
                }
                let Some(other) = self.file_slot(v, &name) else {
                    continue;
                };
                if Identity::open(&root.join(&name)).is_ok_and(|(_, current)| current == info) {
                    v.scan_links.join(slot, other);
                    update(v, other, size, time);
                }
            }
        }
    }
    fn refresh(
        &mut self,
        v: &mut Volume,
        parent: usize,
        path: &Path,
        names: Option<&HashMap<&str, bool>>,
        new_dirs: &mut Vec<(usize, PathBuf)>,
    ) -> io::Result<()> {
        let path = exact_path(path);
        if fs::symlink_metadata(&path)
            .is_ok_and(|m| m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0)
        {
            return Ok(());
        }
        let entries = match fs::read_dir(&path) {
            Ok(list) => list,
            Err(e) if names.is_none() && locked(&e) => {
                v.skipped += 1;
                v.retry_locked_scan(parent as u64);
                return Ok(());
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                ) =>
            {
                v.skipped += 1;
                return Ok(());
            }
            Err(e) => return Err(e),
        };
        let mut existing = HashMap::new();
        // 先分离待核对的槽位，避免一批改名对同一大目录反复线性删除。
        let mut children = std::mem::take(&mut self.children[parent]);
        let mut keep = 0;
        for i in 0..children.len() {
            let slot = children[i];
            let name = v.row(slot).ok_or_else(invalid)?.node.name.get(&v.names);
            if names.is_none_or(|set| set.contains_key(name)) {
                existing.insert(name.to_owned(), slot);
            } else {
                children[keep] = slot;
                keep += 1;
            }
        }
        children.truncate(keep);
        self.children[parent] = children;
        for entry in entries {
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if names.is_some_and(|set| !set.contains_key(name.as_str())) {
                continue;
            }
            let meta = match entry.metadata() {
                Ok(m) => m,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            let Some(directory) = scan_directory(&meta) else {
                continue;
            };
            if let Some(slot) = existing.remove(&name) {
                if slot & FOLDER != 0 && directory && names.is_none_or(|set| !set[name.as_str()]) {
                    // 目录时间变化需要刷新已显示的行，保留子树及其权限缓存。
                    v.folders[(slot ^ FOLDER) as usize].attributes_changed();
                    v.catalog.updates += 1;
                    self.children[parent].push(slot);
                    continue;
                }
                self.remove(v, slot);
            }
            let node = Node {
                parent: parent as u64,
                name: name.into(),
            };
            let slot = if directory {
                let i = v.free_dirs.last().copied().unwrap_or(v.folders.len());
                if self.children.len() == i + 6 {
                    self.children.push(Vec::new());
                }
                v.put_dir(i as u64 + 6, node);
                new_dirs.push((i + 6, entry.path()));
                FOLDER | i as u32
            } else {
                let i = if let Some(i) = v.free.pop() {
                    v.rows[i] = Row {
                        node: Entry::new(&mut v.names, node),
                        revision: new_revision(),
                    };
                    v.location_changed(i);
                    i
                } else {
                    v.put(None, node);
                    v.rows.len() - 1
                };
                v.catalog
                    .attrs
                    .set(i, (meta.len() as i64, meta.last_write_time()));
                self.check_files.push(i as u32);
                i as u32
            };
            self.children[parent].push(slot);
            v.catalog.updates += 1;
        }
        for slot in existing.into_values() {
            self.remove(v, slot);
        }
        Ok(())
    }
}

#[cfg(test)]
fn alternate_component(root: &Path, name: &str) -> Option<String> {
    let path = root.join(name);
    let wide: Vec<_> = path.to_str()?.encode_utf16().chain([0]).collect();
    let mut buf = [0; 1024];
    let n =
        unsafe { GetShortPathNameW(wide.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if n == 0 || n >= buf.len() {
        return None;
    }
    let short = String::from_utf16(&buf[..n]).ok()?;
    let alias = short.rsplit('\\').next()?;
    (alias != name && alias.contains('~')).then(|| alias.to_owned())
}

#[test]
fn directory_alias_notifications_follow_real_names_and_conflicts() -> io::Result<()> {
    let root = std::env::temp_dir().join(format!("ZZAlias-{}", std::process::id()));
    fs::create_dir(&root)?;
    let result = (|| -> io::Result<()> {
        let long = "Long Test Directory 12345";
        let regular = "Plain~9";
        fs::create_dir(root.join(long))?;
        fs::create_dir(root.join(regular))?;
        fs::write(root.join("outside.txt"), b"outside")?;
        fs::write(root.join(regular).join("ordinary.txt"), b"test")?;
        let mut w = Watch::new(&root)?;
        let mut v = Volume::walk('C', root.clone(), "目录别名".into());
        w.index(&v);
        let epoch = w.access_epoch;
        assert!(directory_alias(&root, regular).is_none());
        let ordinary = format!(r"{regular}\ordinary.txt");
        let security = |id| Change {
            id: Some(id),
            ..Default::default()
        };
        let ordinary_id = Watch::single_entry(&root.join(&ordinary)).unwrap().1;
        w.permissions
            .insert(ordinary.clone(), security(ordinary_id));
        w.apply(&mut v, &root)?;
        assert_eq!(epoch, v.scan_access);
        assert!(w.file_slot(&v, &ordinary).is_some());
        // 部分卷禁用了 8.3 名称，此时仍验证普通波浪号目录。
        let Some(alias) = alternate_component(&root, long) else {
            return Ok(());
        };
        assert_eq!(directory_alias(&root, &alias).as_deref(), Some(long));
        let child = format!(r"{long}\file.txt");
        let other = format!(r"{alias}\file.txt");
        fs::write(root.join(&child), b"x")?;
        let id = Watch::single_entry(&root.join(&child)).unwrap().1;
        let added = Change {
            added: true,
            renamed: true,
            id: Some(id),
        };
        let outside = w.file_slot(&v, "outside.txt").unwrap() as usize;
        let old = v.rows[outside].revision;
        w.changes.insert(other.clone(), added);
        w.permissions.insert(other.clone(), security(id));
        w.apply(&mut v, &root)?;
        assert_eq!(epoch, v.scan_access, "{:?}", w.rechecks);
        assert_eq!(old, v.rows[outside].revision);
        let i = w.file_slot(&v, &child).unwrap() as usize;
        let revision = v.rows[i].revision;
        w.permissions.insert(other.clone(), security(id));
        w.apply(&mut v, &root)?;
        assert_eq!(epoch, v.scan_access);
        assert_ne!(v.rows[i].revision, revision);
        w.permissions.insert(other.clone(), security(id));
        w.permissions.insert(child.clone(), security(id + 1));
        w.apply(&mut v, &root)?;
        assert_ne!(epoch, v.scan_access);
        assert_eq!(w.rechecks, (1, "安全通知身份冲突"));
        let changed = v.scan_access;
        w.permissions.insert(other.clone(), Change::default());
        w.apply(&mut v, &root)?;
        assert_ne!(changed, v.scan_access);
        assert_eq!(w.rechecks, (2, "安全通知身份冲突"));
        let changed = v.scan_access;
        w.permissions.insert(other.clone(), security(id ^ 1));
        w.apply(&mut v, &root)?;
        assert_ne!(changed, v.scan_access);
        assert_eq!(w.rechecks, (3, "编号或名称冲突"));
        fs::create_dir(root.join(long).join("Nested Second Directory"))?;
        if let Some(nested) = alternate_component(&root.join(long), "Nested Second Directory") {
            let mut paths = Changes::new();
            let full = format!(r"{long}\Nested Second Directory\test");
            paths.insert(format!(r"{alias}\{nested}\test"), added);
            paths.insert(full.clone(), security(id));
            expand_notifications(&root, &mut paths, &mut Changes::new());
            assert_eq!(paths.len(), 1);
            assert!(paths[&full].renamed && !paths[&full].added);
        }
        // 同名短目录被删除后，别名可能被新目录复用。两种名称都要参与刷新。
        let mut changes = Changes::from([(alias.clone(), added)]);
        expand_notifications(&root, &mut changes, &mut Changes::new());
        assert!(changes[&alias].renamed && !changes[&alias].added);
        assert!(changes[long].added);
        fs::remove_file(root.join(child))?;
        w.changes.insert(
            other,
            Change {
                renamed: true,
                ..Default::default()
            },
        );
        w.apply(&mut v, &root)?;
        assert!(w.file_slot(&v, &format!(r"{long}\file.txt")).is_none());
        assert!(w
            .file_slot(&v, &format!(r"{regular}\ordinary.txt"))
            .is_some());
        Ok(())
    })();
    fs::remove_dir_all(root)?;
    result
}

#[test]
fn extended_security_notification_requires_one_identity() -> io::Result<()> {
    let mut changes = Changes::new();
    let start = std::mem::offset_of!(FILE_NOTIFY_EXTENDED_INFORMATION, FileName);
    let id = std::mem::offset_of!(FILE_NOTIFY_EXTENDED_INFORMATION, FileId);
    let mut payload = vec![0u8; start + 2];
    payload[4] = FILE_ACTION_MODIFIED as u8;
    payload[start - 4] = 2;
    payload[start] = b'a';
    payload[id] = 7;
    assert!(parse(&payload[..start], &mut changes, true).is_err());
    parse(&payload, &mut changes, true)?;
    parse(&payload, &mut changes, true)?;
    assert_eq!(changes["a"].id, Some(7));
    assert!(!changes["a"].renamed);
    payload[id] = 8;
    parse(&payload, &mut changes, true)?;
    assert!(changes["a"].renamed);
    Ok(())
}

#[test]
fn only_single_add_with_modifications_is_unambiguous() -> io::Result<()> {
    let mut changes = Changes::new();
    let mut payload = [0u8; 14];
    payload[8] = 2;
    payload[12] = b'a';
    for (action, added) in [
        (FILE_ACTION_ADDED, true),
        (FILE_ACTION_MODIFIED, true),
        (FILE_ACTION_ADDED, false),
        (FILE_ACTION_REMOVED, false),
        (FILE_ACTION_ADDED, false),
    ] {
        payload[4] = action as u8;
        parse(&payload, &mut changes, false)?;
        assert!(changes["a"].renamed);
        assert_eq!(changes["a"].added, added);
    }
    Ok(())
}

#[test]
fn invalid_notification() {
    let mut changes = Changes::new();
    assert!(parse(&[], &mut changes, false).is_err());
    let mut payload = vec![0u8; 12];
    payload[4] = 1;
    payload[8] = 4;
    payload.extend([46, 0, 46, 0]);
    assert!(parse(&payload, &mut changes, false).is_err());
    payload[12] = b'a';
    payload[0] = 4;
    assert!(parse(&payload, &mut changes, false).is_err());
}

#[test]
#[ignore = "需有创建符号链接权限，核对普通扫描和通知结果"]
fn scan_matches_disk_links() -> io::Result<()> {
    use std::os::windows::fs::{symlink_dir, symlink_file};
    let root = std::env::temp_dir().join(format!("ZZLinks-{}", std::process::id()));
    fs::create_dir(&root)?;
    let result = (|| -> io::Result<()> {
        let mut w = Watch::new(&root)?;
        let mut v = Volume::walk('D', root.clone(), "测试".into());
        let source = root.join("报告 ①.TXT");
        fs::write(&source, "data")?;
        fs::hard_link(&source, root.join("别名.txt"))?;
        symlink_file(&source, root.join("文件链接.txt"))?;
        let link = "Directory Loop 目录循环";
        symlink_dir(&root, root.join(link))?;
        if let Some(short) = alternate_component(&root, link) {
            assert!(directory_alias(&root, &short).is_none());
        }
        let mut expected = Vec::new();
        for entry in fs::read_dir(&root)? {
            let entry = entry?;
            let name = entry.file_name().into_string().map_err(|_| invalid())?;
            if name.ends_with(".txt") || name.ends_with(".TXT") {
                expected.push(PathBuf::from(r"D:\").join(&name));
            }
            w.changes.insert(
                name,
                Change {
                    added: false,
                    renamed: true,
                    id: None,
                },
            );
        }
        expected.sort();
        assert_eq!(expected.len(), 3);
        w.apply(&mut v, &root)?;
        for volume in [v, Volume::walk('D', root.clone(), "测试".into())] {
            let index = Index {
                volumes: vec![volume],
                last: Instant::now(),
            };
            let mut found = index.find("ext:txt");
            found.sort();
            assert_eq!(found, expected);
            assert_eq!(index.volumes[0].scoped_count(), expected.len());
        }
        Ok(())
    })();
    fs::remove_dir_all(root)?;
    result
}

#[test]
fn security_change_rechecks_subtree_and_rejects_replacements() -> io::Result<()> {
    let root = std::env::temp_dir().join(format!("ZZSubtree-{}", std::process::id()));
    fs::create_dir(&root)?;
    let result = (|| -> io::Result<()> {
        let target = r"a\b\item";
        fs::create_dir_all(root.join(r"a\b"))?;
        fs::write(root.join(target), b"file")?;
        fs::write(root.join("outside"), b"outside")?;
        let mut w = Watch::new(&root)?;
        let mut v = Volume::walk('D', root.clone(), "目录权限".into());
        w.apply(&mut v, &root)?;
        let epoch = v.scan_access;
        let before: Vec<_> = v
            .folders
            .iter()
            .chain(&v.rows)
            .map(|r| r.revision)
            .collect();
        w.permissions.insert("a".into(), Change::default());
        w.apply(&mut v, &root)?;
        assert_eq!(v.scan_access, epoch);
        for (row, revision) in v.folders.iter().chain(&v.rows).zip(before) {
            assert_eq!(
                row.revision != revision,
                row.node.name.get(&v.names) != "outside"
            );
        }
        assert!(w
            .invalidate_path(&mut v, &root, "a", None, &mut SecurityBudget::new(2))
            .is_err());
        let id = Watch::single_entry(&root.join(target)).unwrap().1;
        w.changes.insert(
            target.into(),
            Change {
                added: false,
                renamed: true,
                id: None,
            },
        );
        assert!(w
            .invalidate_path(&mut v, &root, "a", None, &mut SecurityBudget::new(128))
            .is_err());
        assert!(w
            .invalidate_path(&mut v, &root, target, None, &mut SecurityBudget::new(128))
            .is_err());
        assert!(w
            .invalidate_path(
                &mut v,
                &root,
                target,
                Some(id),
                &mut SecurityBudget::new(128)
            )
            .is_ok());
        fs::rename(root.join(target), root.join("moved"))?;
        fs::write(root.join(target), b"replacement")?;
        w.permissions.insert(
            target.into(),
            Change {
                added: false,
                renamed: false,
                id: Some(id),
            },
        );
        w.apply(&mut v, &root)?;
        assert_ne!(v.scan_access, epoch);
        assert_eq!(w.rechecks, (1, "编号或名称冲突"));
        Ok(())
    })();
    fs::remove_dir_all(root)?;
    result
}

#[test]
fn security_arriving_between_two_subscriptions() -> io::Result<()> {
    let root = std::env::temp_dir().join(format!("ZZSplitAcl-{}", std::process::id()));
    fs::create_dir(&root)?;
    let result = (|| -> io::Result<()> {
        let mut w = Watch::new(&root)?;
        let mut v = Volume::walk('D', root.clone(), "跨批次权限".into());
        w.apply(&mut v, &root)?;
        let epoch = v.scan_access;

        // 名称订阅刚返回后，目录和文件才落盘。安全订阅能在同一轮拿到文件编号。
        w.files.poll(&mut w.changes)?;
        fs::create_dir(root.join("new"))?;
        let path = r"new\item";
        fs::write(root.join(path), b"sample")?;
        let id = Watch::single_entry(&root.join(path)).unwrap().1;
        w.permissions.insert(
            path.into(),
            Change {
                id: Some(id),
                ..Change::default()
            },
        );
        w.poll_security()?;
        w.apply(&mut v, &root)?;
        assert_eq!(v.scan_access, epoch, "{:?}", w.rechecks);
        let parent = w.parent(&v, "new").unwrap();
        assert_eq!(w.children[parent].len(), 1);
        Ok(())
    })();
    fs::remove_dir_all(root)?;
    result
}

#[test]
fn security_with_new_directory_checks_identity_and_external_links() -> io::Result<()> {
    let root = std::env::temp_dir().join(format!("ZZTreeAcl-{}", std::process::id()));
    fs::create_dir(&root)?;
    let result = (|| -> io::Result<()> {
        fs::write(root.join("outside"), b"x")?;
        let mut w = Watch::new(&root)?;
        let mut v = Volume::walk('D', root.clone(), "新目录权限".into());
        w.apply(&mut v, &root)?;
        let epoch = v.scan_access;
        let outside = v.rows[0].revision;
        for (dir, linked) in [("new", false), ("linked", true)] {
            fs::create_dir(root.join(dir))?;
            let file = format!("{dir}\\sample");
            if linked {
                fs::hard_link(root.join("outside"), root.join(&file))?;
            } else {
                fs::write(root.join(&file), b"data")?;
            }
            for path in [dir, file.as_str()] {
                w.changes.insert(
                    path.into(),
                    Change {
                        renamed: true,
                        added: true,
                        id: None,
                    },
                );
                if !linked || path == dir {
                    let id = Watch::single_entry(&root.join(path)).unwrap().1;
                    w.permissions.insert(
                        path.into(),
                        Change {
                            id: Some(id),
                            ..Change::default()
                        },
                    );
                }
            }
            w.apply(&mut v, &root)?;
            assert_eq!(v.scan_access != epoch, linked);
            assert_eq!(w.rechecks.0, u64::from(linked));
            if linked {
                assert_eq!(w.rechecks.1, "链接数不为一");
            }
            assert_eq!(v.rows[0].revision, outside);
            assert_eq!(w.children[w.parent(&v, dir).unwrap()].len(), 1);
        }
        Ok(())
    })();
    fs::remove_dir_all(root)?;
    result
}

#[test]
fn security_budget_checks_broad_directories_and_limits_work() -> io::Result<()> {
    let root = std::env::temp_dir().join(format!("ZZBroadAcl-{}", std::process::id()));
    fs::create_dir(&root)?;
    let result = (|| -> io::Result<()> {
        let dir = root.join("batch");
        fs::create_dir(&dir)?;
        fs::write(root.join("other"), b"b")?;
        for i in 0..160 {
            fs::write(dir.join(i.to_string()), b"a")?;
        }
        let mut w = Watch::new(&root)?;
        let mut v = Volume::walk('D', root.clone(), "批量权限".into());
        w.index(&v);
        let before: Vec<_> = v.rows.iter().map(|r| r.revision).collect();
        let mut budget = SecurityBudget::new(SECURITY_LIMIT);
        // 结构断言与机器负载无关，另用已过期的时钟覆盖超时分支。
        budget.started += Duration::from_secs(60);
        w.invalidate_path(&mut v, &root, "batch", None, &mut budget)
            .unwrap();
        assert_eq!(budget.left, SECURITY_LIMIT - 161);
        for (row, revision) in v.rows.iter().zip(before) {
            assert_eq!(
                row.revision != revision,
                row.node.name.get(&v.names) != "other"
            );
        }
        budget.started = Instant::now() - Duration::from_secs(1);
        assert_eq!(budget.check(), Err("局部核验超时"));
        fs::hard_link(root.join("other"), dir.join("0.link"))?;
        let mut v = Volume::walk('D', root.clone(), "硬链接".into());
        let mut w = Watch::new(&root)?;
        let epoch = w.access_epoch;
        w.permissions.insert("batch".into(), Change::default());
        w.apply(&mut v, &root)?;
        assert_ne!(w.access_epoch, epoch);
        assert_eq!(w.rechecks.0, 1);
        for i in 0..=SECURITY_LIMIT {
            w.permissions.insert(i.to_string(), Change::default());
        }
        w.apply(&mut v, &root)?;
        assert_eq!(w.rechecks, (2, "权限通知超限"));
        Ok(())
    })();
    fs::remove_dir_all(root)?;
    result
}

#[test]
fn new_file_security_before_name_refresh_is_bounded_by_parent() -> io::Result<()> {
    let root = std::env::temp_dir().join(format!("ZZNewAcl-{}", std::process::id()));
    fs::create_dir(&root)?;
    let result = (|| -> io::Result<()> {
        let dir = root.join("busy");
        fs::create_dir(&dir)?;
        fs::write(root.join("outside"), b"b")?;
        for i in 0..192 {
            fs::write(dir.join(i.to_string()), b"a")?;
        }
        let mut w = Watch::new(&root)?;
        let mut v = Volume::walk('D', root.clone(), "权限通知先行".into());
        w.index(&v);
        let before: Vec<_> = v.rows.iter().map(|r| r.revision).collect();
        let path = r"busy\new";
        fs::write(root.join(path), b"c")?;
        let id = Watch::single_entry(&root.join(path)).unwrap().1;
        assert!(w
            .invalidate_path(&mut v, &root, path, Some(id), &mut SecurityBudget::new(1))
            .is_err());
        assert!(w
            .invalidate_path(&mut v, &root, path, None, &mut SecurityBudget::new(128))
            .is_err());
        w.invalidate_path(&mut v, &root, path, Some(id), &mut SecurityBudget::new(128))
            .unwrap();
        let epoch = w.access_epoch;
        w.permissions.insert(
            path.into(),
            Change {
                added: false,
                renamed: false,
                id: Some(id),
            },
        );
        w.changes.insert(
            path.into(),
            Change {
                added: false,
                renamed: true,
                id: None,
            },
        );
        w.apply(&mut v, &root)?;
        assert_eq!(v.scan_access, epoch);
        assert_eq!(v.rows.len(), 194);
        for (row, revision) in v.rows.iter().zip(before) {
            assert_eq!(
                row.revision != revision,
                row.node.name.get(&v.names) != "outside"
            );
        }
        Ok(())
    })();
    fs::remove_dir_all(root)?;
    result
}

#[test]
fn write_through_one_link_updates_all_indexed_sizes_and_times() -> io::Result<()> {
    let root = std::env::current_dir()?.join(format!("ZZLinkAttrs-{}", std::process::id()));
    fs::create_dir(&root)?;
    let result = (|| -> io::Result<()> {
        let source = root.join("原件");
        let alias = root.join(r"子目录\副本");
        fs::create_dir(root.join("子目录"))?;
        fs::write(&source, b"a")?;
        fs::hard_link(&source, &alias)?;
        fs::hard_link(&source, root.join("alias"))?;
        fs::write(root.join("unrelated"), b"b")?;
        let mut w = Watch::new(&root)?;
        let mut v = Volume::walk('D', root.clone(), "链接更新".into());
        w.apply(&mut v, &root)?;
        let epoch = v.scan_access;
        let before = v.rows.iter().map(|r| r.revision).collect::<Vec<_>>();
        // 仅送达一个名字的写入通知，其他目录的枚举结果仍可能保留旧长度。
        fs::write(&alias, b"updated")?;
        let time = File::open(&source)?.metadata()?.last_write_time();
        w.changes.insert(r"子目录\副本".into(), Change::default());
        w.apply(&mut v, &root)?;
        assert_eq!(v.scan_access, epoch);
        let mut seen = 0;
        for (slot, (row, old)) in v.rows.iter().zip(before).enumerate() {
            if row.node.name.get(&v.names) == "unrelated" {
                assert_eq!(row.revision, old);
                continue;
            }
            assert_ne!(row.revision, old);
            assert_eq!(v.catalog.attrs.get(slot), (7, time));
            seen += 1;
        }
        assert_eq!(seen, 3);
        // 即使原名被另一个文件复用，也不能把旧对象的属性写给新文件。
        fs::remove_file(&source)?;
        fs::write(&source, b"xx")?;
        fs::write(&alias, b"replaced")?;
        w.changes.insert("原件".into(), Change::default());
        w.changes.insert(r"子目录\副本".into(), Change::default());
        w.apply(&mut v, &root)?;
        for (slot, row) in v.rows.iter().enumerate() {
            let size = match row.node.name.get(&v.names) {
                "原件" => 2,
                "unrelated" => 1,
                _ => 8,
            };
            assert_eq!(v.catalog.attrs.get(slot).0, size);
        }
        Ok(())
    })();
    fs::remove_dir_all(root)?;
    result
}

#[test]
fn surviving_links_follow_writes_before_deletion_and_directory_moves() -> io::Result<()> {
    let work = std::env::current_dir()?.join(format!("ZZLinkMove-{}", std::process::id()));
    fs::create_dir(&work)?;
    let result = std::panic::catch_unwind(|| -> io::Result<()> {
        let root = work.join("inside");
        let other = work.join("outside");
        fs::create_dir(&root)?;
        fs::create_dir(&other)?;
        let source = root.join("a");
        let removed = root.join("b");
        let reused = root.join("c");
        fs::write(&source, b"old")?;
        fs::hard_link(&source, &removed)?;
        fs::hard_link(&source, &reused)?;
        fs::hard_link(&source, other.join("d"))?;
        let mut watch = Watch::new(&root)?;
        let mut v = Volume::walk('D', root.clone(), "链接更新".into());
        watch.apply(&mut v, &root)?;
        let verify = |v: &Volume, expected: &[(&str, i64)]| -> io::Result<()> {
            for &(name, size) in expected {
                let slot = v
                    .rows
                    .iter()
                    .position(|r| r.node.name.get(&v.names) == name)
                    .unwrap();
                let dir = if name == "d" {
                    root.join("sub")
                } else {
                    root.clone()
                };
                let time = File::open(dir.join(name))?.metadata()?.last_write_time();
                assert_eq!(v.catalog.attrs.get(slot), (size, time), "{name}");
            }
            Ok(())
        };
        // 写入和删除可能合并为同一条通知，不能再从已消失的名称查找其他链接。
        fs::write(&removed, b"updated")?;
        fs::remove_file(&removed)?;
        let change = Change {
            renamed: true,
            ..Default::default()
        };
        watch.changes.insert("b".into(), change);
        watch.apply(&mut v, &root)?;
        verify(&v, &[("a", 7), ("c", 7)])?;
        // 只收到移入目录的通知，仍应恢复子项的当前属性。
        fs::rename(other, root.join("sub"))?;
        watch.changes.insert("sub".into(), change);
        watch.apply(&mut v, &root)?;
        verify(&v, &[("a", 7), ("c", 7), ("d", 7)])?;
        fs::write(&reused, b"three longer")?;
        fs::remove_file(&reused)?;
        fs::write(&reused, b"x")?;
        watch.changes.insert("c".into(), change);
        watch.apply(&mut v, &root)?;
        verify(&v, &[("a", 12), ("c", 1), ("d", 12)])?;
        Ok(())
    });
    fs::remove_dir_all(work)?;
    result.unwrap()
}

#[test]
fn security_rechecks_complete_link_set_or_invalidates_volume() -> io::Result<()> {
    // TEMP 可能使用 8.3 短名，构造与卷枚举一致的长名根目录。
    let temp = fs::canonicalize(std::env::temp_dir())?;
    let dir = temp.to_str().unwrap();
    let base = Path::new(dir.strip_prefix(r"\\?\").unwrap_or(dir))
        .join(format!("ZZAliases-{}", std::process::id()));
    fs::create_dir(&base)?;
    let result = (|| -> io::Result<()> {
        let root = base.join("索引");
        fs::create_dir(&root)?;
        fs::create_dir(root.join("子目录"))?;
        let path = r"子目录\源.txt";
        let source = root.join(path);
        fs::write(&source, b"a")?;
        fs::write(root.join("other"), b"b")?;
        fs::hard_link(&source, root.join("alias"))?;
        fs::hard_link(&source, root.join(r"子目录\副本"))?;
        let mut w = Watch::new(&root)?;
        let mut v = Volume::walk('D', root.clone(), "权限范围".into());
        w.apply(&mut v, &root)?;
        let epoch = v.scan_access;
        let before: Vec<_> = v.rows.iter().map(|r| r.revision).collect();
        let id = Identity::open(&source).unwrap().1.id;
        let event = Change {
            id: Some(id),
            ..Change::default()
        };
        w.permissions.insert(path.into(), event);
        w.apply(&mut v, &root)?;
        assert_eq!(epoch, v.scan_access, "{:?}", w.rechecks);
        let mut changed = 0;
        for (row, revision) in v.rows.iter().zip(before) {
            let name = row.node.name.get(&v.names);
            assert_eq!(
                row.revision != revision,
                matches!(name, "源.txt" | "alias" | "副本")
            );
            changed += usize::from(row.revision != revision);
        }
        assert_eq!(changed, 3);
        assert!(w
            .invalidate_path(&mut v, &root, path, Some(id), &mut SecurityBudget::new(5))
            .is_err());
        w.permissions.insert(
            path.into(),
            Change {
                id: Some(id ^ 1),
                ..event
            },
        );
        w.apply(&mut v, &root)?;
        assert_ne!(epoch, v.scan_access);
        // 新名称尚未入表，或在扫描树之外时，不能只撤销已知路径。
        for alias in [root.join("pending"), base.join("outside")] {
            fs::hard_link(&source, &alias)?;
            let old = v.scan_access;
            w.permissions.insert(path.into(), event);
            w.apply(&mut v, &root)?;
            assert_ne!(old, v.scan_access);
            fs::remove_file(alias)?;
        }
        Ok(())
    })();
    fs::remove_dir_all(base)?;
    result
}

#[test]
fn security_scope_for_single_file_and_aliases() -> io::Result<()> {
    let root = std::env::temp_dir().join(format!("ZZScope-{}", std::process::id()));
    fs::create_dir(&root)?;
    let result = (|| -> io::Result<()> {
        let folder = root.join("样本");
        fs::create_dir(&folder)?;
        fs::write(folder.join("one"), b"a")?;
        fs::write(folder.join("two"), b"b")?;
        fs::hard_link(folder.join("two"), root.join("alias"))?;
        let mut w = Watch::new(&root)?;
        let mut v = Volume::walk('D', root.clone(), "权限范围".into());
        w.apply(&mut v, &root)?;
        let epoch = v.scan_access;
        assert_ne!(epoch, 0);
        let before: Vec<_> = v.rows.iter().map(|r| r.revision).collect();
        w.permissions.insert(r"样本\one".into(), Change::default());
        w.apply(&mut v, &root)?;
        assert_eq!(v.scan_access, epoch);
        for (row, revision) in v.rows.iter().zip(before) {
            assert_eq!(
                row.revision != revision,
                row.node.name.get(&v.names) == "one"
            );
        }
        for path in [r"样本\two", "alias", "样本", "missing"] {
            let old = v.scan_access;
            w.permissions.insert(path.into(), Change::default());
            w.apply(&mut v, &root)?;
            assert_ne!(old, v.scan_access, "{path}");
        }
        w.changes.insert(
            "样本".into(),
            Change {
                added: false,
                renamed: true,
                id: None,
            },
        );
        assert!(w
            .invalidate_path(
                &mut v,
                &root,
                r"样本\one",
                None,
                &mut SecurityBudget::new(128)
            )
            .is_err());
        Ok(())
    })();
    fs::remove_dir_all(root)?;
    result
}

#[test]
fn burst_before_next_poll() -> io::Result<()> {
    let root = std::env::temp_dir().join(format!("ZZBurst-{}", std::process::id()));
    fs::create_dir(&root)?;
    let result = (|| -> io::Result<()> {
        let mut w = Watch::new(&root)?;
        let mut v = Volume::walk('D', root.clone(), "批量写入".into());
        // 模拟构建输出。刻意等整批文件落盘后才继续轮询，通知总量超过 64 KiB。
        for i in 0..768 {
            let file = root.join(format!("{}-{i}.obj", "a".repeat(96)));
            fs::write(file, b"test")?;
        }
        // 空间分析会在第一次查询时确定待统计的文件，不能依赖下一次查询来补齐队列。
        std::thread::sleep(Duration::from_millis(50));
        w.poll()?;
        w.apply(&mut v, &root)?;
        assert_eq!(v.scoped_count(), 768);
        Ok(())
    })();
    fs::remove_dir_all(root)?;
    result
}

#[test]
fn locked_directory_during_scan_recovers_without_a_child_event() -> io::Result<()> {
    let root = std::env::temp_dir().join(format!("ZZLockedScan-{}", std::process::id()));
    fs::create_dir(&root)?;
    let dir = root.join("busy");
    let file = dir.join("prior.txt");
    let result = (|| -> io::Result<()> {
        fs::create_dir(&dir)?;
        fs::write(&file, b"x")?;
        let mut w = Watch::new(&root)?;
        let lock = File::options()
            .access_mode(FILE_LIST_DIRECTORY)
            .share_mode(0)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(&dir)?;
        let mut v = Volume::walk('D', root.clone(), "测试".into());
        assert!(v.rows.is_empty());
        assert_eq!(v.skipped, 1);
        v.scan_locked.front_mut().ok_or_else(invalid)?.0 = Instant::now();
        w.apply(&mut v, &root)?;
        if v.scan_locked.len() != 1 || !v.rows.is_empty() {
            return Err(io::Error::other("持续独占期间丢失补扫任务"));
        }
        drop(lock);
        let now = Instant::now();
        while v.rows.is_empty() && now.elapsed() < Duration::from_secs(3) {
            w.poll()?;
            w.apply(&mut v, &root)?;
            std::thread::sleep(Duration::from_millis(20));
        }
        if v.scoped_count() != 2 {
            return Err(io::Error::other("解锁后未找回扫描时跳过的文件"));
        }
        assert_eq!(v.rows[0].node.name.get(&v.names), "prior.txt");
        assert_eq!(v.skipped, 0);
        assert!(v.scan_locked.is_empty());
        Ok(())
    })();
    fs::remove_file(file)?;
    fs::remove_dir(dir)?;
    fs::remove_dir(root)?;
    result
}

#[test]
fn directory_events() -> io::Result<()> {
    let root = std::env::temp_dir().join(format!("ZZWatch-{}", std::process::id()));
    fs::create_dir(&root)?;
    let mut w = Watch::new(&root)?;
    let mut v = Volume::walk('D', root.clone(), "测试".into());
    let mut check = |expected: &[&str]| -> io::Result<()> {
        let start = Instant::now();
        loop {
            w.poll()?;
            w.apply(&mut v, &root)?;
            let mut got = v
                .rows
                .iter()
                .chain(v.folders.iter())
                .filter(|r| r.node.name.len() != 0)
                .map(|r| v.path(&r.node).unwrap().to_string_lossy()[3..].to_string())
                .collect::<Vec<_>>();
            got.sort();
            if got == expected || start.elapsed() > Duration::from_secs(4) {
                assert_eq!(got, expected);
                assert_eq!(got.len(), v.scoped_count());
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    let a = root.join("WebCad");
    let b = root.join("other");
    fs::create_dir(&a)?;
    fs::write(a.join("a.txt"), b"x")?;
    check(&["WebCad", r"WebCad\a.txt"])?;
    fs::rename(&a, &b)?;
    check(&["other", r"other\a.txt"])?;
    fs::rename(b.join("a.txt"), root.join("B.txt"))?;
    check(&["B.txt", "other"])?;
    fs::rename(root.join("B.txt"), root.join("b.txt"))?;
    check(&["b.txt", "other"])?;
    fs::remove_file(root.join("b.txt"))?;
    fs::remove_dir(&b)?;
    check(&[])?;
    let branch = b.join("src");
    fs::create_dir_all(&branch)?;
    fs::write(branch.join("test.ts"), "abc")?;
    check(&["other", r"other\src", r"other\src\test.ts"])?;
    fs::rename(&b, &a)?;
    check(&["WebCad", r"WebCad\src", r"WebCad\src\test.ts"])?;
    let leaf = a.join("src").join("test.ts");
    let dir = w.parent(&v, "WebCad").unwrap() - 6;
    let before = (v.folders[dir].revision, v.catalog.updates);
    let child = w.parent(&v, r"WebCad\src").unwrap() - 6;
    let revision = v.folders[child].revision;
    w.changes.insert("WebCad".into(), Change::default());
    w.apply(&mut v, &root)?;
    assert_ne!(v.folders[dir].revision, before.0);
    assert!(v.catalog.updates > before.1);
    assert_eq!(v.folders[child].revision, revision);
    fs::write(&leaf, "123456789")?;
    let start = Instant::now();
    loop {
        w.poll()?;
        w.apply(&mut v, &root)?;
        let slot = v
            .rows
            .iter()
            .position(|r| r.node.name.get(&v.names) == "test.ts")
            .ok_or_else(invalid)?;
        if v.catalog.attrs.get(slot).0 == 9 {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(4), "未更新文件大小");
        std::thread::sleep(Duration::from_millis(10));
    }
    fs::remove_file(leaf)?;
    fs::remove_dir(a.join("src"))?;
    fs::remove_dir(a)?;
    drop(w);
    fs::remove_dir(root)
}
