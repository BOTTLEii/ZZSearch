use super::*;
#[path = "View.rs"]
mod view;
use std::{
    io::{Read, Write},
    os::windows::io::{FromRawHandle, OwnedHandle},
    ptr::{null, null_mut},
    thread,
};
pub(crate) use view::{preview_live, stat_relative};
use windows_sys::Win32::{
    Foundation::*,
    Security::{
        Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW, RevertToSelf,
        SECURITY_ATTRIBUTES,
    },
    Storage::FileSystem::*,
    System::{
        Pipes::*,
        Services::*,
        Threading::CreateEventW,
        IO::{CancelIoEx, GetOverlappedResult, GetOverlappedResultEx, OVERLAPPED},
    },
};
#[cfg(feature = "isolated-test")]
pub const SERVICE: &str = "ZZSearchIntegrationCheck";
#[cfg(feature = "isolated-test")]
const PIPE: &str = r"\\.\pipe\ZZSearchIntegrationCheck.v1";
#[cfg(not(feature = "isolated-test"))]
pub const SERVICE: &str = "ZZSearchIndex";
#[cfg(not(feature = "isolated-test"))]
const PIPE: &str = r"\\.\pipe\ZZSearchIndex.v1";
// 仅支持分卷显示的客户端接收第四项，表示实时条件等待全卷后重查。
const WAIT_VOLUMES: &[u8] = b"[0,1,0,1]";
pub type Status = Vec<(String, usize, usize, String)>;
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}
fn check(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
fn wait(deadline: Instant) -> io::Result<()> {
    if Instant::now() >= deadline {
        return Err(io::Error::new(io::ErrorKind::TimedOut, "索引服务超时"));
    }
    thread::sleep(Duration::from_millis(2));
    Ok(())
}
fn read(pipe: &mut File, max: usize, deadline: Instant) -> io::Result<Vec<u8>> {
    let mut data = vec![0; 4];
    let mut p = 0;
    loop {
        let mut n = 0;
        check(unsafe {
            PeekNamedPipe(
                pipe.as_raw_handle(),
                null_mut(),
                0,
                null_mut(),
                &mut n,
                null_mut(),
            )
        })?;
        if n == 0 {
            wait(deadline)?;
            continue;
        }
        let count = pipe.read(&mut data[p..])?;
        if count == 0 {
            return Err(invalid());
        }
        p += count;
        if p == 4 && data.len() == 4 {
            let len = u32::from_le_bytes(number(&data, 0)?) as usize;
            if len == 0 || len > max {
                return Err(invalid());
            }
            data.resize(4 + len, 0);
        } else if p == data.len() {
            return Ok(data.split_off(4));
        }
    }
}
fn write(pipe: &mut File, data: &[u8]) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut bytes = Vec::with_capacity(data.len() + 4);
    bytes.extend_from_slice(&(data.len() as u32).to_le_bytes());
    bytes.extend_from_slice(data);
    let mut p = 0;
    while p < bytes.len() {
        let n = pipe.write(&bytes[p..])?;
        if n == 0 {
            wait(deadline)?
        }
        p += n;
    }
    Ok(())
}
fn verify(pipe: &File) -> io::Result<()> {
    unsafe {
        let mut pid = 0;
        check(GetNamedPipeServerProcessId(pipe.as_raw_handle(), &mut pid))?;
        let scm = OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT);
        if scm.is_null() {
            return Err(io::Error::last_os_error());
        }
        let svc = OpenServiceW(scm, wide(SERVICE).as_ptr(), SERVICE_QUERY_STATUS);
        let err = io::Error::last_os_error();
        CloseServiceHandle(scm);
        if svc.is_null() {
            return Err(err);
        }
        let mut status = SERVICE_STATUS_PROCESS::default();
        let mut needed = 0;
        let result = check(QueryServiceStatusEx(
            svc,
            SC_STATUS_PROCESS_INFO,
            (&mut status as *mut SERVICE_STATUS_PROCESS).cast(),
            std::mem::size_of_val(&status) as u32,
            &mut needed,
        ));
        CloseServiceHandle(svc);
        result?;
        if status.dwProcessId != pid || pid == 0 || status.dwCurrentState != SERVICE_RUNNING {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "索引服务身份验证失败",
            ));
        }
        Ok(())
    }
}
fn call(op: u8, q: &str) -> io::Result<Vec<u8>> {
    if q.len() > 4096 {
        return Err(invalid());
    }
    let deadline = Instant::now() + Duration::from_secs(120);
    let mut file = loop {
        match File::options()
            .access_mode(FILE_GENERIC_READ | FILE_WRITE_DATA)
            .security_qos_flags(SECURITY_IMPERSONATION)
            .open(PIPE)
        {
            Ok(f) => break f,
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => wait(deadline)?,
            Err(e) => {
                return Err(io::Error::new(
                    e.kind(),
                    format!("请检查 ZZSearchIndex 服务是否已启动 ({e})"),
                ))
            }
        }
    };
    verify(&file)?;
    let mut request = vec![op];
    request.extend_from_slice(q.as_bytes());
    write(&mut file, &request)?;
    let data = read(&mut file, 8 * 1024 * 1024, deadline)?;
    write(&mut file, b"k")?;
    if data[0] != 0 {
        return Err(io::Error::other(
            String::from_utf8_lossy(&data[1..]).into_owned(),
        ));
    }
    Ok(data)
}
// 无法枚举 MFT 的卷由普通客户端自行遍历，禁止服务以系统身份递归用户目录。
static LOCAL: std::sync::Mutex<Option<Index>> = std::sync::Mutex::new(None);
pub fn prepare(refresh: bool) -> io::Result<Status> {
    prepare_with_progress(refresh, false)
}
pub fn prepare_with_progress(refresh: bool, progressive: bool) -> io::Result<Status> {
    let mode = if progressive && !refresh {
        "progress"
    } else {
        ""
    };
    let mut status: Status =
        serde_json::from_slice(&call(if refresh { 1 } else { 0 }, mode)?[1..])?;
    let mut local = LOCAL.lock().map_err(|_| invalid())?;
    let index = local.get_or_insert_with(|| Index {
        volumes: vec![],
        last: Instant::now(),
    });
    index.volumes.retain(|v| {
        !refresh
            && status.iter().any(|(letter, _, _, mode)| {
                letter.starts_with(v.letter) && mode.starts_with("卷不可用")
            })
    });
    for (drive, count, skipped, mode) in &mut status {
        if !mode.starts_with("卷不可用") {
            continue;
        }
        let letter = drive
            .chars()
            .next()
            .filter(char::is_ascii_uppercase)
            .ok_or_else(invalid)?;
        if !index.volumes.iter().any(|v| v.letter == letter) {
            index
                .volumes
                .push(Volume::scan(letter, "本地目录扫描".into()));
        }
        let v = index
            .volumes
            .iter()
            .find(|v| v.letter == letter)
            .ok_or_else(invalid)?;
        *count = v.rows.len() + v.dirs.len();
        *skipped = v.skipped;
        *mode = format!("本地目录扫描，{mode}");
    }
    Ok(status)
}
pub fn search(q: &str) -> io::Result<Vec<PathBuf>> {
    let query = Query::new(q)?;
    if query.1.active() {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);
        let version = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let session = format!("{:032x}", std::process::id());
        let mut cursor = None;
        let mut paths = Vec::new();
        loop {
            let (rows, next) = search_page(&session, version, q, cursor)?;
            paths.extend(rows.into_iter().map(|r| r.0));
            if paths.len() >= 50 || next.is_none() {
                break;
            }
            cursor = next;
        }
        paths.truncate(50);
        return Ok(paths);
    }
    let local = LOCAL.lock().map_err(|_| invalid())?;
    if let Some(index) = local.as_ref().filter(|i| !i.volumes.is_empty()) {
        // 合并扫描卷时沿用引擎的匹配等级，避免把查询表达式误当成文件名。
        let mut hits: Vec<(usize, PathBuf)> = serde_json::from_slice(&call(10, q)?[1..])?;
        hits.extend(index.ranked_preview(&query, visible)?);
        hits.sort_by_key(|(rank, p)| (*rank, p.as_os_str().as_encoded_bytes()[0]));
        return Ok(hits.into_iter().take(50).map(|(_, p)| p).collect());
    }
    drop(local);
    Ok(serde_json::from_slice(&call(2, q)?[1..])?)
}

