use super::*;
use std::collections::HashSet;
use std::path::Path;

// 每次只显示两层。文件夹按槽位合并，文件只保留最大的若干项，其余面积归入“其他”。
const TOP: usize = 128;
const DETAIL: usize = 12;
const BATCH: usize = 8192;
type Measurement = (u64, Option<u64>);
type Tile = (usize, String, bool, u64, usize);
type SlotMap<T> = HashMap<u32, T, std::hash::BuildHasherDefault<FileIdHasher>>;
type Route = [Option<u32>; 2];

#[derive(Default, Clone, Copy)]
struct Total {
    bytes: u64,
    files: usize,
    revision: u64,
}
impl Total {
    fn add(&mut self, bytes: u64, files: usize) -> io::Result<()> {
        self.bytes = self
            .bytes
            .checked_add(bytes)
            .ok_or_else(|| io::Error::other("统计大小超出范围"))?;
        self.files += files;
        Ok(())
    }
}

// 子项变化也会更新目录时间。分组只依赖路径身份，文件仍须核对完整属性版本。
fn tile_revision(slot: u32, row: &Row) -> u64 {
    if slot & FOLDER != 0 {
        row.revision & ROW_ID_MASK
    } else {
        row.revision
    }
}

// 堆顶是预览中最先被淘汰的文件。大小相同时保留槽号较小的文件。
#[derive(PartialEq, Eq, PartialOrd, Ord, Clone, Copy, Default)]
struct Leaf {
    bytes: std::cmp::Reverse<u64>,
    slot: u32,
    revision: u64,
}
impl Leaf {
    fn new(slot: u32, row: &Row, bytes: u64) -> Self {
        debug_assert_eq!(slot & FOLDER, 0);
        Self {
            slot,
            revision: row.revision,
            bytes: std::cmp::Reverse(bytes),
        }
    }
    fn item(&self) -> (u32, Total) {
        (
            self.slot,
            Total {
                bytes: self.bytes.0,
                revision: self.revision,
                files: 1,
            },
        )
    }
}
// 顶层目录直接带上第二层统计。只做一次目录查找，末层没有子表。
#[derive(Default)]
struct Level<Children = ()> {
    folders: SlotMap<(Total, Children)>,
    files: std::collections::BinaryHeap<Leaf>,
}
impl<Children: Default> Level<Children> {
    fn folder(
        &mut self,
        v: &Volume,
        slot: u32,
        bytes: u64,
        files: usize,
    ) -> io::Result<&mut Children> {
        debug_assert_ne!(slot & FOLDER, 0);
        let revision = tile_revision(slot, v.row(slot).ok_or_else(invalid)?);
        let (folder, detail) = self.folders.entry(slot).or_insert_with(|| {
            (
                Total {
                    revision,
                    ..Total::default()
                },
                Children::default(),
            )
        });
        if folder.revision != revision {
            return Err(io::Error::other("目录结构已变化，请刷新"));
        }
        folder.add(bytes, files)?;
        Ok(detail)
    }
    // 文件大小固定，保留能进入预览的候选即可。目录总量还会增长，不能按同样方式淘汰。
    fn file(&mut self, item: Leaf, limit: usize) {
        if self.files.len() < limit {
            self.files.push(item);
        } else if item < *self.files.peek().unwrap() {
            *self.files.peek_mut().unwrap() = item;
        }
    }
    fn largest(&self, limit: usize) -> Vec<(u32, Total)> {
        let mut items: Vec<_> = self.files.iter().map(Leaf::item).collect();
        // 宽目录每次预览只保留两批候选。分界点之后的目录不可能进入当前前列。
        let mut cutoff = None;
        for (&slot, (total, _)) in &self.folders {
            let item = (slot, *total);
            if cutoff.is_some_and(|end| rank(&item) >= end) {
                continue;
            }
            items.push(item);
            if items.len() >= 2 * limit {
                cutoff = Some(rank(items.select_nth_unstable_by_key(limit, rank).1));
                items.truncate(limit);
            }
        }
        if items.len() > limit {
            items.select_nth_unstable_by_key(limit, rank);
            items.truncate(limit);
        }
        items.sort_unstable_by_key(rank);
        items
    }
}
fn rank(&(slot, total): &(u32, Total)) -> (u64, u32) {
    (!total.bytes, slot)
}

// 深度零表示尚未访过，已缓存的目录至少离卷根一层。
// 两个图块槽号带 FOLDER 位，零表示该层没有目录。
#[derive(Default, Clone, Copy)]
struct CachedRoute {
    depth: u16,
    slots: [u32; 2],
}

// 同一批内的目录结构不变。两个图块都是目录时只合计数量和字节。
// 第二层是文件时暂存一组明细，写入时仍逐个检查版本并选出最大的文件。
#[derive(Default)]
struct FolderRun {
    pair: [u32; 2],
    leaves: [Leaf; DETAIL],
    bytes: u64,
    files: usize,
}

