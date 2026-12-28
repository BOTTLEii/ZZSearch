use super::*;
use std::{
    io::{Read, Write},
    path::Path,
};
use windows_sys::Win32::Storage::FileSystem::GetVolumeInformationW;

#[path = "Snapshot.rs"]
mod snapshot;

fn serial(letter: char) -> io::Result<u32> {
    let mut id = 0;
    let root = [letter as u16, 58, 92, 0];
    let ok = unsafe {
        GetVolumeInformationW(
            root.as_ptr(),
            std::ptr::null_mut(),
            0,
            &mut id,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            0,
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(id)
    }
}

// 目录和文件均带两个编号和名称长度，带属性的文件还要存储大小和时间。
fn fixed_bytes(dirs: usize, files: usize, attrs: bool) -> usize {
    dirs.saturating_mul(20)
        .saturating_add(files.saturating_mul(if attrs { 36 } else { 20 }))
}

#[derive(Default)]
struct FileBlock {
    files: Volume,
    ids: Vec<u64>,
}
impl FileBlock {
    fn parse(&mut self, part: &[u8], files: usize) -> io::Result<()> {
        // 这里只解析 ZZIDX003、ZZIDX004 中纯文件的块，两个版本都含大小和时间。
        self.files.catalog.complete = true;
        // 按 36 字节的文件记录头和约 20 字节的名称预留，实际容量随内容增长。
        let rows = (part.len() / 56).min(files);
        if self.files.rows.capacity() < rows {
            self.files.rows.try_reserve(rows).map_err(|_| invalid())?;
            self.files
                .catalog
                .attrs
                .try_reserve(rows)
                .map_err(|_| invalid())?;
            self.ids.try_reserve(rows).map_err(|_| invalid())?;
            self.files
                .names
                .try_reserve(part.len() / 2)
                .map_err(|_| invalid())?;
        }
        self.files.load_records(part, 0, files, &mut self.ids)
    }
    fn append(
        &mut self,
        v: &mut Volume,
        ids: &mut Vec<u64>,
        files: usize,
        bytes: usize,
    ) -> io::Result<()> {
        let block = &mut self.files;
        if block.rows.len() > files - v.rows.len() || block.names.len() > bytes - v.names.len() {
            return Err(invalid());
        }
        // 按原块顺序合并，保留名称的长度与大小写标志、硬链接主路径和待更新顺序。
        let base = v.names.len();
        v.names.push_str(&block.names);
        block.names.clear();
        v.rows.extend(block.rows.drain(..).map(|mut row| {
            row.node.name.rebase(base);
            row
        }));
        ids.append(&mut self.ids);
        v.catalog.dirty.append(&mut block.catalog.dirty);
        v.catalog.attrs.append_loaded(&mut block.catalog.attrs);
        Ok(())
    }
}

// 已恢复的行大多有序。少量倒序项单独排序，达到上限则交给通用排序。
fn order_keys<T: Ord + Copy>(keys: &mut [T]) {
    let n = keys.len();
    if n < 4096 {
        keys.sort_unstable();
        return;
    }
    let Some(first) = keys.windows(2).position(|pair| pair[0] > pair[1]) else {
        return;
    };
    let mut extra = Vec::new();
    let prefix = first + 1;
    let mut live = prefix;
    for i in prefix..n {
        let key = keys[i];
        if key >= keys[live - 1] {
            keys[live] = key;
            live += 1;
            continue;
        }
        // 连续几条刚挪到前面的记录可能偏大。只回看末尾的一小段，限制单次工作量。
        const BACK: usize = 4;
        if live > BACK && key < keys[live - BACK - 1] {
            extra.push(key);
        } else {
            let mut at = live - 1;
            while at > 0 && key < keys[at - 1] {
                at -= 1;
            }
            extra.extend_from_slice(&keys[at..live]);
            keys[at] = key;
            live = at + 1;
        }
        if extra.len() >= n / 16 {
            keys[live..=i].copy_from_slice(&extra);
            keys.sort_unstable();
            return;
        }
    }
    // 前缀仍有序。从尾部合并，不覆盖还未消费的键。
    extra.sort_unstable();
    for (j, key) in extra.into_iter().enumerate().rev() {
        while live > 0 && keys[live - 1] > key {
            keys[live + j] = keys[live - 1];
            live -= 1;
        }
        keys[live + j] = key;
    }
}

// 先按槽位收集可保留已有顺序。空槽和硬链接占多数时按文件号收集，限制临时空间。
fn snapshot_order(
    order: &mut Vec<(u64, u64, usize)>,
    rows: &[Row],
    count: usize,
    ids: impl Iterator<Item = (u64, usize)>,
) {
    debug_assert!(order.is_empty());
    if rows.len() <= count.saturating_mul(2) {
        order.reserve_exact(rows.len());
        order.resize(rows.len(), (0, 0, usize::MAX));
        for (id, slot) in ids {
            order[slot] = (0, id, slot);
        }
        order.retain(|row| row.2 != usize::MAX);
        for (parent, _, slot) in &mut *order {
            *parent = rows[*slot].node.parent;
        }
        order_keys(order);
    } else {
        order.reserve_exact(count);
        order.extend(ids.map(|(id, slot)| (rows[slot].node.parent, id, slot)));
        order.sort_unstable();
    }
}

impl Volume {
    pub(super) fn save(&self, path: &Path, serial: u32) -> io::Result<()> {
        // 多个独立窗口可以同时建库。独占创建临时文件，避免跟随已有链接或截断另一进程的写入。
        let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
        let mut file = File::options().write(true).create_new(true).open(&tmp)?;
        let result = (|| {
            self.encode(&mut file, serial)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&tmp, path)
        })();
        if result.is_err() {
            if let Err(err) = fs::remove_file(tmp) {
                if err.kind() != io::ErrorKind::NotFound {
                    return Err(err);
                }
            }
        }
        result
    }
    fn encode(&self, mut file: impl Write, serial: u32) -> io::Result<()> {
        let scan = self.is_scan();
        let (journal, pos) = self
            .cursor
            .or_else(|| scan.then_some((0, 0)))
            .ok_or_else(invalid)?;
        let files = self.rows.len() - self.free.len();
        let mut encoder = snapshot::Encoder::default();
        let mut data = Vec::with_capacity(52);
        data.extend_from_slice(snapshot::MAGIC);
        data.extend_from_slice(&serial.to_le_bytes());
        for n in [
            journal,
            pos,
            self.skipped as u64,
            self.dirs.len() as u64,
            files as u64,
        ] {
            data.extend_from_slice(&n.to_le_bytes())
        }
        encoder.write(&mut file, &data)?;
        // 名称池可能保留旧名称，估值只用于控制压缩线程数。块长度和校验均以实际内容为准。
        let bytes = fixed_bytes(self.dirs.len(), files, true).saturating_add(self.names.len());
        encoder.records(&mut file, bytes, |send| self.snapshot_records(scan, send))?;
        data.clear();
        for (&id, &(code, link)) in &self.catalog.missed {
            data.extend(id.to_le_bytes());
            data.extend(code.to_le_bytes());
            data.push(u8::from(link));
        }
        data.extend((self.catalog.missed.len() as u64).to_le_bytes());
        encoder.write(&mut file, &data)?;
        encoder.finish(&mut file)
    }
    fn snapshot_records(
        &self,
        scan: bool,
        mut send: impl FnMut(&mut Vec<u8>) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut data = Vec::with_capacity(snapshot::MAX);
        let mut write_node = |id: u64, node: &Entry, attrs: Option<(i64, u64)>| -> io::Result<()> {
            let mut header = [0; 20];
            header[..8].copy_from_slice(&id.to_le_bytes());
            header[8..16].copy_from_slice(&node.parent.to_le_bytes());
            header[16..].copy_from_slice(&(node.name.len() as u32).to_le_bytes());
            data.extend_from_slice(&header);
            data.extend_from_slice(node.name.get(&self.names).as_bytes());
            if let Some((size, time)) = attrs {
                let mut attrs = [0; 16];
                attrs[..8].copy_from_slice(&size.to_le_bytes());
                attrs[8..].copy_from_slice(&time.to_le_bytes());
                data.extend_from_slice(&attrs);
            }
            if data.len() >= snapshot::BLOCK {
                send(&mut data)?;
                data.clear();
            }
            Ok(())
        };
        // 同目录的名称及时间往往相近。按父目录和编号排序，同一文件的所有硬链接连续写出。
        let mut order = Vec::new();
        snapshot_order(
            &mut order,
            &self.folders,
            self.dirs.len(),
            self.dirs.iter().map(|(&id, &slot)| (id, slot)),
        );
        for (_, id, slot) in order.drain(..) {
            write_node(id, &self.folders[slot].node, None)?;
        }
        // 普通目录没有 NTFS 编号。独立的 .scan 快照只在当前用户下复用，打开后仍后台核查全卷。
        if scan {
            for (slot, row) in self.rows.iter().enumerate() {
                if row.node.name.len() == 0 {
                    continue;
                }
                write_node(
                    slot as u64 + 1,
                    &row.node,
                    Some(self.catalog.attrs.get(slot)),
                )?;
            }
            return send(&mut data);
        }
        snapshot_order(&mut order, &self.rows, self.slots.len(), self.slots.iter());
        // 位图只标记有别名的主槽，避免为每个文件都查询一次硬链接表。
        let mut linked = vec![
            0u64;
            if self.catalog.links.is_empty() {
                0
            } else {
                self.rows.len().div_ceil(64)
            }
        ];
        for &id in self.catalog.links.keys() {
            if let Some(slot) = self.slots.get(id) {
                linked[slot / 64] |= 1u64 << (slot % 64);
            }
        }
        for (_, id, slot) in order {
            write_node(
                id,
                &self.rows[slot].node,
                Some(self.catalog.attrs.get(slot)),
            )?;
            if !linked.is_empty() && linked[slot / 64] & (1u64 << (slot % 64)) != 0 {
                for &i in &self.catalog.links[&id] {
                    write_node(id, &self.rows[i].node, Some(self.catalog.attrs.get(i)))?;
                }
            }
        }
        send(&mut data)
    }
    fn header(serial: u32, data: &[u8]) -> io::Result<(u64, u64)> {
        if data.len() < 52
            || (&data[..8] != b"ZZIDX002"
                && &data[..8] != b"ZZIDX001"
                && &data[..8] != b"ZZIDX003"
                && &data[..8] != snapshot::MAGIC)
            || u32::from_le_bytes(number(data, 8)?) != serial
        {
            return Err(invalid());
        }
        Ok((u64at(data, 12)?, u64at(data, 20)?))
    }
    pub(super) fn decode(letter: char, serial: u32, data: &[u8]) -> io::Result<Self> {
        Self::decode_rows(letter, serial, data, false)
    }
    fn decode_rows(letter: char, serial: u32, data: &[u8], scan: bool) -> io::Result<Self> {
        let cursor = Self::header(serial, data)?;
        if data.len() < 56 {
            return Err(invalid());
        }
        let (b, crc) = data.split_at(data.len() - 4);
        if crc32fast::hash(b).to_le_bytes() != crc {
            return Err(invalid());
        }
        let dirs = u64at(b, 36)? as usize;
        let files = u64at(b, 44)? as usize;
        let records = &b[52..];
        let (records, missed) = if &data[..8] == snapshot::MAGIC {
            let end = records.len().checked_sub(8).ok_or_else(invalid)?;
            let count = u64at(records, end)? as usize;
            if count > dirs.saturating_add(1) || count > end / 13 {
                return Err(invalid());
            }
            records[..end].split_at(end - count * 13)
        } else {
            (records, &[][..])
        };
        let blocks = if &data[..8] == snapshot::MAGIC || &data[..8] == b"ZZIDX003" {
            Some(snapshot::Blocks::read(records)?)
        } else {
            None
        };
        let raw = blocks.as_ref().map_or(records.len(), |b| b.bytes);
        if dirs.checked_add(files).ok_or_else(invalid)? > raw / 21 {
            return Err(invalid());
        }
        let mut v = Self {
            letter,
            cursor: Some(cursor),
            skipped: u64at(b, 28)? as usize,
            mode: "缓存 + USN".into(),
            ..Default::default()
        };
        v.catalog.complete = &data[..8] != b"ZZIDX001";
        let overhead = fixed_bytes(dirs, files, v.catalog.complete);
        let bytes = raw.checked_sub(overhead).ok_or_else(invalid)?;
        if bytes < dirs + files || bytes > Name::POOL_LIMIT {
            return Err(invalid());
        }
        // 给日志回放留出增长空间，避免少量新文件导致数组容量翻倍。
        let capacity = files + files / 64;
        v.catalog
            .attrs
            .try_reserve(capacity)
            .map_err(|_| invalid())?;
        v.dirs.try_reserve(dirs).map_err(|_| invalid())?;
        v.folders
            .try_reserve(dirs + dirs / 64)
            .map_err(|_| invalid())?;
        v.rows.try_reserve(capacity).map_err(|_| invalid())?;
        v.names
            .try_reserve(bytes + bytes / 64)
            .map_err(|_| invalid())?;
        // 编号和文件行同步写入。合并时按快照顺序保留主路径和后续硬链接。
        let mut ids = Vec::new();
        ids.try_reserve_exact(files).map_err(|_| invalid())?;
        if let Some(blocks) = blocks {
            let parallel = blocks.parallel();
            // 只有目录已全部读完，才给回收的缓冲区附加文件解析任务。
            blocks.visit(
                |part, batch: &mut Option<Box<FileBlock>>| {
                    if let Some(batch) = batch {
                        batch.parse(part, files)?;
                    }
                    Ok(())
                },
                |part, batch| {
                    if let Some(batch) = batch {
                        batch.append(&mut v, &mut ids, files, bytes)
                    } else {
                        v.load_records(part, dirs, files, &mut ids)?;
                        if v.names.len() > bytes {
                            return Err(invalid());
                        }
                        if parallel && v.dirs.len() == dirs {
                            *batch = Some(Box::default());
                        }
                        Ok(())
                    }
                },
            )?;
        } else {
            v.load_records(records, dirs, files, &mut ids)?;
        }
        // 普通扫描写入递增行号，恢复时不用建立编号表。旧快照非递增时仍要检查重复编号。
        if !scan || !ids.windows(2).all(|pair| pair[0] < pair[1]) {
            v.slots = FileRecords::new(ids.iter().copied())?;
            if v.slots.dense.is_empty() {
                v.slots
                    .other
                    .try_reserve(ids.len())
                    .map_err(|_| invalid())?;
            }
            for (slot, id) in ids.into_iter().enumerate() {
                if v.slots.insert_initial(id, slot).is_some() {
                    v.catalog.links.entry(id).or_default().push(slot);
                }
            }
        }
        // 同一编号可以有多个别名，但不允许重复的父目录与名称。
        for (&id, aliases) in &v.catalog.links {
            // 两条路径的硬链接最常见，父目录不同即可判定，无需建集合或读取名称池。
            if let &[other] = aliases.as_slice() {
                let a = &v.rows[v.slots.get(id).ok_or_else(invalid)?].node;
                let b = &v.rows[other].node;
                if a.parent == b.parent && a.name.get(&v.names) == b.name.get(&v.names) {
                    return Err(invalid());
                }
                continue;
            }
            let mut seen = std::collections::HashSet::new();
            for i in v.paths(id) {
                let e = &v.rows[i].node;
                if !seen.insert((e.parent, e.name.get(&v.names))) {
                    return Err(invalid());
                }
            }
        }
        if v.rows.len() != files || v.dirs.len() != dirs || v.names.len() != bytes {
            return Err(invalid());
        }
        for record in missed.chunks_exact(13) {
            let id = u64at(record, 0)?;
            let code = i32::from_le_bytes(number(record, 8)?);
            if record[12] > 1
                || (id & 0xffff_ffff_ffff != 5 && !v.dirs.contains_key(&id))
                || v.catalog
                    .missed
                    .insert(id, (code, record[12] != 0))
                    .is_some()
            {
                return Err(invalid());
            }
            v.catalog.retry_dirs = Some(Instant::now() + Duration::from_secs(5));
        }
        Ok(v)
    }
    // 编解码也用于局部日志片段，只有用作全卷快照时才要求目录可达。
    fn decode_snapshot(letter: char, serial: u32, data: &[u8]) -> io::Result<Self> {
        let v = Self::decode(letter, serial, data)?;
        v.validate_tree()?;
        Ok(v)
    }
    // CRC 只能保证写入后的字节未变。断链和环会令整棵子树在路径核验时消失。
    fn validate_tree(&self) -> io::Result<()> {
        let mut metadata = std::collections::HashSet::new();
        let mut state = vec![0u8; self.folders.len()];
        let mut chain = Vec::new();
        // 解码时目录槽位连续。同一父编号已通过完整父链校验时直接标记后续兄弟目录。
        let mut previous = 5;
        for (start, row) in self.folders.iter().enumerate() {
            if row.node.parent == previous {
                state[start] = 2;
                continue;
            }
            let mut at = start;
            while state[at] != 2 {
                if state[at] == 1 {
                    return Err(invalid());
                }
                state[at] = 1;
                chain.push(at);
                let parent = self.folders[at].node.parent;
                if parent & 0xffff_ffff_ffff == 5 {
                    break;
                }
                if let Some(&next) = self.dirs.get(&parent) {
                    at = next;
                } else if self.cursor != Some((0, 0))
                    && (metadata.contains(&parent) || catalog::metadata_parent(self.letter, parent))
                {
                    metadata.insert(parent);
                    break;
                } else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "目录的上级记录缺失",
                    ));
                }
            }
            for i in chain.drain(..) {
                state[i] = 2;
            }
            previous = row.node.parent;
        }
        if self.cursor == Some((0, 0)) {
            self.check_file_parents(None)?;
        }
        Ok(())
    }
    fn check_file_parents(&self, disk: Option<&File>) -> io::Result<()> {
        // 快照中可能保留已删除目录的旧别名。只对仍在卷上的缺失父目录触发重建。
        let mut previous = 5;
        for row in &self.rows {
            let parent = row.node.parent;
            if parent != previous && row.node.name.len() != 0 {
                if parent & 0xffff_ffff_ffff != 5
                    && !self.dirs.contains_key(&parent)
                    && disk.is_none_or(|f| catalog::directory_exists(f, parent))
                {
                    return Err(invalid());
                }
                previous = parent;
            }
        }
        Ok(())
    }
    // 只抽查可枚举的真实一级目录。先读名称再回放，避免把启动期间新建的目录误判为缺失。
    fn root_directories(letter: char) -> Vec<String> {
        fs::read_dir(format!("{letter}:\\"))
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir() && !t.is_symlink()))
            .filter_map(|e| e.file_name().into_string().ok())
            .collect()
    }
    fn check_roots(&self, roots: &[String]) -> io::Result<()> {
        let indexed = self
            .folders
            .iter()
            .filter(|r| r.node.parent & 0xffff_ffff_ffff == 5)
            .map(|r| r.node.name.get(&self.names))
            .collect::<std::collections::HashSet<_>>();
        for name in roots {
            if !indexed.contains(name.as_str())
                && fs::symlink_metadata(format!("{}:\\{name}", self.letter))
                    .is_ok_and(|m| m.is_dir() && m.file_attributes() & 0x400 == 0)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "快照缺少磁盘根目录下的项目",
                ));
            }
        }
        Ok(())
    }
    fn load_records(
        &mut self,
        b: &[u8],
        dirs: usize,
        files: usize,
        ids: &mut Vec<u64>,
    ) -> io::Result<()> {
        let mut p = 0;
        while p < b.len() {
            let id = u64at(b, p)?;
            let parent = u64at(b, p + 8)?;
            let n = u32::from_le_bytes(number(b, p + 16)?) as usize;
            p += 20;
            let name =
                std::str::from_utf8(b.get(p..p + n).ok_or_else(invalid)?).map_err(|_| invalid())?;
            if name.is_empty()
                || n > Name::MAX
                || memchr::memchr3(b'\\', b'/', b':', name.as_bytes()).is_some()
                || memchr::memchr(0, name.as_bytes()).is_some()
                || matches!(name, "." | "..")
            {
                return Err(invalid());
            }
            p += n;
            if self.dirs.len() < dirs {
                let name = Name::push(&mut self.names, name);
                if self.dirs.insert(id, self.folders.len()).is_some() {
                    return Err(invalid());
                }
                self.folders.push(Row {
                    revision: new_revision(),
                    node: Entry { parent, name },
                });
            } else {
                if self.rows.len() >= files {
                    return Err(invalid());
                }
                let attrs = if self.catalog.complete {
                    let values = (u64at(b, p)? as i64, u64at(b, p + 8)?);
                    p += 16;
                    values
                } else {
                    (0, 0)
                };
                if attrs.1 == 0 && self.catalog.complete {
                    self.catalog.dirty.push(id);
                }
                ids.push(id);
                self.rows.push(Row {
                    revision: new_revision(),
                    node: Entry {
                        parent,
                        name: Name::push(&mut self.names, name),
                    },
                });
                self.catalog.attrs.push(attrs);
            }
        }
        Ok(())
    }
    fn read_snapshot(
        mut file: impl Read,
        serial: u32,
        range: (u64, u64, u64),
        len: usize,
    ) -> io::Result<Vec<u8>> {
        // 日志可能在服务释放索引期间滚动。先读固定头，避免为失效快照解压建表。
        let mut header = [0; 52];
        file.read_exact(&mut header)?;
        check_cursor(Self::header(serial, &header)?, range)?;
        let mut data = Vec::new();
        data.try_reserve_exact(len).map_err(|_| invalid())?;
        data.extend_from_slice(&header);
        file.read_to_end(&mut data)?;
        Ok(data)
    }
    fn prepare_scope(&mut self, rules: &scope::Scope) {
        self.apply_scope(rules);
        if self.mask.is_some() {
            self.mode.push_str("，自定义目录范围");
        }
        self.schedule_catalog();
    }
    fn unavailable(letter: char, rules: &scope::Scope, e: io::Error) -> Self {
        Self {
            letter,
            skipped: 1,
            mode: if rules.restricted(letter) {
                format!("限定范围卷不可用 {e}")
            } else {
                format!("卷不可用 {e}")
            },
            ..Default::default()
        }
    }
    fn restore(letter: char, serial: u32, path: &Path) -> io::Result<(Self, u64)> {
        let file = File::open(path)?;
        let len = file.metadata()?.len() as usize;
        let data = Self::read_snapshot(file, serial, journal(&open(letter)?)?, len)?;
        let mut v = Self::decode_snapshot(letter, serial, &data)?;
        // 老版没有保存失败清单，保留可搜索的行，在后台做一次目录核查。
        if &data[..8] != snapshot::MAGIC || path.extension().is_some_and(|e| e == "warm") {
            v.catalog.complete = false;
        }
        drop(data);
        let saved = v.cursor.ok_or_else(invalid)?.1;
        // 解码期间卷仍有写入，回放前再次确认日志范围。
        let roots = Self::root_directories(letter);
        v.replay(false)?;
        v.check_roots(&roots)?;
        v.check_file_parents(Some(&open(letter)?))?;
        Ok((v, saved))
    }
    fn restore_scan(letter: char, serial: u32, path: &Path) -> io::Result<Self> {
        let mut v = Self::decode_rows(letter, serial, &fs::read(path)?, true)?;
        v.validate_tree()?;
        if v.cursor != Some((0, 0)) || !v.catalog.links.is_empty() {
            return Err(invalid());
        }
        v.slots = FileRecords::default();
        v.cursor = None;
        v.catalog.dirty.clear();
        v.mode = "目录缓存，后台核查中".into();
        Ok(v)
    }
    fn restore_best(letter: char, id: u32, path: &Path, fast: bool) -> io::Result<(Self, u64)> {
        if !fast {
            return Self::restore(letter, id, path);
        }
        // 手动重建后可能在目录补扫完成前关窗，此时新 .warm 应优先于重建前的 .idx。
        let warm = path.with_extension("warm");
        let modified = |p: &Path| fs::metadata(p).and_then(|m| m.modified()).ok();
        let (first, second) = if modified(&warm) > modified(path) {
            (warm.as_path(), path)
        } else {
            (path, warm.as_path())
        };
        Self::restore(letter, id, first).or_else(|err| {
            Self::restore(letter, id, second).map_err(|other| {
                if err.kind() == io::ErrorKind::NotFound {
                    other
                } else {
                    err
                }
            })
        })
    }
}