pub type SpaceTile = (usize, String, bool, u64, usize);
pub type SpacePage = (String, usize, usize, usize, usize, Vec<SpaceTile>);

// 每次只请求一批，面板可在批次间取消。空路径释放，省略路径则继续已有分析。
pub fn space_page(
    session: &str,
    version: u32,
    root: Option<&str>,
    query: &str,
    allocated: bool,
    refresh: bool,
) -> io::Result<SpacePage> {
    if session.len() != 32 || !session.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(invalid());
    }
    let mut request = format!("{session}\n{version}\n");
    if let Some(path) = root {
        if path.is_empty() {
            request.push_str("page-progress\n");
            call(5, &request)?;
            return Ok(("closed".into(), 0, 0, 0, 0, vec![]));
        }
        request.push_str(&serde_json::to_string(&(
            path,
            query,
            Vec::<String>::new(),
            allocated,
            refresh,
        ))?);
    }
    Ok(serde_json::from_slice(&call(32, &request)?[1..])?)
}

pub type MarkedPath = (PathBuf, Vec<[usize; 2]>);
pub type PageCursor = (usize, usize, bool, bool);
pub type SearchPage = (Vec<MarkedPath>, Option<PageCursor>);

// 窗口按固定行号取视口，连续翻页按实际返回的路径数补位。游标始终跨过所有已读槽位。
fn collect_page(
    mut offset: usize,
    confirmed: usize,
    limit: usize,
    mut read: impl FnMut(usize, usize) -> io::Result<Vec<Option<MarkedPath>>>,
) -> io::Result<(usize, Vec<MarkedPath>)> {
    let mut paths = Vec::with_capacity(limit);
    while offset < confirmed && paths.len() < limit {
        let count = (limit - paths.len()).min(confirmed - offset);
        let rows = read(offset, count)?;
        if rows.len() != count {
            return Err(invalid());
        }
        offset += count;
        paths.extend(rows.into_iter().flatten());
    }
    Ok((offset, paths))
}