#[derive(Default)]
pub(super) struct Map {
    allocated: bool,
    processed: usize,
    // 单批只有一个卷，槽位足以分桶。查找仍须匹配完整的盘符和版本。
    batch: HashMap<Key, Measurement, std::hash::BuildHasherDefault<FileIdHasher>>,
    next_preview: Option<Instant>,
    skipped: usize,
    duplicates: usize,
    aliases: SlotMap<u64>,
    linked: Vec<u64>,
    seen: HashSet<u64, std::hash::BuildHasherDefault<FileIdHasher>>,
    total: Total,
    top: Level<Level>,
    routes: SlotMap<CachedRoute>,
    direct_routes: Vec<CachedRoute>,
    last: Option<(u64, Route)>,
    trail: Vec<u32>,
    directory_generation: u64,
}
impl Map {
    pub(super) fn needs_measurement(&self, v: &Volume) -> bool {
        self.allocated || v.cursor.is_none()
    }

    fn index_links(&mut self, v: &Volume) {
        if v.catalog.links.is_empty() {
            return;
        }
        // 标记所有名称（含主路径），大多数普通文件只查位图，不访问链接散列表。
        self.linked.resize(v.rows.len().div_ceil(64), 0);
        self.aliases
            .reserve(v.catalog.links.len().saturating_mul(2).min(v.rows.len()));
        for (&id, extra) in &v.catalog.links {
            for i in v.slots.get(id).into_iter().chain(extra.iter().copied()) {
                self.linked[i / 64] |= 1 << (i % 64);
                self.aliases.insert(i as u32, id);
            }
        }
    }
    fn link_id(&self, slot: u32) -> Option<u64> {
        if self.linked.get(slot as usize / 64)? & (1 << (slot % 64)) == 0 {
            return None;
        }
        self.aliases.get(&slot).copied()
    }

    // 普通扫描或统计分配大小时，复用本批核验已取得的大小与硬链接编号。
    // 仅保留到本批汇总，压缩、稀疏等无法确认分配大小的项仍按句柄测量。
    pub(super) fn verify_batch(
        &mut self,
        pipe: &File,
        index: &Index,
        keys: &[Key],
    ) -> io::Result<Vec<Result<(i64, u64), ReadFailure>>> {
        let allocated = self.allocated;
        let results = parallel(pipe, index, keys, |dir, buf, v, row, k| {
            let mut measurement = None;
            let attrs = verify_entry(dir, buf, v, row, k, |stat| {
                if stat.FileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0
                    && use_relative_size(stat, allocated)
                {
                    let size = if allocated {
                        stat.AllocationSize
                    } else {
                        stat.EndOfFile
                    };
                    measurement = Some(size_and_link(size, stat.FileId as u64, stat.NumberOfLinks));
                }
            })?;
            Ok((attrs, measurement.transpose()?))
        })?;
        Ok(keys
            .iter()
            .zip(results)
            .map(|(&k, result)| {
                result.map(|(attrs, measurement)| {
                    if let Some(info) = measurement {
                        self.batch.insert(k, info);
                    }
                    attrs
                })
            })
            .collect())
    }