const SAVE_DELTA: u64 = 8 * 1024 * 1024;

#[derive(Default)]
struct IdleSaves(Vec<(char, Instant)>);
impl IdleSaves {
    fn schedule(&mut self, letter: char, delta: u64, upgrade: bool) {
        if (upgrade || delta >= SAVE_DELTA) && !self.0.iter().any(|&(d, _)| d == letter) {
            self.0.push((letter, Instant::now()));
        }
    }
    fn take_ready(&mut self, now: Instant) -> Option<char> {
        let i = self.0.iter().position(|&(_, due)| due <= now)?;
        Some(self.0.remove(i).0)
    }
    fn retry(&mut self, v: &mut Volume, err: io::Error) {
        v.save_error = format!("，快照保存失败 {err}");
        self.0
            .push((v.letter, Instant::now() + Duration::from_secs(60)));
    }
}

struct Rebuild {
    letter: char,
    serial: u32,
    reason: String,
    job: Option<std::thread::JoinHandle<io::Result<Volume>>>,
    previous: Option<watch::Watch>,
}
#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Service,
    Scan,
    Fast,
}

// 快速模式的快照可能包含受保护目录的名称，放在仅系统和管理员可读的固定目录。
// 不接受命令行传入的路径。普通模式只保存当前用户能枚举到的记录。
fn portable_root(scan: bool) -> io::Result<PathBuf> {
    use std::{
        ffi::OsString,
        os::windows::ffi::{OsStrExt, OsStringExt},
        ptr::null_mut,
    };
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::{
            Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW,
            SECURITY_ATTRIBUTES,
        },
        Storage::FileSystem::{CreateDirectoryW, FILE_ATTRIBUTE_REPARSE_POINT},
        UI::Shell::{SHGetFolderPathW, CSIDL_LOCAL_APPDATA, CSIDL_PROGRAM_FILES},
    };
    let mut path = [0u16; 260];
    let id = if scan {
        CSIDL_LOCAL_APPDATA
    } else {
        CSIDL_PROGRAM_FILES
    };
    if unsafe { SHGetFolderPathW(null_mut(), id as i32, null_mut(), 0, path.as_mut_ptr()) } != 0 {
        return Err(invalid());
    }
    let len = path
        .iter()
        .position(|&c| c == 0)
        .filter(|&n| n > 0)
        .ok_or_else(invalid)?;
    let base = PathBuf::from(OsString::from_wide(&path[..len]));
    let mut name = if scan {
        "ZZSearch.ScanCache"
    } else {
        "ZZSearch.FastCache"
    }
    .to_string();
    if cfg!(feature = "isolated-test") {
        name.push_str(".Check");
    }
    let root = base.join(name);
    if scan {
        fs::create_dir_all(&root)?;
    } else if !root.try_exists()? {
        let acl: Vec<u16> = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)\0"
            .encode_utf16()
            .collect();
        let folder: Vec<u16> = root.as_os_str().encode_wide().chain([0]).collect();
        let mut sd = null_mut();
        unsafe {
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                acl.as_ptr(),
                1,
                &mut sd,
                null_mut(),
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            let sa = SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd,
                bInheritHandle: 0,
            };
            let ok = CreateDirectoryW(folder.as_ptr(), &sa);
            let err = io::Error::last_os_error();
            LocalFree(sd);
            if ok == 0 && err.kind() != io::ErrorKind::AlreadyExists {
                return Err(err);
            }
        }
    }
    let meta = fs::symlink_metadata(&root)?;
    if !meta.is_dir() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(invalid());
    }
    Ok(root)
}
pub struct Store {
    mode: Mode,
    rebuilding: Vec<Rebuild>,
    watchers: HashMap<char, watch::Watch>,
    watch_errors: HashMap<char, String>,
    repairs: HashMap<char, Instant>,
    scope: scope::Scope,
    root: PathBuf,
    index: Index,
    identity: HashMap<char, u32>,
    saved: HashMap<char, u64>,
    pending_saves: IdleSaves,
}
impl Store {
    pub fn load(root: PathBuf) -> io::Result<Self> {
        Self::start(root, false)
    }
    pub(crate) fn start(root: PathBuf, progressive: bool) -> io::Result<Self> {
        Self::open_store(root, progressive, Mode::Service)
    }
    pub(crate) fn portable(scan: bool) -> io::Result<Self> {
        Self::open_store(
            portable_root(scan)?,
            true,
            if scan { Mode::Scan } else { Mode::Fast },
        )
    }
    fn open_store(root: PathBuf, progressive: bool, mode: Mode) -> io::Result<Self> {
        let mut store = Self {
            mode,
            rebuilding: Vec::new(),
            watchers: HashMap::new(),
            watch_errors: HashMap::new(),
            repairs: HashMap::new(),
            scope: scope::Scope::default(),
            root,
            index: Index {
                volumes: vec![],
                last: Instant::now(),
            },
            identity: HashMap::new(),
            saved: HashMap::new(),
            pending_saves: IdleSaves::default(),
        };
        store.update_for_query(true, progressive, false)?;
        Ok(store)
    }
    // 升级或追赶日志不阻塞首个查询。每次空闲只写一卷，写失败时保留原文件。
    pub(crate) fn save_idle(&mut self) {
        let Some(letter) = self.pending_saves.take_ready(Instant::now()) else {
            return;
        };
        let Some(v) = self.index.volumes.iter_mut().find(|v| v.letter == letter) else {
            return;
        };
        let Some((_, pos)) = v.cursor.filter(|_| v.catalog.complete) else {
            return;
        };
        let Some(&id) = self.identity.get(&letter) else {
            return;
        };
        let result = serial(letter).and_then(|current| {
            if current != id {
                return Err(invalid());
            }
            v.save(&self.root.join(format!("{letter}.idx")), id)
        });
        match result {
            Ok(()) => {
                v.save_error.clear();
                self.saved.insert(letter, pos);
            }
            Err(err) => self.pending_saves.retry(v, err),
        }
    }
    pub fn index(&self) -> &Index {
        &self.index
    }
    // 关闭临时引擎前保存已合并的卷。未做完目录核查的快照下次恢复时继续补扫。
    pub(crate) fn finish_portable(&mut self) -> io::Result<()> {
        if self.mode != Mode::Fast {
            return Ok(());
        }
        for v in &self.index.volumes {
            let Some((_, pos)) = v.cursor else { continue };
            let letter = v.letter;
            if self.saved.get(&letter) == Some(&pos)
                && !v.catalog.repaired
                && v.catalog.complete
                && !self.pending_saves.0.iter().any(|&(d, _)| d == letter)
            {
                continue;
            }
            let Some(&s) = self.identity.get(&letter) else {
                continue;
            };
            if serial(letter).ok() != Some(s) {
                continue;
            }
            let ext = if v.catalog.complete { "idx" } else { "warm" };
            v.save(&self.root.join(format!("{letter}.{ext}")), s)?;
        }
        Ok(())
    }
    // 按小批次补全目录记录。首次升级沿用旧文件名快照，完成后原子替换。
    pub(crate) fn prepare_catalog(&mut self) -> bool {
        let Some(i) = self.index.volumes.iter_mut().position(|v| {
            if v.catalog
                .paused
                .as_ref()
                .is_some_and(|(until, _)| Instant::now() < *until)
            {
                return false;
            }
            v.catalog.paused.is_some()
                || v.retry_catalog()
                || (v.catalog.complete && v.attrs_pending())
        }) else {
            return false;
        };
        let result = self.catalog_batch(i, false);
        let v = &mut self.index.volumes[i];
        // 短暂断盘或卷被占用时保留任务。重试仍需核对卷序列号，不能把旧队列用于新卷。
        v.catalog.paused = result.err().map(|e| {
            (
                Instant::now() + Duration::from_secs(2),
                format!("，补充索引暂停 {e}"),
            )
        });
        true
    }
    fn catalog_batch(&mut self, i: usize, foreground: bool) -> io::Result<()> {
        let v = &mut self.index.volumes[i];
        let letter = v.letter;

        let id = serial(letter)?;
        if self.identity.get(&letter) != Some(&id) {
            return Err(invalid());
        }
        let f = open(letter)?;
        if v.catalog.pending.is_empty() {
            if v.catalog.paused.is_some() {
                v.sync()?;
                v.refresh_scope(&self.scope);
                self.pending_saves.schedule(letter, 0, true);
            }
            if foreground {
                return v.refresh_filter_attrs(&f);
            }
            v.refresh_attrs(&f);
            return Ok(());
        }
        let retry = v.catalog.complete;
        v.catalog_step(&f, 1024);
        if v.catalog.pending.is_empty() && retry {
            if std::mem::take(&mut v.catalog.repaired) {
                self.pending_saves.schedule(letter, 0, true);
            }
        } else if v.catalog.complete && !retry {
            v.catalog.repaired = false;
            v.sync()?;
            v.refresh_scope(&self.scope);
            if v.cursor.is_some() {
                // 首次目录核查后的整卷压缩也等管道空闲，避免阻塞快速输入。
                self.pending_saves.schedule(letter, 0, true);
            }
        }
        Ok(())
    }
    // 属性未知时正向和否定筛选都会漏项。每次续查只推进一批，给新查询留出切换机会。
    pub(crate) fn properties_ready(&mut self, drives: u32) -> io::Result<bool> {
        let needed = |letter| drives & query::drive_bit(letter) != 0;
        if self.rebuilding.iter().any(|task| needed(task.letter)) {
            return Ok(false);
        }
        for i in 0..self.index.volumes.len() {
            let v = &mut self.index.volumes[i];
            if needed(v.letter) && (v.retry_catalog() || v.attrs_pending()) {
                self.catalog_batch(i, true)?;
                let v = &mut self.index.volumes[i];
                v.catalog.paused = None;
                if !v.catalog.pending.is_empty() || v.attrs_pending() {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }
    pub(crate) fn status(&self) -> pipe::Status {
        let mut rows = self.index.status();
        for (drive, _, _, info) in &mut rows {
            let letter = drive.as_bytes()[0] as char;
            if let Some(watch) = self.watchers.get(&letter) {
                if !watch.watches_permissions() {
                    info.insert_str(0, "权限监听降级，查询时重新核验，");
                }
                let (count, reason) = watch.rechecks;
                if count != 0 {
                    info.insert_str(0, &format!("权限整卷复核 {count} 次（最近因{reason}），"));
                }
            }
            if let Some(error) = self.watch_errors.get(&letter) {
                info.push_str(&format!("，监听不可用，等待重试 {error}"));
            }
        }
        for task in &self.rebuilding {
            let drive = format!("{}:", task.letter);
            if let Some(row) = rows.iter_mut().find(|r| r.0 == drive) {
                row.3 = "正在核查缓存".into();
            } else {
                rows.push((drive, 0, 0, "正在重建".into()));
            }
        }
        rows.sort_by_key(|row| row.0.as_bytes()[0]);
        rows
    }
    pub(crate) fn rebuilding(&self) -> bool {
        !self.rebuilding.is_empty()
    }
    // 只接受已装载且当前范围允许的本地卷，不能让客户端指定扫描路径或快照文件。
    pub(crate) fn rebuild(&mut self, letter: char) -> io::Result<()> {
        if !letter.is_ascii_uppercase()
            || !self.scope.drive(letter)
            || !self.index.volumes.iter().any(|v| v.letter == letter)
            || !Index::drives()?.contains(&letter)
        {
            return Err(io::Error::other("该磁盘未在索引范围内"));
        }
        if self.rebuilding.iter().any(|r| r.letter == letter) {
            return Ok(());
        }
        if self.mode == Mode::Service
            && self
                .repairs
                .get(&letter)
                .is_some_and(|t| t.elapsed() < Duration::from_secs(60))
        {
            return Err(io::Error::other("此卷刚刚重建，请稍后重试"));
        }
        let id = serial(letter)?;
        if self.identity.get(&letter).is_some_and(|s| *s != id) {
            return Err(io::Error::other("磁盘已经更换，请按 F5 刷新"));
        }
        self.repairs.insert(letter, Instant::now());
        self.rebuilding.push(Rebuild {
            letter,
            serial: id,
            reason: "手动重建".into(),
            job: None,
            previous: None,
        });
        self.collect_rebuilds(false)
    }
    fn collect_changes(&mut self) {
        // 手动重扫期间旧卷仍可查询。新监听器积累重放事件，旧监听器只更新原来的槽位，
        // 不能把两套卷的目录编号混用。即便监听正常，旧卷也必须逐项重新核验权限。
        for task in &mut self.rebuilding {
            let Some(watch) = &mut task.previous else {
                continue;
            };
            let Some(v) = self
                .index
                .volumes
                .iter_mut()
                .find(|v| v.letter == task.letter)
            else {
                task.previous = None;
                continue;
            };
            let root = PathBuf::from(format!("{}:\\", task.letter));
            let result = watch.poll().and_then(|()| watch.apply(v, &root));
            v.scan_access = 0;
            v.refresh_scope(&self.scope);
            if result.is_err() {
                task.previous = None;
                task.reason.push_str("，旧索引监听中断");
            }
        }
        let mut failures = Vec::new();
        for (&letter, w) in &mut self.watchers {
            let result = w.poll().and_then(|()| {
                if !self.rebuilding.iter().any(|r| r.letter == letter) {
                    if let Some(v) = self.index.volumes.iter_mut().find(|v| v.letter == letter) {
                        w.apply(v, Path::new(&format!("{letter}:\\")))?;
                    }
                }
                Ok(())
            });
            if let Err(e) = result {
                failures.push((letter, e.to_string()));
            }
        }
        for (letter, error) in failures {
            if let Some(v) = self.index.volumes.iter_mut().find(|v| v.letter == letter) {
                v.scan_access = 0;
            }
            self.watchers.remove(&letter);
            self.watch_errors.insert(letter, error);
        }
        // 缓冲区溢出时不能假定后续通知足以恢复。每卷最多每分钟自动重扫一次。
        for (&letter, err) in &self.watch_errors {
            if self.rebuilding.iter().any(|r| r.letter == letter) {
                continue;
            }
            let Some(&id) = self.identity.get(&letter) else {
                continue;
            };
            if self
                .repairs
                .get(&letter)
                .is_some_and(|t| t.elapsed() < Duration::from_secs(60))
            {
                continue;
            }
            self.repairs.insert(letter, Instant::now());
            self.rebuilding.push(Rebuild {
                letter,
                serial: id,
                reason: format!("监听中断后重扫，{err}"),
                job: None,
                previous: None,
            });
        }
    }
    // 最多同时重建两个卷。后台线程只读取卷，安装结果、应用范围和写盘依然由服务线程负责。
    pub(crate) fn collect_rebuilds(&mut self, wait: bool) -> io::Result<()> {
        if self.mode == Mode::Scan {
            self.collect_changes();
        }
        loop {
            for task in self.rebuilding.iter_mut().take(2) {
                if task.job.is_none() {
                    let letter = task.letter;
                    let mode = self.mode;
                    let path = self.root.join(format!("{letter}.scan"));
                    let id = task.serial;
                    if mode == Mode::Scan {
                        let previous = self.watchers.remove(&letter);
                        if let Some(v) = self.index.volumes.iter_mut().find(|v| v.letter == letter)
                        {
                            v.scan_access = 0;
                            if self.identity.get(&letter) == Some(&task.serial) {
                                task.previous = previous;
                            }
                        }
                        self.watch_errors.remove(&letter);
                        match watch::Watch::new(Path::new(&format!("{letter}:\\"))) {
                            Ok(w) => {
                                self.watchers.insert(letter, w);
                            }
                            Err(e) => {
                                self.watch_errors.insert(letter, e.to_string());
                                self.repairs.insert(letter, Instant::now());
                            }
                        }
                    }
                    task.job = Some(std::thread::Builder::new().spawn(move || {
                        if mode != Mode::Scan {
                            match Volume::mft(letter) {
                                Err(_) if mode == Mode::Fast => (),
                                result => return result,
                            }
                        }
                        let mut v = Volume::scan(letter, "目录扫描，按 F5 重新索引".into());
                        if mode == Mode::Scan && serial(letter)? == id {
                            if let Err(e) = v.save(&path, id) {
                                v.save_error = format!("，目录缓存保存失败 {e}");
                            }
                        }
                        Ok(v)
                    })?);
                }
            }
            let Some(i) = self.rebuilding.iter().position(|task| {
                task.job
                    .as_ref()
                    .is_some_and(|job| wait || job.is_finished())
            }) else {
                break;
            };
            let task = self.rebuilding.remove(i);
            let letter = task.letter;
            let loaded = task
                .job
                .ok_or_else(invalid)?
                .join()
                .map_err(|_| invalid())
                .and_then(|v| v)
                .and_then(|mut v| {
                    if serial(letter)? != task.serial {
                        return Err(invalid());
                    }
                    // 可能在等待窗口请求时又有日志写入，合并前再追赶一次。
                    v.replay(false)?;
                    if let Some(w) = self.watchers.get_mut(&letter) {
                        v.mode = "目录扫描，实时监听".into();
                        if let Err(e) = w.apply(&mut v, Path::new(&format!("{letter}:\\"))) {
                            v.scan_access = 0;
                            self.watch_errors.insert(letter, e.to_string());
                            self.watchers.remove(&letter);
                        }
                    }
                    if !task.reason.is_empty() {
                        v.mode.push_str(&format!("，{}", task.reason));
                    }
                    v.prepare_scope(&self.scope);
                    self.identity.insert(letter, task.serial);
                    self.saved.remove(&letter);
                    self.pending_saves.0.retain(|&(d, _)| d != letter);
                    Ok(v)
                });
            // 非 NTFS 卷枚举失败后等待手动刷新或换盘，避免每次状态轮询再次启动相同任务。
            if loaded.is_err() {
                self.watchers.remove(&letter);
                self.watch_errors.remove(&letter);
                if serial(letter).ok() == Some(task.serial) {
                    self.identity.insert(letter, task.serial);
                }
            }
            self.index.volumes.retain(|v| v.letter != letter);
            self.index
                .volumes
                .push(loaded.unwrap_or_else(|e| Volume::unavailable(letter, &self.scope, e)));
            self.index.volumes.sort_by_key(|v| v.letter);
        }
        Ok(())
    }
    pub fn update(&mut self, refresh: bool) -> io::Result<()> {
        self.update_for_query(refresh, false, false)
    }
    pub(crate) fn progress(&mut self) -> io::Result<()> {
        self.update_for_query(false, true, false)
    }
    // 命令 5 只要求重新核验本次查询。监听完整时，回放目录通知并核对卷身份即可。
    // 命令 1 的手动重扫不走这里。监听失效或已有重建时，不能在计数中途换成新卷。
    pub(crate) fn refresh_view(&mut self) -> io::Result<u32> {
        if self.mode != Mode::Scan {
            self.update(true)?;
            return Ok(0);
        }
        self.collect_rebuilds(false)?;
        let watched = self
            .index
            .volumes
            .iter()
            .all(|v| v.scan_access != 0 && self.watchers.contains_key(&v.letter));
        self.update_for_query(!watched, false, true)?;
        Ok(self
            .rebuilding
            .iter()
            .fold(0, |mask, job| mask | query::drive_bit(job.letter)))
    }
    pub(crate) fn update_for_query(
        &mut self,
        refresh: bool,
        progressive: bool,
        properties: bool,
    ) -> io::Result<()> {
        let progressive = progressive || self.mode != Mode::Service;
        self.collect_rebuilds(self.mode == Mode::Service && (refresh || !progressive))?;

        // 属性筛选可能紧跟文件写入，首批要先回放日志。续查沿用本次进度。
        if !refresh && !properties && self.index.last.elapsed() < Duration::from_millis(100) {
            return Ok(());
        }
        if refresh && self.mode == Mode::Service {
            let updated = scope::Scope::load(&self.root)?;
            if updated != self.scope {
                // 范围切换时重新分配行版本，令已打开窗口中的旧引用失效。
                self.index.volumes.clear();
                self.pending_saves = IdleSaves::default();
                self.scope = updated;
            }
        }
        let mut drives = Index::drives()?;
        let rules = &self.scope;
        drives.retain(|&d| rules.drive(d));
        self.index.volumes.retain(|v| drives.contains(&v.letter));
        self.identity.retain(|d, _| drives.contains(d));
        self.watchers.retain(|d, _| drives.contains(d));
        self.watch_errors.retain(|d, _| drives.contains(d));
        self.repairs.retain(|d, _| drives.contains(d));
        self.saved.retain(|d, _| drives.contains(d));
        self.pending_saves.0.retain(|(d, _)| drives.contains(d));
        let mut reload = Vec::new();
        for letter in drives {
            if self.rebuilding.iter().any(|task| task.letter == letter) {
                continue;
            }
            let id = serial(letter);
            let slot = self.index.volumes.iter().position(|v| v.letter == letter);
            // 未插入介质的读卡器可能持续没有序列号，不应为每次轮询生成一个新卷。
            if !refresh && slot.is_some() && id.is_err() && !self.identity.contains_key(&letter) {
                continue;
            }
            if let (Some(i), Ok(&s)) = (slot, id.as_ref()) {
                let v = &mut self.index.volumes[i];
                // 普通模式的内存结果已应用目录通知，F5 期间不能退回更早的磁盘快照。
                if self.mode == Mode::Scan
                    && refresh
                    && self.identity.get(&letter) == Some(&s)
                    && v.catalog.complete
                {
                    self.rebuilding.push(Rebuild {
                        letter,
                        serial: s,
                        reason: "手动刷新".into(),
                        job: None,
                        previous: None,
                    });
                    continue;
                }
                if self.identity.get(&letter) == Some(&s)
                    && (!refresh || v.cursor.is_some())
                    && v.sync_for_query().is_ok()
                {
                    v.refresh_scope(rules);
                    // 默认驻留仅 120 秒，按同步后的游标差值排队，写盘仍等到空闲。
                    if v.catalog.complete {
                        if v.catalog.paused.take().is_some() {
                            v.catalog.repaired = true;
                        }
                        if std::mem::take(&mut v.catalog.repaired) {
                            self.pending_saves.schedule(letter, 0, true);
                        }
                        if let Some((_, pos)) = v.cursor {
                            let previous = self.saved.get(&letter).copied().unwrap_or(0);
                            self.pending_saves.schedule(
                                letter,
                                pos.saturating_sub(previous),
                                false,
                            );
                        }
                    }
                    continue;
                }
            }
            reload.push((letter, id, slot));
        }
        // 只将需要恢复的卷交给工作线程。两个卷一组，限制同时驻留的压缩快照数量。
        let root = self.root.as_path();
        let mode = self.mode;
        let mut pending = reload.into_iter();
        while let Some(first) = pending.next() {
            let read = |(letter, id, slot): (char, io::Result<u32>, Option<usize>)| {
                let loaded = id.and_then(|s| {
                    if mode == Mode::Scan {
                        let cached =
                            Volume::restore_scan(letter, s, &root.join(format!("{letter}.scan")));
                        if serial(letter)? != s {
                            return Err(invalid());
                        }
                        return Ok((s, cached.map(|v| (v, None))));
                    }
                    let path = root.join(format!("{letter}.idx"));
                    let restored = Volume::restore_best(letter, s, &path, mode == Mode::Fast);
                    let (mut v, old) = match restored {
                        Ok((v, pos)) => (v, Some(pos)),
                        Err(e) if progressive => return Ok((s, Err(e))),
                        Err(_) => (Volume::mft(letter)?, None),
                    };
                    if serial(letter)? != s {
                        return Err(invalid());
                    }
                    v.prepare_scope(rules);
                    Ok((s, Ok((v, old))))
                });
                (letter, slot, loaded)
            };
            let pair = std::thread::scope(|scope| -> io::Result<_> {
                let other = pending
                    .next()
                    .map(|next| std::thread::Builder::new().spawn_scoped(scope, move || read(next)))
                    .transpose()?;
                let one = read(first);
                let two = other
                    .map(|job| job.join().map_err(|_| invalid()))
                    .transpose()?;
                Ok([Some(one), two])
            })?;
            for (letter, slot, loaded) in pair.into_iter().flatten() {
                self.identity.remove(&letter);
                self.saved.remove(&letter);
                self.pending_saves.0.retain(|&(d, _)| d != letter);
                let loaded = match loaded {
                    Ok((serial, Err(cause))) => {
                        self.rebuilding.push(Rebuild {
                            letter,
                            serial,
                            reason: if cause.kind() != io::ErrorKind::NotFound {
                                format!("快照校验失败后重建，{cause}")
                            } else {
                                String::new()
                            },
                            job: None,
                            previous: None,
                        });
                        // 其余卷还在使用原下标，最后统一移除失效卷。
                        continue;
                    }
                    Ok((s, Ok((v, old)))) => Ok((v, s, old)),
                    Err(e) => Err(e),
                };
                let loaded = loaded.map(|(mut v, s, old)| {
                    let path = root.join(format!("{letter}.idx"));
                    self.identity.insert(letter, s);
                    if mode == Mode::Scan {
                        self.rebuilding.push(Rebuild {
                            letter,
                            serial: s,
                            reason: String::new(),
                            job: None,
                            previous: None,
                        });
                    }
                    if let Some((_, pos)) = v.cursor.filter(|_| v.catalog.complete) {
                        // 将旧格式升级和大批日志回放后的写盘推迟到管道空闲时。
                        if let Some(previous) = old {
                            self.saved.insert(letter, previous);
                            self.pending_saves.schedule(
                                letter,
                                pos.saturating_sub(previous),
                                false,
                            );
                        } else if let Err(e) = v.save(&path, s) {
                            self.pending_saves.retry(&mut v, e);
                        } else {
                            self.saved.insert(letter, pos);
                        }
                    }
                    v
                });
                let v = loaded.unwrap_or_else(|e| Volume::unavailable(letter, rules, e));
                if let Some(i) = slot {
                    self.index.volumes[i] = v
                } else {
                    self.index.volumes.push(v)
                }
            }
        }
        if !self.rebuilding.is_empty() {
            self.index.volumes.retain(|v| {
                self.identity.contains_key(&v.letter)
                    || !self.rebuilding.iter().any(|t| t.letter == v.letter)
            });
            self.collect_rebuilds(false)?;
        }
        // 新接入的盘符可能排在旧盘之前，翻页游标要求盘符有序。
        self.index.volumes.sort_by_key(|v| v.letter);
        self.index.last = Instant::now();
        Ok(())
    }
}

#[test]
#[ignore = "用仅有 D 盘快照的隔离目录验证 C 盘重建时的查询和合并"]
fn live_progressive_load() -> io::Result<()> {
    let root = PathBuf::from(std::env::var_os("ZZ_REBUILD_CHECK").ok_or_else(invalid)?);
    assert!(!root.join("C.idx").exists() && root.join("D.idx").is_file());
    let start = Instant::now();
    let mut store = Store::start(root, true)?;
    let status = store.status();
    assert_eq!(status.len(), 2);
    assert_eq!(status[0].3, "正在重建");
    assert!(status[1].3.starts_with("缓存"));
    // C 卷尚在重建。D 卷的跨批次属性查询应独立完成，不能在第一批就返回就绪。
    let drives = Query::new("D: size:>0")?.property_drives();
    assert!(!store.properties_ready(query::drive_bit('C'))?);
    let d = &mut store.index.volumes[0];
    assert_eq!(d.letter, 'D');
    d.catalog.dirty.extend(std::iter::repeat_n(0, 2049));
    assert!(!store.properties_ready(drives)?);
    while !store.properties_ready(drives)? {}
    assert!(!store.index.volumes[0].attrs_pending());
    let first = store.index().find("D: config");
    assert!(!first.is_empty());
    println!(
        "ready={:?}, count={}, preview={}",
        start.elapsed(),
        status[1].1,
        first.len()
    );
    // 旧客户端需要全部卷，必须等到重建结果已合并再返回。
    store.update(false)?;
    assert!(!store.rebuilding());
    assert_eq!(store.index().find("D: config"), first);
    assert!(!store.index().find("C: notepad.exe").is_empty());
    let status = store.status();
    assert_eq!(status[0].0, "C:");
    assert!(status[0].3.starts_with("MFT"));
    assert_eq!(status[1].0, "D:");
    println!(
        "merged={:?}, count={}",
        start.elapsed(),
        status[0].1 + status[1].1
    );
    // 仅修改这个隔离实例记住的序列号，模拟补扫期间同一盘符被替换。
    let old_c = store.index.volumes[0].generation.0;
    let old_d = store.index.volumes[1].generation.0;
    *store.identity.get_mut(&'D').ok_or_else(invalid)? ^= 1;
    let d = &mut store.index.volumes[1];
    d.catalog.pending.push(5);
    let pending = d.catalog.pending.len();
    // C 卷刚完成 MFT 枚举，推迟其补扫以单独验证 D 卷队列。
    store.index.volumes[0].catalog.paused =
        Some((Instant::now() + Duration::from_secs(30), String::new()));
    assert!(store.properties_ready(drives).is_err());
    assert!(store.prepare_catalog());
    assert!(store.index.volumes[1].catalog.paused.is_some());
    assert_eq!(store.index.volumes[1].catalog.pending.len(), pending);
    assert!(!store.prepare_catalog());
    store.index.last = Instant::now() - Duration::from_secs(1);
    store.progress()?;
    assert_eq!(store.index.volumes[0].generation.0, old_c);
    assert_ne!(store.index.volumes[1].generation.0, old_d);
    assert!(store.index.volumes[1].catalog.paused.is_none());
    assert_eq!(store.index().find("D: config"), first);
    // 模拟已装载卷的日志被替换，仍能使用的周边卷不应被一起丢弃。
    let loaded_d = store.index.volumes[1].generation.0;
    store.index.volumes[1]
        .cursor
        .as_mut()
        .ok_or_else(invalid)?
        .0 ^= 1;
    store.index.last = Instant::now() - Duration::from_secs(1);
    store.progress()?;
    assert_eq!(store.index.volumes[0].generation.0, old_c);
    assert_ne!(store.index.volumes[1].generation.0, loaded_d);
    assert_eq!(store.index().find("D: config"), first);
    Ok(())
}

#[test]
fn snapshot_preflight() -> io::Result<()> {
    let v = Volume {
        cursor: Some((42, 100)),
        ..Default::default()
    };
    let mut data = Vec::new();
    v.encode(&mut data, 7)?;
    for range in [(42, 101, 120), (42, 1, 99), (43, 1, 120)] {
        let mut input = io::Cursor::new(&data);
        assert!(Volume::read_snapshot(&mut input, 7, range, data.len()).is_err());
        assert_eq!(input.position(), 52);
    }
    for range in [(42, 100, 120), (42, 1, 100)] {
        let bytes = Volume::read_snapshot(&data[..], 7, range, data.len())?;
        assert_eq!(Volume::decode('C', 7, &bytes)?.cursor, v.cursor);
    }
    assert!(Volume::read_snapshot(&data[..51], 7, (42, 1, 100), 51).is_err());
    Ok(())
}

#[test]
fn idle_save_threshold_and_retry() {
    let mut queue = IdleSaves::default();
    queue.schedule('C', SAVE_DELTA - 1, false);
    assert_eq!(queue.take_ready(Instant::now()), None);
    queue.schedule('C', SAVE_DELTA, false);
    queue.schedule('C', SAVE_DELTA + 1, false);
    assert_eq!(queue.take_ready(Instant::now()), Some('C'));
    let mut v = Volume {
        letter: 'C',
        ..Default::default()
    };
    queue.retry(&mut v, invalid());
    queue.schedule('C', SAVE_DELTA, false);
    queue.schedule('D', 0, true);
    let now = Instant::now();
    assert_eq!(queue.take_ready(now), Some('D'));
    assert_eq!(queue.take_ready(now), None);
    assert_eq!(queue.take_ready(now + Duration::from_secs(60)), Some('C'));
    assert!(queue.0.is_empty());
}

#[test]
fn disconnected_snapshot() -> io::Result<()> {
    // 由正常编码器生成，CRC、卷号和记录数量均正确，只有目录链不成立。
    for parent in [88, 6, 7] {
        let mut v = Volume {
            letter: 'D',
            cursor: Some((10, 12)),
            ..Default::default()
        };
        v.put_dir(
            6,
            Node {
                parent,
                name: "WebCad".into(),
            },
        );
        v.put_dir(
            7,
            Node {
                parent: 6,
                name: "src".into(),
            },
        );
        v.put_name(Some(8), 7, "WebCad.ts");
        let mut bytes = Vec::new();
        v.encode(&mut bytes, 73)?;
        assert!(
            Volume::decode_snapshot('D', 73, &bytes).is_err(),
            "parent={parent}"
        );
    }
    Ok(())
}

#[test]
#[ignore = "验证进程退出后真实文件增删、改名和移动，快照只在内存中保存"]
fn offline_replay() -> io::Result<()> {
    let cwd = std::env::current_dir()?;
    let letter = cwd.to_string_lossy().chars().next().ok_or_else(invalid)?;
    let name = format!("ZZOfflineProbe-{}", std::process::id());
    let dir = cwd.join(&name);
    fs::create_dir(&dir)?;
    let first = dir.join("old.txt");
    let removed = dir.join("removed.txt");
    let sub = dir.join("WebCad");
    let moved = sub.join("new.txt");
    let added = dir.join("added.txt");
    fs::write(&first, "a")?;
    fs::write(&removed, "b")?;
    let mut bytes = Vec::new();
    Volume::mft(letter)?.encode(&mut bytes, 77)?;
    fs::create_dir(&sub)?;
    fs::rename(&first, &moved)?;
    fs::remove_file(&removed)?;
    fs::write(&added, "c")?;
    let found = Volume::decode_snapshot(letter, 77, &bytes).and_then(|mut restored| {
        drop(bytes);
        restored.replay(false)?;
        Ok(Index {
            volumes: vec![restored],
            last: Instant::now(),
        }
        .find(&format!(r"file: path:{name}")))
    });
    fs::remove_file(&moved)?;
    fs::remove_file(&added)?;
    fs::remove_dir(sub)?;
    fs::remove_dir(dir)?;
    let mut results = found?;
    results.sort();
    let mut expected = [added, moved];
    expected.sort();
    assert_eq!(results, expected);
    Ok(())
}

#[test]
#[ignore = "在本机临时目录创建样本，验证日志位置正确但漏掉一级目录的快照能自动重建"]
fn missing_root_snapshot() -> io::Result<()> {
    let temp = std::env::temp_dir().join(format!("ZZMissingRoot-{}", std::process::id()));
    let letter = std::env::current_dir()?
        .to_string_lossy()
        .chars()
        .next()
        .ok_or_else(invalid)?
        .to_ascii_uppercase();
    let id = serial(letter)?;
    let disk = open(letter)?;
    let (journal, _, pos) = journal(&disk)?;
    let mut v = Volume {
        letter,
        cursor: Some((journal, pos)),
        ..Default::default()
    };
    v.put_name(Some(71), 5, "test.txt");
    fs::create_dir(&temp)?;
    let path = temp.join(format!("{letter}.idx"));
    let scope = temp.join("Scope.txt");
    fs::write(&scope, format!("+{letter}:\\"))?;
    v.save(&path, id)?;
    let mut store = Store::start(temp.clone(), true)?;
    let rebuilding = store.rebuilding();
    store.collect_rebuilds(true)?;
    fs::remove_file(path)?;
    fs::remove_file(scope)?;
    fs::remove_dir(temp)?;
    assert!(rebuilding, "不完整快照被当作可用卷");
    assert_eq!(store.index.volumes.len(), 1);
    assert!(store.index.volumes[0].mode.contains("快照校验失败后重建"));
    assert!(!store.index().find("Cache.rs").is_empty());
    Ok(())
}

#[test]
fn scan_cache_checks_ids_before_discarding_them() -> io::Result<()> {
    let path = std::env::temp_dir().join(format!("ZZScanIds-{}.scan", std::process::id()));
    assert!(!path.try_exists()?);
    let mut v = Volume {
        letter: 'D',
        cursor: Some((0, 0)),
        ..Default::default()
    };
    v.catalog.complete = true;
    v.put_dir_name(9, 5, "资料");
    // 旧记录按父目录排列，非递增的行号也可以合法且唯一。
    v.put_name(Some(70), 5, "a.txt");
    v.put_name(Some(13), 9, "b.txt");
    v.save(&path, 14)?;
    let result = Volume::restore_scan('D', 14, &path);
    fs::remove_file(&path)?;
    let loaded = result?;
    assert!(loaded.slots.is_empty() && loaded.catalog.links.is_empty());
    assert_eq!(loaded.rows.len(), 2);
    assert_eq!(
        loaded.path(&loaded.rows[1].node),
        Some(PathBuf::from(r"D:\资料\b.txt"))
    );

    // 重复编号在普通扫描中非法，即便两条路径名称不同、校验码也正确。
    v.remember(
        70,
        Node {
            parent: 9,
            name: "a2.txt".into(),
        },
        (8, 12),
    );
    v.save(&path, 14)?;
    let result = Volume::restore_scan('D', 14, &path);
    fs::remove_file(&path)?;
    assert!(result.is_err());
    Ok(())
}

#[test]
fn scan_cache_roundtrip() -> io::Result<()> {
    let path = std::env::temp_dir().join(format!("ZZScanCheck-{}.scan", std::process::id()));
    let mut v = Volume {
        letter: 'D',
        ..Default::default()
    };
    v.catalog.complete = true;
    v.put_dir(
        6,
        Node {
            parent: 5,
            name: "目录".into(),
        },
    );
    v.put(
        None,
        Node {
            parent: 6,
            name: "a.txt".into(),
        },
    );
    v.catalog.attrs.set(0, (31, 100));
    assert!(!path.try_exists()?);
    v.save(&path, 73)?;
    let wrong = Volume::restore_scan('D', 74, &path);
    let loaded = Volume::restore_scan('D', 73, &path);
    fs::remove_file(&path)?;
    assert!(wrong.is_err());
    let mut loaded = loaded?;
    assert!(loaded.cursor.is_none() && loaded.slots.is_empty());
    assert_eq!(loaded.catalog.attrs, [(31, 100)].into_iter().collect());
    assert_eq!(
        loaded.path(&loaded.rows[0].node),
        Some(PathBuf::from(r"D:\目录\a.txt"))
    );
    loaded.schedule_catalog();
    assert!(loaded.catalog.pending.is_empty());
    Ok(())
}

#[test]
fn multi_block_snapshot_preserves_offsets_and_write_errors() -> io::Result<()> {
    let mut v = Volume {
        letter: 'D',
        ..Default::default()
    };
    v.catalog.complete = true;
    v.put_dir_name(6, 5, "目录");
    // 用普通扫描的行号顺序跨过多个压缩块，检查合并后的名称偏移和大文件属性。
    let label = "普通检索".repeat(19);
    let mut dirty = Vec::new();
    for i in 0..65_536 {
        v.put_name(None, 6, &format!("{label}-{i:05}-Å"));
        let size = match i % 101 {
            0 => 1i64 << 40,
            1 => -1,
            _ => i as i64,
        };
        let modified = if i % 521 == 0 {
            dirty.push(i as u64 + 1);
            0
        } else {
            i as u64 + 1
        };
        v.catalog.attrs.set(i, (size, modified));
    }
    let mut data = Vec::new();
    v.encode(&mut data, 72)?;
    let copy = Volume::decode_snapshot('D', 72, &data)?;
    assert_eq!(copy.rows.len(), v.rows.len());
    assert!(copy.names == v.names);
    assert!(copy
        .rows
        .iter()
        .zip(&v.rows)
        .all(|(a, b)| a.node.parent == b.node.parent && a.node.name.0 == b.node.name.0));
    assert!(copy.catalog.attrs == v.catalog.attrs);
    assert_eq!(copy.catalog.dirty, dirty);

    // 写入失败时终止未完成的块，保留输出端的错误和已经写出的前缀。
    let mut partial = vec![0u8; data.len() / 3];
    let err = v
        .encode(io::Cursor::new(partial.as_mut_slice()), 72)
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::WriteZero);
    assert!(partial == data[..partial.len()]);
    Ok(())
}

#[test]
fn snapshot_order_ignores_free_slots_and_keeps_aliases() -> io::Result<()> {
    // 同一父目录保留相同的文件号和别名顺序，只改变行的排列和空槽数量。
    fn saved(order: &[u64], holes: bool) -> io::Result<Vec<u8>> {
        let mut v = Volume {
            letter: 'D',
            cursor: Some((0, 0)),
            ..Default::default()
        };
        v.catalog.complete = true;
        v.put_dir_name(6, 5, "目录");
        for &i in order {
            let id = 10_000 + if i == 8191 { 1 << 48 } else { i };
            v.put_name(Some(id), 6, &format!("文件-{i}"));
            if i % 127 == 0 {
                v.remember(
                    id,
                    Node {
                        parent: 5,
                        name: format!("别名-{i}").into(),
                    },
                    (1 << 35, 23),
                );
            }
        }
        if holes {
            for id in 100_000..110_000 {
                v.put_name(Some(id), 5, &format!("删除-{id}"));
            }
            for id in 100_000..110_000 {
                v.unlink(id, v.slots.get(id).unwrap());
            }
        }
        let mut data = Vec::new();
        v.encode(&mut data, 37)?;
        Ok(data)
    }
    let mut order: Vec<_> = (0..8192).collect();
    let canonical = saved(&order, false)?;
    let v = Volume::decode_snapshot('D', 37, &canonical)?;
    assert_eq!(v.slots.len(), order.len());
    assert_eq!(v.slots.get(10_000), Some(0));
    assert_eq!(v.slots.get((1 << 48) + 10_000), Some(v.rows.len() - 1));
    assert_eq!(v.catalog.links[&10_000], [1]);
    assert_eq!(v.catalog.attrs.get(1), (1 << 35, 23));
    order.swap(0, 8191);
    order.swap(1, 7);
    order.swap(5000, 5001);
    for i in 0..4 {
        order.swap(900 + i, 7000 + i);
    }
    assert!(saved(&order, false)? == canonical);
    order.reverse();
    assert!(saved(&order, false)? == canonical);
    assert!(saved(&order, true)? == canonical);
    Ok(())
}

#[test]
fn cache_integrity() {
    let mut v = Volume {
        letter: 'D',
        cursor: Some((70, 80)),
        ..Default::default()
    };
    v.put_dir(
        7,
        Node {
            parent: 5,
            name: "资料".into(),
        },
    );
    v.put(
        Some(10),
        Node {
            parent: 7,
            name: "报告.PDF".into(),
        },
    );
    v.catalog.missed.insert(7, (5, true));
    // 覆盖分块边界，确保多次写入后的 CRC 与整份快照兼容。
    let long = "z".repeat(200);
    for i in 0..5000 {
        v.put(
            Some(100 + i),
            Node {
                parent: 7,
                name: format!("{i}{long}").into(),
            },
        );
    }
    // 快照仍保存完整大小和时间，覆盖哨兵、4 GiB 边界和同一槽位改写。
    let sizes = [-1, 0, 0xffff_fffe, 0xffff_ffff, 1 << 32, i64::MAX];
    for (i, size) in sizes.into_iter().enumerate() {
        let slot = v.slots.get(100 + i as u64).unwrap();
        v.catalog.attrs.set(slot, (i64::MAX, 1));
        v.catalog.attrs.set(slot, (size, u64::MAX - i as u64));
        assert_eq!(v.catalog.attrs.get(slot), (size, u64::MAX - i as u64));
    }
    let dir = std::env::temp_dir().join(format!("ZZCacheTest-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let p = dir.join("test.idx");
    v.save(&p, 8).unwrap();
    v.save(&p, 8).unwrap();
    let mut b = fs::read(&p).unwrap();
    fs::remove_file(p).unwrap();
    fs::remove_dir(dir).unwrap();
    let restored = Volume::decode('D', 8, &b).unwrap();
    assert_eq!(restored.cursor, v.cursor);
    assert_eq!(restored.catalog.missed, v.catalog.missed);
    assert!(restored.catalog.retry_dirs.is_some());
    let mut corrupt = b.clone();
    let trailer = corrupt.len() - 12;
    corrupt[trailer..trailer + 8].copy_from_slice(&u64::MAX.to_le_bytes());
    seal(&mut corrupt);
    assert!(Volume::decode('D', 8, &corrupt).is_err());
    assert_eq!(restored.rows.len(), 5001);
    for (i, size) in sizes.into_iter().enumerate() {
        let slot = restored.slots.get(100 + i as u64).unwrap();
        assert_eq!(
            restored.catalog.attrs.get(slot),
            (size, u64::MAX - i as u64)
        );
    }
    assert_eq!(
        restored
            .path(&restored.rows[restored.slots.get(10).unwrap()].node)
            .unwrap(),
        PathBuf::from(r"D:\资料\报告.PDF")
    );
    assert!(Volume::decode('D', 9, &b).is_err());
    assert!(Volume::decode('D', 8, &b[..30]).is_err());
    b[30] ^= 1;
    assert!(Volume::decode('D', 8, &b).is_err());
}

#[cfg(test)]
fn seal(bytes: &mut [u8]) {
    let (body, crc) = bytes.split_at_mut(bytes.len() - 4);
    crc.copy_from_slice(&crc32fast::hash(body).to_le_bytes());
}

#[test]
fn old_snapshots_and_block_validation() -> io::Result<()> {
    for complete in [false, true] {
        let mut b = if complete { b"ZZIDX002" } else { b"ZZIDX001" }.to_vec();
        b.extend(7u32.to_le_bytes());
        for value in [10u64, 12, 0, 0, 1, 101, 5] {
            b.extend(value.to_le_bytes());
        }
        b.extend(1u32.to_le_bytes());
        b.extend(b"x");
        if complete {
            b.extend(99i64.to_le_bytes());
            b.extend(777u64.to_le_bytes());
        }
        b.extend([0; 4]);
        seal(&mut b);
        let v = Volume::decode('C', 7, &b)?;
        assert_eq!(v.catalog.complete, complete);
        assert_eq!(
            v.catalog.attrs,
            [if complete { (99, 777) } else { (0, 0) }]
                .into_iter()
                .collect()
        );
        assert_eq!(v.rows[0].node.name.get(&v.names), "x");
        if complete {
            let mut upgraded = Vec::new();
            v.encode(&mut upgraded, 7)?;
            assert_eq!(&upgraded[..8], snapshot::MAGIC);
            assert_eq!(
                Volume::decode('C', 7, &upgraded)?.catalog.attrs,
                v.catalog.attrs
            );
            for (at, size) in [
                (52, 0u32),
                (52, u32::MAX),
                (56, 0),
                (56, u32::MAX),
                (52, 36),
            ] {
                let mut bad = upgraded.clone();
                bad[at..at + 4].copy_from_slice(&size.to_le_bytes());
                seal(&mut bad);
                assert!(Volume::decode('C', 7, &bad).is_err());
            }
            let mut plain = upgraded[..52].to_vec();
            plain[..8].copy_from_slice(b"ZZIDX003");
            plain.extend(37u32.to_le_bytes());
            plain.extend(37u32.to_le_bytes());
            plain.extend(&b[52..]);
            seal(&mut plain);
            assert_eq!(
                Volume::decode('C', 7, &plain)?.catalog.attrs,
                v.catalog.attrs
            );
        }
    }
    let v = Volume {
        cursor: Some((1, 2)),
        ..Default::default()
    };
    let mut empty = Vec::new();
    v.encode(&mut empty, 3)?;
    assert!(Volume::decode('D', 3, &empty)?.rows.is_empty());
    Ok(())
}

#[test]
#[ignore = "只读比较真实卷的快照预检和完整解码，允许日志已滚动"]
fn live_snapshot_preflight() -> io::Result<()> {
    let root = std::env::var_os("ZZ_SNAPSHOT_CHECK").ok_or_else(invalid)?;
    for letter in ['C', 'D'] {
        let path = Path::new(&root).join(format!("{letter}.idx"));
        let id = serial(letter)?;
        let data = fs::read(&path)?;
        let start = Instant::now();
        let volume = Volume::decode(letter, id, &data)?;
        let decode = start.elapsed();
        let start = Instant::now();
        let mut file = File::open(&path)?;
        let len = file.metadata()?.len() as usize;
        let range = journal(&open(letter)?)?;
        let valid = check_cursor(volume.cursor.unwrap(), range).is_ok();
        let result = Volume::read_snapshot(&mut file, id, range, len);
        let read = start.elapsed();
        if valid {
            assert!(result? == data);
        } else {
            use std::io::Seek;
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
            assert_eq!(file.stream_position()?, 52);
        }
        println!("preflight,{letter},valid={valid},read={read:?},decode={decode:?}");
    }
    Ok(())
}

#[test]
#[ignore = "只读对照指定卷快照，逐条核对压缩前后的名称、父目录、硬链接和属性"]
fn compare_local_snapshots() -> io::Result<()> {
    let Some(root) = std::env::var_os("ZZ_SNAPSHOT_CHECK") else {
        return Ok(());
    };
    for letter in ['C', 'D'] {
        let data = fs::read(Path::new(&root).join(format!("{letter}.idx")))?;
        let serial = u32::from_le_bytes(number(&data, 8)?);
        let timer = Instant::now();
        let mut v = Volume::decode(letter, serial, &data)
            .map_err(|e| io::Error::new(e.kind(), format!("{letter} 读取快照失败，{e}")))?;
        println!(
            "decode,{letter},{:.2} ms",
            timer.elapsed().as_secs_f64() * 1000.0
        );
        assert!(v.catalog.complete);
        let mut packed = Vec::new();
        let now = Instant::now();
        v.encode(&mut packed, serial)?;
        let write_ms = now.elapsed().as_secs_f64() * 1000.0;
        let w = Volume::decode(letter, serial, &packed)
            .map_err(|e| io::Error::new(e.kind(), format!("{letter} 快照往返失败，{e}")))?;
        assert_eq!(v.cursor, w.cursor);
        assert_eq!(v.skipped, w.skipped);
        assert_eq!(v.catalog.missed, w.catalog.missed);
        assert_eq!(v.rows.len(), w.rows.len());
        assert_eq!(v.slots.len(), w.slots.len());
        assert_eq!(v.dirs.len(), w.dirs.len());
        let same = |a: &Entry, b: &Entry| {
            a.parent == b.parent && a.name.get(&v.names) == b.name.get(&w.names)
        };
        for &id in v.dirs.keys() {
            assert!(same(v.directory(id).unwrap(), w.directory(id).unwrap()));
        }
        for (id, _) in v.slots.iter() {
            assert_eq!(v.paths(id).count(), w.paths(id).count());
            for i in v.paths(id) {
                assert!(w.paths(id).any(|j| same(&v.rows[i].node, &w.rows[j].node)
                    && v.catalog.attrs.get(i) == w.catalog.attrs.get(j)));
            }
        }
        println!(
            "snapshot,{letter},{},{},{},{},{},{},{write_ms:.2}",
            std::str::from_utf8(&data[..8]).unwrap(),
            data.len(),
            packed.len(),
            v.dirs.len(),
            v.rows.len(),
            v.rows.len() - v.slots.len()
        );
        if std::env::var_os("ZZ_REPLAY_CHECK").is_some() {
            let before = v.cursor.unwrap().1;
            let now = Instant::now();
            v.replay(false)?;
            println!(
                "replay,{letter},{} bytes,{:.2} ms",
                v.cursor.unwrap().1 - before,
                now.elapsed().as_secs_f64() * 1000.
            );
        }
        drop((v, w));
        // 同一份输入交替计时，单独衡量校验、解压和重建内存表的开销。
        for run in 0..7 {
            let mut times = [0.0; 2];
            for i in [run % 2, 1 - run % 2] {
                let bytes = [&data, &packed][i];
                let start = Instant::now();
                let decoded = Volume::decode(letter, serial, bytes).map_err(|e| {
                    io::Error::new(
                        e.kind(),
                        format!("{letter} 重复读取快照失败 (run={run}, source={i})，{e}"),
                    )
                })?;
                times[i] = start.elapsed().as_secs_f64() * 1000.0;
                std::hint::black_box(&decoded);
            }
            println!("restore,{letter},{run},{:.2},{:.2}", times[0], times[1]);
        }
    }
    Ok(())
}