#[test]
fn page_cursor_skips_unavailable_runs_without_losing_the_next_row() -> io::Result<()> {
    let read = |at: usize, n: usize| {
        Ok((at..at + n)
            .map(|i| {
                matches!(i, 0 | 8 | 10 | 11 | 14).then(|| (PathBuf::from(i.to_string()), vec![]))
            })
            .collect())
    };
    let (next, first) = collect_page(0, 17, 3, read)?;
    assert_eq!(next, 11);
    let (end, last) = collect_page(next, 17, 3, read)?;
    assert_eq!(end, 17);
    let paths: Vec<_> = first
        .into_iter()
        .chain(last)
        .map(|(path, _)| path)
        .collect();
    assert_eq!(paths, ["0", "8", "10", "11", "14"].map(PathBuf::from));
    assert!(collect_page(0, 1, 3, |_, _| Ok(vec![])).is_err());
    Ok(())
}

// 游标只记录已读槽数、已确认数量、计数状态和是否已转入回退卷。用户继续翻页时才推进下一批权限核验。
pub fn search_page(
    session: &str,
    version: u32,
    q: &str,
    cursor: Option<PageCursor>,
) -> io::Result<SearchPage> {
    search_page_with_progress(session, version, q, cursor, false)
}
pub fn search_page_with_progress(
    session: &str,
    version: u32,
    q: &str,
    cursor: Option<PageCursor>,
    progressive: bool,
) -> io::Result<SearchPage> {
    const LIMIT: usize = 50;
    if session.len() != 32 || !session.bytes().all(|b| b.is_ascii_hexdigit()) || q.trim().is_empty()
    {
        return Err(invalid());
    }
    let header = format!("{session}\n{version}\n");
    let (offset, mut confirmed, mut done, local_page) = cursor.unwrap_or_default();
    // 回退卷只在普通进程内扫描，服务结果结束后按本地匹配顺序继续，不向服务上传本地路径。
    if local_page {
        let local = LOCAL.lock().map_err(|_| invalid())?;
        let index = local.as_ref().ok_or_else(invalid)?;
        let query = Query::new(q)?;
        if query.1.active() {
            return Err(io::Error::other("查询条件中的实时筛选仅支持索引服务卷"));
        }
        let hits = index.query_candidates(&query, 0, 4)?;
        let mut paths = Vec::new();
        let mut next = offset;
        for hit in hits.iter().skip(offset) {
            next += 1;
            let Some(path) = hit.path().filter(|p| visible(p)) else {
                continue;
            };
            let slot = hit.position as u32;
            let row = hit.volume.row(slot).ok_or_else(invalid)?;
            let marks = query.highlights(
                hit.volume,
                &row.node,
                (slot & !FOLDER) as usize,
                slot & FOLDER != 0,
            );
            paths.push((path, marks));
            if paths.len() == LIMIT {
                break;
            }
        }
        return Ok((paths, (next < hits.len()).then_some((next, 0, true, true))));
    }
    if offset > confirmed {
        return Err(invalid());
    }
    if cursor.is_none() || (!done && confirmed - offset < LIMIT) {
        let data = if cursor.is_none() {
            let mode = if progressive { "page-progress" } else { "page" };
            call(5, &format!("{header}{mode}\n{q}"))?
        } else {
            call(6, &header)?
        };
        // 实时条件等最后一个卷就绪后由面板换版本重查，不沿用旧分页或读取回退卷。
        if progressive && cursor.is_none() && &data[1..] == WAIT_VOLUMES {
            return Ok((vec![], None));
        }
        let [count, finished, _]: [usize; 3] = serde_json::from_slice(&data[1..])?;
        confirmed = count;
        done = finished != 0;
    }
    type RowDetails = (PathBuf, i64, u64, bool, bool, Vec<[usize; 2]>);
    if offset > confirmed {
        return Err(invalid());
    }
    let (next, paths) = collect_page(offset, confirmed, LIMIT, |at, count| {
        let data = call(7, &format!("{header}{at}\n{count}\nmarks"))?;
        let rows: Vec<Option<RowDetails>> = serde_json::from_slice(&data[1..])?;
        Ok(rows
            .into_iter()
            .map(|r| r.map(|(p, _, _, _, _, m)| (p, m)))
            .collect())
    })?;
    let more = if !done || next < confirmed {
        Some((next, confirmed, done, false))
    } else {
        LOCAL
            .lock()
            .map_err(|_| invalid())?
            .as_ref()
            .filter(|i| !i.volumes.is_empty())
            .map(|_| (0, 0, true, true))
    };
    Ok((paths, more))
}