    fn prepare_routes(&mut self, v: &Volume, count: usize) {
        // 候选量达到目录槽数的四分之一后按槽位直接寻址，最多约 12 MiB。
        // 较小选区和超大目录表只缓存实际访问的目录。
        let len = v.folders.len();
        if len <= count.saturating_mul(4) && len <= 1_048_576 {
            self.direct_routes.resize(len, CachedRoute::default());
        } else {
            self.routes
                .reserve(v.dirs.len().min(count / 8).min(131_072));
        }
    }
    fn remember_route(&mut self, slot: u32, depth: usize, route: Route) {
        debug_assert!((1..=PARENT_LIMIT).contains(&depth));
        let hit = CachedRoute {
            depth: depth as u16,
            slots: route.map(Option::unwrap_or_default),
        };
        if let Some(cell) = self.direct_routes.get_mut(slot as usize) {
            *cell = hit;
        } else {
            self.routes.insert(slot, hit);
        }
    }
    // 只缓存分析根目录以内的两层归属。遇到已知祖先时仍要计入它到卷根的距离。
    #[inline]
    fn route(&mut self, v: &Volume, parent: u64, depth: usize) -> Option<Route> {
        if parent & 0xffff_ffff_ffff == 5 {
            return (depth == 0).then_some([None; 2]);
        }
        if let Some((id, route)) = self.last {
            if id == parent {
                return Some(route);
            }
        }
        self.lookup_route(v, parent, depth)
    }
    fn lookup_route(&mut self, v: &Volume, parent: u64, depth: usize) -> Option<Route> {
        let mut id = parent;
        self.trail.clear();
        let limit = v.dirs.len().min(PARENT_LIMIT);
        let mut height = depth;
        let mut route = loop {
            if id & 0xffff_ffff_ffff == 5 {
                if depth != 0 {
                    let inside = self.trail.len().checked_sub(depth)?;
                    if inside == 0 {
                        self.remember_route(self.trail[0], depth, [None; 2]);
                    }
                    self.trail.truncate(inside);
                }
                break [None; 2];
            }
            let slot = *v.dirs.get(&id)?;
            let known = self
                .direct_routes
                .get(slot)
                .or_else(|| self.routes.get(&(slot as u32)))
                .filter(|hit| hit.depth != 0);
            if let Some(hit) = known {
                height = usize::from(hit.depth);
                if self.trail.len() + height > limit {
                    return None;
                }
                break hit.slots.map(|s| (s != 0).then_some(s));
            }
            if self.trail.len() >= limit {
                return None;
            }
            self.trail.push(slot as u32);
            id = v.folders[slot].node.parent;
        };
        while let Some(slot) = self.trail.pop() {
            height += 1;
            if route[0].is_none() {
                route[0] = Some(FOLDER | slot);
            } else if route[1].is_none() {
                route[1] = Some(FOLDER | slot);
            }
            self.remember_route(slot, height, route);
        }
        self.last = Some((parent, route));
        Some(route)
    }
    #[cfg(test)]
    fn add(
        &mut self,
        v: &Volume,
        key: Key,
        depth: usize,
        measurement: Option<(u64, Option<u64>)>,
    ) -> io::Result<()> {
        let mut run = FolderRun::default();
        self.add_checked(v, key, depth, key.checked_row(v), measurement, &mut run)?;
        self.flush_run(v, &mut run)
    }
    fn flush_run(&mut self, v: &Volume, run: &mut FolderRun) -> io::Result<()> {
        if run.files == 0 {
            return Ok(());
        }
        let [first, second] = run.pair;
        let detail = self.top.folder(v, first, run.bytes, run.files)?;
        if second != 0 {
            detail.folder(v, second, run.bytes, run.files)?;
        } else {
            if detail.files.is_empty() {
                detail.files.reserve(run.files.min(DETAIL));
            }
            for &item in &run.leaves[..run.files] {
                detail.file(item, DETAIL);
            }
        }
        run.files = 0;
        run.bytes = 0;
        Ok(())
    }
    fn add_checked(
        &mut self,
        v: &Volume,
        key: Key,
        depth: usize,
        row: Option<&Row>,
        measurement: Option<Measurement>,
        run: &mut FolderRun,
    ) -> io::Result<()> {
        let Some((row, (bytes, link))) = row.zip(measurement) else {
            self.skipped += 1;
            return Ok(());
        };
        let Some([first, second]) = self.route(v, row.node.parent, depth) else {
            self.skipped += 1;
            return Ok(());
        };
        if link.is_some_and(|id| !self.seen.insert(id)) {
            self.duplicates += 1;
            return Ok(());
        }
        self.total.add(bytes, 1)?;
        let Some(first) = first else {
            self.top.file(Leaf::new(key.slot, row, bytes), TOP);
            return Ok(());
        };
        let pair = [first, second.unwrap_or_default()];
        if run.pair != pair || (second.is_none() && run.files == run.leaves.len()) {
            self.flush_run(v, run)?;
            run.pair = pair;
        }
        if second.is_none() {
            run.leaves[run.files] = Leaf::new(key.slot, row, bytes);
        }
        // 总量已经过溢出检查，本组大小不会超过总量。
        run.bytes += bytes;
        run.files += 1;
        Ok(())
    }
    fn rows(&self, v: &Volume, allowed: impl Fn(&Path) -> bool) -> Vec<Tile> {
        let mut rows = Vec::new();

        let mut emit = |items: Vec<(u32, Total)>, parent: usize, mut left: Total| {
            let mut children = Vec::new();
            for (slot, total) in items {
                let Some(row) = v.row(slot) else { continue };
                if tile_revision(slot, row) != total.revision
                    || !v.path(&row.node).is_some_and(|p| allowed(&p))
                {
                    continue;
                }
                left.bytes -= total.bytes;
                left.files -= total.files;
                let folder = slot & FOLDER != 0;
                rows.push((
                    parent,
                    row.node.name.get(&v.names).into(),
                    folder,
                    total.bytes,
                    total.files,
                ));
                if parent == 0 && folder {
                    children.push((slot, rows.len(), total));
                }
            }
            if left.files != 0 {
                rows.push((parent, String::new(), false, left.bytes, left.files));
            }
            children
        };
        let next = emit(self.top.largest(TOP), 0, self.total);
        for (slot, parent, total) in next {
            if let Some((_, level)) = self.top.folders.get(&slot) {
                emit(level.largest(DETAIL), parent, total);
            }
        }
        rows
    }
}

// 实盘上压缩小文件按名查询可能给出异常分配大小。压缩和稀疏文件按句柄复核，
// 逻辑长度仍可使用快速路径，不能用文件长度或簇取整替代实际分配值。
fn use_relative_size(stat: &FILE_STAT_INFORMATION, allocated: bool) -> bool {
    !allocated
        || (stat.FileAttributes & (FILE_ATTRIBUTE_COMPRESSED | FILE_ATTRIBUTE_SPARSE_FILE) == 0
            && stat.AllocationSize >= 0)
}

fn size_and_link(size: i64, id: u64, links: u32) -> io::Result<Measurement> {
    Ok((
        u64::try_from(size).map_err(|_| invalid())?,
        (links > 1 && id != 0).then_some(id),
    ))
}

fn standard_info(file: &File) -> io::Result<FILE_STANDARD_INFO> {
    let mut info = FILE_STANDARD_INFO::default();
    check(unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileStandardInfo,
            (&mut info as *mut FILE_STANDARD_INFO).cast(),
            std::mem::size_of_val(&info) as u32,
        )
    })?;
    Ok(info)
}

// 匹配和汇总可能相隔多个批次。只复核同一路径的属性变化，不跟随已复用的槽位。
// 此处已进入调用者上下文，按当前句柄核验权限、文件编号、筛选条件和硬链接。
fn remeasure_changed(
    v: &Volume,
    key: Key,
    query: &Query,
    allocated: bool,
) -> io::Result<Option<(Key, Measurement)>> {
    let slot = key.slot as usize;
    let row = v.rows.get(slot).ok_or_else(invalid)?;
    if v.cursor.is_none()
        || query.1.active()
        || (row.revision ^ key.revision()) & ROW_ID_MASK != 0
        || row.node.name.len() == 0
        || !v.included(false, slot, row.node.parent)
    {
        return Err(invalid());
    }
    let path = v.path(&row.node).ok_or_else(invalid)?;
    let file = accessible(&path).ok_or_else(invalid)?;
    let (id, size, time) = Volume::file_identity(&file).ok_or_else(invalid)?;
    if !v.paths(id).any(|i| i == slot) {
        return Err(invalid());
    }
    if !query
        .scan(v, false)
        .matches_file(&row.node, slot, (size, time))
    {
        return Ok(None);
    }
    let info = standard_info(&file)?;
    let current = Key::new(key.drive(), key.slot, row.revision);
    let result = size_and_link(
        if allocated { info.AllocationSize } else { size },
        id,
        info.NumberOfLinks,
    )?;
    Ok(Some((current, result)))
}

// 快速路径与搜索权限核验共用父目录句柄。回退时打开重解析点本身，不读取正文。
fn measure(
    dir: &File,
    buffer: &mut Vec<u16>,
    v: &Volume,
    row: &Row,
    key: Key,
    allocated: bool,
) -> io::Result<Measurement> {
    if key.folder() {
        return Err(invalid());
    }
    let (id, size, allocation, links) = if let Some(stat) =
        stat_relative(dir, row.node.name.get(&v.names), buffer)
            .filter(|stat| use_relative_size(stat, allocated))
    {
        if stat.FileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
            return Err(invalid());
        }
        (
            stat.FileId as u64,
            stat.EndOfFile,
            stat.AllocationSize,
            stat.NumberOfLinks,
        )
    } else {
        let file = open_child(&v.path(&row.node).ok_or_else(invalid)?)?;
        let (id, size, _) = Volume::file_identity(&file).ok_or_else(invalid)?;
        let info = standard_info(&file)?;
        (id, size, info.AllocationSize, info.NumberOfLinks)
    };
    if v.cursor.is_some() && !v.paths(id).any(|i| i == key.slot as usize) {
        return Err(invalid());
    }
    size_and_link(if allocated { allocation } else { size }, id, links)
}

impl View {
    pub(super) fn start_space(
        &mut self,
        pipe: &File,
        store: &mut cache::Store,
        arg: &str,
        version: u64,
    ) -> io::Result<Vec<u8>> {
        let (root, word, excluded, allocated, refresh): (String, String, Vec<String>, bool, bool) =
            serde_json::from_str(arg)?;
        if excluded.len() > 8 || root.contains(r"\\") {
            return Err(invalid());
        }
        let roots = vec![root];
        let q = if word.trim().is_empty() {
            "file:"
        } else {
            &word
        };
        let compiled = Query::scoped(q, &roots)?;
        let drive = query::drive_bit(roots[0].as_bytes()[0] as char);
        // 刷新分析只需追赶日志和重新核验，避免让普通扫描模式重建所有磁盘。
        store.update_for_query(false, true, true)?;
        self.included = roots;
        self.excluded = excluded;
        self.recent.clear();
        self.transient = true;
        self.set_query(q, compiled, version, refresh);
        self.waiting_drives = drive;
        self.space = Some(Box::new(Map {
            allocated,
            // 首次尽快给出可导航的图块，后续减少重排，避免目标在鼠标下频繁移动。
            next_preview: Some(Instant::now() + Duration::from_millis(55)),
            ..Map::default()
        }));
        self.next_space(pipe, store)
    }