pub fn listener() -> io::Result<File> {
    listen(PIPE)
}
fn listen(name: &str) -> io::Result<File> {
    unsafe {
        // 交互用户仅可读写管道数据，禁止创建同名实例和网络访问。
        let mut sd = null_mut();
        check(ConvertStringSecurityDescriptorToSecurityDescriptorW(
            wide("D:P(A;;GA;;;SY)(A;;0x0012019b;;;IU)").as_ptr(),
            1,
            &mut sd,
            null_mut(),
        ))?;
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        };
        let handle = CreateNamedPipeW(
            wide(name).as_ptr(),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE | FILE_FLAG_OVERLAPPED,
            PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            1024 * 1024,
            8192,
            500,
            &sa,
        );
        let err = io::Error::last_os_error();
        LocalFree(sd);
        if handle == INVALID_HANDLE_VALUE {
            return Err(err);
        }
        Ok(File::from_raw_handle(handle))
    }
}
// 服务端一次只等待一个 I/O。超时后必须等待取消完成，避免系统继续使用栈上缓冲区。
fn transfer(
    pipe: &File,
    wait: impl FnOnce() -> u32,
    issue: impl FnOnce(*mut OVERLAPPED) -> i32,
) -> io::Result<usize> {
    let handle = pipe.as_raw_handle();
    let raw = unsafe { CreateEventW(null(), 1, 0, null()) };
    if raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    let event = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut op = OVERLAPPED {
        hEvent: event.as_raw_handle(),
        ..Default::default()
    };
    let timeout = if issue(&mut op) == 0 {
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
            return Err(e);
        }
        // 管道监听已挂起，处理一批后台工作时客户端也能连入。异常展开前要先收回栈上的异步操作。
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(wait)) {
            Ok(ms) => ms,
            Err(payload) => {
                unsafe {
                    CancelIoEx(handle, &op);
                    GetOverlappedResult(handle, &op, &mut 0, 1);
                }
                std::panic::resume_unwind(payload)
            }
        }
    } else {
        0
    };
    let mut n = 0;
    unsafe {
        if GetOverlappedResultEx(handle, &op, &mut n, timeout, 0) == 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() == Some(WAIT_TIMEOUT as i32)
                || e.raw_os_error() == Some(ERROR_IO_INCOMPLETE as i32)
            {
                CancelIoEx(handle, &op);
                if GetOverlappedResult(handle, &op, &mut n, 1) != 0 {
                    return Ok(n as usize);
                }
                return Err(io::ErrorKind::TimedOut.into());
            }
            return Err(e);
        }
    }
    Ok(n as usize)
}
fn receive(pipe: &File, max: usize) -> io::Result<Vec<u8>> {
    let deadline = Instant::now() + Duration::from_secs(3);
    let fill = |mut b: &mut [u8]| -> io::Result<()> {
        while !b.is_empty() {
            let ms = deadline
                .saturating_duration_since(Instant::now())
                .as_millis() as u32;
            if ms == 0 {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let n = transfer(
                pipe,
                || ms,
                |op| unsafe {
                    ReadFile(
                        pipe.as_raw_handle(),
                        b.as_mut_ptr(),
                        b.len() as u32,
                        null_mut(),
                        op,
                    )
                },
            )?;
            if n == 0 {
                return Err(invalid());
            }
            b = &mut b[n..];
        }
        Ok(())
    };
    let mut len = [0; 4];
    fill(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len == 0 || len > max {
        return Err(invalid());
    }
    let mut msg = vec![0; len];
    fill(&mut msg)?;
    Ok(msg)
}
fn send_frame(pipe: &File, data: &[u8]) -> io::Result<()> {
    let mut bytes = Vec::with_capacity(4 + data.len());
    bytes.extend_from_slice(&(data.len() as u32).to_le_bytes());
    bytes.extend_from_slice(data);
    let sent = transfer(
        pipe,
        || 3000,
        |op| unsafe {
            WriteFile(
                pipe.as_raw_handle(),
                bytes.as_ptr(),
                bytes.len() as u32,
                null_mut(),
                op,
            )
        },
    )?;
    if sent != bytes.len() {
        return Err(io::ErrorKind::WriteZero.into());
    }
    Ok(())
}
pub(super) fn open_parent(parent: &std::path::Path) -> io::Result<File> {
    // 句柄只作相对名称的根目录，允许多个线程共用。显式保留同步句柄要求的访问权。
    File::options()
        .access_mode(FILE_LIST_DIRECTORY | SYNCHRONIZE)
        .custom_flags(
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_OVERLAPPED,
        )
        .open(exact_path(parent))
}
fn listable(parent: &std::path::Path) -> bool {
    open_parent(parent).is_ok()
}
pub(super) fn open_child(path: &std::path::Path) -> io::Result<File> {
    File::options()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(exact_path(path))
}
fn accessible(path: &std::path::Path) -> Option<File> {
    if !listable(path.parent()?) {
        return None;
    }
    open_child(path).ok()
}
fn visible(path: &std::path::Path) -> bool {
    accessible(path).is_some()
}
fn inspect(path: &std::path::Path) -> Option<(i64, u64)> {
    Some(attributes(&accessible(path)?))
}
fn attributes(file: &File) -> (i64, u64) {
    // 复用权限检查得到的句柄，避免在 .NET 客户端重新解析长路径。
    match file.metadata() {
        Ok(m) => (
            if m.is_dir() { -1 } else { m.len() as i64 },
            m.last_write_time(),
        ),
        Err(_) => (-1, 0),
    }
}
// 线程令牌只在当前线程有效，每个读取文件的线程必须单独模拟请求方。
struct Caller(std::marker::PhantomData<*mut ()>);
impl Caller {
    fn enter(pipe: &File) -> io::Result<Self> {
        check(unsafe { ImpersonateNamedPipeClient(pipe.as_raw_handle()) })?;
        Ok(Self(std::marker::PhantomData))
    }
}
impl Drop for Caller {
    fn drop(&mut self) {
        if unsafe { RevertToSelf() } == 0 {
            std::process::abort()
        }
    }
}

// 保留旧协议的 64 行帧，先发第一帧，随后逐批核验，断开连接时放弃后续批次。
fn stream(pipe: &File, index: &Index, query: &Query, cursor: u64) -> io::Result<Vec<u8>> {
    let start = Instant::now();
    const BLOCK: usize = 64;
    const BATCH: usize = 4_096;
    let sections = index.preview_sections(query, cursor, false)?;
    let mut candidates = Index::short_candidates(&sections).peekable();
    let mut batch = Vec::with_capacity(BATCH);
    let mut frame = Vec::with_capacity(1 + BLOCK * 160);
    let mut name = String::new();
    let mut parts = Vec::with_capacity(12);
    let mut limit = BLOCK;
    loop {
        batch.clear();
        batch.extend(candidates.by_ref().take(limit));
        if batch.is_empty() {
            break;
        }
        let rows = view::inspect_page(pipe, index, &batch)?;
        for (n, part) in rows.chunks(BLOCK).enumerate() {
            frame.clear();
            frame.push(2);
            for (item, info) in batch[n * BLOCK..].iter().zip(part) {
                let Some((size, time)) = info else {
                    continue;
                };
                let v = item.volume;
                let row = v.row(item.position as u32).ok_or_else(invalid)?;
                if v.write_path(row.node.parent, Some(row.node.name), &mut parts, &mut name)
                    .is_none()
                {
                    continue;
                }
                frame.extend_from_slice(&(name.len() as u32).to_le_bytes());
                frame.extend_from_slice(name.as_bytes());
                frame.extend_from_slice(&size.to_le_bytes());
                frame.extend_from_slice(&time.to_le_bytes());
            }
            if frame.len() > 1 {
                send_frame(pipe, &frame)?;
            }
            // 大查询定期释放单实例管道，指向第一条尚未发送的候选项。
            if start.elapsed() >= Duration::from_millis(450) {
                let cursor = batch
                    .get((n + 1) * BLOCK)
                    .or_else(|| candidates.peek())
                    .map_or(0, |c| c.position);
                return Ok(cursor.to_le_bytes().to_vec());
            }
        }
        limit = BATCH;
    }
    Ok(0u64.to_le_bytes().to_vec())
}

// 旧客户端对所有非零状态都按原有错误正文处理。分类只使用固定编号。
fn reply_error(error: &io::Error) -> u8 {
    match error.kind() {
        io::ErrorKind::InvalidData => 2,
        io::ErrorKind::PermissionDenied => 3,
        io::ErrorKind::NotFound => 4,
        io::ErrorKind::TimedOut => 5,
        io::ErrorKind::InvalidInput => 6,
        _ => match error.to_string().as_str() {
            "结果已过期，请刷新" | "搜索已变更，请刷新" => 7,
            "属性仍在补齐，请稍后排序" => 8,
            "该磁盘未在索引范围内" | "磁盘已经更换，请按 F5 刷新" => 9,
            "此卷刚刚重建，请稍后重试" => 10,
            _ => 1,
        },
    }
}

#[test]
fn stable_reply_categories() {
    assert_eq!(reply_error(&invalid()), 2);
    assert_eq!(reply_error(&io::Error::from_raw_os_error(5)), 3);
    assert_eq!(reply_error(&io::Error::other("结果已过期，请刷新")), 7);
    assert_eq!(reply_error(&io::Error::other("unclassified")), 1);
}

fn answer(
    pipe: &File,
    store: &mut cache::Store,
    views: &mut view::Sessions,
    request: &[u8],
) -> io::Result<Vec<u8>> {
    match request[0] {
        0 | 1 => {
            if request == b"\0progress" {
                store.progress()?;
            } else {
                store.update(request[0] == 1)?;
            }
            Ok(serde_json::to_vec(&store.status())?)
        }
        14 => {
            let [_, letter @ b'A'..=b'Z'] = request else {
                return Err(invalid());
            };
            store.rebuild(*letter as char)?;
            Ok(serde_json::to_vec(&store.status())?)
        }
        5..=9 | 11 | 32..=33 => views.request(pipe, store, request),
        2..=4 | 10 => {
            let q = std::str::from_utf8(&request[1..]).map_err(|_| invalid())?;
            let (cursor, q) = if matches!(request[0], 3 | 4) {
                let (pos, key) = q.split_once('\n').ok_or_else(invalid)?;
                (pos.parse::<u64>().map_err(|_| invalid())?, key)
            } else {
                (0, q)
            };
            let query = Query::new(q)?;
            if query.1.active() {
                return Err(io::Error::other("查询条件中的实时筛选需要新版分页接口"));
            }
            if cursor == 0 {
                let drives = query.property_drives();
                store.update_for_query(false, false, drives != 0)?;
                if drives != 0 {
                    // 旧接口没有进度帧，必须在第一页匹配前完成补查。
                    store.collect_rebuilds(true)?;
                    while !store.properties_ready(drives)? {}
                }
            }
            if request[0] == 4 {
                return stream(pipe, store.index(), &query, cursor);
            }
            let index = store.index();
            let inspect = |batch: &[Candidate<'_>]| view::inspect_page(pipe, index, batch);
            if request[0] == 3 {
                return Ok(serde_json::to_vec(
                    &index.query_page(&query, cursor, inspect)?,
                )?);
            }
            let (_, found) = index.checked_page(
                &query,
                ShortQuery::Preview,
                inspect,
                |rank, (path, _, _)| (rank, path),
            )?;
            if request[0] == 10 {
                Ok(serde_json::to_vec(&found)?)
            } else {
                Ok(serde_json::to_vec(
                    &found.into_iter().map(|(_, p)| p).collect::<Vec<_>>(),
                )?)
            }
        }
        _ => Err(invalid()),
    }
}
fn retention(mode: &[u8]) -> io::Result<Duration> {
    match mode {
        b"120" => Ok(Duration::from_secs(120)),
        b"600" => Ok(Duration::from_secs(600)),
        b"always" => Ok(Duration::MAX),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "未知的驻留策略",
        )),
    }
}
pub fn serve(pipe: File, root: PathBuf, stop: impl Fn() -> bool) -> io::Result<()> {
    run(pipe, Backend::Installed(root), stop)
}
enum Backend {
    Installed(PathBuf),
    Portable { pid: u32, scan_only: bool },
}
// 窗口在专用线程调用此入口。复用本地管道协议和进程号核验，收到关闭命令后再返回。
#[cfg(feature = "in-process")]
#[no_mangle]
pub extern "system" fn zz_search_index(high: u64, low: u64, scan: i32) -> i32 {
    let nonce = format!("{high:016x}{low:016x}");
    match portable(std::process::id(), &nonce, scan != 0) {
        Ok(()) => 0,
        Err(e) => e.raw_os_error().unwrap_or(13),
    }
}

// 仅在随窗口加载的独立 DLL 中安装钩子。panic 消息、构建目录和任意文件名都不跨过接口。
#[cfg(feature = "in-process")]
#[no_mangle]
pub extern "system" fn zz_search_index_report(
    high: u64,
    low: u64,
    scan: i32,
    report: extern "system" fn(i32, i32, i32),
) -> i32 {
    std::panic::set_hook(Box::new(move |info| {
        let (mut source, mut line, mut column) = (0, 0, 0);
        if let Some(place) = info.location() {
            const SOURCES: &[&str] = &[
                "Engine.rs",
                "Pipe.rs",
                "Cache.rs",
                "Snapshot.rs",
                "View.rs",
                "Query.rs",
                "Catalog.rs",
                "Watch.rs",
                "Space.rs",
                "Scope.rs",
                "Smart.rs",
            ];
            let file = place.file().rsplit(['/', '\\']).next().unwrap_or_default();
            source = SOURCES
                .iter()
                .position(|&name| name == file)
                .map_or(0, |i| i as i32 + 1);
            line = place.line() as i32;
            column = place.column() as i32;
        }
        report(source, line, column);
    }));
    zz_search_index(high, low, scan)
}

// 免安装版只接受启动它的窗口进程，窗口意外退出时也结束本次索引。
pub fn portable(pid: u32, nonce: &str, scan_only: bool) -> io::Result<()> {
    use windows_sys::Win32::System::Threading::{
        OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
    };
    if pid == 0 || nonce.len() != 32 || !nonce.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(invalid());
    }
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    let parent = unsafe { OwnedHandle::from_raw_handle(handle) };
    let pipe = listen(&format!(r"\\.\pipe\ZZSearch.Portable.{nonce}"))?;
    run(pipe, Backend::Portable { pid, scan_only }, || unsafe {
        WaitForSingleObject(parent.as_raw_handle(), 0) != WAIT_TIMEOUT
    })
}
fn run(pipe: File, backend: Backend, stop: impl Fn() -> bool) -> io::Result<()> {
    let mut idle = Duration::from_secs(120);
    let handle = pipe.as_raw_handle();
    let mut maintenance = Instant::now();
    let mut last_request = Instant::now();
    let mut store: Option<cache::Store> = None;
    let mut views = view::Sessions::default();
    let mut background = false;
    let mut followup = false;
    let mut last_batch = Instant::now();
    while !stop() {
        // 待命只保留管道。没有存活的查询窗口时，回收索引和会话，下次从快照追赶日志。
        if store.is_some() && maintenance.elapsed() >= Duration::from_secs(5) {
            views.expire();
            if matches!(backend, Backend::Installed(_))
                && last_request.elapsed() >= idle
                && !views.in_use()
            {
                views = view::Sessions::default();
                store = None;
            } else if let Some(active) = &mut store {
                if last_request.elapsed() >= Duration::from_secs(3) {
                    active.save_idle();
                }
                if active.index().last.elapsed() >= Duration::from_secs(60) {
                    if active.rebuilding() {
                        active.progress()?;
                    } else {
                        active.update(false)?;
                    }
                }
            }
            maintenance = Instant::now();
        }
        if let Some(active) = &mut store {
            active.collect_rebuilds(false)?;
        }
        let wait_ms = || {
            // 计数后通常马上续查或取首屏。先用原有的短等待接收下一帧，
            // 连续换词超过 50 毫秒时仍给补扫机会，避免一直推迟后台工作。
            if std::mem::take(&mut followup) && last_batch.elapsed() < Duration::from_millis(50) {
                return 2;
            }
            last_batch = Instant::now();
            store.as_mut().map_or(500, |active| {
                if !active.prepare_catalog() && !views.prepare_names(active, background) {
                    return 500;
                }
                // 刚处理前台请求时先让出管道。已空闲时每批只探测新连接，避免逐批等待系统时钟。
                if background {
                    0
                } else {
                    2
                }
            })
        };
        if let Err(e) = transfer(&pipe, wait_ms, |op| unsafe { ConnectNamedPipe(handle, op) }) {
            if e.kind() == io::ErrorKind::TimedOut {
                background = true;
                continue;
            }
            match e.raw_os_error() {
                Some(x) if x == ERROR_PIPE_CONNECTED as i32 => {}
                Some(x) if x == ERROR_NO_DATA as i32 => {
                    unsafe { DisconnectNamedPipe(handle) };
                    continue;
                }
                _ => return Err(e),
            }
        }
        if let Backend::Portable { pid, .. } = backend {
            let mut client = 0;
            if unsafe { GetNamedPipeClientProcessId(handle, &mut client) } == 0 || client != pid {
                unsafe { DisconnectNamedPipe(handle) };
                continue;
            }
        }
        if let Ok(request) = receive(&pipe, 4097) {
            // 仅在权限预热批次之间或管道空闲时推进名称排序，不插队到计数和取页之间。
            background = request[0] == 9;
            followup = matches!(request[0], 5 | 6);
            if matches!(backend, Backend::Portable { .. }) && request == [13] {
                let mut reply = b"\0true".to_vec();
                if let Some(Err(e)) = store.as_mut().map(cache::Store::finish_portable) {
                    reply = vec![reply_error(&e)];
                    reply.extend_from_slice(format!("保存临时极速索引失败 {e}").as_bytes());
                }
                send_frame(&pipe, &reply)?;
                let _ = receive(&pipe, 1);
                return Ok(());
            }
            let mut reply = vec![0];
            let result = (|| {
                if request[0] == 12 {
                    idle = retention(&request[1..])?;
                    return Ok(b"true".to_vec());
                }
                if !matches!(request.first(), Some(0..=11 | 14 | 32..=33))
                    || (request[0] == 14 && store.is_none())
                {
                    return Err(invalid());
                }
                if store.is_none() {
                    store = Some(match &backend {
                        Backend::Installed(root) => {
                            cache::Store::start(root.clone(), request == b"\0progress")?
                        }
                        Backend::Portable { scan_only, .. } => cache::Store::portable(*scan_only)?,
                    });
                }
                answer(
                    &pipe,
                    store.as_mut().ok_or_else(invalid)?,
                    &mut views,
                    &request,
                )
            })();
            if request[0] != 11 {
                last_request = Instant::now();
            }
            match result {
                Ok(data) => reply.extend_from_slice(&data),
                Err(e) => {
                    reply[0] = reply_error(&e);
                    reply.extend_from_slice(e.to_string().as_bytes())
                }
            }
            if send_frame(&pipe, &reply).is_ok() {
                // 等客户端确认已读取响应再断开，超时则放弃本次连接。
                let _ = receive(&pipe, 1);
            }
        }
        unsafe { DisconnectNamedPipe(handle) };
    }
    Ok(())
}