    // 前两阶段复用查询和权限核验。分配大小需另读元数据，每批结束后让出管道。
    pub(super) fn next_space(
        &mut self,
        pipe: &File,
        store: &mut cache::Store,
    ) -> io::Result<Vec<u8>> {
        if self.space.is_none() {
            return Err(io::Error::other("空间分析已结束，请刷新"));
        }
        if self.waiting_drives != 0 {
            self.start_when_ready(pipe, store)?;
        } else if self.scanned != self.ordered.len() {
            self.advance(pipe, store.index())?;
        }
        if self.waiting_drives != 0 {
            return Ok(serde_json::to_vec(&(
                "index",
                self.scanned,
                self.ordered.len(),
                0,
                0,
                Vec::<Tile>::new(),
            ))?);
        }
        let index = store.index();
        let [root] = self.included.as_slice() else {
            return Err(invalid());
        };
        let letter = root.as_bytes()[0].to_ascii_uppercase() as char;
        let v = index
            .volumes
            .iter()
            .find(|v| v.letter == letter)
            .filter(|v| !v.mode.starts_with("卷不可用"))
            .ok_or_else(|| io::Error::other("卷尚未就绪或不在索引范围内"))?;
        if self.loaded[(letter as u8 - b'A') as usize] != v.generation.0 {
            return Err(io::Error::other("索引已更新，请刷新"));
        }
        let depth = root[3..].split('\\').filter(|s| !s.is_empty()).count();
        let mut map = self.space.take().ok_or_else(invalid)?;
        // 只有目录结构变化才影响父链。普通文件增删不清空已经归类的目录。
        let generation = v.directory_generation();
        if map.directory_generation != generation {
            map.routes.clear();
            map.direct_routes.fill(CachedRoute::default());
            map.last = None;
            map.directory_generation = generation;
        }
        let allocated = map.allocated;
        let direct = map.needs_measurement(v);
        if map.processed == 0 && self.matched != 0 {
            map.prepare_routes(v, self.ordered.len());
            if !direct {
                map.index_links(v);
            }
        }
        let limit = if !direct {
            262144
        } else if map.batch.is_empty() {
            BATCH
        } else {
            CheckBatch::MAX
        };
        let end = self.matched.min(map.processed + limit);
        let keys = &self.ordered[map.processed..end];
        // 核验队列按父目录排序，汇总按原序。按盘符、槽位和版本取回已核验项，
        // 其余项（含压缩、重解析点和实时筛选）再按原通道读取。
        let missing;
        let reads = if !direct || map.batch.is_empty() {
            keys
        } else {
            missing = keys
                .iter()
                .copied()
                .filter(|k| !map.batch.contains_key(k))
                .collect::<Vec<_>>();
            &missing[..]
        };
        let mut measured = if direct && !reads.is_empty() {
            parallel(pipe, index, reads, |d, b, v, r, k| {
                measure(d, b, v, r, k, allocated)
            })?
        } else {
            Vec::new()
        }
        .into_iter();
        let access = self.rights.borrow();
        let mut run = FolderRun::default();
        for &key in keys {
            let row = key.checked_row(v);
            let info = if direct {
                match map.batch.get(&key) {
                    Some(&value) => Some(value),
                    None => measured.next().ok_or_else(invalid)?.ok(),
                }
            } else if key.folder() {
                continue;
            } else if row.is_some() {
                let slot = key.slot as usize;
                let attr = v.catalog.attrs.get(slot);
                let attr = if attr.1 == 0 {
                    access.supplemental(key)
                } else {
                    Some(attr)
                };
                attr.and_then(|(size, _)| Some((u64::try_from(size).ok()?, map.link_id(key.slot))))
            } else {
                None
            };
            if key.folder() {
                continue;
            }
            if info.is_none() && row.is_none() {
                let _caller = Caller::enter(pipe)?;
                match remeasure_changed(v, key, &self.compiled, allocated) {
                    Ok(Some((current, value))) => map.add_checked(
                        v,
                        current,
                        depth,
                        current.checked_row(v),
                        Some(value),
                        &mut run,
                    )?,
                    Ok(None) => (), // 当前属性不再匹配筛选条件。
                    Err(_) => map.skipped += 1,
                }
            } else {
                map.add_checked(v, key, depth, row, info, &mut run)?;
            }
        }
        map.flush_run(v, &mut run)?;
        map.batch.clear();
        map.processed = end;
        // ordered 仅前 matched 项已核验。分批发布这段前缀，用户在计数期间也可以下钻。
        let checking = self.scanned != self.ordered.len();
        let done = !checking && end == self.matched;
        let preview = end > 0
            && map
                .next_preview
                .is_some_and(|deadline| Instant::now() >= deadline);
        let rows = if done || preview {
            map.next_preview = Some(Instant::now() + Duration::from_millis(850));
            // 输出路径前仍以调用者身份复核，隐藏项只保留合计。
            let _caller = Caller::enter(pipe)?;
            map.rows(v, visible)
        } else {
            Vec::new()
        };
        let (phase, completed, total) = if checking {
            ("check", self.scanned, self.ordered.len())
        } else {
            (if done { "done" } else { "measure" }, end, self.matched)
        };
        let reply =
            serde_json::to_vec(&(phase, completed, total, map.skipped, map.duplicates, rows))?;
        if !done {
            self.space = Some(map);
        }
        Ok(reply)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(parent: u64, name: &str) -> Node {
        Node {
            parent,
            name: name.into(),
        }
    }
    fn key(v: &Volume, i: usize) -> Key {
        Key::new(v.letter as u8, i as u32, v.rows[i].revision)
    }
    #[test]
    fn link_membership_covers_primary_and_aliases_across_words() -> io::Result<()> {
        let mut v = Volume {
            letter: 'D',
            ..Default::default()
        };
        let links = [0, 63, 64, 129];
        for i in 0..132 {
            let id = if links.contains(&i) { 17 } else { 100 + i };
            v.remember(id, node(5, &format!("item{i}")), (7, 1));
        }
        let mut map = Map::default();
        map.index_links(&v);
        for i in 0..v.rows.len() {
            let link = map.link_id(i as u32);
            assert_eq!(link, links.contains(&(i as u64)).then_some(17));
            map.add(&v, key(&v, i), 0, Some((7, link)))?;
        }
        assert_eq!(map.link_id(192), None);
        assert_eq!(
            (map.total.files, map.total.bytes, map.duplicates),
            (129, 129 * 7, 3)
        );
        Ok(())
    }

    #[test]
    fn scoped_totals_preserve_area_and_hide_revoked_or_replaced_names() -> io::Result<()> {
        let mut v = Volume {
            letter: 'D',
            ..Default::default()
        };
        v.put_dir(10, node(5, "资料"));
        v.put_dir(11, node(10, "图库"));
        v.put_dir(12, node(11, "旧图"));
        v.put_dir(13, node(12, "归档"));
        v.put(None, node(13, "a.png"));
        v.put(None, node(11, "b.png"));
        v.put(None, node(10, "c.png"));
        v.put(None, node(10, "d.png"));
        let mut map = Map::default();
        map.add(&v, key(&v, 0), 1, Some((1 << 34, Some(8))))?;
        map.add(&v, key(&v, 1), 1, Some((0, None)))?;
        map.add(&v, key(&v, 2), 1, Some((1 << 34, Some(8))))?;
        map.add(&v, key(&v, 3), 1, Some((10, None)))?;
        map.add(&v, key(&v, 1), 1, None)?;
        assert_eq!((map.skipped, map.duplicates), (1, 1));
        assert_eq!(
            map.rows(&v, |_| true),
            vec![
                (0, "图库".into(), true, 1 << 34, 2),
                (0, "d.png".into(), false, 10, 1),
                (1, "旧图".into(), true, 1 << 34, 1),
                (1, "b.png".into(), false, 0, 1)
            ]
        );
        v.rows[3].attributes_changed();
        assert_eq!(
            map.rows(&v, |p| !p.ends_with("图库")),
            vec![(0, "".into(), false, (1 << 34) + 10, 3)]
        );
        Ok(())
    }

    #[test]
    fn route_counts_depth_above_a_cached_ancestor() {
        let mut v = Volume {
            letter: 'D',
            ..Default::default()
        };
        let max = PARENT_LIMIT as u64;
        for n in 1..=max + 2 {
            v.put_dir(5 + n, node(4 + n, "a"));
        }
        for n in [1, max - 1, max, max + 1, max + 2, max] {
            v.put_name(None, 5 + n, "file");
        }
        for count in [1, 100_000] {
            for depth in [0, 1, 25] {
                let mut map = Map::default();
                map.prepare_routes(&v, count);
                for row in &v.rows {
                    let parent = row.node.parent;
                    let expected = v.path(&row.node).is_some() && parent - 5 >= depth as u64;
                    assert_eq!(
                        map.route(&v, parent, depth).is_some(),
                        expected,
                        "{parent} {depth} {count}"
                    );
                }
            }
        }
    }

    #[test]
    fn grouped_folders_match_each_batch_and_recheck_identity() -> io::Result<()> {
        let mut v = Volume {
            letter: 'D',
            ..Default::default()
        };
        for (id, parent) in [(6, 5), (7, 5), (8, 6), (9, 6), (10, 7), (11, 8)] {
            v.put_dir_name(id, parent, &format!("dir{id}"));
        }
        let parents = [8, 8, 11, 6, 5, 8, 9, 10, 10, 10, 11, 8, 99];
        for (i, &parent) in parents.iter().enumerate() {
            v.put_name(None, parent, &format!("a{i}"));
        }
        let mut one = Map::default();
        let mut groups = Map::default();
        groups.prepare_routes(&v, parents.len());
        for slots in [&[0, 1, 2][..], &[3, 4, 5, 6, 7, 8, 9, 10, 11, 12]] {
            let mut run = FolderRun::default();
            for &i in slots {
                let k = key(&v, i);
                let link = matches!(i, 2 | 7).then_some(18);
                let info = (i != 8).then_some((if link.is_some() { 7 } else { i as u64 }, link));
                one.add(&v, k, 0, info)?;
                groups.add_checked(&v, k, 0, k.checked_row(&v), info, &mut run)?;
            }
            groups.flush_run(&v, &mut run)?;
            assert_eq!(groups.rows(&v, |_| true), one.rows(&v, |_| true));
            assert_eq!(
                (groups.skipped, groups.duplicates),
                (one.skipped, one.duplicates)
            );
        }
        assert_eq!(
            (groups.total.files, groups.skipped, groups.duplicates),
            (10, 2, 1)
        );
        // 同一目录的直接子文件多于可见明细数时，需要在批内多次提交。
        let mut run = FolderRun::default();
        for i in 0..(DETAIL * 3 + 2) {
            v.put_name(None, 6, &format!("report{i}"));
            let k = key(&v, v.rows.len() - 1);
            let info = Some((i as u64 + 1, None));
            one.add(&v, k, 0, info)?;
            groups.add_checked(&v, k, 0, k.checked_row(&v), info, &mut run)?;
        }
        groups.flush_run(&v, &mut run)?;
        assert_eq!(groups.rows(&v, |_| true), one.rows(&v, |_| true));
        // 同一槽位已被另一个目录占用，即使批内只有一个分组也要拒绝旧的汇总。
        v.folders[2].revision = new_revision();
        let mut run = FolderRun::default();
        let k = key(&v, 1);
        groups.add_checked(&v, k, 0, k.checked_row(&v), Some((2, None)), &mut run)?;
        assert!(groups.flush_run(&v, &mut run).is_err());
        Ok(())
    }

    #[test]
    fn scoped_route_handles_shared_ancestors_missing_and_cyclic_parents() {
        let mut v = Volume::default();
        for (id, parent) in [
            (10, 5),
            (11, 10),
            (12, 11),
            (13, 12),
            (14, 12),
            (15, 13),
            (16, 17),
            (17, 16),
        ] {
            v.put_dir(id, node(parent, "目录"));
        }
        let mut map = Map::default();
        assert_eq!(
            map.route(&v, 15, 2),
            Some([Some(FOLDER | 2), Some(FOLDER | 3)])
        );
        assert_eq!(
            map.route(&v, 14, 2),
            Some([Some(FOLDER | 2), Some(FOLDER | 4)])
        );
        assert_eq!(map.route(&v, 12, 2), Some([Some(FOLDER | 2), None]));
        assert_eq!(map.route(&v, 11, 2), Some([None, None]));
        assert_eq!(map.route(&v, 10, 2), None);
        assert_eq!(map.route(&v, 16, 2), None);
        assert_eq!(map.route(&v, 99, 2), None);
    }

    #[test]
    fn folder_timestamp_changes_between_batches_keep_totals_and_names() -> io::Result<()> {
        let mut v = Volume {
            letter: 'D',
            ..Default::default()
        };
        v.put_dir(10, node(5, "根"));
        v.put_dir(11, node(10, "素材"));
        v.put_dir(12, node(11, "已完成"));
        v.put(None, node(12, "a"));
        v.put(None, node(12, "b"));
        let mut map = Map::default();
        map.add(&v, key(&v, 0), 1, Some((12, None)))?;
        v.folders[1].attributes_changed();
        v.folders[2].attributes_changed();
        map.add(&v, key(&v, 1), 1, Some((19, None)))?;
        v.folders[1].attributes_changed();
        let rows = map.rows(&v, |_| true);
        assert_eq!(
            rows,
            vec![
                (0, "素材".into(), true, 31, 2),
                (1, "已完成".into(), true, 31, 2)
            ]
        );
        assert_eq!(
            map.rows(&v, |_| false),
            vec![(0, String::new(), false, 31, 2)]
        );
        v.put_dir(11, node(10, "新目录"));
        assert_eq!(
            map.rows(&v, |_| true),
            vec![(0, String::new(), false, 31, 2)]
        );
        assert!(map.add(&v, key(&v, 1), 1, Some((19, None))).is_err());
        Ok(())
    }

    #[test]
    #[ignore = "内存构造深链、宽目录和多级目录，单独计时两层归属计算"]
    fn route_stress() {
        for (label, n) in [("deep", 8192usize), ("wide", 50000), ("tree", 50000)] {
            let mut v = Volume {
                letter: 'D',
                ..Default::default()
            };
            for i in 0..n {
                let parent = if label == "wide" || i == 0 {
                    5
                } else if label == "deep" {
                    99 + i as u64
                } else {
                    100 + ((i - 1) / 4) as u64
                };
                v.put_dir(100 + i as u64, node(parent, "x"));
            }
            for reverse in [false, true] {
                let mut samples = Vec::new();
                for _ in 0..3 {
                    let mut map = Map::default();
                    let start = Instant::now();
                    for i in 0..n {
                        let slot = if reverse { n - i - 1 } else { i };
                        let route = map.route(&v, 100 + slot as u64, 0).unwrap();
                        assert_eq!(
                            route[0],
                            Some(FOLDER | if label == "wide" { slot as u32 } else { 0 })
                        );
                        if label == "deep" {
                            assert_eq!(route[1], (slot > 0).then_some(FOLDER | 1));
                        }
                    }
                    samples.push(start.elapsed());
                }
                samples.sort();
                println!("{label} reverse={reverse} n={n} median={:?}", samples[1]);
            }
        }
    }

    #[test]
    fn bounded_tail_keeps_the_largest_files_and_counts_every_byte() -> io::Result<()> {
        let mut v = Volume {
            letter: 'C',
            ..Default::default()
        };
        let mut map = Map::default();
        for i in 0..1000 {
            v.put(None, node(5, &i.to_string()));
            map.add(&v, key(&v, i), 0, Some((i as u64, None)))?;
        }
        let rows = map.rows(&v, |_| true);
        assert_eq!(rows.len(), TOP + 1);
        assert_eq!(rows[0].3, 999);
        assert_eq!(rows[TOP - 1].3, 1000 - TOP as u64);
        assert_eq!(rows[TOP].4, 1000 - TOP);
        assert_eq!(rows.iter().map(|r| r.3).sum::<u64>(), 499500);
        Ok(())
    }

    #[test]
    fn wide_preview_matches_full_order_with_ties_and_growing_folders() -> io::Result<()> {
        let mut v = Volume {
            letter: 'D',
            ..Default::default()
        };
        let mut level = Level::<()>::default();
        let mut expected = Vec::new();
        for i in 0..5000 {
            let size = (i * 73 % 223) as u64;
            v.put_dir_name(100 + i as u64, 5, "dir");
            level.folder(&v, FOLDER | i, size, 1)?;
            expected.push((FOLDER | i, size));
            if i % 3 == 0 {
                v.put_name(None, 5, "file");
                let file = (v.rows.len() - 1) as u32;
                level.file(Leaf::new(file, &v.rows[file as usize], size), TOP);
                expected.push((file, size));
            }
        }
        for pass in 0..2 {
            if pass == 1 {
                level.folder(&v, FOLDER, 500, 1)?;
                expected[0].1 += 500;
            }
            let mut sorted = expected.clone();
            sorted.sort_unstable_by_key(|&(id, n)| (!n, id));
            let preview = level.largest(TOP);
            assert!(preview
                .iter()
                .map(|&(id, t)| (id, t.bytes))
                .eq(sorted.into_iter().take(TOP)));
        }
        Ok(())
    }

    #[test]
    fn compressed_and_sparse_allocations_require_a_handle() {
        for attrs in [
            FILE_ATTRIBUTE_COMPRESSED | FILE_ATTRIBUTE_ARCHIVE,
            FILE_ATTRIBUTE_SPARSE_FILE,
        ] {
            let stat = FILE_STAT_INFORMATION {
                FileAttributes: attrs,
                EndOfFile: 125,
                AllocationSize: i64::MAX,
                ..Default::default()
            };
            assert!(!use_relative_size(&stat, true));
            assert!(use_relative_size(&stat, false));
        }
        let mut normal = FILE_STAT_INFORMATION::default();
        assert!(use_relative_size(&normal, true));
        normal.AllocationSize = -1;
        assert!(!use_relative_size(&normal, true));
    }

    #[test]
    fn remeasure_only_same_file_after_attributes_change() -> io::Result<()> {
        let base = std::env::current_dir()?;
        let name = format!("space-update-{}", std::process::id());
        let path = base.join(&name);
        let mut file = File::create_new(&path)?;
        let result = (|| -> io::Result<()> {
            let mut v = Volume {
                letter: base.to_str().unwrap().chars().next().unwrap(),
                cursor: Some((1, 0)),
                ..Default::default()
            };
            v.put_dir(10, node(5, &base.to_str().unwrap()[3..]));
            let id = Volume::file_identity(&file).ok_or_else(invalid)?.0;
            v.put(Some(id), node(10, &name));
            let before = key(&v, 0);
            file.write_all(&[7; 8192])?;
            file.sync_all()?;
            v.rows[0].attributes_changed();
            assert!(before.checked_row(&v).is_none());
            let query = Query::new("file:")?;
            let (current, info) = remeasure_changed(&v, before, &query, false)?.unwrap();
            assert!(current == key(&v, 0));
            assert_eq!(info, (8192, None));
            let disk = remeasure_changed(&v, before, &query, true)?.unwrap().1;
            assert_eq!(disk.0, standard_info(&file)?.AllocationSize as u64);
            assert!(remeasure_changed(&v, before, &Query::new("size:<1kb")?, false)?.is_none());
            assert!(remeasure_changed(&v, before, &Query::new("dupe:")?, false).is_err());
            v.slots.remove(id);
            assert!(remeasure_changed(&v, before, &query, false).is_err());
            v.slots.insert(id, 0);
            v.rows[0].revision = new_revision();
            assert!(remeasure_changed(&v, before, &query, false).is_err());
            Ok(())
        })();
        drop(file);
        fs::remove_file(path)?;
        result
    }

    #[test]
    #[ignore = "需要支持稀疏文件和压缩文件的 NTFS 测试目录"]
    fn ntfs_special_allocations_match_handle() -> io::Result<()> {
        let base = std::env::current_dir()?;
        let dir = open_parent(&base)?;
        for sparse in [true, false] {
            let name = format!("space-特殊文件-{}-{sparse}", std::process::id());
            let path = base.join(&name);
            let mut f = File::create_new(&path)?;
            let result = (|| -> io::Result<_> {
                if sparse {
                    control(&f, FSCTL_SET_SPARSE, &[], &mut [])?;
                    f.write_all(&[42; 4096])?;
                    // 只有成功设置稀疏标记后才扩展逻辑长度。
                    f.set_len((5u64 << 30) + 7)?;
                } else {
                    control(&f, FSCTL_SET_COMPRESSION, &1u16.to_le_bytes(), &mut [])?;
                    f.write_all(&vec![42; 256 * 1024])?;
                }
                f.sync_all()?;
                let expected = standard_info(&f)?;
                let mut v = Volume {
                    letter: base.to_str().unwrap().chars().next().unwrap(),
                    ..Default::default()
                };
                v.put_dir(10, node(5, &base.to_str().unwrap()[3..]));
                v.put(None, node(10, &name));
                let read =
                    |allocated| measure(&dir, &mut vec![], &v, &v.rows[0], key(&v, 0), allocated);
                Ok((expected, read(false)?.0, read(true)?.0))
            })();
            drop(f);
            fs::remove_file(path)?;
            let (expected, logical, allocated) = result?;
            println!("sparse={sparse} logical={logical} allocated={allocated}");
            assert_eq!(logical, expected.EndOfFile as u64);
            assert_eq!(allocated, expected.AllocationSize as u64);
            assert!(allocated > 0 && allocated < logical);
        }
        Ok(())
    }

    #[test]
    fn actual_hard_links_share_identity_and_allocation() -> io::Result<()> {
        let base = std::env::current_dir()?;
        let name = format!("space-test-{}", std::process::id());
        let path = base.join(&name);
        let alias = path.with_extension("link");
        let mut f = File::create_new(&path)?;
        let mut linked = false;
        f.write_all(&[7; 65537])?;
        drop(f);
        let result = (|| -> io::Result<()> {
            fs::hard_link(&path, &alias)?;
            linked = true;
            let dir = open_parent(&base)?;
            let mut v = Volume {
                letter: base.to_str().unwrap().chars().next().unwrap(),
                ..Default::default()
            };
            v.put_dir(10, node(5, &base.to_str().unwrap()[3..]));
            v.put(None, node(10, &name));
            v.put(None, node(10, &format!("{name}.link")));
            let read =
                |i, allocated| measure(&dir, &mut vec![], &v, &v.rows[i], key(&v, i), allocated);
            let (size, id) = read(0, false)?;
            assert!(id.is_some());
            assert_eq!(size, 65537);
            let allocated = read(0, true)?;
            assert_eq!(allocated.1, id);
            assert_eq!(read(1, true)?, allocated);
            Ok(())
        })();
        if linked {
            fs::remove_file(alias)?;
        }
        fs::remove_file(path)?;
        result
    }
}
