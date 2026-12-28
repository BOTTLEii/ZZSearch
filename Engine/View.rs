use super::*;
#[path = "Inspect.rs"]
mod inspect;
#[path = "Space.rs"]
mod space;
pub(crate) use inspect::preview_live;
use std::{cell::RefCell, rc::Rc};
use windows_sys::Win32::{
    Security::{GetTokenInformation, TokenStatistics, TOKEN_QUERY, TOKEN_STATISTICS},
    System::Threading::{GetCurrentThread, OpenThreadToken},
};

const VIEW_LIMIT: usize = 64;
const CACHE_LIMIT: usize = 4096;
const META_TTL: Duration = Duration::from_secs(5);
const ACCESS_TTL: Duration = Duration::from_secs(120);
// 每个周期分三段。记录只按实际核验所在段的起点计时，绝不向后取整。
const ACCESS_STEP: Duration = Duration::from_secs(ACCESS_TTL.as_secs() / 3);

#[derive(Clone, Copy, PartialEq, Eq)]
struct Key {
    slot: u32,
    tag: [u8; 8],
}
impl std::hash::Hash for Key {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        // 固定长度的盘符和版本整体写入，避免逐项额外哈希数组长度。
        state.write_u64(u64::from_le_bytes(self.tag));
        state.write_u32(self.slot);
    }
}
impl Key {
    // 用版本号的高字节存盘符，每项从 16 字节降为 12 字节。版本号超界时禁止截断复用。
    fn new(drive: u8, slot: u32, revision: u64) -> Self {
        let mut tag = revision.to_le_bytes();
        assert_eq!(tag[7], 0);
        tag[7] = drive;
        Self { slot, tag }
    }
    fn drive(self) -> u8 {
        self.tag[7]
    }
    fn revision(self) -> u64 {
        let mut tag = self.tag;
        tag[7] = 0;
        u64::from_le_bytes(tag)
    }
    fn get<'a>(&self, index: &'a Index) -> Option<(&'a Volume, &'a Row)> {
        let v = index
            .volumes
            .iter()
            .find(|v| v.letter as u8 == self.drive())?;
        Some((v, self.checked_row(v)?))
    }
    fn checked_row(self, v: &Volume) -> Option<&Row> {
        let row = v.row(self.slot)?;
        (row.revision == self.revision()
            && row.node.name.len() != 0
            && v.included(self.folder(), self.access().2, row.node.parent))
        .then_some(row)
    }
    fn path(&self, index: &Index) -> Option<PathBuf> {
        let (v, row) = self.get(index)?;
        v.path(&row.node)
    }
    // 仅属性改变时沿用原行位置，重新匹配大小、时间和索引范围。实时筛选须由新查询执行。
    fn resolve<'a>(self, index: &'a Index, query: &Query) -> Option<(Self, &'a Row)> {
        if let Some((_, row)) = self.get(index) {
            return Some((self, row));
        }
        if query.1.active() {
            return None;
        }
        let v = index
            .volumes
            .iter()
            .find(|v| v.letter as u8 == self.drive())?;
        let row = v.row(self.slot)?;
        if (row.revision ^ self.revision()) & ROW_ID_MASK != 0 {
            return None;
        }
        query
            .scan(v, self.folder())
            .rank(&row.node, self.access().2)?;
        Some((Self::new(self.drive(), self.slot, row.revision), row))
    }
    fn previous<'a>(self, index: &'a Index, query: &Query) -> Option<(&'a Volume, &'a Entry)> {
        if self.folder() || query.1.active() {
            return None;
        }
        let v = index
            .volumes
            .iter()
            .find(|v| v.letter as u8 == self.drive())?;
        let entry = v.previous_path(self.revision()).or_else(|| {
            // 属性变化后尚未补齐时，直接用文件句柄重新判定筛选条件。
            let row = v.row(self.slot)?;
            ((row.revision ^ self.revision()) & ROW_ID_MASK == 0 && row.node.name.len() != 0)
                .then_some(&row.node)
        })?;
        Some((v, entry))
    }
    // 文件可能通过临时文件改名保存。以客户端身份核验原路径，不跟随复用的槽位。
    fn recover(
        (v, entry): (&Volume, &Entry),
        query: &Query,
        _user: &Caller,
    ) -> Option<(Key, PathBuf, i64, u64)> {
        let path = v.path(entry)?;
        let file = accessible(&path)?;
        let (id, size, time) = Volume::file_identity(&file)?;
        let key = Self::recheck_path(v, entry, query, id, (size, time))?;
        Some((key, path, size, time))
    }
    fn recheck_path(
        v: &Volume,
        entry: &Entry,
        query: &Query,
        id: u64,
        attrs: (i64, u64),
    ) -> Option<Self> {
        let slot = v.paths(id).find(|&i| {
            let node = &v.rows[i].node;
            node.parent == entry.parent && node.name.get(&v.names) == entry.name.get(&v.names)
        })?;
        let row = &v.rows[slot];
        query
            .scan(v, false)
            .matches_file(&row.node, slot, attrs)
            .then(|| Key::new(v.letter as u8, slot as u32, row.revision))
    }
}
struct Metadata {
    at: Instant,
    size: i64,
    modified: u64,
}
// 低位记录权限位和版本的低 31 位。仅改写少量文件时，按块保存高位，避免分配整卷的高位表。
#[derive(Default)]
struct AccessStates {
    low: Vec<u32>,
    high: SlotAttrs<u32>,
    // 两个位图分别标记可跨过一次、两次轮换的槽位。命中缓存不打标。
    recent: Vec<u64>,
    later: Vec<u64>,
}
impl AccessStates {
    fn len(&self) -> usize {
        self.low.len()
    }
    fn resize(&mut self, len: usize) {
        if len < self.low.len() {
            for mask in [&mut self.recent, &mut self.later] {
                mask.truncate(len.div_ceil(64));
                if let Some(bits) = mask.get_mut(len / 64) {
                    *bits &= (1 << (len % 64)) - 1;
                }
            }
            self.high.blocks.truncate(len.div_ceil(ATTR_BLOCK));
            if let Some(Some(block)) = self.high.blocks.get_mut(len / ATTR_BLOCK) {
                block[len % ATTR_BLOCK..].fill(0);
            }
        }
        size_states(&mut self.low, len);
    }
    fn get(&self, slot: usize) -> u64 {
        let low = self.low.get(slot).copied().unwrap_or(0);
        let high = self.high.get(slot).unwrap_or(0);
        (u64::from(high) << 32) | u64::from(low)
    }
    fn mark_recent(&mut self, slot: usize, age: Duration) {
        let words = self.len().div_ceil(64);
        for (mask, threshold) in [
            (&mut self.recent, ACCESS_STEP),
            (&mut self.later, ACCESS_STEP * 2),
        ] {
            if age >= threshold {
                if slot / 64 >= mask.len() {
                    mask.resize(words, 0);
                }
                mask[slot / 64] |= 1 << (slot % 64);
            }
        }
    }
    fn retain_recent(&mut self) {
        if self.recent.is_empty() {
            *self = Self::default();
            return;
        }
        // 先移出旧标记。整组均有效时跳过该组，期满只处理未复核的槽位。
        let recent = std::mem::replace(&mut self.recent, std::mem::take(&mut self.later));
        for word in 0..self.len().div_ceil(64) {
            let mut expired = !recent.get(word).copied().unwrap_or(0);
            while expired != 0 {
                let i = word * 64 + expired.trailing_zeros() as usize;
                if i >= self.len() {
                    break;
                }
                self.set(i, 0);
                expired &= expired - 1;
            }
        }
    }
    fn set(&mut self, slot: usize, state: u64) {
        // 撤权、共享冲突和复用槽位均不可继承原版本的标记。
        for mask in [&mut self.recent, &mut self.later] {
            if let Some(bits) = mask.get_mut(slot / 64) {
                *bits &= !(1 << (slot % 64));
            }
        }
        let high = (state >> 32) as u32;
        if high != 0 || self.high.get(slot).is_some() {
            self.high.set(slot, high);
        }
        self.low[slot] = state as u32;
    }
}
// 补扫期间可能只命中少数文件。按槽位分块，避免首个命中就分配整卷的临时属性。
const ATTR_BLOCK: usize = 512;
#[derive(Default)]
struct SlotAttrs<T> {
    blocks: Vec<Option<Box<[T; ATTR_BLOCK]>>>,
}
impl<T: Default + Copy> SlotAttrs<T> {
    fn set(&mut self, slot: usize, value: T) {
        let block = slot / ATTR_BLOCK;
        if block >= self.blocks.len() {
            self.blocks.resize_with(block + 1, || None);
        }
        let rows = self.blocks[block].get_or_insert_with(|| Box::new([T::default(); ATTR_BLOCK]));
        rows[slot % ATTR_BLOCK] = value;
    }
    fn get(&self, slot: usize) -> Option<T> {
        Some(self.blocks.get(slot / ATTR_BLOCK)?.as_ref()?[slot % ATTR_BLOCK])
    }
}
#[derive(Default)]
struct Access {
    letters: Vec<query::NameCache>,
    names: SortRanks,
    numbers: [SortRanks; 2],
    states: [[AccessStates; 2]; 26],
    scan_access: [u64; 26],
    rechecking: [[usize; 2]; 26],
    // 权限核验已经读到属性。目录没有持久化时间，文件只在卷补扫期间需要临时值。
    folder_times: [SlotAttrs<u64>; 26],
    pending_attrs: [SlotAttrs<(i64, u64)>; 26],
    retry: std::collections::VecDeque<(Instant, Key)>,
}
impl Access {
    // 只有持续监听文件和安全描述符的扫描卷才可复用同一调用者的核验记录。
    // 父目录改权限可能影响整个子树，收到安全通知后连同拒绝记录一起失效。
    fn sync_scan_access(&mut self, v: &Volume, drive: usize) {
        if v.cursor.is_none() && (v.scan_access == 0 || self.scan_access[drive] != v.scan_access) {
            self.scan_access[drive] = v.scan_access;
            self.rechecking[drive] = [0; 2];
            for states in &mut self.states[drive] {
                states.resize(0);
            }
        }
    }
    const RECHECK_VISITS: usize = 65_536;
    // 以最近一轮已推进的槽位估算剩余工作。为切换窗口或再次启动后台批次预留 8 秒，
    // 按每批平均 40 毫秒估算。只改变单批数量，不改变核验或过期条件。
    fn recheck_limit(&self, age: Duration) -> usize {
        let remaining = self
            .states
            .iter()
            .zip(&self.rechecking)
            .flat_map(|(states, offsets)| states.iter().zip(offsets))
            .map(|(states, &offset)| states.len().saturating_sub(offset))
            .sum::<usize>();
        let window = ACCESS_TTL
            .saturating_sub(age)
            .saturating_sub(Duration::from_secs(8));
        let batches = (window.as_millis() as usize / 40).max(1);
        remaining
            .div_ceil(batches)
            .clamp(CheckBatch::PARALLEL / 2, CheckBatch::PARALLEL)
    }
    // 只复核未跨过下次轮换且版本仍一致的槽位。共享同一权限表的窗口共用游标。
    // None 才表示全部扫描完成。连续一段没有待核验项，也要让出管道后继续后面的卷。
    fn recheck_batch(&mut self, index: &Index, limit: usize) -> Option<Vec<Key>> {
        let mut keys = Vec::with_capacity(limit);
        let mut visited = 0;
        for v in &index.volumes {
            let drive = v.letter as u8;
            let di = (drive - b'A') as usize;
            self.sync_scan_access(v, di);
            if !v.catalog.complete || (v.is_scan() && v.scan_access == 0) {
                continue;
            }
            for (kind, rows) in [&v.rows, &v.folders].into_iter().enumerate() {
                let states = &self.states[di][kind];
                let offset = &mut self.rechecking[di][kind];
                while *offset < states.len().min(rows.len()) {
                    let i = *offset;
                    let row = &rows[i];
                    *offset += 1;
                    visited += 1;
                    if row.node.name.len() != 0
                        && states.get(i) >> 1 == row.revision
                        && states
                            .recent
                            .get(i / 64)
                            .is_none_or(|bits| bits & (1 << (i % 64)) == 0)
                        && v.included(kind == 1, i, row.node.parent)
                    {
                        let slot = (i as u32) | if kind == 1 { FOLDER } else { 0 };
                        keys.push(Key::new(drive, slot, row.revision));
                    }
                    if keys.len() == limit || visited >= Self::RECHECK_VISITS {
                        return Some(keys);
                    }
                }
            }
        }
        (!keys.is_empty()).then_some(keys)
    }
    // 只有当前调用者刚刚打开且权限结论一致的记录能跨过本轮到期点。
    // 撤权、恢复、独占等变化立即丢弃旧结论，交给前台查询按正常流程重验。
    fn confirm_access(
        &mut self,
        k: Key,
        result: Result<(i64, u64), ReadFailure>,
        age: Duration,
    ) -> bool {
        let (drive, kind, i) = k.access();
        let state = self.states[drive][kind].get(i);
        if state >> 1 != k.revision() {
            return false;
        }
        let unchanged = result != Err(ReadFailure::Locked)
            && (state & 1 != 0) == result.is_ok()
            && (!k.folder() || result.is_err() || self.supplemental(k) == result.ok());
        if unchanged {
            self.states[drive][kind].mark_recent(i, age);
        } else {
            self.states[drive][kind].set(i, 0);
            self.forget_numbers(k);
        }
        unchanged
    }
    fn release_completed(&mut self, index: &Index) {
        for v in &index.volumes {
            if v.catalog.complete {
                self.pending_attrs[(v.letter as u8 - b'A') as usize] = SlotAttrs::default();
            }
        }
    }
    // 计数后文件可能删除或被独占。只撤销对应版本的可见记录，稍后重新核验。
    fn unavailable(&mut self, key: Key, now: Instant) {
        let (drive, kind, slot) = key.access();
        let states = &mut self.states[drive][kind];
        if states.get(slot) == (key.revision() << 1) | 1 {
            states.set(slot, key.revision() << 1);
            self.retry.push_back((now + Duration::from_secs(5), key));
            self.forget_numbers(key);
        }
    }
    fn forget_numbers(&mut self, k: Key) {
        // 属性变更会触发版本重验，旧序号不能沿用到新文件或新目录时间。
        for column in &mut self.numbers {
            column.forget(k);
        }
    }
    fn record(&mut self, k: Key, result: Result<(i64, u64), ReadFailure>, pending: bool) {
        self.forget_numbers(k);
        let (drive, kind, slot) = k.access();
        let states = &mut self.states[drive][kind];
        states.set(slot, (k.revision() << 1) | u64::from(result.is_ok()));
        let Ok(attr) = result else { return };
        if k.folder() {
            self.folder_times[drive].set(slot, attr.1);
        } else if pending {
            self.pending_attrs[drive].set(slot, attr);
        }
    }
    fn supplemental(&self, k: Key) -> Option<(i64, u64)> {
        let (drive, kind, slot) = k.access();
        // 权限记录与属性同批写入。更新、撤权或槽位复用后不得再读旧值。
        if self.states[drive][kind].get(slot) != (k.revision() << 1) | 1 {
            return None;
        }
        let attr = if k.folder() {
            (-1, self.folder_times[drive].get(slot)?)
        } else {
            self.pending_attrs[drive].get(slot)?
        };
        (attr.1 != 0).then_some(attr)
    }
    // 临时共享冲突短暂记为拒绝。到期时只取消对应旧版本的拒绝，不影响已复用的槽位。
    fn expire_locks(&mut self, now: Instant) -> Option<Instant> {
        while let Some(&(due, key)) = self.retry.front() {
            if due > now {
                return Some(due);
            }
            self.retry.pop_front();
            let (drive, kind, i) = key.access();
            let states = &mut self.states[drive][kind];
            if i < states.len() && states.get(i) == key.revision() << 1 {
                states.set(i, 0);
            }
        }
        None
    }
}
type Rights = Rc<RefCell<Access>>;

// 按排序表覆盖的总行数选择位宽。零保留给未收录的槽位。
#[derive(Default)]
enum RankSlots {
    #[default]
    Empty,
    Compact(Vec<[u8; 3]>),
    Full(Vec<u32>),
}
impl RankSlots {
    fn new(count: usize, max: usize) -> Self {
        if max < 1 << 24 {
            Self::Compact(vec![[0; 3]; count])
        } else {
            Self::Full(vec![0; count])
        }
    }
    fn get(&self, slot: usize) -> Option<u32> {
        match self {
            Self::Empty => None,
            Self::Compact(v) => {
                let &[a, b, c] = v.get(slot)?;
                Some(u32::from_le_bytes([a, b, c, 0]))
            }
            Self::Full(v) => v.get(slot).copied(),
        }
    }
    fn compact(rank: u32) -> [u8; 3] {
        let [a, b, c, hi] = rank.to_le_bytes();
        assert_eq!(hi, 0);
        [a, b, c]
    }
    fn set(&mut self, slot: usize, rank: u32) {
        match self {
            Self::Empty => unreachable!(),
            Self::Compact(v) => v[slot] = Self::compact(rank),
            Self::Full(v) => v[slot] = rank,
        }
    }
}

// 每位表示该序号与前一项同值。跨字的组额外记下组首，稀疏查询无需二分搜索。
#[derive(Default)]
struct Ties {
    words: Vec<u64>,
    first: Vec<u32>,
}
impl Ties {
    // 数值列已经排序，每一位只与前一行比较。跨块的组也读取相邻值，
    // 后续再按字补齐组首，稀疏和密集投影仍共用一张表。
    fn numbers(order: &[(u64, usize)]) -> Self {
        let n = order.len().div_ceil(64);
        let mut out = Self {
            words: vec![0; n],
            first: vec![0; n],
        };
        const CHUNK: usize = ORDER_CHUNK / 64;
        run_jobs(out.words.chunks_mut(CHUNK).enumerate(), |(block, words)| {
            for (i, word) in words.iter_mut().enumerate() {
                let base = (block * CHUNK + i) * 64;
                let mut mask = 0;
                for j in base.max(1)..(base + 64).min(order.len()) {
                    mask |= u64::from(order[j - 1].0 == order[j].0) << (j - base);
                }
                *word = mask;
            }
        });
        let mut start = 0;
        for (i, &word) in out.words.iter().enumerate() {
            if word & 1 != 0 {
                out.first[i] = start;
            }
            // 全为一时，末项仍属于上一个字末尾的同值组。
            if word != u64::MAX {
                start = (i * 64 + 63) as u32 - word.leading_ones();
            }
        }
        out
    }
    fn push(&mut self, group: std::ops::Range<u32>) {
        let mut pos = group.start as usize + 1;
        let end = group.end as usize;
        let count = end.div_ceil(64);
        if self.words.len() < count {
            self.words.resize(count, 0);
            self.first.resize(count, 0);
        }
        while pos < end {
            let i = pos / 64;
            let next = end.min((i + 1) * 64);
            if pos.is_multiple_of(64) {
                self.first[i] = group.start;
            }
            self.words[i] |= (u64::MAX << (pos % 64)) & (u64::MAX >> ((i + 1) * 64 - next));
            pos = next;
        }
    }
    fn start(&self, rank: u32) -> u32 {
        let i = rank as usize / 64;
        let Some(&word) = self.words.get(i) else {
            return rank;
        };
        let offset = rank % 64;
        let n = (word << (63 - offset)).leading_ones();
        if n > offset {
            self.first[i]
        } else {
            rank - n
        }
    }
    fn next(&self, mut pos: usize, end: usize, same: bool) -> usize {
        while pos < end {
            let Some(&word) = self.words.get(pos / 64) else {
                return if same { end } else { pos };
            };
            let hits = (if same { word } else { !word }) & (u64::MAX << (pos % 64));
            pos &= !63;
            if hits != 0 {
                return end.min(pos + hits.trailing_zeros() as usize);
            }
            pos += 64;
        }
        end
    }
    fn groups(
        &self,
        mut pos: usize,
        end: usize,
    ) -> impl Iterator<Item = std::ops::Range<usize>> + '_ {
        std::iter::from_fn(move || {
            let joined = self.next(pos, end, true);
            if joined == end {
                return None;
            }
            pos = self.next(joined + 1, end, false);
            Some(joined - 1..pos)
        })
    }
    fn shrink_to_fit(&mut self) {
        self.words.shrink_to_fit();
        self.first.shrink_to_fit();
    }
}
const MAX_RANK_ADDITIONS: usize = 256;
// 密集投影可以容纳更多新增项，但反复插回大量缺失项比重建整列更慢。
// 限制为结果的 1/32，最多两个投影块。小查询仍以直接排序为主。
fn numeric_additions(count: usize) -> usize {
    if count >= 4 * SORT_BLOCK {
        (count / 32).min(2 * ORDER_CHUNK)
    } else {
        (count / 128).max(MAX_RANK_ADDITIONS)
    }
}
// 排序键按原始行顺序读取。上一列只排列当前结果，追加的缓存项始终位于末尾。
#[derive(Clone, Copy)]
struct SortRows<'a> {
    keys: &'a [Key],
    prior: &'a [u32],
    extra: &'a [Key],
}
impl<'a> SortRows<'a> {
    fn plain(keys: &'a [Key]) -> Self {
        Self {
            keys,
            prior: &[],
            extra: &[],
        }
    }
    fn original(&self, display: usize) -> usize {
        self.prior.get(display).map_or(display, |&row| row as usize)
    }
    fn key(&self, row: usize) -> Key {
        *self
            .keys
            .get(row)
            .unwrap_or_else(|| &self.extra[row - self.keys.len()])
    }
}

// 每个槽位有唯一的排序位置，0 表示未收录。
#[derive(Default)]
struct SortRanks {
    generation: [u64; 26],
    end: [usize; 26],
    ranks: [[RankSlots; 2]; 26],
    len: usize,
    ties: Ties,
    desc: bool,
}
fn directory_priority(parts: &[&str]) -> u8 {
    let mut priority = 1;
    for part in parts {
        if [
            "Temp",
            "Cache",
            "Caches",
            "node_modules",
            ".git",
            "__pycache__",
        ]
        .iter()
        .any(|s| part.eq_ignore_ascii_case(s))
        {
            return 2;
        }
        if ["Desktop", "Documents", "Downloads", "桌面", "文档", "下载"]
            .iter()
            .any(|s| part.eq_ignore_ascii_case(s))
        {
            priority = 0;
        }
    }
    priority
}
fn name_of(index: &Index, key: Key) -> &str {
    key.get(index)
        .map_or("", |(v, r)| r.node.name.get(&v.names))
}
impl SortRanks {
    fn reset(&mut self, index: &Index, max: usize) {
        *self = Self::default();
        self.generation = generations(index);
        for v in &index.volumes {
            let d = (v.letter as u8 - b'A') as usize;
            self.end[d] = v.names.len();
            self.ranks[d] = [
                RankSlots::new(v.rows.len(), max),
                RankSlots::new(v.folders.len(), max),
            ];
        }
    }
    fn sort_ties(group: &mut [u32], rows: usize) {
        // 缩小查询范围后，同值组常只多了空位。非零行号仍有序时可直接交给后续压缩。
        if group.len() >= 16 && group.iter().copied().filter(|&i| i != 0).is_sorted() {
            return;
        }
        // 行号从 1 开始且互不重复。仅在大组中按位置标记，限制临时位图的大小。
        if group.len() < 16_384.max(rows / 64) {
            group.sort_unstable();
            return;
        }
        let mut bits = vec![0u64; rows / 64 + 1];
        for &pos in group.iter() {
            bits[pos as usize / 64] |= 1 << (pos % 64);
        }
        bits[0] &= !1;
        let mut n = 0;
        for (i, mut word) in bits.into_iter().enumerate() {
            while word != 0 {
                group[n] = (i * 64) as u32 + word.trailing_zeros();
                n += 1;
                word &= word - 1;
            }
        }
        // 空位会在整列合并时清掉，组内只需保证非零行号有序。
        group[n..].fill(0);
    }
    // 只投影当前通过权限核验的结果，同值项按输入顺序占用组内位置。
    fn project(
        &self,
        index: &Index,
        keys: &[Key],
        prior: &[u32],
        limit: usize,
        reverse: Option<&dyn Fn(usize) -> bool>,
        cmp: impl Fn(usize, usize) -> std::cmp::Ordering + Sync,
    ) -> Option<Vec<u32>> {
        if self.len == 0
            || keys.len().saturating_sub(self.len) > limit
            || self.generation != generations(index)
        {
            return None;
        }
        use std::sync::atomic::{AtomicU32, Ordering};
        // 按盘符定位卷，投影时仍逐行复核版本和索引范围。
        let mut volumes = [None; 26];
        for v in &index.volumes {
            volumes[(v.letter as u8 - b'A') as usize] = Some(v);
        }
        let slot = |key: Key, drive: usize, kind: usize| {
            let rank = self.ranks[drive][kind]
                .get(key.access().2)?
                .checked_sub(1)?;
            let row = key.checked_row(volumes[drive]?)?;
            (row.node.name.offset() < self.end[drive]).then_some(rank)
        };
        if keys.len() < self.len / 8 && reverse.is_none() {
            // 稀疏结果的高位保存重名组起点，低位保存当前行号。缺失项排到末尾再插回。
            let mut pairs = vec![0u64; keys.len()];
            let missing = std::sync::atomic::AtomicUsize::new(0);
            run_jobs(
                pairs.chunks_mut(ORDER_CHUNK).enumerate(),
                |(block, part)| {
                    for (offset, pair) in part.iter_mut().enumerate() {
                        let i = block * ORDER_CHUNK + offset;
                        let key = keys[position(prior, i)];
                        let (drive, kind, _) = key.access();
                        let rank = if let Some(rank) = slot(key, drive, kind) {
                            self.ties.start(rank)
                        } else if missing.fetch_add(1, Ordering::Relaxed) < limit {
                            u32::MAX
                        } else {
                            break;
                        };
                        *pair = (u64::from(rank) << 32) | i as u64;
                    }
                },
            );
            let missing = missing.into_inner();
            if missing > limit {
                return None;
            }
            pairs.sort_unstable();
            let added = pairs
                .drain(keys.len() - missing..)
                .map(|n| n as u32)
                .collect();
            let order = pairs.into_iter().map(|n| n as u32).collect();
            return Some(Self::merge_added(order, added, cmp));
        }
        // 上一列的行号是一个完整排列。先反查显示位置，再按原始顺序读取索引与排序表。
        let inverse: Vec<_> = (0..prior.len()).map(|_| AtomicU32::new(0)).collect();
        run_jobs(prior.chunks(ORDER_CHUNK).enumerate(), |(block, rows)| {
            for (offset, &row) in rows.iter().enumerate() {
                inverse[row as usize]
                    .store((block * ORDER_CHUNK + offset) as u32, Ordering::Relaxed);
            }
        });
        let display = |i: usize| {
            if prior.is_empty() {
                i
            } else {
                inverse[i].load(Ordering::Relaxed) as usize
            }
        };
        // 不同线程写入不同位置，结束后统一读取。原子写入用于安全共享非连续的槽位。
        let slots: Vec<_> = (0..self.len.max(keys.len()))
            .map(|_| AtomicU32::new(0))
            .collect();
        let added = std::sync::Mutex::new(Vec::new());
        let full = std::sync::atomic::AtomicBool::new(false);
        run_jobs((0..keys.len()).step_by(ORDER_CHUNK), |start| {
            if full.load(Ordering::Relaxed) {
                return;
            }
            let mut missing = Vec::new();
            // 连续的同卷文件或目录共用排名表，逐行仍复核槽位版本和索引范围。
            let mut row = start;
            let end = keys.len().min(start + ORDER_CHUNK);
            'groups: while row < end {
                let head = keys[row];
                let (drive, kind, _) = head.access();
                for &key in &keys[row..end] {
                    if key.drive() != head.drive() || key.folder() != head.folder() {
                        break;
                    }
                    let i = display(row) as u32;
                    if let Some(rank) = slot(key, drive, kind) {
                        slots[rank as usize].store(i + 1, Ordering::Relaxed);
                    } else {
                        missing.push(i);
                        if missing.len() > limit {
                            break 'groups;
                        }
                    }
                    row += 1;
                }
            }
            if !missing.is_empty() {
                let mut all = added.lock().unwrap();
                // 多个分块同时超限时，只需多保存一项来触发全量重排。
                let take = limit + 1 - all.len();
                all.extend(missing.into_iter().take(take));
                if all.len() > limit {
                    full.store(true, Ordering::Relaxed);
                }
            }
        });
        let added = added.into_inner().unwrap();
        if added.len() > limit {
            return None;
        }
        let mut order: Vec<_> = slots.into_iter().map(AtomicU32::into_inner).collect();
        // 沿用上一列的同值顺序。倒序时先翻转组内，抵消下方整表翻转。
        let mut tail = order.as_mut_slice();
        let mut offset = 0;
        let mut blocks = Vec::new();
        // 同值组大小差异很大，按覆盖行数分配任务，同时保留完整的组。
        while offset < self.len {
            let end = self.ties.next(offset + 16_384, self.len, false);
            let (part, rest) = tail.split_at_mut(end - offset);
            blocks.push((offset, part));
            offset = end;
            tail = rest;
        }
        let backwards = reverse.is_some();
        let mut spans = vec![(0, 0); blocks.len()];
        run_jobs(
            blocks.into_iter().zip(&mut spans),
            |((offset, part), span)| {
                for range in self.ties.groups(offset, offset + part.len()) {
                    let group = &mut part[range.start - offset..range.end - offset];
                    Self::sort_ties(group, keys.len());
                    if backwards {
                        group.reverse();
                    }
                }
                // 工作线程趁本块仍在缓存时去掉空位，主线程只需拼接非空区间。
                let mut filled = 0;
                for i in 0..part.len() {
                    let v = part[i];
                    part[filled] = v.wrapping_sub(1);
                    filled += usize::from(v != 0);
                }
                *span = (offset, filled);
            },
        );
        let mut n = 0;
        for (start, count) in spans {
            if start != n && count != 0 {
                order.copy_within(start..start + count, n);
            }
            n += count;
        }
        if n + added.len() != keys.len() {
            return None;
        }
        order.truncate(n);
        if let Some(unknown) = reverse {
            // 未知属性在两个方向都排末尾。
            order.reverse();
            let n = order.partition_point(|&i| unknown(i as usize));
            order.rotate_left(n);
        }
        Some(Self::merge_added(order, added, cmp))
    }
    fn merge_added(
        mut order: Vec<u32>,
        added: Vec<u32>,
        cmp: impl Fn(usize, usize) -> std::cmp::Ordering + Sync,
    ) -> Vec<u32> {
        if !added.is_empty() {
            // 在同一份只读顺序中并行找插入位置，同一个缺口内再按排序键和原位置排序。
            // 从尾部合并，每段旧数据只搬一次。
            let compare = |&a: &u32, &b: &u32| cmp(a as usize, b as usize).then(a.cmp(&b));
            let mut inserts: Vec<_> = added.into_iter().map(|pos| (0, pos)).collect();
            run_jobs(inserts.chunks_mut(64), |part| {
                for (start, pos) in part {
                    *start = order.partition_point(|i| compare(i, pos).is_lt());
                }
            });
            inserts.sort_unstable_by(|(x, a), (y, b)| x.cmp(y).then_with(|| compare(a, b)));
            let mut n = order.len();
            let mut to = n + inserts.len();
            order.resize(to, 0);
            for (start, pos) in inserts.into_iter().rev() {
                to -= n - start;
                order.copy_within(start..n, to);
                to -= 1;
                order[to] = pos;
                n = start;
            }
        }
        order
    }
    fn worthwhile(index: &Index, count: usize) -> bool {
        if count < SORT_BLOCK || count >= u32::MAX as usize {
            return false;
        }
        let slots: usize = index
            .volumes
            .iter()
            .map(|v| v.rows.len() + v.folders.len())
            .sum();
        slots < u32::MAX as usize && count >= slots / 8
    }
    fn forget(&mut self, key: Key) {
        let (d, t, i) = key.access();
        let slots = &mut self.ranks[d][t];
        if slots.get(i).is_some() {
            slots.set(i, 0);
        }
    }
    // 大查询轮换时，只补入上一张表中未命中的槽位。合并后的序号表仍按当前结果投影。
    fn extra(
        &mut self,
        index: &Index,
        keys: &[Key],
        allowed: impl Fn(Key) -> bool + Sync,
    ) -> Vec<Key> {
        let mut extra = Vec::new();
        if self.len == 0 || self.generation != generations(index) {
            return extra;
        }
        for &key in keys {
            self.forget(key);
        }
        let mut groups = Vec::new();
        for v in &index.volumes {
            for (t, rows) in [&v.rows, &v.folders].into_iter().enumerate() {
                for (n, part) in rows.chunks(SORT_BLOCK).enumerate() {
                    groups.push((v.letter as u8, t, n * SORT_BLOCK, part, Vec::new()));
                }
            }
        }
        run_jobs(
            groups.iter_mut(),
            |&mut (letter, t, base, rows, ref mut result)| {
                let d = (letter - b'A') as usize;
                let slots = &self.ranks[d][t];
                for (i, row) in rows.iter().enumerate() {
                    let slot = base + i;
                    if slots.get(slot).unwrap_or(0) != 0
                        && row.node.name.len() != 0
                        && row.node.name.offset() < self.end[d]
                    {
                        let key = Key::new(
                            letter,
                            slot as u32 | if t == 1 { FOLDER } else { 0 },
                            row.revision,
                        );
                        if allowed(key) {
                            result.push(key);
                        }
                    }
                }
            },
        );
        extra.reserve_exact(groups.iter().map(|g| g.4.len()).sum());
        for (_, _, _, _, part) in groups {
            extra.extend(part);
        }
        extra
    }
    // 结果大部分仍按卷和类型连续。按连续段选择存储位宽，避免逐行重复判断。
    fn assign(&mut self, mut keys: &[Key], mut ranks: &[std::sync::atomic::AtomicU32]) {
        use std::sync::atomic::{AtomicU32, Ordering};
        fn fill<T>(
            slots: &mut [T],
            keys: &[Key],
            ranks: &[AtomicU32],
            pack: impl Fn(u32) -> T,
        ) -> usize {
            let head = keys[0];
            for (n, (&key, rank)) in keys.iter().zip(ranks).enumerate() {
                if key.drive() != head.drive() || key.folder() != head.folder() {
                    return n;
                }
                let rank = rank.load(Ordering::Relaxed);
                if rank != 0 {
                    slots[key.access().2] = pack(rank);
                }
            }
            keys.len()
        }
        assert_eq!(keys.len(), ranks.len());
        while let Some(key) = keys.first() {
            let (d, t, _) = key.access();
            let n = match &mut self.ranks[d][t] {
                RankSlots::Empty => {
                    // 原查询中的整卷已撤下，只能出现没有有效序号的旧行。
                    assert_eq!(ranks[0].load(Ordering::Relaxed), 0);
                    1
                }
                RankSlots::Full(slots) => fill(slots, keys, ranks, |n| n),
                RankSlots::Compact(slots) => fill(slots, keys, ranks, RankSlots::compact),
            };
            keys = &keys[n..];
            ranks = &ranks[n..];
        }
    }
    fn remember_numbers(
        &mut self,
        index: &Index,
        input: SortRows<'_>,
        order: &[(u64, usize)],
        pending: &[usize],
        desc: bool,
        bytes: bool,
    ) {
        self.reset(index, order.len());
        self.desc = desc;
        // 排序下标是完整排列。先并行反查每个输入行的位置，随后按输入顺序更新压缩槽表。
        // 跳过失效项。按大小排序时目录属于未知值，仍要为有效目录保留序号。
        use std::sync::atomic::{AtomicU32, Ordering};
        let inverse: Vec<_> = (0..order.len()).map(|_| AtomicU32::new(0)).collect();
        run_jobs(order.chunks(SORT_BLOCK).enumerate(), |(block, chunk)| {
            for (offset, &(n, pos)) in chunk.iter().enumerate() {
                let pos = input.original(pos);
                if n == u64::MAX {
                    let key = input.key(pos);
                    if !bytes || !key.folder() || key.get(index).is_none() {
                        continue;
                    }
                }
                let rank = (block * SORT_BLOCK + offset + 1) as u32;
                inverse[pos].store(rank, Ordering::Relaxed);
            }
        });
        self.len = order.len();
        self.ties = Ties::numbers(order);
        let (keys, extra) = inverse.split_at(input.keys.len());
        self.assign(input.keys, keys);
        self.assign(input.extra, extra);
        // 补读值只用于本轮。下次按调用者重新核验这些行，其他行仍可复用排序位置。
        for &i in pending {
            self.forget(input.key(i));
        }
    }
    // 长公共前缀可能覆盖数万项，按八字节稳定分组。小组和达到递归上限的组只比较剩余部分。
    fn sort_suffixes<'a>(
        group: &mut [(u64, usize)],
        suffix: &impl Fn(usize) -> &'a [u8],
        offset: usize,
    ) {
        if group.len() == 2 {
            if suffix(group[0].1) > suffix(group[1].1) {
                group.swap(0, 1);
            }
            return;
        }
        if group.len() < 8 || offset >= 32 {
            group.sort_by_key(|&(_, i)| suffix(i).get(offset..).unwrap_or_default());
            return;
        }
        for (prefix, i) in group.iter_mut() {
            let bytes = suffix(*i).get(offset..).unwrap_or_default();
            let mut buf = [0; 8];
            let n = bytes.len().min(8);
            buf[..n].copy_from_slice(&bytes[..n]);
            *prefix = u64::from_be_bytes(buf);
        }
        group.sort_by_key(|p| p.0);
        for sub in group.chunk_by_mut(|a, b| a.0 == b.0) {
            // 文件名不含零字节，补零说明本组已比较到末尾。
            if sub.len() > 1 && sub[0].0 as u8 != 0 {
                Self::sort_suffixes(sub, suffix, offset + 8);
            }
        }
    }
    fn name_order(&mut self, index: &Index, keys: &[Key], prior: &[u32]) -> Vec<u32> {
        let cache = Self::worthwhile(index, keys.len());
        // 首次排序使用连续缓冲区，先按前八字节分桶，仅对相同前缀比较完整名称。
        let extra = if cache {
            self.extra(index, keys, |_| true)
        } else {
            Vec::new()
        };
        if cache {
            self.reset(index, keys.len() + extra.len());
        }
        let input = SortRows {
            keys,
            prior,
            extra: &extra,
        };
        let mut order = self.sort_name_block(index, input, cache);
        if cache {
            self.ties.shrink_to_fit();
        }
        if !extra.is_empty() {
            order.retain(|&(_, i)| i < keys.len());
        }
        drop(extra);
        order.into_iter().map(|(_, i)| i as u32).collect()
    }
    // 按名称顺序追加互不重叠的区间，同名项必须位于同一区间。
    fn sort_name_block(
        &mut self,
        index: &Index,
        input: SortRows<'_>,
        cache: bool,
    ) -> Vec<(u64, usize)> {
        let SortRows { keys, prior, extra } = input;
        let len = keys.len() + extra.len();
        // 前八字节已在排序键中，分段并行折叠，临时缓冲只保存余下的字节。
        // 按字节分割允许前缀末端落在多字节字符中间，比较时不需要转回字符串。
        const CHUNK: usize = 8192;
        let mut prefixes = vec![0; len];
        let mut suffixes: Vec<(Vec<u8>, Vec<u32>)> = (0..len.div_ceil(CHUNK))
            .map(|_| Default::default())
            .collect();
        run_jobs(
            prefixes.chunks_mut(CHUNK).zip(&mut suffixes).enumerate(),
            |(block, (rows, (text, ends)))| {
                text.reserve(rows.len() * 12);
                ends.reserve_exact(rows.len() + 1);
                ends.push(0);
                for (offset, pair) in rows.iter_mut().enumerate() {
                    let i = block * CHUNK + offset;
                    let key = input.key(i);
                    let name = key
                        .get(index)
                        .map_or_else(Default::default, |(v, row)| row.node.name.folded(&v.names));
                    let bytes = name.as_bytes();
                    let mut prefix = if let Some(&p) = bytes.first_chunk::<8>() {
                        if bytes.len() > 8 {
                            let start = text.len();
                            text.extend_from_slice(&bytes[8..]);
                            text[start..].make_ascii_lowercase();
                        }
                        p
                    } else {
                        let mut p = [0; 8];
                        p[..bytes.len()].copy_from_slice(bytes);
                        p
                    };
                    prefix.make_ascii_lowercase();
                    *pair = u64::from_be_bytes(prefix);
                    ends.push(u32::try_from(text.len()).expect("分段名称长度超限"));
                }
            },
        );
        let mut order = sort_ranges(display_values(prefixes, prior));
        let suffix = |i: usize| {
            let i = input.original(i);
            let (text, ends) = &suffixes[i / CHUNK];
            let n = i % CHUNK;
            &text[ends[n] as usize..ends[n + 1] as usize]
        };
        // 同一前缀不可跨块，先处理大组，避免少数长公共前缀拖住最后一批任务。
        use std::sync::atomic::{AtomicU32, Ordering};
        let stale = order.partition_point(|p| p.0 == 0);
        let mut blocks = Vec::new();
        let mut tail = &mut order[stale..];
        let mut start = if cache { self.len } else { 0 };
        while !tail.is_empty() {
            let mut n = tail.len().min(CHUNK);
            while n < tail.len() && tail[n].0 == tail[n - 1].0 {
                n += 1;
            }
            let (part, rest) = tail.split_at_mut(n);
            blocks.push((start, part, Vec::new()));
            start += n;
            tail = rest;
        }
        // 输入行号唯一，线程分别写入各自的序号。最后顺序读取原列表，避免串行随机访问百万项。
        let inverse: Vec<_> = if cache {
            (0..len).map(|_| AtomicU32::new(0)).collect()
        } else {
            Vec::new()
        };
        blocks.sort_unstable_by_key(|(_, part, _)| std::cmp::Reverse(part.len()));
        run_jobs(blocks.iter_mut(), |(start, part, ties)| {
            let mut rank = *start as u32;
            for group in part.chunk_by_mut(|a, b| a.0 == b.0) {
                // 首段补零说明组内名称都已结束，可直接记录同名区间。
                let short = group[0].0 as u8 == 0;
                if group.len() > 1 && !short {
                    Self::sort_suffixes(group, &suffix, 0);
                }
                if cache {
                    if group.len() > 1 && short {
                        ties.push(rank..rank + group.len() as u32);
                    } else if group.len() > 1 {
                        let mut base = rank;
                        for same in group.chunk_by(|a, b| suffix(a.1) == suffix(b.1)) {
                            let end = base + same.len() as u32;
                            if same.len() > 1 {
                                ties.push(base..end);
                            }
                            base = end;
                        }
                    }
                    for &(_, i) in group.iter() {
                        rank += 1;
                        inverse[input.original(i)].store(rank, Ordering::Relaxed);
                    }
                }
            }
        });
        drop(suffixes);
        if cache {
            self.len += len - stale;
            blocks.sort_unstable_by_key(|block| block.0);
            for (_, _, ties) in blocks {
                for group in ties {
                    self.ties.push(group);
                }
            }
            let (visible, tail) = inverse.split_at(keys.len());
            self.assign(keys, visible);
            self.assign(extra, tail);
        }
        order
    }
}
// 只拆分超大桶。按与基准名称第一个不同的字节分组，相同名称不会跨组。
struct NameSplit {
    pivot: Vec<u8>,
    parts: Vec<Vec<u32>>,
}
impl NameSplit {
    fn new(text: &[u8]) -> Self {
        Self {
            pivot: text.to_ascii_lowercase(),
            parts: vec![Vec::new(); 2 * (text.len() + 1) + 1],
        }
    }
    fn push(&mut self, text: &[u8], packed: u32) -> bool {
        let common = self
            .pivot
            .iter()
            .zip(text)
            .take_while(|(a, b)| a.eq_ignore_ascii_case(b))
            .count();
        let next = text.get(common).map(u8::to_ascii_lowercase);
        let middle = self.pivot.len() + 1;
        // 栈尾先取。比基准小且更早出现差异的名称排在前面，大于基准时反过来。
        let at = match next.cmp(&self.pivot.get(common).copied()) {
            std::cmp::Ordering::Less => 2 * middle - common,
            std::cmp::Ordering::Greater => common,
            std::cmp::Ordering::Equal => middle,
        };
        self.parts[at].push(packed);
        // 完全同名的超大组无法继续细分，保留原来的按需排序保护。
        at != middle || self.parts[at].len() <= 2 * SORT_BLOCK
    }
}

// 每份驻留索引只预排一次。临时桶只存盘符、类型和槽号，不保留路径或访问状态。
#[derive(Default)]
struct NameOrder {
    ranks: SortRanks,
    todo: Vec<(char, bool, std::ops::Range<usize>)>,
    buckets: Vec<Vec<u32>>,
    split: Option<NameSplit>,
    next_build: Option<Instant>,
}
impl NameOrder {
    fn ready(&self) -> Option<&SortRanks> {
        (self.buckets.is_empty() && self.ranks.len != 0).then_some(&self.ranks)
    }
    fn step(&mut self, index: &Index) -> bool {
        const BATCH: usize = 32_768;
        if self.ranks.generation != generations(index) {
            // 连续写入期间按需排序。一次预排结束后至少间隔 30 秒再补建同一索引的顺序。
            if self.ranks.len == 0 && self.next_build.is_some_and(|due| Instant::now() < due) {
                return false;
            }
            *self = Self::default();
            let count: usize = index
                .volumes
                .iter()
                .map(|v| v.rows.len() + v.folders.len())
                .sum();
            // 只预排可用三字节序号覆盖的大索引。其余继续按实际命中项排序。
            if !(SORT_BLOCK..1 << 24).contains(&count) {
                self.ranks.generation = generations(index);
                return false;
            }
            self.ranks.reset(index, count);
            for v in &index.volumes {
                self.todo.push((v.letter, false, 0..v.rows.len()));
                self.todo.push((v.letter, true, 0..v.folders.len()));
            }
            self.buckets = vec![Vec::new(); 1 << 16];
        }
        if let Some((letter, folder, slots)) = self.todo.last_mut() {
            let v = index.volumes.iter().find(|v| v.letter == *letter).unwrap();
            let rows = if *folder { &v.folders } else { &v.rows };
            let d = (v.letter as u8 - b'A') as usize;
            let tag = ((d as u32) << 25) | (u32::from(*folder) << 24);
            for slot in slots.by_ref().take(BATCH) {
                let row = &rows[slot];
                let name = row.node.name;
                if name.len() == 0
                    || name.offset() >= self.ranks.end[d]
                    || !v.included(*folder, slot, row.node.parent)
                {
                    continue;
                }
                let text = name.folded(&v.names);
                let b = text.as_bytes();
                let prefix = u16::from_be_bytes([
                    b[0].to_ascii_lowercase(),
                    b.get(1).copied().unwrap_or(0).to_ascii_lowercase(),
                ]);
                // 小前缀放在末尾，按升序取出时同时释放桶。
                self.buckets[!prefix as usize].push(tag | slot as u32);
            }
            if slots.start == slots.end {
                self.todo.pop();
            }
            return true;
        }
        if self.buckets.is_empty() {
            return false;
        }
        let mut volumes = [None; 26];
        for v in &index.volumes {
            volumes[(v.letter as u8 - b'A') as usize] = Some(v);
        }
        let unpack = |packed: u32| {
            let d = (packed >> 25) as usize;
            let v = volumes[d]?;
            let slot = (packed & 0xff_ffff) | ((packed & (1 << 24)) << 7);
            let row = v.row(slot)?;
            // 拆分或排序前排除已改名、删除及复用的槽位，新记录交给投影时的增量合并。
            let name = row.node.name;
            (name.len() != 0 && name.offset() < self.ranks.end[d])
                .then(|| (Key::new(v.letter as u8, slot, row.revision), v, name))
        };
        let mut keys = Vec::with_capacity(BATCH);
        while keys.len() < BATCH {
            let Some(bucket) = self.buckets.last_mut() else {
                break;
            };
            if !keys.is_empty() && keys.len() + bucket.len() > BATCH {
                break;
            }
            if self.split.is_some() || bucket.len() > 2 * SORT_BLOCK {
                // 每次只搬一批，子桶仍过大时在后续轮次继续细分。
                for _ in 0..BATCH {
                    let Some(packed) = bucket.pop() else { break };
                    let Some((_, v, name)) = unpack(packed) else {
                        continue;
                    };
                    let text = name.folded(&v.names);
                    let split = self
                        .split
                        .get_or_insert_with(|| NameSplit::new(text.as_bytes()));
                    if !split.push(text.as_bytes(), packed) {
                        *self = Self::default();
                        self.ranks.generation = generations(index);
                        return false;
                    }
                }
                if bucket.is_empty() {
                    self.buckets.pop();
                    if let Some(split) = self.split.take() {
                        self.buckets
                            .extend(split.parts.into_iter().filter(|p| !p.is_empty()));
                    }
                }
                return true;
            }
            keys.extend(
                self.buckets
                    .pop()
                    .unwrap()
                    .into_iter()
                    .filter_map(|p| unpack(p).map(|x| x.0)),
            );
        }
        self.ranks
            .sort_name_block(index, SortRows::plain(&keys), true);
        if self.buckets.is_empty() {
            self.buckets = Vec::new();
            self.ranks.ties.shrink_to_fit();
            self.next_build = Some(Instant::now() + Duration::from_secs(30));
        }
        !self.buckets.is_empty()
    }
}
impl Key {
    fn folder(self) -> bool {
        self.slot & FOLDER != 0
    }
    fn access(self) -> (usize, usize, usize) {
        Self::access_slot(self.drive(), self.slot)
    }
    fn access_slot(drive: u8, slot: u32) -> (usize, usize, usize) {
        (
            (drive - b'A') as usize,
            usize::from(slot & FOLDER != 0),
            (slot & !FOLDER) as usize,
        )
    }
}
fn size_states(states: &mut Vec<u32>, len: usize) {
    if states.capacity() == 0 {
        *states = vec![0; len];
        return;
    }
    if states.capacity() < len {
        states.reserve_exact(len - states.len() + len / 64);
    }
    states.resize(len, 0);
}
// 预览只改变取页位置，原始候选、计数、最终排序的同值顺序和变化摘要均保持不变。
#[derive(Default)]
struct Preview {
    head: Vec<(usize, Key)>,
    pending: Vec<usize>,
    skipped: Vec<usize>,
}
impl Preview {
    fn new(selected: Vec<(usize, Key)>, scanned: usize) -> Self {
        let mut indices: Vec<_> = selected.iter().map(|&(i, _)| i).collect();
        indices.sort_unstable();
        let mut pending = indices.split_off(indices.partition_point(|&i| i < scanned));
        pending.reverse();
        Self {
            head: selected,
            pending,
            skipped: indices,
        }
    }
    fn at(&self, ordered: &[Key], i: usize) -> Key {
        if let Some(&(_, k)) = self.head.get(i) {
            return k;
        }
        let mut pos = i - self.head.len();
        for &skip in &self.skipped {
            if skip > pos {
                break;
            }
            pos += 1;
        }
        ordered[pos]
    }
    // 记录已通过核验的预览行在压缩后的实际位置，拒绝项不占行号。
    fn advance(&mut self, i: usize, matched: usize, current: Option<Key>) {
        if self.pending.last() != Some(&i) {
            return;
        }
        self.pending.pop();
        // 核验期间可能换版或撤权。取页应跟随新版本，失效时由下一条可见结果补位。
        if let Some(key) = current {
            if let Some(item) = self.head.iter_mut().find(|item| item.0 == i) {
                item.1 = key;
                self.skipped.push(matched);
            }
        } else {
            self.head.retain(|item| item.0 != i);
        }
    }
}

// 每段仅保留有限个文件候选。目录时间和缺失属性留给最终排序，不用服务身份补读。
fn preview_indices(
    index: &Index,
    keys: &[Key],
    matched: usize,
    scanned: usize,
    count: usize,
    bytes: bool,
    desc: bool,
) -> io::Result<Vec<usize>> {
    let mut parts = vec![Vec::new(); keys.len().div_ceil(SORT_BLOCK)];
    let mut volumes = [None; 26];
    for v in &index.volumes {
        volumes[(v.letter as u8 - b'A') as usize] = Some(v);
    }
    distribute(
        workers(),
        keys.chunks(SORT_BLOCK).zip(&mut parts).enumerate(),
        |(block, (part, best))| {
            let mut heap = std::collections::BinaryHeap::with_capacity(count);
            for (offset, &k) in part.iter().enumerate() {
                let i = block * SORT_BLOCK + offset;
                if k.folder() || (matched..scanned).contains(&i) {
                    continue;
                }
                let Some(v) = volumes[k.access().0] else {
                    continue;
                };
                if k.checked_row(v).is_none() {
                    continue;
                }
                let (size, time) = v.catalog.attrs.get(k.slot as usize);
                if time == 0 || (bytes && size < 0) {
                    continue;
                }
                let n = if bytes { size as u64 } else { time };
                let rank = (if desc { !n } else { n }, i);
                if heap.len() < count {
                    heap.push(rank);
                } else if heap.peek().is_some_and(|&worst| rank < worst) {
                    *heap.peek_mut().unwrap() = rank;
                }
            }
            *best = heap.into_vec();
        },
    )?;
    let mut best: Vec<_> = parts.into_iter().flatten().collect();
    best.sort_unstable();
    Ok(best.into_iter().take(count).map(|(_, i)| i).collect())
}
struct View {
    pid: u32,
    login: u64,
    session: String,
    last: Instant,
    checked: Instant,
    version: u64,
    context: Vec<u8>,
    offsets: [[usize; 2]; 26],
    preparing: [u64; 26],
    loaded: [u64; 26],
    transient: bool,
    waiting_drives: u32,
    refresh: bool,
    rights: Rights,
    metadata: HashMap<u64, Metadata>,
    ordered: Vec<Key>,
    // 大结果排序保留原始查询顺序，分页只间接读取可见行。
    positions: Vec<u32>,
    preview: Preview,
    scanned: usize,
    matched: usize,
    query: String,
    included: Vec<String>,
    excluded: Vec<String>,
    recent: Vec<PathBuf>,
    compiled: Query,
    inspection: inspect::Inspection,
    space: Option<Box<space::Map>>,
    stamp: u64,
    before_sort: Option<u64>,
    incomplete_page: bool,
    retry_at: Option<Instant>,
    probe: Option<Box<View>>,
}
fn digest(value: impl std::hash::Hash) -> u64 {
    use std::hash::Hasher;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    value.hash(&mut h);
    h.finish()
}

const SORT_BLOCK: usize = 65_536;
// 分段排序和行号映射使用较小的块，使中等结果也能分给多个线程。
const ORDER_CHUNK: usize = 8192;

// 每块独占输出区间，主线程也参与，系统未能创建线程时可继续领取任务。
fn run_jobs<T>(items: impl ExactSizeIterator<Item = T> + Send, job: impl Fn(T) + Sync) {
    if items.len() < 2 {
        return items.for_each(job);
    }
    let lanes = items.len().min(workers());
    let work = std::sync::Mutex::new(items);
    let run = || loop {
        let Some(part) = work.lock().unwrap().next() else {
            break;
        };
        job(part);
    };
    // 短任务复用查询线程，发起方也参与，不为每一轮排序反复创建线程。
    if let Some(team) = interactive_team() {
        team.in_place_scope(|scope| {
            for _ in 1..lanes.min(1 + team.current_num_threads()) {
                scope.spawn(|_| run());
            }
            run();
        });
        return;
    }
    thread::scope(|scope| {
        for _ in 1..lanes {
            if thread::Builder::new().spawn_scoped(scope, run).is_err() {
                break;
            }
        }
        run();
    });
}

fn for_blocks<T: Send>(data: &mut [T], job: impl Fn(usize, &mut [T]) + Sync) {
    run_jobs(data.chunks_mut(SORT_BLOCK).enumerate(), |(i, part)| {
        job(i * SORT_BLOCK, part);
    });
}

// 固定分段并按原序合并，轮询与排序时即使可用线程数不同也得到同一摘要。
fn result_digest(keys: &[Key]) -> u64 {
    if keys.len() < SORT_BLOCK * 2 {
        return digest(keys);
    }
    let mut hashes = vec![0; keys.len().div_ceil(SORT_BLOCK)];
    run_jobs(keys.chunks(SORT_BLOCK).zip(&mut hashes), |(part, out)| {
        *out = digest(part);
    });
    digest(hashes)
}

fn refresh_order<T: Copy>(
    pipe: Option<&File>,
    index: &Index,
    key_at: impl Fn(usize) -> Key,
    metadata: &mut HashMap<u64, Metadata>,
    order: &mut [T],
    pair: impl Fn(T) -> (u64, usize),
    rank: impl Fn((i64, u64)) -> u64,
) -> io::Result<()> {
    metadata.clear();
    let Some(pipe) = pipe else { return Ok(()) };
    // 同批按调用者身份并行核验，复用父目录句柄。活跃文件用同一次读取决定首屏顺序和显示值。
    let keys: Vec<_> = order
        .iter()
        .take(VIEW_LIMIT)
        .map(|&item| key_at(pair(item).1))
        .collect();
    if keys.is_empty() {
        return Ok(());
    }
    let fresh = parallel(pipe, index, &keys, verify_one)?;
    let mut changed = false;
    let mut first = Vec::with_capacity(keys.len());
    for ((&item, key), result) in order.iter().zip(keys).zip(fresh) {
        let (mut n, pos) = pair(item);
        if let Ok((size, modified)) = result {
            let latest = rank((size, modified));
            changed |= latest != n;
            n = latest;
            metadata.insert(
                key.revision(),
                Metadata {
                    at: Instant::now(),
                    size,
                    modified,
                },
            );
        }
        first.push(((n, pos), item));
    }
    if changed {
        // 尾部仍有序。二分定位后整段搬移，避免逐个读取几百万行的属性。
        first.sort_unstable_by_key(|p| p.0);
        let mut next = first.len();
        let mut out = 0;
        for (key, item) in first {
            let n = order[next..].partition_point(|&p| pair(p) < key);
            order.copy_within(next..next + n, out);
            out += n;
            next += n;
            order[out] = item;
            out += 1;
        }
    }
    Ok(())
}

fn position(order: &[u32], i: usize) -> usize {
    if order.is_empty() {
        i
    } else {
        order[i] as usize
    }
}

// 先连续读取原记录，再按照上列的显示顺序排列小型排序键，避免来回访问整卷行和名称池。
fn display_values<T: Copy + Default + Send + Sync>(values: Vec<T>, positions: &[u32]) -> Vec<T> {
    if positions.is_empty() {
        return values;
    }
    let mut output = vec![T::default(); values.len()];
    for_blocks(&mut output[..positions.len()], |start, part| {
        for (n, value) in part.iter_mut().enumerate() {
            *value = values[positions[start + n] as usize];
        }
    });
    // 不在当前查询内的补充项没有显示行号，原序追加供下一次查询复用。
    output[positions.len()..].copy_from_slice(&values[positions.len()..]);
    output
}
fn ordered_keys(keys: &[Key], position: impl Fn(usize) -> usize + Sync) -> Vec<Key> {
    if keys.len() < SORT_BLOCK * 2 {
        return (0..keys.len()).map(|i| keys[position(i)]).collect();
    }
    let mut out = keys.to_vec();
    for_blocks(&mut out, |start, part| {
        for (i, to) in part.iter_mut().enumerate() {
            *to = keys[position(start + i)];
        }
    });
    out
}

// 大列表按数值逐字节稳定分桶。每趟顺序读取，同行值保留用户上一次排序的顺序。
fn sort_numbers(order: &mut Vec<(u64, usize)>) {
    if order.len() < 16_384 {
        order.sort_by_key(|p| p.0);
        return;
    }
    let mut buffer = vec![(0, 0); order.len()];
    // 每一趟的直方图不受上一趟顺序影响，只遍历一次原数组。
    let mut counts = [[0usize; 256]; 8];
    for &(key, _) in order.iter() {
        for (hist, byte) in counts.iter_mut().zip(key.to_le_bytes()) {
            hist[byte as usize] += 1;
        }
    }
    for (pass, mut offsets) in counts.into_iter().enumerate() {
        let shift = pass * 8;
        let bucket = |n: u64| (n >> shift) as u8 as usize;
        if offsets.contains(&order.len()) {
            continue;
        }
        let mut start = 0;
        for offset in &mut offsets {
            let count = *offset;
            *offset = start;
            start += count;
        }
        for &pair in order.iter() {
            let at = &mut offsets[bucket(pair.0)];
            buffer[*at] = pair;
            *at += 1;
        }
        std::mem::swap(order, &mut buffer);
    }
}
// 按样本分位数划分区间，再并行稳定排序。分位数只影响工作量分配，
// 始终比较完整数值，相同大小、日期或名称前缀必定分在同一区间。
fn sort_ranges(values: Vec<u64>) -> Vec<(u64, usize)> {
    // 输入下标就是原行号，分桶时再生成二元组，省去整列重复的行号。
    let serial = |values: Vec<u64>| {
        let mut order = values
            .into_iter()
            .enumerate()
            .map(|(i, n)| (n, i))
            .collect();
        sort_numbers(&mut order);
        order
    };
    if values.len() < ORDER_CHUNK * 2 || workers() < 2 {
        return serial(values);
    }
    let mut sample: Vec<_> = values
        .iter()
        .step_by(values.len() / 1024)
        .copied()
        .collect();
    sample.sort_unstable();
    let mut limits: [u64; 63] = std::array::from_fn(|i| sample[(i + 1) * sample.len() / 64]);
    // 重复分位点表示大量相等的键，留出单独区间，每个有序块无需再次比较同值项。
    for i in (1..limits.len()).rev() {
        if limits[i] == limits[i - 1] {
            limits[i] = limits[i].saturating_add(1);
        }
    }
    let singleton = |i: usize| {
        let start = if i == 0 { 0 } else { limits[i - 1] };
        // 最后一个区间没有上界，起点为 u64::MAX 时也只容纳一个值。
        limits.get(i).copied() == start.checked_add(1)
    };
    // 先分段统计每个区间的行数，再按输入顺序切出互不重叠的写入范围。
    let mut counts = vec![[0usize; 64]; values.len().div_ceil(ORDER_CHUNK)];
    let mut buckets = vec![0u8; values.len()];
    run_jobs(
        values
            .chunks(ORDER_CHUNK)
            .zip(buckets.chunks_mut(ORDER_CHUNK))
            .zip(&mut counts),
        |((input, ids), hist)| {
            for (&n, id) in input.iter().zip(ids) {
                let b = limits.partition_point(|&limit| limit <= n);
                hist[b] += 1;
                *id = b as u8;
            }
        },
    );
    let totals: [usize; 64] = std::array::from_fn(|i| counts.iter().map(|h| h[i]).sum());
    // 大部分值落在同一区间时继续用逐字节分桶。
    if totals
        .iter()
        .enumerate()
        .any(|(i, &n)| n > values.len() / 3 && !singleton(i))
    {
        return serial(values);
    }
    let mut sorted = vec![(0, 0); values.len()];
    let mut tail = sorted.as_mut_slice();
    let mut targets: Vec<_> = counts.iter().map(|_| Vec::with_capacity(64)).collect();
    for (b, total) in totals.into_iter().enumerate() {
        let (mut section, rest) = tail.split_at_mut(total);
        tail = rest;
        for (target, hist) in targets.iter_mut().zip(&counts) {
            let (out, next) = section.split_at_mut(hist[b]);
            section = next;
            target.push(out);
        }
    }
    run_jobs(
        values
            .chunks(ORDER_CHUNK)
            .zip(buckets.chunks(ORDER_CHUNK))
            .zip(targets)
            .enumerate(),
        |(block, ((input, ids), mut out))| {
            let mut next = [0; 64];
            for (i, (&value, &id)) in input.iter().zip(ids).enumerate() {
                let b = id as usize;
                out[b][next[b]] = (value, block * ORDER_CHUNK + i);
                next[b] += 1;
            }
        },
    );
    drop(values);
    drop(buckets);
    let mut parts = Vec::new();
    let mut tail = sorted.as_mut_slice();
    for (i, total) in totals.into_iter().enumerate() {
        let (part, rest) = tail.split_at_mut(total);
        if part.len() > 1 && !singleton(i) {
            parts.push(part);
        }
        tail = rest;
    }
    parts.sort_unstable_by_key(|p| std::cmp::Reverse(p.len()));
    run_jobs(parts.into_iter(), |part| part.sort_by_key(|p| p.0));
    sorted
}
fn generations(index: &Index) -> [u64; 26] {
    let mut loaded = [0; 26];
    for v in &index.volumes {
        loaded[(v.letter as u8 - b'A') as usize] = v.generation.0;
    }
    loaded
}
fn stamp(index: &Index) -> u64 {
    use windows_sys::Win32::{Foundation::SYSTEMTIME, System::SystemInformation::GetLocalTime};
    let mut now = SYSTEMTIME::default();
    unsafe { GetLocalTime(&mut now) };
    let volumes = index
        .volumes
        .iter()
        .map(|v| {
            (
                v.letter,
                v.generation.0,
                v.cursor,
                v.scan_access,
                v.catalog.pending.len(),
                v.catalog.dirty.len(),
                v.catalog.updates,
                v.rows.len(),
                v.dirs.len(),
            )
        })
        .collect::<Vec<_>>();
    digest((now.wYear, now.wMonth, now.wDay, volumes))
}

fn workers() -> usize {
    // 匹配和序号投影轮流占用内存带宽。限制计算并发，独立的权限核验仍按原批次并行。
    available_workers().min(6)
}
fn available_workers() -> usize {
    thread::available_parallelism().map_or(4, usize::from)
}
// 只在同一登录、相同用户/组 SID、特权和提升状态下复用统计。受限令牌限定到原窗口。
// 路径输出始终重新模拟当前调用者，不把访问令牌或访问结果写入快照。
fn context(token: HANDLE, session: &str, pid: u32) -> io::Result<Vec<u8>> {
    use windows_sys::Win32::Security::{
        GetLengthSid, TokenElevationType, TokenGroupsAndPrivileges, TokenHasRestrictions,
        TokenIsAppContainer, TOKEN_GROUPS_AND_PRIVILEGES,
    };
    let mut out = Vec::new();
    let mut len = 0;
    for class in [
        TokenIsAppContainer,
        TokenHasRestrictions,
        TokenElevationType,
    ] {
        let mut n = 0u32;
        check(unsafe {
            GetTokenInformation(token, class, (&mut n as *mut u32).cast(), 4, &mut len)
        })?;
        out.extend(n.to_le_bytes());
        if class != TokenElevationType && n != 0 {
            out.extend(pid.to_le_bytes());
            out.extend(session.as_bytes());
        }
    }
    unsafe { GetTokenInformation(token, TokenGroupsAndPrivileges, null_mut(), 0, &mut len) };
    if (len as usize) < std::mem::size_of::<TOKEN_GROUPS_AND_PRIVILEGES>() || len > 1024 * 1024 {
        return Err(invalid());
    }
    let mut buf = vec![0u64; (len as usize).div_ceil(8)];
    check(unsafe {
        GetTokenInformation(
            token,
            TokenGroupsAndPrivileges,
            buf.as_mut_ptr().cast(),
            len,
            &mut len,
        )
    })?;
    let t = unsafe { &*buf.as_ptr().cast::<TOKEN_GROUPS_AND_PRIVILEGES>() };
    for (sids, n) in [
        (t.Sids, t.SidCount),
        (t.RestrictedSids, t.RestrictedSidCount),
    ] {
        out.extend(n.to_le_bytes());
        for j in 0..n {
            let item = unsafe { *sids.add(j as usize) };
            out.extend(item.Attributes.to_le_bytes());
            let size = unsafe { GetLengthSid(item.Sid) };
            out.extend_from_slice(unsafe {
                std::slice::from_raw_parts(item.Sid.cast::<u8>(), size as usize)
            });
        }
    }
    for j in 0..t.PrivilegeCount {
        let p = unsafe { *t.Privileges.add(j as usize) };
        out.extend(p.Luid.HighPart.to_le_bytes());
        out.extend(p.Luid.LowPart.to_le_bytes());
        out.extend(p.Attributes.to_le_bytes());
    }
    Ok(out)
}
fn client(pipe: &File, session: &str) -> io::Result<(u32, u64, Vec<u8>)> {
    let mut pid = 0;
    check(unsafe { GetNamedPipeClientProcessId(pipe.as_raw_handle(), &mut pid) })?;
    let _caller = Caller::enter(pipe)?;
    let mut handle = null_mut();
    check(unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut handle) })?;
    let token = unsafe { OwnedHandle::from_raw_handle(handle) };
    let mut stats = TOKEN_STATISTICS::default();
    let mut len = 0;
    check(unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenStatistics,
            (&mut stats as *mut TOKEN_STATISTICS).cast(),
            std::mem::size_of_val(&stats) as u32,
            &mut len,
        )
    })?;
    let auth = stats.AuthenticationId;
    Ok((
        pid,
        (auth.HighPart as u64) << 32 | auth.LowPart as u64,
        context(token.as_raw_handle(), session, pid)?,
    ))
}

#[derive(Clone, Copy, PartialEq)]
enum ReadFailure {
    Unavailable,
    Locked,
}
impl From<io::Error> for ReadFailure {
    fn from(error: io::Error) -> Self {
        if locked(&error) {
            Self::Locked
        } else {
            Self::Unavailable
        }
    }
}
// 同批同目录只解析一次祖先路径，子项仍需以调用者身份逐一核验。句柄不跨请求复用。
type QueryStat = unsafe extern "system" fn(
    *const windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES,
    *mut windows_sys::Win32::System::IO::IO_STATUS_BLOCK,
    *mut std::ffi::c_void,
    u32,
    windows_sys::Wdk::Storage::FileSystem::FILE_INFORMATION_CLASS,
) -> NTSTATUS;
use windows_sys::Wdk::Storage::FileSystem::{FileStatInformation, FILE_STAT_INFORMATION};

// 老系统可能没有 NtQueryInformationByName，动态解析失败时仍按完整路径打开。
fn stat_api() -> Option<QueryStat> {
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    static API: std::sync::OnceLock<Option<QueryStat>> = std::sync::OnceLock::new();
    *API.get_or_init(|| unsafe {
        let module = GetModuleHandleW(wide("ntdll.dll").as_ptr());
        if module.is_null() {
            return None;
        }
        let entry = GetProcAddress(module, c"NtQueryInformationByName".as_ptr().cast())?;
        Some(std::mem::transmute::<
            unsafe extern "system" fn() -> isize,
            QueryStat,
        >(entry))
    })
}
fn relative_name(name: &str, buffer: &mut Vec<u16>) -> Option<u16> {
    // 禁用字符均是 ASCII，按字节检查可向量化。末尾点或空格改走保留原名的完整路径核验。
    let invalid = name
        .bytes()
        .fold(false, |bad, b| bad | matches!(b, b'\\' | b'/' | b':' | 0));
    if invalid || name.is_empty() || name.ends_with(['.', ' ']) {
        return None;
    }
    buffer.clear();
    if name.is_ascii() {
        buffer.extend(name.bytes().map(u16::from));
    } else {
        buffer.extend(name.encode_utf16());
    }
    u16::try_from(buffer.len() * 2).ok()
}
pub(crate) fn stat_relative(
    dir: &File,
    name: &str,
    buffer: &mut Vec<u16>,
) -> Option<FILE_STAT_INFORMATION> {
    use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
    let query = stat_api()?;
    let len = relative_name(name, buffer)?;
    let mut leaf = UNICODE_STRING {
        Length: len,
        MaximumLength: len,
        Buffer: buffer.as_mut_ptr(),
    };
    let object = OBJECT_ATTRIBUTES {
        Length: std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: dir.as_raw_handle(),
        ObjectName: &mut leaf,
        Attributes: OBJ_CASE_INSENSITIVE,
        ..Default::default()
    };
    let mut stat = FILE_STAT_INFORMATION::default();
    let mut ios = Default::default();
    // 系统调用同步完成，目录句柄和 UTF-16 名称在返回之前保持有效。
    let status = unsafe {
        query(
            &object,
            &mut ios,
            (&mut stat as *mut FILE_STAT_INFORMATION).cast(),
            std::mem::size_of_val(&stat) as u32,
            FileStatInformation,
        )
    };
    let rights = FILE_READ_ATTRIBUTES | SYNCHRONIZE;
    (status == STATUS_SUCCESS
        && stat.EffectiveAccess & rights == rights
        && stat.FileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_OFFLINE) == 0)
        .then_some(stat)
}

// NTFS 索引要求卷内编号匹配。共享冲突、重解析点、旧编号等走原检查。
fn verify_one(
    dir: &File,
    buffer: &mut Vec<u16>,
    v: &Volume,
    row: &Row,
    k: Key,
) -> io::Result<(i64, u64)> {
    verify_entry(dir, buffer, v, row, k, |_| ())
}

// 仅向同一批的空间汇总传回已经通过身份检查的文件属性，回退路径仍须独立测量。
fn verify_entry(
    dir: &File,
    buffer: &mut Vec<u16>,
    v: &Volume,
    row: &Row,
    k: Key,
    on_file: impl FnOnce(&FILE_STAT_INFORMATION),
) -> io::Result<(i64, u64)> {
    let slot = k.access().2;
    if let Some(info) = stat_relative(dir, row.node.name.get(&v.names), buffer) {
        // 普通扫描按父目录和名称标识条目，合成编号不能与 NTFS 文件号比较。
        // stat_relative 已按调用者权限核验属性，离线、重解析点及失败项仍走句柄检查。
        if v.is_scan() {
            let directory = info.FileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0;
            if k.folder() == directory {
                if !directory {
                    on_file(&info);
                }
                return Ok((
                    if directory { -1 } else { info.EndOfFile },
                    info.LastWriteTime as u64,
                ));
            }
        }
        let id = info.FileId as u64;
        if k.folder() {
            if v.dirs.get(&id) == Some(&slot) {
                return Ok((-1, info.LastWriteTime as u64));
            }
        } else if v.slots.get(id) == Some(slot)
            || v.catalog
                .links
                .get(&id)
                .is_some_and(|links| links.contains(&slot))
        {
            if v.cursor.is_some()
                && v.catalog.complete
                && v.catalog.attrs.get(slot) != (info.EndOfFile, info.LastWriteTime as u64)
            {
                v.catalog.recheck.lock().unwrap().push(id);
            }
            on_file(&info);
            return Ok((info.EndOfFile, info.LastWriteTime as u64));
        }
    }
    let file = open_child(&v.path(&row.node).ok_or_else(invalid)?)?;
    if !k.folder() {
        if let Some(attrs) = v.checked_file_attrs(slot, &file) {
            return Ok(attrs);
        }
    }
    Ok(attributes(&file))
}

// 打开一个父目录的耗时约等于核验三个子项。按相邻项估算，
// 让目录分散的慢批次早点让出管道，密集目录则少几次往返。
struct CheckBatch {
    keys: Vec<Key>,
    limit: usize,
    parent: Option<(u8, u64)>,
}
impl CheckBatch {
    const WORKERS: usize = 16;
    const SPARSE: usize = 1_024;
    const PARALLEL: usize = 4_096;
    const MAX: usize = 12_288;
    const OPEN_DIR: usize = 3;

    fn new(limit: usize, available: usize) -> Self {
        Self {
            keys: Vec::with_capacity(limit.min(available)),
            limit,
            parent: None,
        }
    }
    fn push(&mut self, key: Key, parent: u64) {
        let id = (key.drive(), parent);
        // 首屏和小批次保持原上限，大批次至少留够并行核验的 4096 项。
        if self.limit > Self::PARALLEL && self.parent != Some(id) {
            self.limit = (self.limit - Self::OPEN_DIR).max(Self::PARALLEL);
            self.parent = Some(id);
        }
        self.keys.push(key);
    }
    fn full(&self) -> bool {
        self.keys.len() >= self.limit
    }
}

// 起初多领一些，尾批缩小以免等待慢目录。尽量将跨边界的小目录完整留给下个线程。
fn check_chunks<'a, T>(
    index: &'a Index,
    keys: &'a [Key],
    mut output: &'a mut [T],
    lanes: usize,
) -> impl Iterator<Item = (&'a [Key], &'a mut [T])> {
    std::iter::from_fn(move || {
        if output.is_empty() {
            return None;
        }
        let rest = &keys[keys.len() - output.len()..];
        let parent_id = |key: &Key| key.get(index).map(|(v, r)| (v.letter, r.node.parent));
        let mut n = (rest.len() / (lanes * 2)).max(2).min(rest.len());
        if n > 2 {
            // 与整批使用相同的目录成本。目录密集时最多领 141 项，逐项换目录时只领 36 项。
            let (mut previous, mut start, mut cost) = (None, 0, 0);
            for (i, key) in rest.iter().enumerate() {
                let parent = parent_id(key);
                if previous != parent {
                    previous = parent;
                    start = i;
                    cost += CheckBatch::OPEN_DIR;
                }
                if i == n || cost >= 144 {
                    n = if start > i / 2 { start } else { i };
                    break;
                }
                cost += 1;
            }
        }
        // 尾批分散时让空闲线程尽早接手，末尾同目录则顺带查完，少一次打开和关闭。
        let cap = rest.len().min(16);
        if n < cap {
            let last = parent_id(&rest[n - 1]);
            while n < cap && parent_id(&rest[n]) == last {
                n += 1;
            }
        }
        let (part, tail) = std::mem::take(&mut output).split_at_mut(n);
        output = tail;
        Some((&rest[..n], part))
    })
}

// 旧协议仍按游标顺序交付。在工作线程中逐项模拟本次调用者，不沿用其他页面的权限结果。
pub(super) fn inspect_page(
    pipe: &File,
    index: &Index,
    batch: &[Candidate<'_>],
) -> io::Result<PageAttrs> {
    let keys = batch
        .iter()
        .map(|item| {
            let slot = item.position as u32;
            let row = item.volume.row(slot).ok_or_else(invalid)?;
            Ok(Key::new(item.volume.letter as u8, slot, row.revision))
        })
        .collect::<io::Result<Vec<_>>>()?;
    let attrs = parallel(pipe, index, &keys, verify_one)?;
    Ok(attrs.into_iter().map(Result::ok).collect())
}

fn parallel<T: Send>(
    pipe: &File,
    index: &Index,
    keys: &[Key],
    read: impl Fn(&File, &mut Vec<u16>, &Volume, &Row, Key) -> io::Result<T> + Sync,
) -> io::Result<Vec<Result<T, ReadFailure>>> {
    parallel_limited(pipe, index, keys, CheckBatch::WORKERS, read)
}
fn parallel_limited<T: Send>(
    pipe: &File,
    index: &Index,
    keys: &[Key],
    limit: usize,
    read: impl Fn(&File, &mut Vec<u16>, &Volume, &Row, Key) -> io::Result<T> + Sync,
) -> io::Result<Vec<Result<T, ReadFailure>>> {
    // 同步 I/O 在首屏后的 1024 项续批也能并行。每 16 项最多启用一路，首屏仍只用两路。
    let lanes = available_workers().min(limit).min(keys.len().div_ceil(16));
    // 密集目录会跨多个工作块。每 64 项只检查两端，最多为本批预留 192 个共享句柄。
    // 采样只决定是否共享，实际读取仍按完整盘符和父目录编号查找。
    let mut shared = HashMap::new();
    let parent_id = |k: &Key| k.get(index).map(|(v, r)| (v.letter as u8, r.node.parent));
    for chunk in keys.chunks_exact(64) {
        if let Some(id) = parent_id(&chunk[0]).filter(|&id| parent_id(&chunk[63]) == Some(id)) {
            shared.entry(id).or_insert_with(std::sync::OnceLock::new);
        }
    }
    let mut results: Vec<_> = (0..keys.len())
        .map(|_| Err(ReadFailure::Unavailable))
        .collect();
    let work = std::sync::Mutex::new(check_chunks(index, keys, &mut results, lanes));
    let run = || -> io::Result<()> {
        let _caller = Caller::enter(pipe)?;
        let mut parent = None;
        let mut local = None;
        let mut buffer = Vec::new();
        let mut parts = Vec::with_capacity(12);
        let mut path = String::new();
        loop {
            let Some((part, out)) = work.lock().map_err(|_| invalid())?.next() else {
                break;
            };
            for (&k, result) in part.iter().zip(out) {
                let Some((v, row)) = k.get(index) else {
                    continue;
                };
                let id = (k.drive(), row.node.parent);
                if parent.as_ref().map(|(key, _)| *key) != Some(id) {
                    parent = Some((id, shared.get(&id)));
                    local = None;
                }
                // 只在模拟本次调用者之后打开。独占冲突同样传给每个子项，解锁后重新核验。
                let open = || {
                    v.write_path(row.node.parent, None, &mut parts, &mut path)
                        .ok_or_else(invalid)
                        .and_then(|()| open_parent(std::path::Path::new(&path)))
                        .map_err(ReadFailure::from)
                };
                let dir = match parent {
                    Some((_, Some(cell))) => cell.get_or_init(open),
                    _ => local.get_or_insert_with(open),
                };
                *result = match dir {
                    Ok(dir) => read(dir, &mut buffer, v, row, k).map_err(ReadFailure::from),
                    Err(error) => Err(*error),
                };
            }
        }
        Ok(())
    };
    // 预复核、稀疏补查和首屏使用短任务队列。每次仍在 run 内独立模拟本次调用者。
    if limit < CheckBatch::WORKERS || keys.len() <= CheckBatch::SPARSE {
        run_interactive(lanes, run)?;
    } else {
        run_workers(lanes, run)?;
    }
    drop(work);
    Ok(results)
}
impl View {
    fn new(pid: u32, login: u64, session: String) -> Self {
        Self {
            pid,
            login,
            session,
            last: Instant::now(),
            checked: Instant::now(),
            version: 0,
            context: Vec::new(),
            offsets: [[0; 2]; 26],
            preparing: [0; 26],
            loaded: [0; 26],
            transient: false,
            waiting_drives: 0,
            refresh: false,
            rights: Default::default(),
            metadata: HashMap::new(),
            ordered: Vec::new(),
            positions: Vec::new(),
            preview: Preview::default(),
            scanned: 0,
            matched: 0,
            query: String::new(),
            included: vec![],
            excluded: vec![],
            recent: vec![],
            compiled: Query::default(),
            inspection: Default::default(),
            space: None,
            stamp: 0,
            before_sort: None,
            incomplete_page: false,
            retry_at: None,
            probe: None,
        }
    }
    fn replace_access(&mut self, rights: Rights, checked: Instant) {
        self.offsets = [[0; 2]; 26];
        self.rights = rights;
        self.metadata.clear();
        self.probe = None;
        self.checked = checked;
    }
    // 预热只补查缺失项，无法证明已缓存的允许和拒绝仍然有效，不能延长它们的有效期。
    fn reset_expired_access(&mut self, refresh: bool) {
        let now = Instant::now();
        let age = now.duration_since(self.checked);
        if !refresh && age < ACCESS_TTL {
            return;
        }
        // 每次只前移一段。刷新、共享表和错过整个轮换间隔均走全清。
        self.probe = None;
        if !refresh && age < ACCESS_TTL + ACCESS_STEP {
            if let Some(access) = Rc::get_mut(&mut self.rights) {
                let access = access.get_mut();
                if access.states.iter().flatten().any(|s| !s.recent.is_empty()) {
                    for states in access.states.iter_mut().flatten() {
                        states.retain_recent();
                    }
                    access.rechecking = [[0; 2]; 26];
                    self.checked += ACCESS_STEP;
                    self.offsets = [[0; 2]; 26];
                    self.metadata.clear();
                    return;
                }
            }
        }
        self.replace_access(Default::default(), now);
    }
    #[cfg(test)]
    fn begin(
        &mut self,
        index: &Index,
        q: &str,
        version: u64,
        refresh: bool,
    ) -> io::Result<Vec<Key>> {
        self.set_query(q, Query::scoped(q, &self.included)?, version, refresh);
        self.begin_current(index)
    }
    fn set_query(&mut self, q: &str, compiled: Query, version: u64, refresh: bool) {
        self.version = version;
        self.query = q.into();
        self.compiled = compiled;
        self.refresh = refresh;
        self.waiting_drives = self.compiled.property_drives();
        self.ordered.clear();
        self.scanned = 0;
        self.matched = 0;
        self.positions = Vec::new();
        self.preview = Preview::default();
        self.before_sort = None;
        self.incomplete_page = false;
        self.inspection = Default::default();
    }
    // 精排只改变同等级内的首批顺序。仍由 advance 和 rows 核验权限，不打开额外文件。
    fn refine_front(&mut self, index: &Index, ends: [usize; RANKS]) {
        const LIMIT: usize = 256;
        let leaves = self
            .recent
            .iter()
            .filter_map(|p| p.file_name())
            .collect::<Vec<_>>();
        let mut path = String::new();
        let mut parts = Vec::new();
        let mut last = None;
        let mut start = 0;
        for (rank, end) in ends.into_iter().enumerate() {
            let end = end.min(LIMIT);
            self.ordered[start..end].sort_by_cached_key(|key| {
                let Some((v, row)) = key.get(index) else {
                    return (usize::MAX, 2, usize::MAX, usize::MAX);
                };
                let name = row.node.name.get(&v.names);
                let parent = (key.drive(), row.node.parent);
                // 同名的最近访问项仍须比较完整路径，跨卷不复用目录偏好。
                let check = leaves.contains(&std::ffi::OsStr::new(name));
                let mut preferred = usize::MAX;
                let location = if let Some((_, location)) =
                    last.filter(|&(id, _)| !check && id == parent)
                {
                    location
                } else {
                    let valid = if check {
                        v.write_path(row.node.parent, Some(row.node.name), &mut parts, &mut path)
                    } else {
                        v.path_parts(row.node.parent, Some(row.node.name), &mut parts)
                    };
                    let priority = if valid.is_some() {
                        if check {
                            let full = std::path::Path::new(&path);
                            preferred = self
                                .recent
                                .iter()
                                .position(|p| p == full)
                                .unwrap_or(usize::MAX);
                        }
                        directory_priority(&parts[1..])
                    } else {
                        1
                    };
                    last = Some((parent, priority));
                    priority
                };
                let gap = if rank >= NEAR {
                    let marks =
                        self.compiled
                            .highlights(v, &row.node, key.access().2, key.folder());
                    marks.windows(2).map(|w| w[1][0] - w[0][1]).sum()
                } else {
                    0
                };
                (preferred, location, gap, name.chars().count())
            });
            start = end;
            if start == LIMIT {
                break;
            }
        }
    }
    fn begin_current(&mut self, index: &Index) -> io::Result<Vec<Key>> {
        self.waiting_drives = 0;
        self.stamp = stamp(index);
        self.loaded = generations(index);
        let buffer = std::mem::take(&mut self.ordered);
        let refresh = self.refresh;
        self.reset_expired_access(refresh);
        // 普通扫描按 F5 后旧卷仍可查询，窗口使用分卷进度请求以免重复重建。
        // 此时未受监听保护的快照不能充当刚核验过的行详情。
        if index
            .volumes
            .iter()
            .any(|v| v.is_scan() && v.scan_access == 0)
        {
            self.metadata.clear();
            self.refresh = true;
        }
        // 自动检查后窗口会立即重查。仅在索引、范围、调用者权限缓存都没变时接续上次扫描。
        if let Some(probe) = self.probe.take().filter(|p| {
            !refresh
                && p.query == self.query
                && p.included == self.included
                && p.stamp == self.stamp
                && p.excluded == self.excluded
                && p.recent == self.recent
                && Rc::ptr_eq(&p.rights, &self.rights)
                && p.last.elapsed() < Duration::from_secs(1)
                && p.retry_at.is_none_or(|due| Instant::now() < due)
        }) {
            self.compiled = probe.compiled;
            self.inspection = probe.inspection;
            self.ordered = probe.ordered;
            self.scanned = probe.scanned;
            self.matched = probe.matched;
            self.retry_at = probe.retry_at;
            return Ok(Vec::new());
        }
        self.rights.borrow_mut().release_completed(index);
        let mut empty = true;
        for v in &index.volumes {
            if v.cursor.is_some() && !self.compiled.1.active() {
                v.previous.get_or_init(Default::default);
            }
            let drive = (v.letter as u8 - b'A') as usize;
            let mut access = self.rights.borrow_mut();
            access.sync_scan_access(v, drive);
            let r = &mut access.states[drive];
            for (states, len) in r.iter_mut().zip([v.rows.len(), v.folders.len()]) {
                empty &= states.len() == 0;
                states.resize(len);
            }
        }
        // 直接在并行匹配中读取访问位，过滤拒绝项，避免再逐条复制和核验整个结果集。
        use std::sync::atomic::{AtomicBool, Ordering};
        // 大列表可能同时有数百项过期。最多收集一个续批，避免少量变动触发串行复查整表。
        let overflow = AtomicBool::new(false);
        let pending = std::sync::Mutex::new(Vec::new());
        // 管道串行处理请求。权限表只读，每个匹配线程独占一段名称缓存。
        self.retry_at = self.rights.borrow_mut().expire_locks(Instant::now());
        let mut guard = self.rights.borrow_mut();
        let Access {
            states, letters, ..
        } = &mut *guard;
        self.compiled.exclude(&self.excluded)?;
        let (ordered, ends) = index.ranked_candidates(
            &self.compiled,
            Some(letters),
            workers(),
            buffer,
            |volume, position, revision| Key::new(volume.letter as u8, position as u32, revision),
            |v, position, revision| {
                // 首次查询或强制刷新后没有可复用记录，不逐行触碰空权限表。
                if empty || self.compiled.1.active() {
                    return true;
                }
                // 直接按卷、类型和槽位读权限，待复核或写入最终列表时再打包版本号。
                let slot = position as u32;
                let (drive, kind, i) = Key::access_slot(v.letter as u8, slot);
                let state = states[drive][kind].get(i);
                if state >> 1 != revision {
                    if !overflow.load(Ordering::Relaxed) {
                        let mut keys = pending.lock().unwrap();
                        if keys.len() < CheckBatch::SPARSE {
                            keys.push(Key::new(v.letter as u8, slot, revision));
                        } else {
                            overflow.store(true, Ordering::Relaxed);
                        }
                    }
                } else if state & 1 == 0 {
                    return false;
                }
                true
            },
        )?;
        drop(guard);
        self.ordered = ordered;
        if self.compiled.has_name_terms() || !self.recent.is_empty() {
            self.refine_front(index, ends);
        }
        if self.compiled.1.active() || overflow.into_inner() {
            return Ok(Vec::new());
        }
        if empty && !self.ordered.is_empty() {
            return Ok(if self.ordered.len() <= 32 {
                self.ordered.clone()
            } else {
                Vec::new()
            });
        }
        let pending = pending.into_inner().map_err(|_| invalid())?;
        // 只对权限已基本核验的列表扩大首批。冷查、短列表和大范围失效仍优先交付原来的首屏。
        let limit = (self.ordered.len() / 32)
            .clamp(32, 128)
            .max(self.ordered.len() / 256);
        if pending.len() > limit {
            return Ok(Vec::new());
        }
        if pending.is_empty() {
            self.matched = self.ordered.len();
            self.scanned = self.matched;
        }
        Ok(pending)
    }
    fn start(
        &mut self,
        pipe: &File,
        index: &Index,
        q: &str,
        version: u64,
        refresh: bool,
    ) -> io::Result<Vec<u8>> {
        self.set_query(q, Query::scoped(q, &self.included)?, version, refresh);
        self.start_current(pipe, index)
    }
    fn start_when_ready(&mut self, pipe: &File, store: &mut cache::Store) -> io::Result<Vec<u8>> {
        if self.waiting_drives != 0 && !store.properties_ready(self.waiting_drives)? {
            return Ok(b"[0,0,0]".to_vec());
        }
        self.start_current(pipe, store.index())
    }
    fn start_current(&mut self, pipe: &File, index: &Index) -> io::Result<Vec<u8>> {
        let mut pending = self.begin_current(index)?;
        if pending.is_empty() {
            return self.advance(pipe, index);
        }
        // 同一请求内索引不可变，已匹配的其他行均通过当前版本核验。
        // 若有新拒绝项，仍按原顺序过滤，绝不把未经核验的行计入结果。
        self.verify(pipe, index, &mut pending)?;
        self.finish_pending(&pending);
        Ok(serde_json::to_vec(&[self.matched, 1, pending.len()])?)
    }
    fn finish_pending(&mut self, pending: &[Key]) {
        let rights = self.rights.borrow();
        let allowed = |k: &Key| {
            let (d, t, i) = k.access();
            rights.states[d][t].get(i) == (k.revision() << 1) | 1
        };
        if !pending.iter().all(allowed) {
            self.ordered.retain(allowed);
        }
        self.matched = self.ordered.len();
        self.scanned = self.matched;
    }
    // 没有日志变化时只比较卷状态。变动时重用权限缓存，不替换用户正在浏览的排序结果。
    fn changed(&mut self, pipe: &File, index: &Index) -> io::Result<bool> {
        self.probe = None;
        // 实时筛选只由用户刷新，避免状态轮询反复读取正文。
        if self.compiled.1.active() {
            return Ok(false);
        }
        // 轮询前访问权可能已经恢复，即使结果清单不变，窗口仍需取回缺失的行。
        if self.incomplete_page
            || self.checked.elapsed() >= ACCESS_TTL
            || self.loaded != generations(index)
        {
            return Ok(true);
        }
        let now = stamp(index);
        if self.stamp == now && self.retry_at.is_none_or(|due| Instant::now() < due) {
            return Ok(false);
        }
        let mut probe = Self::new(self.pid, self.login, String::new());
        probe.checked = self.checked;
        probe.rights = Rc::clone(&self.rights);
        probe.included.clone_from(&self.included);
        probe.excluded.clone_from(&self.excluded);
        probe.recent.clone_from(&self.recent);
        probe.start(pipe, index, &self.query, self.version, false)?;
        if probe.scanned < probe.ordered.len()
            || self.matched != probe.matched
            || self.before_sort.map_or_else(
                || self.ordered != probe.ordered,
                |hash| hash != result_digest(&probe.ordered),
            )
        {
            self.probe = Some(Box::new(probe));
            return Ok(true);
        }
        self.stamp = now;
        self.retry_at = probe.retry_at;
        Ok(false)
    }
    #[cfg(test)]
    fn state(&self, k: Key) -> u64 {
        let (drive, kind, i) = k.access();
        self.rights.borrow().states[drive][kind].get(i)
    }
    #[cfg(test)]
    fn set_state(&self, k: Key, value: u64) {
        let (drive, kind, i) = k.access();
        self.rights.borrow_mut().states[drive][kind].set(i, value);
    }
    fn recheck(&mut self, pipe: &File, index: &Index) -> io::Result<Vec<u8>> {
        // 用批次开始时刻判断所属时段，跨界的慢请求按较早时刻处理。
        let age = self.checked.elapsed();
        if !(ACCESS_STEP..ACCESS_TTL).contains(&age) || self.space.is_some() || self.transient {
            return Ok(b"[1]".to_vec());
        }
        if self.scanned != self.ordered.len() {
            return Ok(b"[0]".to_vec());
        }
        let mut access = self.rights.borrow_mut();
        let limit = access.recheck_limit(age);
        let Some(mut keys) = access.recheck_batch(index, limit) else {
            return Ok(b"[1]".to_vec());
        };
        drop(access);
        if keys.is_empty() {
            return Ok(b"[0]".to_vec());
        }
        keys.sort_by_cached_key(|k| k.get(index).map_or(0, |(_, r)| r.node.parent));
        // 提前复核要与窗口输入和布局共享处理器，只限制同时核验数，不改变批量和有效期。
        let verified = parallel_limited(pipe, index, &keys, workers(), verify_one)?;
        let mut access = self.rights.borrow_mut();
        for (key, result) in keys.into_iter().zip(verified) {
            if !access.confirm_access(key, result, age) {
                self.retry_at = Some(Instant::now());
                self.probe = None;
            }
        }
        Ok(b"[0]".to_vec())
    }
    // 预热和前台查询共用核验函数，预热游标不会改变已经显示的查询结果。
    fn prepare(&mut self, pipe: &File, index: &Index, short: bool) -> io::Result<Vec<u8>> {
        // 分页过程中不能清空当前结果仍依赖的权限表，等下一次查询统一换表。
        if self.scanned == self.ordered.len() {
            self.reset_expired_access(false);
        }
        self.rights.borrow_mut().release_completed(index);
        // 首轮少占用管道，后续增大批量以摊薄线程和管道往返开销。
        let batch = if self.offsets == [[0; 2]; 26] {
            512
        } else if short {
            // 空窗口刚打开就可能收到输入，限制单次预热占用管道的时间。
            1024
        } else if index.volumes.iter().any(|v| !v.catalog.pending.is_empty()) {
            // 首次补扫也在读取目录，缩短两次补扫之间的权限预热，不改变实际核验范围。
            2048
        } else {
            CheckBatch::MAX
        };
        let mut todo = CheckBatch::new(batch, batch);
        let mut total = 0;
        let mut completed = 0;
        let mut pending = false;
        for v in &index.volumes {
            if v.cursor.is_none() && v.scan_access == 0 {
                continue;
            }
            pending |= !v.catalog.pending.is_empty();
            let drive = v.letter as u8;
            let di = (drive - b'A') as usize;
            let generation = if v.cursor.is_some() {
                v.generation.0
            } else {
                v.scan_access
            };
            self.rights.borrow_mut().sync_scan_access(v, di);
            if self.preparing[di] != generation {
                self.preparing[di] = generation;
                self.offsets[di] = [0; 2];
            }
            for (kind, rows) in [&v.rows, &v.folders].into_iter().enumerate() {
                let states = &mut self.rights.borrow_mut().states[di][kind];
                states.resize(rows.len());
                let at = &mut self.offsets[di][kind];
                *at = (*at).min(rows.len());
                while *at < rows.len() && !todo.full() {
                    let row = &rows[*at];
                    if row.node.name.len() != 0
                        && states.get(*at) >> 1 != row.revision
                        && v.included(kind == 1, *at, row.node.parent)
                    {
                        let slot = (*at as u32) | if kind == 1 { FOLDER } else { 0 };
                        todo.push(Key::new(drive, slot, row.revision), row.node.parent);
                    }
                    *at += 1;
                }
                total += rows.len();
                completed += *at;
            }
        }
        self.verify(pipe, index, &mut todo.keys)?;
        Ok(serde_json::to_vec(&[
            (completed == total && !pending) as usize,
            completed,
            total,
        ])?)
    }
    fn verify(&mut self, pipe: &File, index: &Index, unknown: &mut [Key]) -> io::Result<()> {
        if !unknown.is_empty() {
            // 只重排权限工作队列，让同目录项落在同一线程，复用本批父目录检查。
            // 核验结果按槽位写回，用户结果顺序仍由 ordered 决定。
            // 分组只缓存父目录编号。复用句柄前仍须比较盘符和完整编号。
            let parent = |k: &Key| k.get(index).map_or(0, |(_, r)| r.node.parent);
            if unknown.len() >= 512 && !unknown.iter().map(parent).is_sorted() {
                unknown.sort_by_cached_key(parent);
            }
            // 批次开始时取时间，跨边界的慢请求按较早的时刻处理。
            let age = self.checked.elapsed();
            let results = match self.space.as_mut() {
                Some(map)
                    if unknown[0]
                        .get(index)
                        .is_some_and(|(v, _)| map.needs_measurement(v)) =>
                {
                    map.verify_batch(pipe, index, unknown)?
                }
                _ => parallel(pipe, index, unknown, verify_one)?,
            };
            let mut pending = [false; 26];
            for v in &index.volumes {
                pending[(v.letter as u8 - b'A') as usize] = !v.catalog.complete;
            }
            let mut rights = self.rights.borrow_mut();
            for (k, allow) in unknown.iter().zip(results) {
                if allow == Err(ReadFailure::Locked) {
                    let due = Instant::now() + Duration::from_secs(5);
                    self.retry_at.get_or_insert(due);
                    rights.retry.push_back((due, *k));
                }
                let (drive, kind, slot) = k.access();
                rights.record(*k, allow, pending[drive]);
                if age >= ACCESS_STEP {
                    rights.states[drive][kind].mark_recent(slot, age);
                }
            }
        }
        Ok(())
    }
    fn advance(&mut self, pipe: &File, index: &Index) -> io::Result<Vec<u8>> {
        if self.compiled.1.active() {
            return self.advance_live(pipe, index);
        }
        // 只对未核验或已失效的槽位执行权限检查。已核验结果可一次给出总数。
        // 首屏布局期间以小批次让出管道，避免行详情排在大批权限核验后面。
        // 空间分析不阻止服务空闲回收，但整卷汇总仍按大批次核验。
        let page = self.transient && self.space.is_none();
        let limit = match self.scanned {
            0 if !page => 32,
            0 => 64,
            _ if page => 256,
            1..=4096 => 1024,
            _ => CheckBatch::MAX,
        };
        let mut unknown = CheckBatch::new(limit, self.ordered.len() - self.scanned);
        let mut end = self.scanned;
        // 大量已缓存的行后面可能还有少数未知项。先交付视口，避免首批等待整个列表压缩。
        let stop = if self.scanned == 0 || page {
            self.ordered.len().min(self.scanned + limit)
        } else {
            self.ordered.len()
        };
        let mut stale = false;
        let mut rights = self.rights.borrow_mut();
        while end < stop {
            let k = self.ordered[end];
            end += 1;
            // 其他窗口可能在两次分批请求间刷新或更换卷，先排除失效行再访问共享槽位。
            let (current, row) = if let Some(resolved) = k.resolve(index, &self.compiled) {
                resolved
            } else {
                // 正常首批与匹配在同一次请求内完成。失败后遗留的候选不能通过续查重新打开。
                if self.scanned == 0 {
                    stale = true;
                    continue;
                }
                let Some(previous) = k.previous(index, &self.compiled) else {
                    stale = true;
                    continue;
                };
                let user = Caller::enter(pipe)?;
                let Some((key, _, _, _)) = Key::recover(previous, &self.compiled, &user) else {
                    stale = true;
                    continue;
                };
                let (v, row) = key.get(index).ok_or_else(invalid)?;
                let states = &mut rights.states[key.access().0][0];
                if states.len() < v.rows.len() {
                    states.resize(v.rows.len());
                }
                (key, row)
            };
            if current != k {
                self.ordered[end - 1] = current;
            }
            let k = current;
            let (d, t, i) = k.access();
            if rights.states[d][t].get(i) >> 1 != k.revision() {
                unknown.push(k, row.node.parent);
                if unknown.full() {
                    break;
                }
            }
        }
        drop(rights);
        self.verify(pipe, index, &mut unknown.keys)?;
        let rights = self.rights.borrow();
        // 原地压缩，保留精确、前缀和子串匹配顺序，不复制路径。
        for i in self.scanned..end {
            let k = self.ordered[i];
            // 本次调用内索引不可变，整批有效时无需再次遍历目录和版本。
            let (d, t, slot) = k.access();
            let allowed = (!stale || k.get(index).is_some())
                && rights.states[d][t].get(slot) == (k.revision() << 1) | 1;
            self.preview.advance(i, self.matched, allowed.then_some(k));
            if allowed {
                self.ordered[self.matched] = k;
                self.matched += 1;
            }
        }
        self.scanned = end;
        let done = end == self.ordered.len();
        if done {
            self.ordered.truncate(self.matched);
            self.scanned = self.matched
        }
        Ok(serde_json::to_vec(&[
            self.matched,
            done as usize,
            unknown.keys.len(),
        ])?)
    }
    fn preview_candidates(
        &self,
        index: &Index,
        count: usize,
        bytes: bool,
        desc: bool,
    ) -> io::Result<Vec<usize>> {
        if count == 0
            || count > VIEW_LIMIT
            || count > self.matched
            || self.transient
            || self.compiled.1.active()
            || self.space.is_some()
            || !self.preview.head.is_empty()
            || self.scanned >= self.ordered.len()
            || self.loaded != generations(index)
            // 普通扫描在两次请求间也会处理无关目录的通知。受影响的文件和移出子树
            // 都会换行版本，preview_indices 逐项排除失效行，卷重载仍须放弃预览。
            || (self.stamp != stamp(index) && !index.volumes.iter().all(Volume::is_scan))
            || self.checked.elapsed() >= ACCESS_TTL
        {
            return Ok(Vec::new());
        }
        preview_indices(
            index,
            &self.ordered,
            self.matched,
            self.scanned,
            count * 2,
            bytes,
            desc,
        )
    }
    fn preview_rows(
        &mut self,
        pipe: &File,
        index: &Index,
        count: usize,
        bytes: bool,
        desc: bool,
    ) -> io::Result<()> {
        let indices = self.preview_candidates(index, count, bytes, desc)?;
        // 候选不足就沿用已确认的普通首屏。预览不向客户端报告未经核验的数量。
        if indices.is_empty() || indices.len() < count {
            return Ok(());
        }
        let mut keys: Vec<_> = indices.iter().map(|&i| self.ordered[i]).collect();
        self.verify(pipe, index, &mut keys)?;
        let access = self.rights.borrow();
        let selected: Vec<_> = indices
            .into_iter()
            .map(|i| (i, self.ordered[i]))
            .filter(|(_, k)| {
                let (d, t, i) = k.access();
                access.states[d][t].get(i) == (k.revision() << 1) | 1
            })
            .take(count)
            .collect();
        if selected.len() == count {
            self.preview = Preview::new(selected, self.scanned);
        }
        Ok(())
    }
    fn unavailable_row(&mut self, key: Key) {
        self.rights.borrow_mut().unavailable(key, Instant::now());
        self.metadata.remove(&key.revision());
        self.incomplete_page = true;
        self.probe = None;
    }
    fn read_page(
        &mut self,
        pipe: &File,
        store: &mut cache::Store,
        start: usize,
        count: usize,
        highlight: bool,
    ) -> io::Result<Vec<u8>> {
        if let Some(rows) = self.rows(pipe, store.index(), start, count, highlight, true)? {
            return Ok(rows);
        }
        // 先退出调用者身份，再追赶一次日志。每页最多一次，避免持续写入时反复重查。
        store.update_for_query(false, true, true)?;
        self.rows(pipe, store.index(), start, count, highlight, false)?
            .ok_or_else(invalid)
    }
    fn rows(
        &mut self,
        pipe: &File,
        index: &Index,
        start: usize,
        count: usize,
        highlight: bool,
        can_retry: bool,
    ) -> io::Result<Option<Vec<u8>>> {
        if count > VIEW_LIMIT || start > self.matched {
            return Err(invalid());
        }
        let user = Caller::enter(pipe)?;
        let live = self.compiled.1.active();
        let properties = !live && self.compiled.property_drives() != 0;
        let page = start..self.matched.min(start + count);
        let mut rows = Vec::with_capacity(page.len());
        for i in page {
            let old = self.preview.at(&self.ordered, position(&self.positions, i));
            let Some((key, _)) = old.resolve(index, &self.compiled) else {
                if let Some((key, path, size, time)) = old
                    .previous(index, &self.compiled)
                    .and_then(|entry| Key::recover(entry, &self.compiled, &user))
                {
                    rows.push(Some((path, size, time, false, key)));
                    continue;
                }
                if can_retry && !live {
                    return Ok(None);
                }
                if !live {
                    self.unavailable_row(old);
                }
                rows.push(None);
                continue;
            };
            let mut changed_filter = false;
            let item = (|| {
                let path = key.path(index)?;
                // 缓存只复用属性值，输出实际路径前仍须重新确认访问权。
                let file = accessible(&path)?;
                if properties && !key.folder() {
                    // 同名替换可能早于日志回放，旧的大小和时间不能让新文件通过筛选。
                    let (v, row) = key.get(index)?;
                    let (id, size, time) = Volume::file_identity(&file)?;
                    let slot = key.slot as usize;
                    if (v.cursor.is_some() && !v.paths(id).any(|i| i == slot))
                        || (v.catalog.attrs.get(slot) != (size, time)
                            && !self.compiled.scan(v, false).matches_file(
                                &row.node,
                                slot,
                                (size, time),
                            ))
                    {
                        changed_filter = true;
                        return None;
                    }
                    return Some((path, size, time, false));
                }
                if let Some(m) = self
                    .metadata
                    .get(&key.revision())
                    .filter(|m| m.at.elapsed() < META_TTL)
                {
                    return Some((path, m.size, m.modified, true));
                }
                if !key.folder()
                    && !self.refresh
                    && index.last.elapsed() < Duration::from_millis(250)
                    && !self.metadata.contains_key(&key.revision())
                {
                    let (v, _) = key.get(index)?;
                    let (size, time) = v.catalog.attrs.get(key.slot as usize);
                    if time > 0 && self.metadata.len() < CACHE_LIMIT {
                        self.metadata.insert(
                            key.revision(),
                            Metadata {
                                size,
                                modified: time,
                                at: Instant::now(),
                            },
                        );
                        return Some((path, size, time, true));
                    }
                }
                let Ok(m) = file.metadata() else {
                    return Some((path, -1, 0, false));
                };
                if self.metadata.len() >= CACHE_LIMIT {
                    self.metadata.retain(|_, m| m.at.elapsed() < META_TTL);
                    if self.metadata.len() >= CACHE_LIMIT {
                        self.metadata.clear()
                    }
                }
                let size = if key.folder() { -1 } else { m.len() as i64 };
                let modified = m.last_write_time();
                self.metadata.insert(
                    key.revision(),
                    Metadata {
                        size,
                        modified,
                        at: Instant::now(),
                    },
                );
                Some((path, size, modified, false))
            })();
            if item.is_none() && !live {
                if can_retry {
                    return Ok(None);
                }
                if changed_filter {
                    // 条件不再匹配不等于撤权，不能污染其他查询的权限缓存。
                    self.incomplete_page = true;
                    self.probe = None;
                } else {
                    self.unavailable_row(key);
                }
            }
            rows.push(item.map(|(p, s, t, cached)| (p, s, t, cached, key)));
        }
        if highlight {
            let marked: Vec<_> = rows
                .into_iter()
                .map(|item| {
                    let (p, s, t, cached, key) = item?;
                    let folder = key.folder();
                    let (v, row) = key.get(index)?;
                    let marks = self
                        .compiled
                        .highlights(v, &row.node, key.access().2, folder);
                    Some((p, s, t, cached, folder, marks))
                })
                .collect();
            Ok(Some(serde_json::to_vec(&marked)?))
        } else {
            let rows: Vec<_> = rows
                .into_iter()
                .map(|row| row.map(|(p, s, t, cached, key)| (p, s, t, cached, key.folder())))
                .collect();
            Ok(Some(serde_json::to_vec(&rows)?))
        }
    }
    // 重复换列时合成两次排序的位置，保持同值项的上一列顺序。
    fn apply_positions(&mut self, mut positions: Vec<u32>) {
        if !self.positions.is_empty() {
            let previous = &self.positions;
            for_blocks(&mut positions, |_, part| {
                for i in part {
                    *i = previous[*i as usize];
                }
            });
        }
        if positions.capacity() > positions.len() * 2 {
            positions.shrink_to_fit();
        }
        self.positions = positions;
    }
    // 只有改写原始顺序时才需要保存摘要，供自动更新与未排序的新查询比较。
    fn materialize(&mut self) {
        self.before_sort
            .get_or_insert_with(|| result_digest(&self.ordered));
        if !self.positions.is_empty() {
            let order = std::mem::take(&mut self.positions);
            self.ordered = ordered_keys(&self.ordered, |i| order[i] as usize);
        }
    }
    fn sort_attributes(
        &mut self,
        pipe: Option<&File>,
        index: &Index,
        bytes: bool,
        desc: bool,
    ) -> io::Result<()> {
        // 日期为正数，大小整体加一以便区分空文件和未知值。
        let rank = |(size, time): (i64, u64)| {
            let n = if bytes {
                if size < 0 {
                    0
                } else {
                    size as u64 + 1
                }
            } else {
                time
            };
            if desc {
                !n
            } else {
                n.wrapping_sub(1)
            }
        };
        let column_index = usize::from(bytes);
        let keys = &self.ordered;
        let indexed = |access: &Access, key: Key| {
            let Some((v, _)) = key.get(index) else {
                return Some(u64::MAX);
            };
            let attr = if key.folder() {
                if bytes {
                    return Some(u64::MAX);
                }
                access.supplemental(key)?
            } else {
                let attr = v.catalog.attrs.get(key.slot as usize);
                if attr.1 != 0 {
                    attr
                } else if !v.catalog.complete {
                    access.supplemental(key)?
                } else {
                    return None;
                }
            };
            Some(rank(attr))
        };
        let current = !self.compiled.1.active()
            && index
                .volumes
                .iter()
                .all(|v| (v.cursor.is_some() || v.scan_access != 0) && v.catalog.complete);
        let projectable = (4096..u32::MAX as usize).contains(&keys.len());
        let folders = bytes && projectable && keys.iter().all(|k| k.folder());
        let cache = current && SortRanks::worthwhile(index, keys.len());
        let rights = self.rights.borrow();
        let column = &rights.numbers[column_index];
        // 小结果可直接排已有整数序号，不为它另建整卷排序表。
        let sparse = column.desc == desc && keys.len() >= 4096 && keys.len() < column.len / 8;
        if folders || cache || (current && sparse) {
            // 二分插回少量缺失项时，同一行可能被比较多次。只在本次排序内复用调用者的核验结果。
            let reads = std::sync::Mutex::new((HashMap::new(), None));
            let access = &*rights;
            let number = |i| {
                let key = keys[position(&self.positions, i)];
                indexed(access, key).unwrap_or_else(|| {
                    // 通常直接读内存。只有需要补读时才持锁模拟调用者，并限制串行 I/O。
                    let mut cached = reads.lock().unwrap();
                    let (values, failure) = &mut *cached;
                    if values.len() > MAX_RANK_ADDITIONS {
                        return values.get(&i).copied().unwrap_or(u64::MAX);
                    }
                    *values.entry(i).or_insert_with(|| {
                        let user = pipe.ok_or_else(invalid).and_then(Caller::enter);
                        match user {
                            Ok(_caller) => key
                                .path(index)
                                .and_then(|p| inspect(&p))
                                .map_or(u64::MAX, rank),
                            Err(e) => {
                                *failure = Some(e);
                                u64::MAX
                            }
                        }
                    })
                })
            };
            let unknown = |i| number(i) == u64::MAX;
            let reverse = (column.desc != desc).then_some(&unknown as &dyn Fn(usize) -> bool);
            let projected = if folders {
                // 目录的索引大小均为未知，保留当前显示顺序，仍按调用者身份复核首屏。
                Some((0..keys.len() as u32).collect())
            } else {
                column.project(
                    index,
                    keys,
                    &self.positions,
                    numeric_additions(keys.len()),
                    reverse,
                    |a, b| number(a).cmp(&number(b)),
                )
            };
            let complete = || -> io::Result<bool> {
                let mut cached = reads.lock().unwrap();
                if let Some(e) = cached.1.take() {
                    return Err(e);
                }
                Ok(cached.0.len() <= MAX_RANK_ADDITIONS)
            };
            // 超过临时补读预算时丢弃整个投影，交给下方分批并行核验。
            if let Some(mut positions) = projected {
                if complete()? {
                    refresh_order(
                        pipe,
                        index,
                        |i| keys[position(&self.positions, i)],
                        &mut self.metadata,
                        &mut positions,
                        |i| (number(i as usize), i as usize),
                        rank,
                    )?;
                    if complete()? {
                        drop(rights);
                        self.apply_positions(positions);
                        return Ok(());
                    }
                }
            }
        }
        drop(rights);
        // 首次按数值排序也只保留行号，切换列时以当前显示顺序决定同值项先后。
        if !projectable {
            self.materialize();
        }
        let keys = &self.ordered;
        let key_at = |i| keys[position(&self.positions, i)];
        let mut rights = self.rights.borrow_mut();
        let Access {
            states, numbers, ..
        } = &mut *rights;
        let extra = if cache {
            numbers[column_index].extra(index, keys, |k| {
                let (d, t, i) = k.access();
                states[d][t].get(i) == (k.revision() << 1) | 1
            })
        } else {
            Vec::new()
        };
        let access = &*rights;
        let input = SortRows {
            keys,
            prior: &self.positions,
            extra: &extra,
        };
        let mut values = vec![0; keys.len() + extra.len()];
        let pending = std::sync::Mutex::new(Vec::new());
        for_blocks(&mut values, |start, part| {
            let mut missing = Vec::new();
            for (offset, item) in part.iter_mut().enumerate() {
                let pos = start + offset;
                let n = indexed(access, input.key(pos)).unwrap_or_else(|| {
                    if pos < keys.len() {
                        missing.push(pos);
                    }
                    u64::MAX
                });
                *item = n;
            }
            if !missing.is_empty() {
                pending.lock().unwrap().extend(missing);
            }
        });
        let pending = pending.into_inner().unwrap();
        for missing in pending.chunks(4096) {
            let todo: Vec<_> = missing.iter().map(|&pos| keys[pos]).collect();
            let reads = parallel(
                pipe.ok_or_else(invalid)?,
                index,
                &todo,
                |_, _, v, row, _| {
                    let file = open_child(&v.path(&row.node).ok_or_else(invalid)?)?;
                    Ok(attributes(&file))
                },
            )?;
            for (&pos, attr) in missing.iter().zip(reads) {
                values[pos] = attr.map_or(u64::MAX, rank);
            }
        }

        let mut order = sort_ranges(display_values(values, &self.positions));
        if cache && pending.len() <= MAX_RANK_ADDITIONS {
            rights.numbers[column_index]
                .remember_numbers(index, input, &order, &pending, desc, bytes);
        }
        drop(rights);
        if !extra.is_empty() {
            order.retain(|&(_, i)| i < keys.len());
        }
        drop(extra);
        refresh_order(
            pipe,
            index,
            key_at,
            &mut self.metadata,
            &mut order,
            |p| p,
            rank,
        )?;
        if projectable {
            let mut positions = vec![0; order.len()];
            for_blocks(&mut positions, |start, part| {
                for (pos, n) in part.iter_mut().zip(&order[start..]) {
                    *pos = n.1 as u32;
                }
            });
            self.apply_positions(positions);
        } else {
            self.ordered = ordered_keys(keys, |i| order[i].1);
        }
        Ok(())
    }
    fn extension(index: &Index, key: Key) -> Option<std::borrow::Cow<'_, str>> {
        let (v, row) = key.get(index)?;
        if key.folder() {
            return Some(std::borrow::Cow::Borrowed(""));
        }
        let name = row.node.name;
        let s = name.get(&v.names);
        let s = memchr::memrchr(b'.', s.as_bytes()).map_or("", |i| &s[i + 1..]);
        Some(if !name.needs_fold() || s.is_ascii() {
            std::borrow::Cow::Borrowed(s)
        } else {
            std::borrow::Cow::Owned(s.chars().flat_map(char::to_lowercase).collect())
        })
    }
    fn kind_order(&self, index: &Index) -> Vec<u32> {
        let (keys, positions) = (&self.ordered, &self.positions);
        let suffix = |i: usize| Self::extension(index, keys[position(positions, i)]);
        // 失效项为 0，空扩展名为 1。NTFS 名称不含零字节，短扩展名用前缀就能确定顺序。
        let mut prefixes = vec![0; self.ordered.len()];
        for_blocks(&mut prefixes, |start, block| {
            for (n, id) in block.iter_mut().enumerate() {
                let Some(s) = Self::extension(index, keys[start + n]) else {
                    continue;
                };
                if s.is_empty() {
                    *id = 1;
                    continue;
                }
                let mut bytes = [0; 8];
                let len = s.len().min(bytes.len());
                bytes[..len].copy_from_slice(&s.as_bytes()[..len]);
                bytes.make_ascii_lowercase();
                *id = u64::from_be_bytes(bytes);
            }
        });
        let mut order = sort_ranges(display_values(prefixes, positions));
        for group in order.chunk_by_mut(|a, b| a.0 == b.0) {
            if group.len() > 1 && group[0].0 > 1 && group[0].0 & 255 != 0 {
                let first = suffix(group[0].1).unwrap();
                if !group[1..]
                    .iter()
                    .all(|p| suffix(p.1).unwrap().eq_ignore_ascii_case(&first))
                {
                    group.sort_by_cached_key(|&(_, i)| suffix(i).unwrap().to_ascii_lowercase());
                }
            }
        }
        order.into_iter().map(|(_, i)| i as u32).collect()
    }
    // 目录排序只需要其父链。大查询按卷记住相同路径的序号，小查询只构造实际用到的路径。
    fn folder_ranks(v: &Volume, selected: Option<&[usize]>) -> Vec<u32> {
        #[derive(Clone)]
        struct Dir {
            label: std::ops::Range<usize>,
            child: usize,
            sibling: usize,
        }
        let root = v.folders.len();
        let mut dirs = vec![
            Dir {
                label: 0..0,
                child: root,
                sibling: root
            };
            root + 1
        ];
        let mut pool = String::new();
        // 沿需要的父链建邻接表，每个名字只写一次。无父节点和环不可从根访问，序号保持 0。
        for mut i in 0..root {
            if selected.is_some_and(|n| n[i] == 0) {
                continue;
            }
            while i != root && dirs[i].label.end == 0 {
                let row = &v.folders[i].node;
                if row.name.len() == 0 {
                    break;
                }
                let name = row.name.get(&v.names);
                let start = pool.len();
                if !row.name.needs_fold() {
                    pool.push_str(name);
                    pool[start..].make_ascii_lowercase();
                } else {
                    pool.push_str(&name.to_lowercase());
                }
                pool.push('\\');
                dirs[i].label = start..pool.len();
                let parent = if row.parent & 0xffff_ffff_ffff == 5 {
                    root
                } else if let Some(&p) = v.dirs.get(&row.parent) {
                    p
                } else {
                    break;
                };
                dirs[i].sibling = std::mem::replace(&mut dirs[parent].child, i);
                i = parent;
            }
        }
        let mut order = vec![0u32; root];
        // 同层的目录名和「目录名 + 反斜杠」分别参与比较。例如 Docs! 排在 Docs 的子项之前。
        // 用栈逆序展开，合并大小写折叠后相同父路径的所有子项，避免构造整条路径。
        let mut pending = vec![("", true, 0usize, root)];
        let mut children = Vec::new();
        let mut rank = 0;
        while let Some(&(text, expand, depth, _)) = pending.last() {
            if !expand {
                rank += 1;
            }
            while let Some(&(s, more, d, i)) = pending.last() {
                if d != depth || expand != more || s != text {
                    break;
                }
                pending.pop();
                if !expand {
                    order[i] = rank;
                    continue;
                }
                let mut child = dirs[i].child;
                while child != root {
                    let dir = &dirs[child];
                    let full = &pool[dir.label.clone()];
                    children.push((&full[..full.len() - 1], false, depth + 1, child));
                    if dir.child != root && depth + 1 < PARENT_LIMIT {
                        children.push((full, true, depth + 1, child));
                    }
                    child = dir.sibling;
                }
            }
            if expand {
                children.sort_unstable_by(|a, b| b.0.cmp(a.0));
                pending.append(&mut children);
            }
        }
        order
    }
    fn folder_order(&self, index: &Index) -> Vec<u32> {
        // 0 表示失效行，1 表示无法构造路径。其余按盘符、根目录和目录序号排列。
        let mut volumes = [None; 26];
        for v in &index.volumes {
            volumes[(v.letter as u8 - b'A') as usize] = Some(v);
        }
        let mut total = 2;
        let mut offsets = [0; 26];
        for v in volumes.into_iter().flatten() {
            let d = (v.letter as u8 - b'A') as usize;
            offsets[d] = total;
            total += 1 + v.folders.len();
        }
        let (keys, positions) = (&self.ordered, &self.positions);
        let ready = volumes.map(|v| v.and_then(|v| v.location_changes.get()?.folder_order.get()));
        // 目录变化会使整卷序号失效。稀疏结果只要求命中卷的序号就绪。
        let sparse = keys.len() < total / 4 && total <= u32::MAX as usize;
        let cached = volumes
            .iter()
            .enumerate()
            .all(|(d, v)| v.is_none() || ready[d].is_some())
            || (sparse && keys.iter().all(|k| ready[k.access().0].is_some()));
        let mut groups = vec![0; keys.len()];
        for_blocks(&mut groups, |start, block| {
            for (n, group) in block.iter_mut().enumerate() {
                let key = keys[start + n];
                let d = key.access().0;
                let Some(v) = volumes[d] else {
                    continue;
                };
                let Some(row) = key.checked_row(v) else {
                    continue;
                };
                let base = offsets[d];
                let parent = row.node.parent;
                *group = if parent & 0xffff_ffff_ffff == 5 {
                    base
                } else if let Some(&slot) = v.dirs.get(&parent) {
                    if cached {
                        let rank = ready[d].unwrap()[slot];
                        if rank == 0 {
                            1
                        } else {
                            base + rank as usize
                        }
                    } else {
                        base + slot + 1
                    }
                } else {
                    1
                };
            }
        });
        let groups = display_values(groups, positions);
        // 稀疏命中且已有目录序号时，按序号和当前行号排序，不再分配整卷目录表。
        if cached && sparse {
            let mut pairs: Vec<_> = groups
                .into_iter()
                .enumerate()
                .map(|(i, n)| ((n as u64) << 32) | (i as u64))
                .collect();
            pairs.sort_unstable();
            return pairs.into_iter().map(|n| n as u32).collect();
        }
        let mut counts = vec![0; total];
        for &id in &groups {
            counts[id] += 1;
        }
        if cached {
            return Self::group_folders(groups, counts, |id| id);
        }
        let mut ranks: Vec<_> = (0..total).collect();
        let mut jobs = Vec::new();
        let mut rest = &mut ranks[2..];
        for v in volumes.into_iter().flatten() {
            let base = offsets[(v.letter as u8 - b'A') as usize];
            let slots = base + 1..base + 1 + v.folders.len();
            let (out, tail) = rest.split_at_mut(v.folders.len() + 1);
            rest = tail;
            let selected = &counts[slots];
            let hits = selected.iter().sum::<usize>();
            if hits == 0 {
                continue;
            }
            jobs.push((v, base, hits, selected, &mut out[1..]));
        }
        run_jobs(jobs.into_iter(), |(v, base, hits, selected, out)| {
            let cache = &v
                .location_changes
                .get_or_init(Default::default)
                .folder_order;
            let partial;
            let order = if let Some(order) = cache.get() {
                order
            } else if hits >= v.folders.len() {
                cache.get_or_init(|| Self::folder_ranks(v, None))
            } else {
                partial = Self::folder_ranks(v, Some(selected));
                &partial
            };
            for (id, &r) in out.iter_mut().zip(order) {
                *id = if r == 0 { 1 } else { base + r as usize };
            }
        });
        // 同一路径可能对应多个目录编号，先合并计数，再按输入顺序写入。
        let mut next = vec![0; total];
        for (n, &id) in counts.into_iter().zip(&ranks) {
            next[id] += n;
        }
        Self::group_folders(groups, next, |id| ranks[id])
    }
    fn group_folders(
        groups: Vec<usize>,
        mut next: Vec<usize>,
        rank: impl Fn(usize) -> usize,
    ) -> Vec<u32> {
        let mut offset = 0;
        for n in &mut next {
            let count = *n;
            *n = offset;
            offset += count;
        }
        let mut sorted = vec![0; groups.len()];
        for (i, id) in groups.into_iter().enumerate() {
            let dest = &mut next[rank(id)];
            sorted[*dest] = i as u32;
            *dest += 1;
        }
        sorted
    }
    fn apply_text_order(&mut self, index: &Index, mut order: Vec<u32>, desc: bool) {
        if desc {
            order.reverse();
        } else {
            let stale = order.partition_point(|&i| {
                self.ordered[position(&self.positions, i as usize)]
                    .get(index)
                    .is_none()
            });
            order.rotate_left(stale);
        }
        self.apply_positions(order);
    }
    fn sort(
        &mut self,
        pipe: Option<&File>,
        index: &Index,
        field: &str,
        desc: bool,
        prepared: Option<&mut NameOrder>,
    ) -> io::Result<()> {
        if self.matched != self.ordered.len() {
            return Err(invalid());
        }
        self.preview = Preview::default();
        // 排序前可能刚回放日志。仅更新仍匹配的原路径，避免把改写过的文件当成失效项排到末尾。
        if !self.compiled.1.active() && self.stamp != stamp(index) {
            // 日志水位变化通常只影响极少数行。按块比较版本，只对有变化的槽位
            // 重新匹配原路径。先收集变动，所有任务成功后再一起更新行和排序表。
            let mut volumes = [None; 26];
            for v in &index.volumes {
                volumes[(v.letter as u8 - b'A') as usize] = Some(v);
            }
            let query = &self.compiled;
            let changes = std::sync::Mutex::new(Vec::new());
            compute(
                workers(),
                self.ordered.chunks(SORT_BLOCK).enumerate(),
                |(n, part)| {
                    let mut updates = Vec::new();
                    for (i, &key) in part.iter().enumerate() {
                        let Some(row) = volumes[key.access().0].and_then(|v| v.row(key.slot))
                        else {
                            continue;
                        };
                        if key.revision() != row.revision {
                            if let Some((current, _)) = key.resolve(index, query) {
                                updates.push((n * SORT_BLOCK + i, current));
                            }
                        }
                    }
                    if !updates.is_empty() {
                        changes.lock().unwrap().extend(updates);
                    }
                },
            )?;
            let mut rights = self.rights.borrow_mut();
            for (i, current) in changes.into_inner().unwrap() {
                rights.forget_numbers(self.ordered[i]);
                self.ordered[i] = current;
            }
        }
        if matches!(field, "Bytes" | "Date") {
            self.sort_attributes(pipe, index, field == "Bytes", desc)?;
            self.refresh = true;
            return Ok(());
        }
        let keys = &self.ordered;
        let projectable = (4096..u32::MAX as usize).contains(&keys.len());
        if projectable && matches!(field, "Kind" | "Folder") {
            // 只合成行号，换列时保留同值项的当前次序，原始结果仍供变更检测使用。
            let order = if field == "Kind" {
                self.kind_order(index)
            } else {
                self.folder_order(index)
            };
            self.apply_text_order(index, order, desc);
            return Ok(());
        }
        if projectable && field == "Name" {
            let at = |i| keys[position(&self.positions, i)];
            let folded = |i| name_of(index, at(i)).chars().flat_map(char::to_lowercase);
            let project = |names: &SortRanks| {
                names.project(
                    index,
                    keys,
                    &self.positions,
                    MAX_RANK_ADDITIONS,
                    None,
                    |a, b| folded(a).cmp(folded(b)),
                )
            };
            let mut cached = None;
            if let Some(order) = prepared {
                if let Some(names) = order.ready() {
                    cached = project(names);
                    // 变动超过增量合并上限时，释放陈旧的全局表。当前查询走原有排序，空闲时补建。
                    if cached.is_none() && names.generation == generations(index) {
                        order.ranks = SortRanks::default();
                    }
                }
            }
            if cached.is_none() {
                cached = project(&self.rights.borrow().names);
            }
            let order = cached.unwrap_or_else(|| {
                self.rights
                    .borrow_mut()
                    .names
                    .name_order(index, keys, &self.positions)
            });
            self.apply_text_order(index, order, desc);
            return Ok(());
        }
        self.materialize();
        match field {
            "Name" => self.ordered.sort_by_cached_key(|&key| {
                name_of(index, key)
                    .chars()
                    .flat_map(char::to_lowercase)
                    .collect::<String>()
            }),
            "Folder" => self.ordered.sort_by_cached_key(|&key| {
                let (v, row) = key.get(index)?;
                Some(
                    v.path(&row.node)
                        .and_then(|p| p.parent().map(|d| d.to_string_lossy().to_lowercase()))
                        .unwrap_or_default(),
                )
            }),
            "Kind" => self.ordered.sort_by_cached_key(|&key| {
                Self::extension(index, key).map(|s| s.to_ascii_lowercase())
            }),
            _ => return Err(invalid()),
        }
        if desc {
            self.ordered.reverse()
        } else {
            // 排序前的日志回放会使少量路径失效。空键统一放末尾，不能占住名称升序的首屏。
            let stale = self.ordered.partition_point(|k| k.get(index).is_none());
            self.ordered.rotate_left(stale);
        }
        Ok(())
    }
}

impl View {
    // 托盘和已退出窗口都不再消费当前结果。保留核验记录，唤醒后仍逐行复核访问权。
    fn release_results(&mut self) {
        self.space = None;
        self.waiting_drives = 0;
        self.query = String::new();
        self.compiled = Query::default();
        self.inspection = Default::default();
        self.recent = Vec::new();
        self.included = Vec::new();
        self.excluded = Vec::new();
        self.ordered = Vec::new();
        self.positions = Vec::new();
        self.preview = Preview::default();
        self.probe = None;
        self.metadata = HashMap::new();
        self.scanned = 0;
        self.matched = 0;
        self.before_sort = None;
        self.incomplete_page = false;
        self.retry_at = None;
        self.transient = true;
    }
}

#[derive(Default)]
pub(super) struct Sessions(Vec<View>, NameOrder);
fn parse(s: &str) -> io::Result<usize> {
    s.parse().map_err(|_| invalid())
}
// 仅在确认客户端退出时回收其排序结果。无法查询进程时仍按会话超时处理。
fn exited(pid: u32) -> bool {
    use windows_sys::Win32::System::Threading::{
        OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
    };
    if pid == 0 {
        return true;
    }
    let raw = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if raw.is_null() {
        return io::Error::last_os_error().raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32);
    }
    let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
    unsafe { WaitForSingleObject(handle.as_raw_handle(), 0) == WAIT_OBJECT_0 }
}
impl Sessions {
    pub(super) fn prepare_names(&mut self, store: &cache::Store, background: bool) -> bool {
        if self.0.is_empty() || store.rebuilding() {
            return false;
        }
        if !background {
            return !self.1.buckets.is_empty()
                || self.1.ranks.generation != generations(store.index());
        }
        let ready = self.1.ready().is_some();
        let pending = self.1.step(store.index());
        if !ready && self.1.ready().is_some() {
            for view in &self.0 {
                view.rights.borrow_mut().names = SortRanks::default();
            }
        }
        pending
    }
    fn shared_access(&self, login: u64, context: &[u8]) -> Option<(Rights, Instant)> {
        self.0
            .iter()
            .filter(|v| {
                v.login == login && v.context == context && v.checked.elapsed() < ACCESS_TTL
            })
            .max_by_key(|v| v.last)
            .map(|v| (Rc::clone(&v.rights), v.checked))
    }
    // 同一登录和权限上下文的其他窗口可能已经重新核验。沿用原起点，不能续期。
    fn reuse_after_expiry(&mut self, i: usize) {
        let view = &self.0[i];
        if view.checked.elapsed() >= ACCESS_TTL {
            if let Some((rights, checked)) = self.shared_access(view.login, &view.context) {
                self.0[i].replace_access(rights, checked);
            }
        }
    }
    fn make_room(&mut self, pid: u32) {
        if self.0.len() < 4 {
            return;
        }
        // 先回收已退出的进程。单个进程连续创建查询时，优先淘汰自己的旧视图，
        // 避免一轮批量查询挤掉其他窗口正在滚动或排序的结果。
        let busy = self.0.iter().filter(|v| v.pid == pid).count() >= 2;
        self.0
            .sort_by_key(|v| (v.pid != 0, busy && v.pid != pid, v.last));
        self.0.remove(0);
    }
    pub(super) fn in_use(&self) -> bool {
        self.0.iter().any(|v| !v.transient && !exited(v.pid))
    }
    fn release(&mut self, i: usize) {
        self.0[i].release_results();
        let rights = &self.0[i].rights;
        // 预热和小查询也持有权限表。只在其他大列表还会使用时保留排序缓存。
        if !self
            .0
            .iter()
            .any(|v| v.ordered.len() >= SORT_BLOCK && Rc::ptr_eq(&v.rights, rights))
        {
            let mut access = rights.borrow_mut();
            access.letters.clear();
            access.names = SortRanks::default();
            access.numbers = Default::default();
        }
    }
    fn retire(&mut self) {
        for i in 0..self.0.len() {
            let v = &mut self.0[i];
            if v.probe
                .as_ref()
                .is_some_and(|p| p.last.elapsed() >= Duration::from_secs(1))
            {
                v.probe = None;
            }
            if v.pid != 0 && exited(v.pid) {
                v.pid = 0;
                self.release(i);
            }
        }
    }
    pub(super) fn expire(&mut self) {
        self.expire_at(Instant::now());
    }
    fn expire_at(&mut self, now: Instant) {
        self.retire();
        // 已退出或收到托盘的空会话只用于复用权限，过期后无需等到分页会话超时。
        self.0.retain_mut(|v| {
            let released = v.transient && v.query.is_empty() && v.ordered.is_empty();
            let expired = now.duration_since(v.checked) >= ACCESS_TTL;
            let idle = now.duration_since(v.last);
            if (released && expired) || idle >= Duration::from_secs(1800) {
                return false;
            }
            // 小会话也可能持有其他窗口建的整卷权限和排序表。仅分离已完成的空闲视图，
            // 保留分页顺序和过期标记，让下次查询重新核验，不清空其他会话仍在使用的表。
            if expired
                && idle >= META_TTL
                && v.scanned == v.ordered.len()
                && v.rights
                    .borrow()
                    .states
                    .iter()
                    .flatten()
                    .any(|s| s.len() != 0)
            {
                v.rights = Default::default();
                v.metadata = HashMap::new();
            }
            true
        })
    }
    pub(super) fn request(
        &mut self,
        pipe: &File,
        store: &mut cache::Store,
        request: &[u8],
    ) -> io::Result<Vec<u8>> {
        let data = std::str::from_utf8(&request[1..]).map_err(|_| invalid())?;
        let mut fields = data.splitn(3, '\n');
        let session = fields.next().ok_or_else(invalid)?;
        if session.len() != 32 || !session.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(invalid());
        }
        let version = parse(fields.next().ok_or_else(invalid)?)? as u64;
        let arg = fields.next().ok_or_else(invalid)?;
        let (pid, login, context) = client(pipe, session)?;
        let op = request[0];
        let start_space = op == 32 && arg.starts_with('[');
        let found = self.0.iter().position(|v| {
            v.pid == pid && v.login == login && v.session == session && v.context == context
        });
        let i = match found {
            Some(i) => i,
            None if op == 9 && arg == "recheck" => return Ok(b"[1]".to_vec()),
            None if op == 5 || op == 9 || start_space => {
                self.retire();
                let mut new = View::new(pid, login, session.to_owned());
                if let Some((rights, checked)) = self.shared_access(login, &context) {
                    // 未准备完就关窗也可复用已核验的槽位。新窗口从头检查版本，跳过有效项。
                    new.replace_access(rights, checked);
                }
                self.0
                    .retain(|v| v.pid != 0 || v.login != login || v.context != context);
                new.context = context;
                self.make_room(pid);
                self.0.push(new);
                self.0.len() - 1
            }
            _ => return Err(io::Error::other("结果已过期，请刷新")),
        };
        let view = &mut self.0[i];
        view.last = Instant::now();
        if op == 9 {
            store.progress()?;
            if arg == "recheck" {
                return view.recheck(pipe, store.index());
            }
            if view.scanned == view.ordered.len() {
                self.reuse_after_expiry(i);
            }
            return self.0[i].prepare(pipe, store.index(), arg == "short");
        }
        if start_space {
            return view.start_space(pipe, store, arg, version);
        }
        if op != 5 && view.version != version {
            return Err(io::Error::other("搜索已变更，请刷新"));
        }
        match op {
            32 if arg.is_empty() => view.next_space(pipe, store),
            5 => {
                view.space = None;
                let (flag, q) = arg.split_once('\n').ok_or_else(invalid)?;
                // 沿用旧窗口的空分页通知，避免在收起时重新匹配或分配候选列表。
                if flag == "page-progress" && q.is_empty() {
                    view.version = version;
                    view.rights.borrow_mut().release_completed(store.index());
                    self.release(i);
                    return Ok(b"[0,1,0]".to_vec());
                }
                view.transient = matches!(flag, "page" | "page-progress");
                let refresh = matches!(flag, "1" | "options-refresh");
                let options;
                let query = if matches!(flag, "options" | "options-refresh" | "options-progress") {
                    // 旧窗口发送三项。新窗口仅在限定位置时附带第四项，旧服务会拒绝而非忽略范围。
                    let (word, excluded, recent, included): (
                        String,
                        Vec<String>,
                        Vec<PathBuf>,
                        Vec<String>,
                    ) = serde_json::from_str(q).or_else(|_| {
                        serde_json::from_str(q)
                            .map(|(word, excluded, recent)| (word, excluded, recent, Vec::new()))
                    })?;
                    if excluded.len() > 8 || recent.len() > 8 || included.len() > 128 {
                        return Err(invalid());
                    }
                    view.included = included;
                    view.excluded = excluded;
                    view.recent = recent;
                    options = word;
                    &options
                } else {
                    view.included.clear();
                    view.excluded.clear();
                    view.recent.clear();
                    q
                };
                let compiled = Query::scoped(query, &view.included)?;
                let progressive = matches!(flag, "progress" | "options-progress" | "page-progress");
                // 窗口尚未看到所有卷就绪。等窗口刷新范围后再执行一次实时检查，避免反复读取正文。
                if progressive && compiled.1.active() {
                    view.waiting_drives = 0;
                    view.version = version;
                    view.ordered = Vec::new();
                    view.positions = Vec::new();
                    view.preview = Preview::default();
                    view.scanned = 0;
                    view.matched = 0;
                    view.inspection = Default::default();
                    return Ok(WAIT_VOLUMES.to_vec());
                }
                let waiting = if refresh {
                    store.refresh_view()?
                } else {
                    store.update_for_query(false, progressive, compiled.property_drives() != 0)?;
                    self.reuse_after_expiry(i);
                    0
                };
                self.0[i].set_query(query, compiled, version, refresh);
                self.0[i].waiting_drives |= waiting;
                self.0[i].start_when_ready(pipe, store)
            }
            6 if view.waiting_drives != 0 => view.start_when_ready(pipe, store),
            11 if view.waiting_drives != 0 => Ok(b"true".to_vec()),
            8 | 33 if view.waiting_drives != 0 => Err(io::Error::other("属性仍在补齐，请稍后排序")),
            6 => view.advance(pipe, store.index()),
            11 => {
                if arg == "progress" {
                    store.progress()?;
                    if store.rebuilding() && !view.compiled.1.active() {
                        return Ok(b"true".to_vec());
                    }
                } else {
                    store.update(false)?;
                }
                // 变动探测会缓存候选项供下次查询复用，不能在属性未齐时生成候选项。
                let drives = view.compiled.property_drives();
                if drives != 0 && !view.compiled.1.active() && !store.properties_ready(drives)? {
                    return Ok(b"true".to_vec());
                }
                Ok(serde_json::to_vec(&view.changed(pipe, store.index())?)?)
            }
            7 => {
                let (a, b) = arg.split_once('\n').ok_or_else(invalid)?;
                let (b, hint) = b
                    .split_once("\nmarks\n")
                    .map_or((b, None), |(n, hint)| (n, Some(hint)));
                let marks = b.strip_suffix("\nmarks");
                let start = parse(a)?;
                let count = parse(marks.unwrap_or(b))?;
                if let Some(hint) = hint {
                    if start != 0
                        || !matches!(hint, "Date:desc" | "Date:asc" | "Bytes:desc" | "Bytes:asc")
                    {
                        return Err(invalid());
                    }
                    view.preview_rows(
                        pipe,
                        store.index(),
                        count,
                        hint.starts_with("Bytes"),
                        hint.ends_with("desc"),
                    )?;
                }
                let highlight = marks.is_some() || hint.is_some();
                view.read_page(pipe, store, start, count, highlight)
            }
            8 | 33 => {
                let (field, order) = arg.split_once('\n').ok_or_else(invalid)?;
                let (order, first) = if op == 33 {
                    let (dir, n) = order.split_once('\n').ok_or_else(invalid)?;
                    let count = parse(n)?;
                    if !matches!(field, "Date" | "Bytes")
                        || !matches!(dir, "asc" | "desc")
                        || !(1..=VIEW_LIMIT).contains(&count)
                        || view.matched < count
                        || view.matched < 2
                    {
                        return Err(invalid());
                    }
                    (dir, count)
                } else {
                    (order, 0)
                };
                view.space = None;
                let start = Instant::now();
                if !store.rebuilding() {
                    store.update(false)?;
                }
                view.sort(
                    Some(pipe),
                    store.index(),
                    field,
                    order == "desc",
                    Some(&mut self.1),
                )?;
                if op == 8 {
                    return Ok(b"true".to_vec());
                }
                // 同一请求内核验末行、读取带高亮的首屏。两页仍分别模拟调用者。
                // 末行失效时返回空页，窗口按原规则向前分批检查，不能在管道内无限回扫。
                let sorted = start.elapsed();
                let tail = view.read_page(pipe, store, view.matched - 1, 1, false)?;
                let checked = start.elapsed() - sorted;
                let mut reply =
                    format!("[{},{},", sorted.as_micros(), checked.as_micros()).into_bytes();
                if tail == b"[null]" {
                    reply.extend_from_slice(b"[]");
                } else {
                    reply.extend(view.read_page(pipe, store, 0, first, true)?);
                }
                reply.push(b']');
                Ok(reply)
            }
            _ => Err(invalid()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn check_chunks_keep_small_directories_together_and_pair_every_result() {
        let mut index = fixture();
        let rows = &mut index.volumes[0].rows;
        rows[1].node.parent = 5 + (1 << 32);
        let first = Key::new(b'C', 0, rows[0].revision);
        let second = Key::new(b'C', 1, rows[1].revision);
        let mut keys = vec![first; 8197];
        keys[130..160].fill(second);
        let mut values = vec![None; keys.len()];
        let mut chunks = check_chunks(&index, &keys, &mut values, 16).peekable();
        assert_eq!(chunks.peek().unwrap().0.len(), 130);
        for (part, out) in chunks {
            assert_eq!(part.len(), out.len());
            assert!((1..=141).contains(&part.len()));
            for (&k, value) in part.iter().zip(out) {
                *value = Some(k);
            }
        }
        assert!(values.iter().copied().eq(keys.iter().copied().map(Some)));
        keys.iter_mut().step_by(2).for_each(|k| *k = second);
        let (part, _) = check_chunks(&index, &keys, &mut values, 16).next().unwrap();
        assert_eq!(part.len(), 36);
        // 剩余任务少时，短目录只领一次，超长目录仍可并行，最后一项不能漏掉。
        let mut tail = [first; 32];
        tail[5..7].fill(second);
        tail[31] = second;
        let lengths: Vec<_> = check_chunks(&index, &tail, &mut values[..32], 8)
            .map(|(part, _)| part.len())
            .collect();
        assert_eq!(lengths, [5, 2, 16, 8, 1]);
    }
    #[test]
    fn access_batches_bound_scattered_directories_and_keep_small_pages() {
        let fill = |limit, separate: bool, alternate: bool| {
            let mut batch = CheckBatch::new(limit, limit);
            for i in 0..limit {
                if batch.full() {
                    break;
                }
                let drive = if alternate && i % 2 == 1 { b'D' } else { b'C' };
                batch.push(
                    Key::new(drive, i as u32, 1),
                    if separate { i as u64 } else { 5 },
                );
            }
            assert!(batch.full());
            batch.keys.len()
        };
        for size in [32, 64, 256, 512, 1024] {
            assert_eq!(fill(size, true, false), size);
        }
        let dense = fill(CheckBatch::MAX, false, false);
        assert!(dense > 8192 && dense <= CheckBatch::MAX);
        assert_eq!(fill(CheckBatch::MAX, true, false), CheckBatch::PARALLEL);
        assert_eq!(fill(CheckBatch::MAX, false, true), CheckBatch::PARALLEL);
    }

    #[test]
    #[ignore = "只读抽查本机卷，按文件编号和路径复核快速权限结果"]
    fn live_access_equivalence() -> io::Result<()> {
        let root = std::env::var_os("ZZ_SNAPSHOT_CHECK").ok_or_else(invalid)?;
        check_access_equivalence(|letter| {
            let bytes = fs::read(PathBuf::from(&root).join(format!("{letter}.idx")))?;
            Volume::decode(letter, u32::from_le_bytes(number(&bytes, 8)?), &bytes)
        })
    }

    #[test]
    #[ignore = "只读抽查普通扫描卷，核对相对名称与完整路径的访问结果及属性"]
    fn live_scan_access_equivalence() -> io::Result<()> {
        check_access_equivalence(|letter| Ok(Volume::scan(letter, String::new())))
    }

    fn check_access_equivalence(load: impl Fn(char) -> io::Result<Volume>) -> io::Result<()> {
        let mut total = 0;
        let mut mismatches = 0;
        for letter in ['C', 'D'] {
            let v = load(letter)?;
            for (mask, items) in [(0, &v.rows), (FOLDER, &v.folders)] {
                let mut buf = Vec::new();
                for (slot, row) in items.iter().enumerate() {
                    let name = row.node.name.get(&v.names);
                    if slot % 31 != 0 && !name.contains('5') && !name.ends_with(".exe") {
                        continue;
                    }
                    let Some(path) = v.path(&row.node) else {
                        continue;
                    };
                    let Ok(parent) = open_parent(path.parent().unwrap()) else {
                        continue;
                    };
                    let k = Key::new(letter as u8, mask | slot as u32, row.revision);
                    let checked = verify_one(&parent, &mut buf, &v, row, k);
                    let direct = open_child(&path);
                    total += 1;
                    if checked.is_ok() != direct.is_ok()
                        || (v.cursor.is_none()
                            && checked.ok() != direct.as_ref().ok().map(attributes))
                    {
                        mismatches += 1;
                        println!(
                            "diff drive={letter} folder={} length={} suffix={} error={:?}",
                            mask != 0,
                            path.as_os_str().len(),
                            name.ends_with(['.', ' ']),
                            direct.err().and_then(|e| e.raw_os_error())
                        );
                    }
                }
            }
        }
        println!("checked={total}, mismatches={mismatches}");
        assert!(total > 0);
        assert_eq!(mismatches, 0);
        Ok(())
    }
    #[test]
    fn relative_name_preserves_utf16_and_rejects_ambiguous_paths() {
        let mut buffer = Vec::new();
        for name in ["索引-😀.txt", "a", "A file.zip", "é", "目录.1", "短"] {
            let len = relative_name(name, &mut buffer).unwrap();
            assert_eq!(buffer, name.encode_utf16().collect::<Vec<_>>());
            assert_eq!(len as usize, buffer.len() * 2);
        }
        for name in ["", ".", "..", "a\\b", "子/项", "x:y", "a\0b", "尾.", "尾 "] {
            assert_eq!(relative_name(name, &mut buffer), None);
        }
        assert_eq!(relative_name(&"a".repeat(32768), &mut buffer), None);
    }
    #[test]
    fn relative_reads_match_full_paths() -> io::Result<()> {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let parent = open_parent(&root)?;
        let mut buffer = Vec::new();
        if stat_api().is_some() {
            for leaf in ["View.rs", "Cargo.toml"] {
                let direct = open_child(&root.join(leaf))?;
                let stat = stat_relative(&parent, leaf, &mut buffer).ok_or_else(invalid)?;
                assert_eq!(
                    attributes(&direct),
                    (stat.EndOfFile, stat.LastWriteTime as u64)
                );
            }
        }
        for leaf in [
            "",
            ".",
            "..",
            "../README.md",
            "a\\b",
            "C:",
            "x\0",
            "name.",
            "name ",
            "不存在-❄-ZZ9.txt",
        ] {
            assert!(stat_relative(&parent, leaf, &mut buffer).is_none());
        }
        Ok(())
    }
    #[test]
    #[ignore = "只读同一份卷快照，逐行核对并行匹配和五列排序"]
    fn snapshot_order_matches_serial_reference() -> io::Result<()> {
        let root = std::env::var_os("ZZ_SNAPSHOT_CHECK").ok_or_else(invalid)?;
        let mut index = Index {
            volumes: Vec::new(),
            last: Instant::now(),
        };
        for letter in ['C', 'D'] {
            let bytes = fs::read(PathBuf::from(&root).join(format!("{letter}.idx")))?;
            let serial = u32::from_le_bytes(number(&bytes, 8)?);
            index.volumes.push(Volume::decode(letter, serial, &bytes)?);
        }
        // 两条路径都只比较有快照属性的文件，避免磁盘更新导致分页位置变化。
        let query = Query::new("file:a")?;
        let mut buckets: [Vec<Key>; RANKS] = Default::default();
        for v in &index.volumes {
            let mut scan = query.scan(v, false);
            for (i, row) in v.rows.iter().enumerate() {
                if v.catalog.attrs.get(i).1 != 0 {
                    if let Some(rank) = scan.rank(&row.node, i) {
                        buckets[rank].push(Key::new(v.letter as u8, i as u32, row.revision));
                    }
                }
            }
        }
        let mut expected: Vec<_> = buckets.into_iter().flatten().collect();
        let attrs = |key: Key| {
            key.get(&index)
                .unwrap()
                .0
                .catalog
                .attrs
                .get(key.slot as usize)
        };
        let mut view = View::new(1, 2, "snapshot".into());
        // 固定卷上逐行核对不用缓存、首次填充和再次命中，覆盖跨段边界及卷间切换。
        let mut letters = Vec::new();
        assert!(!expected.is_empty());
        for pass in 0..3 {
            view.ordered = index.filter_candidates(
                &query,
                (pass != 0).then_some(&mut letters),
                workers(),
                view.ordered,
                |v, pos, rev| Key::new(v.letter as u8, pos as u32, rev),
                |key| attrs(key).1 != 0,
            )?;
            assert!(view.ordered == expected, "匹配轮次 {pass}");
        }
        view.matched = view.ordered.len();
        println!("matched={}", view.matched);
        let mut names = NameOrder::default();
        let start = Instant::now();
        let mut batches = Vec::new();
        let mut largest = 0;
        loop {
            let batch = Instant::now();
            let pending = names.step(&index);
            batches.push(batch.elapsed());
            if names.todo.is_empty() && largest == 0 {
                largest = names.buckets.iter().map(Vec::len).max().unwrap_or(0);
            }
            if !pending {
                break;
            }
        }
        let elapsed = start.elapsed();
        batches.sort_unstable();
        let ranks = names.ready().unwrap();
        let slots: usize = index
            .volumes
            .iter()
            .map(|v| v.rows.len() + v.folders.len())
            .sum();
        println!(
            "names={elapsed:?} steps={} p95={:?} max={:?} slots={slots} largest={largest} ties={}",
            batches.len(),
            batches[batches.len() * 95 / 100],
            batches.last().unwrap(),
            ranks.ties.groups(0, ranks.len).count()
        );
        for (pass, (field, desc)) in [
            ("Name", false),
            ("Date", true),
            ("Bytes", false),
            ("Name", false),
            ("Date", false),
            ("Bytes", true),
            ("Name", false),
            ("Kind", false),
            ("Folder", true),
            ("Kind", true),
            ("Folder", false),
        ]
        .into_iter()
        .enumerate()
        {
            match field {
                "Folder" | "Kind" => reference_text_order(&index, &mut expected, field, desc),
                "Name" => expected.sort_by_cached_key(|&k| {
                    name_of(&index, k)
                        .chars()
                        .flat_map(char::to_lowercase)
                        .collect::<String>()
                }),
                "Date" => expected.sort_by_cached_key(|&k| {
                    let t = attrs(k).1;
                    if desc {
                        !t
                    } else {
                        t
                    }
                }),
                _ => expected.sort_by_cached_key(|&k| {
                    let n = attrs(k).0;
                    (n < 0, if desc { !n } else { n })
                }),
            }
            let prepared = (pass == 6).then_some(&mut names);
            if pass == 6 {
                view.rights.borrow_mut().names = SortRanks::default();
            }
            let started = Instant::now();
            view.sort(None, &index, field, desc, prepared)?;
            println!("field={field} desc={desc} elapsed={:?}", started.elapsed());
            if pass == 6 {
                assert!(names.ready().is_some());
                assert_eq!(view.rights.borrow().names.len, 0);
                assert_eq!(view.positions.len(), expected.len());
            }
            for (i, key) in expected.iter().enumerate() {
                assert!(
                    view.ordered[position(&view.positions, i)] == *key,
                    "{field} {desc} row {i}"
                );
            }
        }
        Ok(())
    }
    #[test]
    fn parallel_order_matches_stable_sort_and_tracks_tail_changes() -> io::Result<()> {
        let mut index = fixture();
        let v = &mut index.volumes[0];
        for i in 0..(SORT_BLOCK * 2 + 11) {
            v.put_name(Some(100 + i as u64), 5, "same-name");
        }
        // 时间列有大量小分组，大小列混合一个超大组和多个普通分组。
        v.catalog.attrs = (0..v.rows.len())
            .map(|i| {
                let size = if i % 4 == 1 { 0 } else { i * 23 % 503 + 1 };
                (size as i64, (i * 71 % 25_013 + 1) as u64)
            })
            .collect();
        v.catalog.complete = true;
        v.put_dir(
            9,
            Node {
                parent: 5,
                name: "sub".into(),
            },
        );
        let folder = Key::new(b'C', FOLDER, v.folders[0].revision);
        let mut view = View::new(1, 2, "sort".into());
        view.ordered = v
            .rows
            .iter()
            .enumerate()
            .rev()
            .map(|(i, row)| Key::new(b'C', i as u32, row.revision))
            .collect();
        view.ordered.push(folder);
        let mut time = 78;
        {
            let mut rights = view.rights.borrow_mut();
            rights.states[2][0].resize(v.rows.len());
            rights.states[2][1].resize(1);
            rights.record(folder, Ok((-1, time)), false);
        }
        view.matched = view.ordered.len();
        let mut expected = view.ordered.clone();
        let initial = expected.clone();
        let before = result_digest(&expected);
        let last = expected.len() - 1;
        expected.swap(last, last - 1);
        assert_ne!(before, result_digest(&expected));
        expected.swap(last, last - 1);
        // 列切换之间保留上一列的同值顺序，过期行在两个方向都排到末尾。
        index.volumes[0].put_name(Some(102), 5, "replaced");
        for (pass, (field, desc)) in [
            ("Date", true),
            ("Bytes", false),
            ("Date", false),
            ("Bytes", true),
            ("Date", true),
            ("Bytes", false),
        ]
        .into_iter()
        .enumerate()
        {
            if pass == 2 {
                // 子集复用两个方向的序号。一次改写和目录时间重验不应触发全表重排。
                let v = &mut index.volumes[0];
                v.rows[1].revision = new_revision();
                v.catalog.attrs.set(1, (0, 2000));
                let updated = Key::new(b'C', 1, v.rows[1].revision);
                time = 2001;
                let mut rights = view.rights.borrow_mut();
                assert!(rights.numbers.iter().all(|c| c.len == expected.len()));
                let [date, bytes] = &rights.numbers;
                assert!(date.ties.groups(0, date.len).count() > 8192);
                assert!(bytes.ties.groups(0, bytes.len).next().unwrap().len() > 16_384);
                rights.record(updated, Ok(v.catalog.attrs.get(1)), false);
                rights.record(folder, Ok((-1, time)), false);
                expected.retain(|k| k.slot % 3 != 0);
                *expected.iter_mut().find(|k| k.slot == 1).unwrap() = updated;
                view.ordered.clone_from(&expected);
                view.positions.clear();
                view.matched = expected.len();
                view.before_sort = None;
            }
            expected.sort_by_key(|k| {
                let Some((v, _)) = k.get(&index) else {
                    return u64::MAX;
                };
                let (size, time) = if k.folder() {
                    if field == "Bytes" {
                        return u64::MAX;
                    }
                    (-1, time)
                } else {
                    v.catalog.attrs.get(k.slot as usize)
                };
                let n = if field == "Date" {
                    time
                } else {
                    size as u64 + 1
                };
                if desc {
                    !n
                } else {
                    n - 1
                }
            });
            view.sort(None, &index, field, desc, None)?;
            if pass < 2 {
                assert_eq!(view.before_sort, None);
                assert_eq!(view.positions.len(), expected.len());
                assert!(view.ordered == initial);
                assert_eq!(result_digest(&view.ordered), before);
            } else {
                assert!(view
                    .rights
                    .borrow()
                    .numbers
                    .iter()
                    .all(|c| c.ranks[2][0].get(1) == Some(0)));
            }
            assert!(expected
                .iter()
                .enumerate()
                .all(|(i, key)| view.ordered[position(&view.positions, i)] == *key));
            if pass == 1 {
                view.materialize();
                assert_eq!(view.before_sort, Some(before));
                assert!(view.positions.is_empty());
                assert!(view.ordered == expected);
            }
        }
        Ok(())
    }
    fn fixture() -> Index {
        let mut v = Volume {
            letter: 'C',
            cursor: Some((2, 3)),
            ..Default::default()
        };
        for (i, name) in ["abc52.txt", "52", "52.dat", "unrelated"]
            .into_iter()
            .enumerate()
        {
            v.put(
                Some(10 + i as u64),
                Node {
                    parent: 5,
                    name: name.into(),
                },
            );
        }
        Index {
            volumes: vec![v],
            last: Instant::now(),
        }
    }
    // 用逐行构造的完整小写排序键作独立对照，不依赖目录序号或压缩前缀。
    fn reference_text_order(index: &Index, keys: &mut [Key], column: &str, desc: bool) {
        keys.sort_by_cached_key(|&key| {
            let Some((v, row)) = key.get(index) else {
                return (!desc, String::new());
            };
            let text = if column == "Folder" {
                v.path(&row.node)
                    .and_then(|p| p.parent().map(|d| d.to_string_lossy().to_lowercase()))
                    .unwrap_or_default()
            } else if key.folder() {
                String::new()
            } else {
                row.node
                    .name
                    .get(&v.names)
                    .rsplit_once('.')
                    .map_or("", |(_, s)| s)
                    .chars()
                    .flat_map(char::to_lowercase)
                    .collect()
            };
            (desc, text)
        });
        if desc {
            keys.reverse();
        }
    }
    #[test]
    fn folder_order_obeys_path_depth_for_full_and_sparse_results() {
        let mut v = Volume {
            letter: 'C',
            ..Default::default()
        };
        let mut parent = 5;
        for id in 100..100 + 16385 {
            v.put_dir_name(id, parent, "a");
            parent = id;
        }
        let mut selected = vec![0; v.folders.len()];
        selected[16383] = 1;
        selected[16384] = 1;
        for ranks in [
            View::folder_ranks(&v, None),
            View::folder_ranks(&v, Some(&selected)),
        ] {
            for (i, row) in v.folders.iter().enumerate().skip(16383) {
                let file = Entry {
                    parent: 100 + i as u64,
                    name: row.node.name,
                };
                assert_eq!(ranks[i] != 0, v.path(&file).is_some(), "{}", i + 1);
            }
            assert!(ranks[16383] > 0);
            assert_eq!(ranks[16384], 0);
        }
    }
    #[test]
    fn folder_and_kind_orders_match_stable_text_keys_after_changes() -> io::Result<()> {
        let mut index = fixture();
        let mut other = fixture().volumes.pop().unwrap();
        other.letter = 'D';
        index.volumes.insert(0, other);
        let mut view = View::new(1, 2, "text".into());
        for v in &mut index.volumes {
            v.put_dir_name(21, 5, "目录");
            v.put_dir_name(22, 21, "Shared");
            v.put_dir_name(23, 21, "sHARED");
            v.put_dir_name(24, 5, "目录!");
            v.put_dir_name(25, 999, "missing");
            v.put_dir_name(26, 22, "inside");
            v.put_dir_name(27, 23, "Earlier");
            v.put_dir_name(28, 23, "Inside");
            v.put_dir_name(29, 21, "shared!");
            v.put_dir_name(30, 21, "sharedA");
            v.put_dir_name(31, 21, "ΟΣ");
            v.put_dir_name(32, 21, "Ος");
            v.put_dir_name(33, 34, "cycle");
            v.put_dir_name(34, 33, "loop");
            if v.letter == 'D' {
                // 命中目录稀疏的卷只计算本次用到的父链。
                for i in 0..3000 {
                    v.put_dir_name(100 + i, 5, "other");
                }
            }
            let parents = [
                5,
                21,
                23,
                22,
                25,
                24,
                999,
                (17 << 48) | 5,
                26,
                27,
                28,
                29,
                30,
                31,
                32,
                33,
            ];
            let names = [
                "file",
                "a.",
                "b.Js",
                "c.JS",
                "z.abcdefGh",
                "x.ABCDEFGHa",
                "n.abcdefghB",
                "a.b.İΣ",
                ".x",
                "变.中文中文",
                "k.中文中A",
            ];
            for i in 0..2400 {
                v.put_name(None, parents[i % parents.len()], names[i % names.len()]);
            }
            for (i, row) in v.rows.iter().enumerate() {
                view.ordered
                    .push(Key::new(v.letter as u8, i as u32, row.revision));
            }
            view.ordered
                .push(Key::new(v.letter as u8, FOLDER | 1, v.folders[1].revision));
            v.rows[0].revision = new_revision();
        }
        view.matched = view.ordered.len();
        view.positions = (0..view.matched as u32).rev().collect();
        let mut expected: Vec<_> = view.ordered.iter().copied().rev().collect();
        for pass in 0..4 {
            if pass == 1 {
                index.volumes[1].put_dir_name(21, 5, "Moved");
            } else if pass == 2 {
                // C 盘序号已就绪，D 盘只有部分目录。单盘稀疏结果也要保留同值次序。
                let mut few = View::new(1, 2, "few".into());
                few.ordered = view
                    .ordered
                    .iter()
                    .copied()
                    .filter(|k| k.drive() == b'C')
                    .take(128)
                    .collect();
                few.positions = (0..few.ordered.len() as u32).rev().collect();
                let mut sorted: Vec<_> = few.ordered.iter().rev().copied().collect();
                reference_text_order(&index, &mut sorted, "Folder", false);
                few.apply_text_order(&index, few.folder_order(&index), false);
                assert!((0..few.ordered.len())
                    .map(|i| few.ordered[position(&few.positions, i)])
                    .eq(sorted));
                // 再验证所有卷都有完整序号时的跨盘排序。
                let d = &index.volumes[0];
                d.location_changes
                    .get_or_init(Default::default)
                    .folder_order
                    .get_or_init(|| View::folder_ranks(d, None));
            } else if pass == 3 {
                expected.truncate(128);
                view.materialize();
                view.ordered.truncate(128);
                view.matched = 128;
            }
            view.stamp = stamp(&index);
            for (column, desc) in [
                ("Folder", false),
                ("Kind", true),
                ("Folder", true),
                ("Kind", false),
            ] {
                reference_text_order(&index, &mut expected, column, desc);
                view.sort(None, &index, column, desc, None)?;
                assert!(
                    (0..view.ordered.len())
                        .map(|i| view.ordered[position(&view.positions, i)])
                        .eq(expected.iter().copied()),
                    "pass={pass} column={column} desc={desc}"
                );
            }
        }
        Ok(())
    }
    #[test]
    fn folder_sizes_keep_the_last_order_including_stale_rows() -> io::Result<()> {
        let mut index = fixture();
        let v = &mut index.volumes[0];
        v.catalog.complete = true;
        v.catalog.attrs.set(0, (0, 100));
        let file = Key::new(b'C', 0, v.rows[0].revision);
        for i in 0..4097 {
            v.put_dir_name(100 + i, 5, "dir");
        }
        let mut view = View::new(1, 2, "folder".into());
        view.ordered = v
            .folders
            .iter()
            .enumerate()
            .map(|(i, row)| Key::new(b'C', FOLDER | i as u32, row.revision))
            .collect();
        v.folders[5].revision = new_revision();
        view.stamp = stamp(&index);
        view.matched = view.ordered.len();
        let previous: Vec<_> = (0..view.matched as u32).rev().collect();
        view.positions = previous.clone();
        view.metadata.insert(
            view.ordered[5].revision(),
            Metadata {
                at: Instant::now(),
                size: 12,
                modified: 100,
            },
        );
        for desc in [true, false] {
            view.sort(None, &index, "Bytes", desc, None)?;
            assert_eq!(view.positions, previous);
            assert!(view.metadata.is_empty());
        }
        // 混入一个空文件后，两个方向都应让已知大小排在所有目录之前。
        view.ordered[0] = file;
        let mut expected = previous;
        expected.rotate_right(1);
        for desc in [false, true] {
            view.sort(None, &index, "Bytes", desc, None)?;
            assert_eq!(view.positions, expected);
        }
        Ok(())
    }

    #[test]
    fn partial_numeric_ranks_reinsert_fresh_values_and_keep_ties() {
        let index = fixture();
        let keys: Vec<_> = index.volumes[0]
            .rows
            .iter()
            .enumerate()
            .map(|(i, r)| Key::new(b'C', i as u32, r.revision))
            .collect();
        let mut ranks = SortRanks::default();
        let order = [(5, 0), (10, 1), (10, 2), (20, 3)];
        ranks.remember_numbers(&index, SortRows::plain(&keys), &order, &[0], false, false);
        assert_eq!(ranks.ranks[2][0].get(0), Some(0));
        assert_ne!(ranks.ranks[2][0].get(1), Some(0));
        for (fresh, expected) in [(30, [1, 2, 3, 0]), (10, [0, 1, 2, 3]), (15, [1, 2, 0, 3])] {
            let values = [fresh, 10, 10, 20];
            let result = ranks.project(
                &index,
                &keys,
                &[],
                numeric_additions(keys.len()),
                None,
                |a, b| values[a].cmp(&values[b]),
            );
            assert_eq!(result.unwrap(), expected);
        }
    }
    #[test]
    fn projection_switches_volumes_and_types_and_rechecks_stale_slots() {
        let mut index = fixture();
        let mut other = fixture().volumes.remove(0);
        other.letter = 'D';
        index.volumes.push(other);
        for v in &mut index.volumes {
            v.put_dir_name(20, 5, "folder");
        }
        let mut keys = Vec::new();
        for slot in [0, FOLDER, 1, 2] {
            for v in &index.volumes {
                keys.push(Key::new(
                    v.letter as u8,
                    slot,
                    v.row(slot).unwrap().revision,
                ));
            }
        }
        let mut values = vec![6, 1, 4, 2, 4, 1, 3, 4];
        let mut order: Vec<_> = values.iter().copied().zip(0..).collect();
        order.sort_unstable();
        let mut ranks = SortRanks::default();
        ranks.remember_numbers(&index, SortRows::plain(&keys), &order, &[], false, false);
        // 同一次投影交替读取三字节、四字节和已撤下卷的空表。
        let mut full = RankSlots::new(4, 1 << 24);
        for i in 0..4 {
            full.set(i, ranks.ranks[3][0].get(i).unwrap());
        }
        ranks.ranks[3][0] = full;
        index.volumes[0].rows[0].attributes_changed();
        values[0] = 1;
        keys.push(Key::new(b'Z', 0, 1));
        values.push(3);
        let prior = [2, 6, 8, 1, 7, 3, 5, 4, 0];
        let value = |i: usize| values[prior[i] as usize];
        let cmp = |a, b| value(a).cmp(&value(b));
        assert!(ranks.project(&index, &keys, &prior, 1, None, cmp).is_none());
        let mut expected: Vec<_> = (0..keys.len() as u32).collect();
        expected.sort_by_key(|&i| value(i as usize));
        assert_eq!(
            ranks.project(&index, &keys, &prior, 2, None, cmp),
            Some(expected)
        );
    }
    #[test]
    fn parallel_insertions_share_gaps_and_preserve_display_order() {
        // 同一缺口内有不同键，同一键分散在多个工作块，未知值始终排在最后。
        let n = 8192u32;
        let values: Vec<_> = (0..n)
            .map(|i| if i % 11 == 0 { u32::MAX } else { (i * 17) % 31 })
            .collect();
        for desc in [false, true] {
            let key = |i: u32| {
                let x = values[i as usize];
                if desc && x != u32::MAX {
                    !x - 1
                } else {
                    x
                }
            };
            let mut expected: Vec<_> = (0..n).collect();
            expected.sort_by_key(|&i| key(i));
            for stride in [1, 2, 31, 101] {
                let (mut missing, order): (Vec<_>, Vec<_>) =
                    expected.iter().copied().partition(|i| i % stride == 0);
                missing.reverse();
                let actual = SortRanks::merge_added(order, missing, |a, b| {
                    key(a as u32).cmp(&key(b as u32))
                });
                assert_eq!(actual, expected, "{desc} {stride}");
            }
        }
    }
    #[test]
    fn bulk_numeric_reinsert_preserves_ties_and_falls_back_above_limit() {
        let mut index = fixture();
        let v = &mut index.volumes[0];
        for i in 0..131_072 {
            v.put_name(Some(100 + i), 5, "item");
        }
        let keys: Vec<_> = v
            .rows
            .iter()
            .enumerate()
            .map(|(i, r)| Key::new(b'C', i as u32, r.revision))
            .collect();
        let limit = numeric_additions(keys.len());
        assert_eq!(limit, 1024);
        let mut values: Vec<_> = (0..keys.len()).map(|i| (i % 19) as u64).collect();
        let mut order: Vec<_> = values.iter().copied().zip(0..).collect();
        order.sort_unstable();
        let mut ranks = SortRanks::default();
        ranks.remember_numbers(&index, SortRows::plain(&keys), &order, &[], false, false);
        for i in 0..limit {
            let pos = i * 127;
            ranks.forget(keys[pos]);
            values[pos] = (i % 13) as u64;
        }
        let mut expected: Vec<_> = (0..keys.len() as u32).collect();
        expected.sort_by_key(|&i| values[i as usize]);
        let cmp = |a: usize, b: usize| values[a].cmp(&values[b]);
        assert_eq!(
            ranks.project(&index, &keys, &[], limit, None, cmp).unwrap(),
            expected
        );
        ranks.forget(keys[1]);
        assert!(ranks
            .project(&index, &keys, &[], limit, None, cmp)
            .is_none());
    }
    #[test]
    fn scan_access_requires_continuous_notifications_and_matching_revisions() -> io::Result<()> {
        let mut index = fixture();
        let volume = &mut index.volumes[0];
        volume.cursor = None;
        volume.scan_access = new_revision();
        let mut view = View::new(1, 2, "scan".into());
        view.begin(&index, "file:", 1, false)?;
        let keys = view.ordered.clone();
        assert_eq!(keys.len(), 4);
        for (i, key) in keys.iter().enumerate() {
            view.set_state(*key, (key.revision() << 1) | u64::from(i != 1));
        }
        view.begin(&index, "file:52", 2, false)?;
        assert_eq!(view.matched, 2);
        assert!(!view.ordered.contains(&keys[1]));
        index.volumes[0].rows[0].revision = new_revision();
        let pending = view.begin(&index, "file:52", 3, false)?;
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].revision(), index.volumes[0].rows[0].revision);
        let before = stamp(&index);
        index.volumes[0].scan_access = new_revision();
        assert_ne!(stamp(&index), before);
        assert_eq!(view.begin(&index, "file:", 4, false)?.len(), 4);
        for key in &view.ordered {
            view.set_state(*key, (key.revision() << 1) | 1);
        }
        assert_eq!(view.begin(&index, "file:", 5, true)?.len(), 4);
        index.volumes[0].scan_access = 0;
        for version in 6..=7 {
            for key in &view.ordered {
                view.set_state(*key, (key.revision() << 1) | 1);
            }
            assert_eq!(view.begin(&index, "file:", version, false)?.len(), 4);
        }
        Ok(())
    }
    #[test]
    fn compact_states_keep_high_revisions_and_clear_reused_slots() {
        let mut states = AccessStates::default();
        states.resize(2);
        states.set(0, u32::MAX as u64);
        assert_eq!(states.high.blocks.capacity(), 0);
        let wide = (1u64 << 56) | 7;
        states.set(1, wide);
        assert_eq!(states.get(0), u32::MAX as u64);
        assert_eq!(states.get(1), wide);
        states.resize(3);
        assert_eq!(states.get(2), 0);
        states.set(1, 7);
        assert_eq!(states.get(1), 7);
        states.set(1, wide);
        states.resize(1);
        states.resize(2);
        assert_eq!(states.get(1), 0);
    }
    #[test]
    fn rank_width_keeps_the_last_position() {
        for max in [0xff_ffff, 0x100_0000, u32::MAX] {
            let mut slots = RankSlots::new(3, max as usize);
            slots.set(1, max);
            assert_eq!(slots.get(0), Some(0));
            assert_eq!(slots.get(1), Some(max));
            assert_eq!(slots.get(2), Some(0));
            assert_eq!(slots.get(3), None);
            let mut table = SortRanks::default();
            table.ranks[2][0] = slots;
            table.ranks[2][1] = RankSlots::new(1, max as usize);
            table.ranks[3][0] = RankSlots::new(2, max as usize);
            let keys = [
                Key::new(b'C', 2, 1),
                Key::new(b'C', 0, 2),
                Key::new(b'C', FOLDER, 3),
                Key::new(b'D', 1, 4),
                Key::new(b'F', 9, 5),
                Key::new(b'C', 1, 6),
            ];
            let values = [max, 4, 3, 2, 0, 1].map(std::sync::atomic::AtomicU32::new);
            table.assign(&keys, &values);
            assert_eq!(table.ranks[2][0].get(2), Some(max));
            assert_eq!(table.ranks[2][0].get(0), Some(4));
            assert_eq!(table.ranks[2][1].get(0), Some(3));
            assert_eq!(table.ranks[3][0].get(1), Some(2));
            assert_eq!(table.ranks[2][0].get(1), Some(1));
        }
    }
    #[test]
    fn page_rechecks_attributes_without_following_reused_slots() -> io::Result<()> {
        let mut index = fixture();
        let mut view = View::new(1, 2, "page".into());
        index.volumes[0].catalog.attrs.set(0, (12, 1));
        view.begin(&index, "file:abc52", 1, false)?;
        let old = view.ordered[0];
        view.set_state(old, (old.revision() << 1) | 1);
        let update = |v: &mut Volume, size| {
            v.remember(
                10,
                Node {
                    parent: 5,
                    name: "abc52.txt".into(),
                },
                (size, 2),
            );
        };
        update(&mut index.volumes[0], 20);
        update(&mut index.volumes[0], 30);
        let (current, _) = old.resolve(&index, &view.compiled).unwrap();
        assert!(old.get(&index).is_none());
        assert_eq!(current.revision(), index.volumes[0].rows[0].revision);
        assert_ne!(view.state(current) >> 1, current.revision());
        assert!(old.resolve(&index, &Query::new("size:12")?).is_none());
        assert!(old.resolve(&index, &Query::new("size:30")?).is_some());
        assert!(old.resolve(&index, &Query::new("content:test")?).is_none());
        view.matched = view.ordered.len();
        view.sort(None, &index, "Name", false, None)?;
        assert!(view.ordered[0] == current);
        let v = &mut index.volumes[0];
        v.unlink(10, 0);
        v.put_name(Some(99), 5, "abc52.txt");
        assert_eq!(v.slots.get(99), Some(0));
        assert!(old.resolve(&index, &view.compiled).is_none());
        Ok(())
    }
    #[test]
    fn displaced_file_requires_original_path_and_current_attributes() -> io::Result<()> {
        let mut index = fixture();
        let mut view = View::new(1, 2, "page".into());
        view.begin(&index, "file:abc52", 1, false)?;
        let old = view.ordered[0];
        let v = &mut index.volumes[0];
        v.unlink(10, 0);
        v.put_name(Some(98), 5, "different.txt");
        v.put_name(Some(99), 5, "abc52.txt");
        let (v, entry) = old.previous(&index, &view.compiled).unwrap();
        assert!(Key::recheck_path(v, entry, &view.compiled, 98, (30, 2)).is_none());
        let new = Key::recheck_path(v, entry, &view.compiled, 99, (30, 2)).unwrap();
        assert_ne!(new.slot, old.slot);
        assert_eq!(new.path(&index), Some(PathBuf::from(r"C:\abc52.txt")));
        assert!(Key::recheck_path(v, entry, &Query::new("size:12")?, 99, (30, 2)).is_none());
        assert!(Key::recheck_path(v, entry, &Query::new("!size:12")?, 99, (30, 2)).is_some());
        assert!(old.previous(&index, &Query::new("content:test")?).is_none());
        index.volumes[0].compact_names();
        assert!(old.previous(&index, &view.compiled).is_none());
        Ok(())
    }
    #[test]
    fn renamed_parent_cannot_redirect_a_retired_file() -> io::Result<()> {
        let mut index = fixture();
        let v = &mut index.volumes[0];
        v.put_dir(
            25,
            Node {
                parent: 5,
                name: "before".into(),
            },
        );
        v.put_name(Some(10), 25, "abc52.txt");
        let mut view = View::new(1, 2, "page".into());
        view.begin(&index, "file:abc52", 1, false)?;
        let old = view.ordered[0];
        index.volumes[0].unlink(10, 0);
        assert!(old.previous(&index, &view.compiled).is_some());
        index.volumes[0].put_dir(
            25,
            Node {
                parent: 5,
                name: "after".into(),
            },
        );
        assert!(old.previous(&index, &view.compiled).is_none());
        Ok(())
    }
    #[test]
    fn restored_access_still_refreshes_unavailable_page() -> io::Result<()> {
        let index = fixture();
        let mut view = View::new(1, 2, "retry".into());
        let handle = File::open(concat!(env!("CARGO_MANIFEST_DIR"), "/View.rs"))?;
        view.begin(&index, "abc52", 1, false)?;
        let key = view.ordered[0];
        view.set_state(key, (key.revision() << 1) | 1);
        view.advance(&handle, &index)?;
        assert_eq!(view.matched, 1);
        view.unavailable_row(key);
        // 窗口暂停轮询期间，其他视图已重新核验同一版本。命中项相同，但旧页缺少详情。
        let mut access = view.rights.borrow_mut();
        access.expire_locks(Instant::now() + Duration::from_secs(6));
        access.record(key, Ok((1, 2)), false);
        drop(access);
        assert!(view.changed(&handle, &index)?);
        view.start(&handle, &index, "abc52", 2, false)?;
        assert_eq!(view.matched, 1);
        assert!(!view.changed(&handle, &index)?);
        Ok(())
    }
    #[test]
    fn unavailable_row_rechecks_only_the_original_revision() {
        let mut access = Access::default();
        let now = Instant::now();
        let key = Key::new(b'C', 0, 3);
        access.states[2][0].resize(1);
        access.states[2][0].set(0, 7);
        access.numbers[1].ranks[2][0] = RankSlots::new(1, 1);
        access.numbers[1].ranks[2][0].set(0, 1);
        access.unavailable(key, now);
        assert_eq!(access.numbers[1].ranks[2][0].get(0), Some(0));
        access.unavailable(key, now);
        assert_eq!(access.states[2][0].get(0), 6);
        assert_eq!(access.retry.len(), 1);
        access.expire_locks(now + Duration::from_secs(6));
        assert_eq!(access.states[2][0].get(0), 0);
        access.states[2][0].set(0, 9);
        access.unavailable(key, now);
        assert_eq!(access.states[2][0].get(0), 9);
    }
    #[test]
    fn sharing_violation_expires_without_clearing_newer_access() {
        let now = Instant::now();
        let mut access = Access::default();
        access.states[2][0].resize(2);
        access.states[2][0].set(0, 42 << 1);
        access.states[2][0].set(1, (45 << 1) | 1);
        for i in 0..3 {
            access.retry.push_back((now, Key::new(b'C', i, 42)));
        }
        assert!(access.expire_locks(now - Duration::from_secs(1)).is_some());
        assert_eq!(access.states[2][0].get(0), 42 << 1);
        assert!(access.expire_locks(now).is_none());
        assert_eq!(access.states[2][0].get(0), 0);
        assert_eq!(access.states[2][0].get(1), (45 << 1) | 1);
    }
    #[test]
    fn prepared_order_tracks_changes_without_sharing_results() -> io::Result<()> {
        let mut index = fixture();
        let mut d = Volume {
            letter: 'D',
            ..Default::default()
        };
        d.put_dir(
            101,
            Node {
                parent: 5,
                name: "İtem1".into(),
            },
        );
        d.put_name(Some(102), 5, "中文");
        index.volumes.push(d);
        let v = &mut index.volumes[0];
        for i in 0..SORT_BLOCK {
            let prefix = ["İtem", "i\u{307}tem", "ZZ", "中", "x", "Ä", "ä"][i % 7];
            v.put_name(Some(100 + i as u64), 5, &format!("{prefix}{}", i % 571));
        }
        let mut names = NameOrder::default();
        assert!(names.step(&index));
        index.volumes.swap(0, 1);
        while !names.todo.is_empty() {
            assert!(names.step(&index));
            assert!(names.ready().is_none());
        }
        index.volumes.swap(0, 1);
        // 改写已分桶的名称，原槽号不可进入旧前缀区间。
        index.volumes[0].put_name(Some(123), 5, "!first");
        while names.step(&index) {}
        let ranks = names.ready().unwrap();
        assert_eq!(ranks.ranks[2][0].get(27), Some(0));
        let v = &mut index.volumes[0];
        let stale = Key::new(b'C', 0, v.rows[0].revision);
        v.put_name(Some(10), 5, "zz99");
        v.put_name(Some(100_000), 5, "中文");
        let d = &index.volumes[1];
        // 每次仅允许一个不同子集，窗口间不共享路径和同值项的上一列顺序。
        for step in [2, 3, 12] {
            let mut view = View::new(1, 2, "prepared".into());
            view.ordered = index.volumes[0]
                .rows
                .iter()
                .enumerate()
                .rev()
                .step_by(step)
                .map(|(i, r)| Key::new(b'C', i as u32, r.revision))
                .collect();
            view.ordered.extend([
                stale,
                Key::new(b'D', FOLDER, d.folders[0].revision),
                Key::new(b'D', 0, d.rows[0].revision),
            ]);
            view.matched = view.ordered.len();
            let mut expected = view.ordered.clone();
            for desc in [false, true] {
                expected.sort_by_cached_key(|&key| {
                    name_of(&index, key)
                        .chars()
                        .flat_map(char::to_lowercase)
                        .collect::<String>()
                });
                if desc {
                    expected.reverse()
                } else {
                    expected.rotate_left(1)
                }
                view.sort(None, &index, "Name", desc, Some(&mut names))?;
                assert_eq!(view.positions.len(), view.matched);
                assert_eq!(view.rights.borrow().names.len, 0);
                assert!(view
                    .positions
                    .iter()
                    .map(|&i| view.ordered[i as usize])
                    .eq(expected.iter().copied()));
            }
        }
        index.volumes[0].compact_names();
        assert!(names.step(&index));
        assert!(names.ready().is_none());
        index.volumes.remove(0);
        assert!(!names.step(&index));
        assert!(names.ready().is_none());
        Ok(())
    }
    #[test]
    fn busy_index_rebuilds_stale_name_order_only_after_cooldown() -> io::Result<()> {
        let mut index = fixture();
        for i in 0..SORT_BLOCK {
            index.volumes[0].put_name(Some(100 + i as u64), 5, "old");
        }
        let mut names = NameOrder::default();
        while names.step(&index) {}
        assert!(names.ready().is_some());
        let mut view = View::new(1, 2, "busy".into());
        for i in 0..257 {
            index.volumes[0].put_name(Some(100 + i), 5, "new");
        }
        let keys: Vec<_> = index.volumes[0]
            .rows
            .iter()
            .enumerate()
            .skip(4)
            .map(|(i, row)| Key::new(b'C', i as u32, row.revision))
            .rev()
            .collect();
        let mut expected = keys.clone();
        expected.sort_by_key(|&key| name_of(&index, key));
        for rebuilt in [false, true] {
            view.ordered.clone_from(&keys);
            view.matched = keys.len();
            view.positions.clear();
            view.rights = Default::default();
            view.sort(None, &index, "Name", false, Some(&mut names))?;
            assert_eq!(names.ready().is_some(), rebuilt);
            // 两条路径都返回行号。只有全局表尚未重建时才会写入当前会话的排序表。
            assert_eq!(
                view.rights.borrow().names.len,
                if rebuilt { 0 } else { keys.len() }
            );
            assert_eq!(view.positions.len(), keys.len());
            assert!(view.ordered == keys);
            view.materialize();
            assert!(view.ordered == expected);
            if !rebuilt {
                assert!(!names.step(&index));
                assert!(names.buckets.is_empty());
                names.next_build = Some(Instant::now());
                while names.step(&index) {}
            }
        }
        Ok(())
    }
    #[test]
    fn oversized_name_bucket_splits_long_prefixes_and_skips_renamed_slots() -> io::Result<()> {
        let mut index = fixture();
        let names = [
            "abc",
            "Abc文件共同前缀",
            "abc文件共同前缀A",
            "abc文件共同前缀a",
            "abc文件共同前缀b",
            "abz",
        ];
        let count = 2 * SORT_BLOCK + 32;
        for i in 0..count {
            index.volumes[0].put_name(Some(i as u64 + 100), 5, names[i % names.len()]);
        }
        let mut order = NameOrder::default();
        while order.split.is_none() {
            assert!(order.step(&index));
        }
        // 一个槽位还在原桶，另一个已移入子桶。
        index.volumes[0].put_name(Some(100), 5, "!new");
        index.volumes[0].put_name(Some(99 + count as u64), 5, "zz-new");
        while order.step(&index) {}
        let ranks = order.ready().unwrap();
        let slots = &ranks.ranks[2][0];
        assert_eq!(slots.get(4), Some(0));
        assert_eq!(slots.get(count + 3), Some(0));
        let mut view = View::new(1, 2, "split".into());
        view.ordered = index.volumes[0]
            .rows
            .iter()
            .enumerate()
            .rev()
            .map(|(i, r)| Key::new(b'C', i as u32, r.revision))
            .collect();
        view.matched = view.ordered.len();
        let mut expected = view.ordered.clone();
        expected.sort_by_cached_key(|&key| name_of(&index, key).to_lowercase());
        view.sort(None, &index, "Name", false, Some(&mut order))?;
        assert_eq!(view.positions.len(), expected.len());
        view.materialize();
        assert!(view.ordered == expected);
        Ok(())
    }
    #[test]
    fn skewed_names_stop_preparation_until_next_generation() {
        let mut index = fixture();
        for _ in 0..=SORT_BLOCK * 2 {
            index.volumes[0].put_name(None, 5, "common");
        }
        let mut names = NameOrder::default();
        while names.step(&index) {}
        assert!(names.ready().is_none());
        assert!(names.buckets.is_empty() && names.todo.is_empty());
        assert!(!names.step(&index));
        index.volumes[0].compact_names();
        assert!(names.step(&index));
    }
    #[test]
    fn tie_bitmap_preserves_adjacent_and_cross_word_groups() {
        let groups = [
            0..2,
            2..5,
            62..64,
            64..67,
            68..128,
            128..132,
            133..258,
            259..261,
            263..32_900,
        ];
        let mut ties = Ties::default();
        for g in &groups {
            ties.push(g.start as u32..g.end as u32);
        }
        let mut order: Vec<_> = (0..33_000).map(|i| (i as u64, i)).collect();
        for g in &groups {
            for pair in &mut order[g.clone()] {
                pair.0 = g.start as u64;
            }
        }
        let numeric = Ties::numbers(&order);
        assert_eq!(numeric.groups(0, order.len()).collect::<Vec<_>>(), groups);
        let mut actual = Vec::new();
        let mut offset = 0;
        while offset < 33_000 {
            let end = ties.next(offset + 64, 33_000, false);
            actual.extend(ties.groups(offset, end));
            offset = end;
        }
        assert_eq!(actual, groups);
        for rank in 0..33_000 {
            let start = groups
                .iter()
                .find(|g| g.contains(&rank))
                .map_or(rank, |g| g.start);
            assert_eq!(ties.start(rank as u32), start as u32);
            assert_eq!(numeric.start(rank as u32), start as u32);
        }
    }
    #[test]
    fn name_blocks_keep_global_ranks_and_ties() {
        let mut index = fixture();
        let v = &mut index.volumes[0];
        for (i, name) in ["Aa", "AA", "ß", "İ", "İ", "中文", "中文"]
            .iter()
            .enumerate()
        {
            v.put_name(Some(100 + i as u64), 5, name);
        }
        let keys: Vec<_> = v
            .rows
            .iter()
            .enumerate()
            .skip(4)
            .map(|(i, row)| Key::new(b'C', i as u32, row.revision))
            .collect();
        let mut ranks = SortRanks::default();
        ranks.reset(&index, keys.len());
        ranks.sort_name_block(&index, SortRows::plain(&keys[..2]), true);
        ranks.sort_name_block(&index, SortRows::plain(&keys[2..]), true);
        assert_eq!(ranks.len, keys.len());
        assert_eq!(
            ranks.ties.groups(0, ranks.len).collect::<Vec<_>>(),
            [0..2, 2..4, 5..7]
        );
        let prior = [6, 2, 1, 4, 5, 0, 3];
        let order = ranks.project(
            &index,
            &keys,
            &prior,
            MAX_RANK_ADDITIONS,
            None,
            |_, _| unreachable!(),
        );
        assert_eq!(order.unwrap(), [2, 5, 3, 6, 1, 0, 4]);
    }
    #[test]
    fn name_sort_keeps_ties_after_rename_and_compaction() {
        let mut index = fixture();
        for i in 0..135_000 {
            let prefix = [
                "fOO",
                "FOO",
                "长前缀İKÉ",
                "abc12345",
                "A",
                "长前缁",
                "abc1234",
                "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefg",
                "0123456789ABCDE",
            ][i % 9];
            index.volumes[0].put_name(Some(100 + i as u64), 5, &format!("{prefix}{}", i % 257));
        }
        let mut view = View::new(1, 2, "names".into());
        let mut sort_names = |index: &Index, keys: &mut Vec<Key>| {
            view.ordered = std::mem::take(keys);
            view.positions.clear();
            view.before_sort = None;
            view.matched = view.ordered.len();
            view.sort(None, index, "Name", false, None).unwrap();
            view.materialize();
            *keys = std::mem::take(&mut view.ordered);
        };
        for pass in 0..4 {
            let v = &mut index.volumes[0];
            if pass == 2 {
                v.put_name(Some(102), 5, "ABC12345z");
            }
            if pass == 3 {
                v.compact_names();
            }
            let mut actual: Vec<_> = v
                .rows
                .iter()
                .enumerate()
                .map(|(i, r)| Key::new(b'C', i as u32, r.revision))
                .collect();
            if pass == 0 {
                actual.truncate(132_000);
            }
            if pass > 0 {
                actual.reverse();
            }
            let mut expected = actual.clone();
            expected.sort_by_cached_key(|&k| {
                name_of(&index, k)
                    .chars()
                    .flat_map(char::to_lowercase)
                    .collect::<String>()
            });
            sort_names(&index, &mut actual);
            assert!(expected == actual);
            // 在同名组内打乱输入并跳过部分组，覆盖稀疏和密集投影中的空位。
            for step in [3, 13] {
                let mut subset: Vec<_> = actual.iter().rev().step_by(step).copied().collect();
                let mut expected = subset.clone();
                expected.sort_by_cached_key(|&k| {
                    name_of(&index, k)
                        .chars()
                        .flat_map(char::to_lowercase)
                        .collect::<String>()
                });
                sort_names(&index, &mut subset);
                assert!(subset == expected);
            }
        }
    }
    #[test]
    fn alternating_large_queries_keep_only_current_matches() -> io::Result<()> {
        let mut index = fixture();
        let v = &mut index.volumes[0];
        for i in 0..SORT_BLOCK + 1024 {
            v.put_name(Some(i as u64 + 100), 5, &format!("item{}", i % 113));
        }
        v.catalog.complete = true;
        v.catalog.attrs = (0..v.rows.len()).map(|i| ((i % 37) as i64, 1)).collect();
        let mut view = View::new(1, 2, "alternate".into());
        view.rights.borrow_mut().states[2][0].resize(v.rows.len());
        let all: Vec<_> = v
            .rows
            .iter()
            .enumerate()
            .map(|(i, row)| {
                let k = Key::new(b'C', i as u32, row.revision);
                view.set_state(k, (row.revision << 1) | 1);
                k
            })
            .collect();
        for (pass, start) in [0, 1024, 0].into_iter().enumerate() {
            view.before_sort = None;
            view.positions.clear();
            view.ordered = all[start..start + SORT_BLOCK].to_vec();
            view.matched = view.ordered.len();
            let mut expected = view.ordered.clone();
            expected.sort_by_key(|&k| name_of(&index, k));
            view.sort(None, &index, "Name", false, None)?;
            // 首次排序、扩大缓存和命中缓存均不应覆盖未排序结果。
            assert_eq!(view.positions.len(), view.matched);
            assert_eq!(view.before_sort, None);
            assert!(view.ordered == all[start..start + SORT_BLOCK]);
            assert!(expected
                .iter()
                .enumerate()
                .all(|(i, key)| view.ordered[position(&view.positions, i)] == *key));
            expected.sort_by_key(|k| index.volumes[0].catalog.attrs.get(k.slot as usize).0);
            view.sort(None, &index, "Bytes", false, None)?;
            assert!(expected
                .iter()
                .enumerate()
                .all(|(i, key)| view.ordered[position(&view.positions, i)] == *key));
            if pass == 2 {
                assert_eq!(view.positions.len(), view.matched);
                assert_eq!(view.before_sort, None);
                assert!(view.ordered == all[..SORT_BLOCK]);
                // 类型列合成上一列的行号，显示顺序和后续实际重排必须完全一致。
                expected.sort_by_key(|&key| {
                    name_of(&index, key)
                        .rsplit_once('.')
                        .map_or("", |(_, ext)| ext)
                });
                view.sort(None, &index, "Kind", false, None)?;
                assert_eq!(view.positions.len(), view.matched);
                assert!(view.ordered == all[..SORT_BLOCK]);
                assert_eq!(view.before_sort, None);
                assert!(expected
                    .iter()
                    .enumerate()
                    .all(|(i, key)| view.ordered[position(&view.positions, i)] == *key));
                view.materialize();
                assert!(view.ordered == expected);
                assert!(view.positions.is_empty());
                assert_eq!(view.before_sort, Some(result_digest(&all[..SORT_BLOCK])));
            }
            if start != 0 {
                let rights = view.rights.borrow();
                assert_eq!(rights.names.len, SORT_BLOCK + 1024);
                assert_eq!(rights.numbers[1].len, SORT_BLOCK + 1024);
            }
        }
        view.begin(&index, "item", 1, false)?;
        let buffer = view.ordered.as_ptr();
        view.sort(None, &index, "Bytes", true, None)?;
        assert!(!view.positions.is_empty());
        view.begin(&index, "file:item !item99", 2, false)?;
        assert_eq!(view.ordered.as_ptr(), buffer);
        assert!(view.positions.is_empty());
        assert!(view.ordered.iter().all(|&k| name_of(&index, k) != "item99"));
        view.begin(&index, "abc52.txt", 3, false)?;
        assert_eq!(view.matched, 1);
        assert!(view.ordered.capacity() < SORT_BLOCK);
        Ok(())
    }
    #[test]
    fn sparse_and_dense_order_keep_display_positions_at_addition_limit() {
        let mut index = fixture();
        let v = &mut index.volumes[0];
        for i in 0..136_000 {
            v.put_name(Some(i + 100), 5, &format!("item{:03}", i % 127));
        }
        let all: Vec<_> = v
            .rows
            .iter()
            .enumerate()
            .skip(4)
            .map(|(i, row)| Key::new(b'C', i as u32, row.revision))
            .collect();
        let mut ranks = SortRanks::default();
        assert_eq!(ranks.name_order(&index, &all, &[]).len(), all.len());
        // 缺口分散在多个块中，末项恰在第三块的开头。
        for i in 0..MAX_RANK_ADDITIONS {
            ranks.forget(all[i * 64]);
        }
        for missing in [MAX_RANK_ADDITIONS, MAX_RANK_ADDITIONS + 1] {
            if missing > MAX_RANK_ADDITIONS {
                ranks.forget(all[MAX_RANK_ADDITIONS * 64]);
            }
            for n in [16_500, 40_000] {
                let keys = &all[..n];
                let prior: Vec<_> = (0..n as u32).rev().collect();
                let name = |i: usize| name_of(&index, keys[prior[i] as usize]);
                let actual =
                    ranks.project(&index, keys, &prior, MAX_RANK_ADDITIONS, None, |a, b| {
                        name(a).cmp(name(b))
                    });
                if missing > MAX_RANK_ADDITIONS {
                    assert!(actual.is_none());
                } else {
                    let mut expected: Vec<_> = (0..n as u32).collect();
                    expected.sort_by_key(|&i| name(i as usize));
                    assert!(actual.as_ref() == Some(&expected));
                }
            }
        }
    }
    #[test]
    fn large_numeric_sort_matches_stable_order() {
        for mask in [0, 0xff00, u64::MAX] {
            let mut actual = (0..40_000)
                .map(|i| {
                    (
                        ((i % 9991) as u64).wrapping_mul(0x9e3779b97f4a7c15) & mask,
                        i,
                    )
                })
                .collect::<Vec<_>>();
            let mut expected = actual.clone();
            expected.sort_by_key(|x| x.0);
            sort_numbers(&mut actual);
            assert_eq!(actual, expected);
        }
    }
    #[test]
    fn date_buckets_keep_ties_and_outliers() {
        let values: Vec<_> = (0..160_000)
            .map(|i| match i % 1024 {
                0 => u64::MAX,
                1 => 0,
                _ => 133_000_000_000_000_000u64 + (i * 7919 % 9991) * 864_000_000_000,
            })
            .collect();
        for n in [16_383, 16_384, 16_385, 40_001, values.len()] {
            for desc in [true, false] {
                let mut expected: Vec<_> = values[..n]
                    .iter()
                    .enumerate()
                    .map(|(i, &n)| (if desc { !n } else { n }, i))
                    .collect();
                let order = sort_ranges(expected.iter().map(|p| p.0).collect());
                expected.sort_by_key(|p| p.0);
                assert_eq!(order, expected);
            }
        }
        let equal = sort_ranges(vec![u64::MAX; 140_000]);
        assert!(equal.iter().enumerate().all(|(i, p)| i == p.1));
    }
    #[test]
    fn repeated_pivots_keep_stable_order_at_numeric_boundaries() {
        for common in [0, 1, 913, u64::MAX - 1, u64::MAX] {
            let values: Vec<_> = (0..65_537u64)
                .map(|i| match i % 97 {
                    1 => common.saturating_sub(1),
                    2 => common.saturating_add(1),
                    3 => i.wrapping_mul(0x9e3779b97f4a7c15),
                    _ => common,
                })
                .collect();
            let mut expected: Vec<_> = values.iter().enumerate().map(|(i, &n)| (n, i)).collect();
            expected.sort_by_key(|p| p.0);
            assert_eq!(sort_ranges(values), expected);
        }
    }
    #[test]
    fn supplemental_attributes_allocate_only_touched_blocks() {
        let mut access = Access::default();
        let count = 1_000_000;
        access.states[2][0].resize(count);
        for slot in [count - 1, ATTR_BLOCK, ATTR_BLOCK - 1, 0] {
            let key = Key::new(b'C', slot as u32, 1);
            access.record(key, Ok((slot as i64, 123)), true);
        }
        let blocks = &access.pending_attrs[2].blocks;
        assert_eq!(blocks.iter().flatten().count(), 3);
        for slot in [0, ATTR_BLOCK - 1, ATTR_BLOCK, count - 1] {
            let key = Key::new(b'C', slot as u32, 1);
            assert_eq!(access.supplemental(key), Some((slot as i64, 123)));
        }
    }
    #[test]
    fn supplemental_attributes_require_the_verified_revision() {
        let mut access = Access::default();
        for states in &mut access.states[2] {
            states.resize(1);
        }
        let file = Key::new(b'C', 0, 1);
        let folder = Key::new(b'C', FOLDER, 2);
        access.record(file, Ok((0, 123)), true);
        access.record(folder, Ok((-1, 234)), false);
        assert_eq!(access.supplemental(file), Some((0, 123)));
        assert_eq!(access.supplemental(folder), Some((-1, 234)));
        assert_eq!(access.supplemental(Key::new(b'C', FOLDER, 3)), None);
        access.record(file, Err(ReadFailure::Unavailable), true);
        assert_eq!(access.supplemental(file), None);
    }
    #[test]
    fn property_sort_keeps_ties_and_reorders_cycles() -> io::Result<()> {
        let mut index = fixture();
        index.volumes[0].catalog.attrs = [(9, 9), (0, 7), (9, 8), (4, 6)].into_iter().collect();
        let mut view = View::new(1, 2, "sort".into());
        let handle = File::open(concat!(env!("CARGO_MANIFEST_DIR"), "/View.rs"))?;
        view.begin(&index, "file:", 1, false)?;
        for k in &view.ordered {
            view.set_state(*k, (k.revision() << 1) | 1);
        }
        view.advance(&handle, &index)?;
        view.metadata.insert(
            view.ordered[0].revision(),
            Metadata {
                size: 1,
                modified: 2,
                at: Instant::now(),
            },
        );
        for (field, desc, order) in [
            ("Bytes", false, [1, 3, 0, 2]),
            ("Date", true, [0, 2, 1, 3]),
            ("Bytes", true, [0, 2, 3, 1]),
        ] {
            view.sort(None, &index, field, desc, None)?;
            assert_eq!(
                view.ordered.iter().map(|k| k.slot).collect::<Vec<_>>(),
                order
            );
        }
        assert!(view.refresh && view.metadata.is_empty());
        index.volumes[0].unlink(10, 0);
        for (field, desc, order) in [
            ("Date", false, [3, 1, 2, 0]),
            ("Date", true, [2, 1, 3, 0]),
            ("Bytes", false, [1, 3, 2, 0]),
            ("Kind", false, [1, 3, 2, 0]),
            ("Kind", true, [2, 3, 1, 0]),
            ("Folder", false, [2, 3, 1, 0]),
            ("Folder", true, [1, 3, 2, 0]),
            ("Name", false, [1, 2, 3, 0]),
            ("Name", true, [3, 2, 1, 0]),
        ] {
            view.sort(None, &index, field, desc, None)?;
            assert_eq!(
                view.ordered.iter().map(|k| k.slot).collect::<Vec<_>>(),
                order
            );
        }
        Ok(())
    }
    #[test]
    fn replacement_with_equal_counts_expires_empty_view() -> io::Result<()> {
        let mut view = View::new(1, 2, "watch".into());
        let handle = File::open(concat!(env!("CARGO_MANIFEST_DIR"), "/View.rs"))?;
        let old = fixture();
        view.begin(&old, "missing", 1, false)?;
        let other = fixture();
        assert_ne!(stamp(&old), stamp(&other));
        assert!(view.changed(&handle, &other)?);
        Ok(())
    }
    #[test]
    fn empty_and_sorted_views_track_changes() -> io::Result<()> {
        let mut index = fixture();
        let mut v = View::new(1, 2, "watch".into());
        let handle = File::open(concat!(env!("CARGO_MANIFEST_DIR"), "/View.rs"))?;
        v.begin(&index, "52", 1, false)?;
        for k in &v.ordered {
            v.set_state(*k, (k.revision() << 1) | 1);
        }
        v.advance(&handle, &index)?;
        v.sort(None, &index, "Name", true, None)?;
        index.volumes[0].cursor = Some((2, 4));
        assert!(!v.changed(&handle, &index)?);
        index.volumes[0].unlink(11, 1);
        index.volumes[0].cursor = Some((2, 5));
        assert!(v.changed(&handle, &index)?);
        assert_eq!(v.matched, 3);
        let prepared = v.probe.as_ref().unwrap().ordered.as_ptr();
        v.begin(&index, "52", 2, false)?;
        assert_eq!(v.ordered.as_ptr(), prepared);
        assert_eq!(v.matched, 2);
        index.volumes[0].unlink(12, 2);
        index.volumes[0].cursor = Some((2, 6));
        assert!(v.changed(&handle, &index)?);
        index.volumes[0].unlink(10, 0);
        index.volumes[0].cursor = Some((2, 7));
        v.begin(&index, "52", 3, false)?;
        assert_eq!(v.matched, 0);
        v.begin(&index, "missing", 2, false)?;
        assert!(!v.changed(&handle, &index)?);
        assert!(retention(b"invalid").is_err());
        assert_eq!(retention(b"600")?.as_secs(), 600);
        assert_eq!(retention(b"always")?, Duration::MAX);
        Ok(())
    }
    #[test]
    fn directory_access_is_separate_and_expires() -> io::Result<()> {
        let mut index = fixture();
        index.volumes[0].put_dir(
            40,
            Node {
                parent: 5,
                name: "52".into(),
            },
        );
        let mut view = View::new(1, 2, "dirs".into());
        view.begin(&index, "52", 1, false)?;
        let key = *view.ordered.iter().find(|k| k.folder()).unwrap();
        view.set_state(key, (key.revision() << 1) | 1);
        assert_eq!(
            view.state(*view.ordered.iter().find(|k| k.slot == 0).unwrap()),
            0
        );
        view.begin(&index, "folder:52", 2, false)?;
        assert_eq!(view.matched, 1);
        index.volumes[0].put_dir(
            40,
            Node {
                parent: 5,
                name: "updated".into(),
            },
        );
        assert!(key.get(&index).is_none());
        view.begin(&index, "folder:updated", 3, false)?;
        assert_eq!(view.matched, 0);
        assert_eq!(view.ordered.len(), 1);
        Ok(())
    }
    #[test]
    fn result_key_keeps_drive_slot_and_full_revision() {
        assert_eq!(std::mem::size_of::<Key>(), 12);
        let key = Key::new(b'Z', FOLDER | 123, (1u64 << 56) - 1);
        assert_eq!(key.revision(), (1u64 << 56) - 1);
        assert_eq!(key.access(), (25, 1, 123));
    }
    #[test]
    fn sidebar_scopes_all_groups_before_counting() -> io::Result<()> {
        let mut index = fixture();
        let v = &mut index.volumes[0];
        for (id, parent, dir) in [
            (80, 5, "资料 A"),
            (81, 80, "子目录"),
            (82, 5, "资料 AB"),
            (83, 5, "接收"),
        ] {
            v.put_dir(
                id,
                Node {
                    parent,
                    name: dir.into(),
                },
            );
            v.put_name(
                Some(id + 10),
                id,
                if id == 83 { "合同.docx" } else { "52.txt" },
            );
        }
        let mut view = View::new(1, 2, "scope".into());
        view.included = vec![r"c:\资料 a\".into(), r"C:\接收".into()];
        for (i, (word, n)) in [
            ("", 4),
            ("file:", 3),
            ("folder:", 1),
            ("52 | 合同", 3),
            ("filter:文档 52 | 合同", 3),
            ("找:的docx", 1),
            ("D: 52", 0),
            ("file: content:合同", 3),
        ]
        .into_iter()
        .enumerate()
        {
            view.begin(&index, word, i as u64, false)?;
            assert_eq!(view.ordered.len(), n, "{word}");
        }
        view.excluded.push(r"C:\资料 A\子目录".into());
        view.begin(&index, "52 | 合同", 10, false)?;
        assert_eq!(view.ordered.len(), 2);
        view.included = vec![r"D:\".into()];
        view.begin(&index, "", 11, false)?;
        assert!(view.ordered.is_empty());
        for bad in [r"资料", r"C:\..\资料", r"C:\*", r"C:", r"\\server\dir"] {
            assert!(Query::scoped("52", &[bad.into()]).is_err());
        }
        Ok(())
    }
    #[test]
    fn options_preserve_rank_and_exclude_every_group() -> io::Result<()> {
        let mut index = fixture();
        let v = &mut index.volumes[0];
        v.put_dir(
            88,
            Node {
                parent: 5,
                name: "Test Data".into(),
            },
        );
        v.put_name(Some(90), 88, "52-hidden");
        v.put_name(Some(91), 88, "hidden.txt");
        v.put_name(Some(92), 5, "other52.txt");
        let mut view = View::new(1, 2, "test".into());
        view.excluded.push(r"C:\Test Data".into());
        view.recent.push(r"C:\other52.txt".into());
        view.begin(&index, "52 | hidden", 1, false)?;
        assert_eq!(
            view.ordered.iter().map(|k| k.slot).collect::<Vec<_>>(),
            [1, 2, 6, 0]
        );
        Ok(())
    }

    #[test]
    fn relevance_preserves_ranks_and_stops_at_the_first_batch() -> io::Result<()> {
        let mut index = fixture();
        let v = &mut index.volumes[0];
        let base = v.rows.len() as u32;
        for n in 0..257 {
            v.put_name(None, 5, &format!("badge-{n:03}.txt"));
        }
        for name in ["badge.dat", "badge", "badge.EXE"] {
            v.put_name(None, 5, name);
        }
        let mut view = View::new(1, 2, "front".into());
        // 前三个位置留给精确和同名文件。两条最近访问记录分别落在精排边界两侧。
        view.recent = vec![r"C:\badge-253.txt".into(), r"C:\badge-252.txt".into()];
        let expected = [258, 259, 257, 252]
            .into_iter()
            .chain(0..252)
            .chain(253..257)
            .collect::<Vec<_>>();
        for round in 1..=2 {
            view.begin(&index, "badge", round, false)?;
            let positions = view
                .ordered
                .iter()
                .map(|key| key.slot - base)
                .collect::<Vec<_>>();
            assert_eq!(positions, expected);
        }
        Ok(())
    }

    #[test]
    fn relevance_checks_volume_and_full_recent_path() -> io::Result<()> {
        let mut index = fixture();
        index.volumes.push(Volume {
            letter: 'D',
            cursor: Some((4, 5)),
            ..Default::default()
        });
        for (v, dir) in index.volumes.iter_mut().zip(["Cache", "Documents"]) {
            v.put_dir_name(20, 5, dir);
            v.put_name(Some(31), 20, "shared-note.txt");
        }
        let mut view = View::new(1, 2, "front".into());
        // 同一父编号在两个卷上分别对应缓存和文档目录。只有最近访问的完整路径能改变优先级。
        for (paths, first) in [
            (vec![], b'D'),
            (vec![r"C:\Documents\shared-note.txt"], b'D'),
            (vec![r"C:\Cache\shared-note.txt"], b'C'),
        ] {
            view.recent = paths.into_iter().map(PathBuf::from).collect();
            view.begin(&index, "shared-note", 1, false)?;
            assert_eq!(view.ordered.len(), 2);
            assert_eq!(view.ordered[0].drive(), first);
        }
        Ok(())
    }

    #[test]
    fn first_page_relevance() -> io::Result<()> {
        let mut index = fixture();
        let v = &mut index.volumes[0];
        for (id, folder) in [
            (20, "Cache"),
            (21, "Documents"),
            (22, "Desktop"),
            (23, "Temp"),
            (24, "Projects"),
        ] {
            v.put_dir(
                id,
                Node {
                    parent: 5,
                    name: folder.into(),
                },
            );
        }
        let mut goals = Vec::new();
        for (i, word) in [
            "周报", "项目", "合同", "总结", "预算", "报告", "日程", "计划", "笔记", "会议",
        ]
        .into_iter()
        .enumerate()
        {
            for n in 0..12 {
                v.put_name(
                    None,
                    if n < 6 { 20 } else { 23 },
                    &format!("{word}-缓存{n}.txt"),
                );
            }
            v.put_name(None, 24, &format!("{word}-旧版本.txt"));
            goals.push((word, v.rows.len() as u32));
            v.put_name(None, 21 + i as u64 % 2, &format!("{word}-新.txt"));
        }
        let mut view = View::new(1, 2, "quality".into());
        for (word, expected) in goals {
            view.begin(&index, word, 1, false)?;
            assert_eq!(view.ordered.len(), 14);
            assert_eq!(view.ordered[0].slot, expected, "{word}");
        }
        view.recent.push(r"C:\Projects\周报-旧版本.txt".into());
        view.begin(&index, "周报", 2, false)?;
        assert_eq!(view.ordered[0].path(&index).as_ref(), view.recent.first());
        Ok(())
    }

    #[test]
    fn sparse_updates_keep_large_queries_in_one_verified_batch() -> io::Result<()> {
        let mut index = fixture();
        for i in 0..5000 {
            index.volumes[0].put_name(Some(100 + i), 5, "52-cache");
        }
        let mut view = View::new(1, 2, "sparse".into());
        assert!(view.begin(&index, "52", 1, false)?.is_empty());
        let keys = view.ordered.clone();
        for &key in &keys {
            view.set_state(key, (key.revision() << 1) | 1);
        }
        for &key in &keys[100..228] {
            view.set_state(key, 0);
        }
        let pending = view.begin(&index, "52", 2, false)?;
        assert_eq!(pending.len(), 128);
        assert_eq!(view.matched, 0);
        for &key in &pending {
            view.set_state(key, (key.revision() << 1) | u64::from(key != keys[170]));
        }
        view.finish_pending(&pending);
        assert_eq!(view.matched, keys.len() - 1);
        assert!(!view.ordered.contains(&keys[170]));
        for &key in &keys[..129] {
            view.set_state(key, 0);
        }
        assert!(view.begin(&index, "52", 3, false)?.is_empty());
        assert_eq!((view.scanned, view.matched), (0, 0));
        Ok(())
    }
    #[test]
    fn large_sparse_batch_rechecks_each_revision_and_bounds_first_request() -> io::Result<()> {
        let mut index = fixture();
        for i in 0..262_144 {
            index.volumes[0].put_name(Some(100 + i), 5, "52-cache");
        }
        let mut view = View::new(1, 2, "large".into());
        assert!(view.begin(&index, "52", 1, false)?.is_empty());
        let keys = view.ordered.clone();
        for &key in &keys {
            view.set_state(key, (key.revision() << 1) | 1);
        }
        for &key in keys.iter().step_by(251).take(559) {
            index.volumes[0].rows[key.slot as usize].attributes_changed();
        }
        let pending = view.begin(&index, "52", 2, false)?;
        assert_eq!(pending.len(), 559);
        assert_eq!((view.matched, view.scanned), (0, 0));
        let denied = pending[0];
        for &key in &pending {
            assert!(key.get(&index).is_some());
            view.set_state(key, (key.revision() << 1) | u64::from(key != denied));
        }
        view.finish_pending(&pending);
        assert_eq!(view.matched, keys.len() - 1);
        assert!(!view.ordered.iter().any(|key| key.slot == denied.slot));
        for &key in &keys[..1025] {
            view.set_state(key, 0);
        }
        assert!(view.begin(&index, "52", 3, false)?.is_empty());
        assert_eq!((view.matched, view.scanned), (0, 0));
        Ok(())
    }
    #[test]
    fn small_pending_batch_filters_denials_and_honors_the_limit() -> io::Result<()> {
        let mut index = fixture();
        let mut view = View::new(1, 2, "test".into());
        for i in 0..29 {
            index.volumes[0].put_name(Some(100 + i), 5, "52-other");
        }
        let pending = view.begin(&index, "52", 1, false)?;
        assert_eq!(pending.len(), 32);
        for &key in &pending {
            view.set_state(key, (key.revision() << 1) | 1);
        }
        view.finish_pending(&pending);
        assert_eq!(view.matched, 32);
        let denied = view.ordered[3];
        view.set_state(denied, 0);
        let pending = view.begin(&index, "52", 2, false)?;
        assert!(pending == [denied]);
        view.set_state(denied, denied.revision() << 1);
        view.finish_pending(&pending);
        assert_eq!(view.matched, 31);
        assert!(!view.ordered.contains(&denied));
        index.volumes[0].put_name(Some(999), 5, "52-last");
        assert!(view.begin(&index, "52", 3, true)?.is_empty());
        assert_eq!((view.matched, view.scanned, view.ordered.len()), (0, 0, 33));
        Ok(())
    }
    #[test]
    fn verification_workers_finish_before_returning_an_error() -> io::Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let finished = AtomicUsize::new(0);
        let result = run_workers(16, || {
            if finished.fetch_add(1, Ordering::Relaxed) == 0 {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            Ok(())
        });
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(finished.load(Ordering::Relaxed), 16);
        // 失败批次不能让后续请求继承结果，普通文件也不能充当可模拟身份的管道。
        let mut index = fixture();
        let mut view = View::new(1, 2, "workers".into());
        let handle = File::open(concat!(env!("CARGO_MANIFEST_DIR"), "/View.rs"))?;
        assert!(view.start(&handle, &index, "52", 1, true).is_err());
        assert_eq!((view.matched, view.scanned), (0, 0));
        for k in &view.ordered {
            assert_eq!(view.state(*k), 0);
            view.set_state(*k, (k.revision() << 1) | 1);
        }
        index.volumes[0].put_name(Some(11), 5, "replacement");
        assert_eq!(view.advance(&handle, &index)?, b"[2,1,0]");
        assert!(view.ordered.iter().all(|k| k.slot != 1));
        Ok(())
    }
    #[test]
    fn count_filters_before_paging() -> io::Result<()> {
        let index = fixture();
        let mut view = View::new(1, 2, "test".into());
        view.begin(&index, "52", 1, false)?;
        assert_eq!(view.ordered.len(), 3);
        for k in view.ordered.clone() {
            view.set_state(k, (k.revision() << 1) | u64::from(k.slot != 2));
        }
        // 预热后无需接触文件系统，普通文件句柄不能用于模拟管道用户。
        let handle = File::open(concat!(env!("CARGO_MANIFEST_DIR"), "/View.rs"))?;
        assert_eq!(view.advance(&handle, &index)?, b"[2,1,0]");
        assert_eq!(
            view.ordered.iter().map(|k| k.slot).collect::<Vec<_>>(),
            vec![1, 0]
        );
        assert!(view.metadata.is_empty());
        assert!(view.rows(&handle, &index, 3, 1, false, true).is_err());
        assert!(view
            .rows(&handle, &index, 0, VIEW_LIMIT + 1, true, true)
            .is_err());
        Ok(())
    }
    #[test]
    fn cached_letters_recheck_names_and_permissions() -> io::Result<()> {
        let mut index = fixture();
        let mut view = View::new(1, 2, "letters".into());
        let v = &mut index.volumes[0];
        v.put_name(Some(14), 5, "Kelvin");
        view.begin(&index, "5", 1, false)?;
        assert_eq!(view.ordered.len(), 3);
        let denied = view.ordered[0];
        view.set_state(denied, denied.revision() << 1);
        view.begin(&index, "file:5", 2, false)?;
        assert_eq!(view.ordered.len(), 2);
        assert!(!view.ordered.contains(&denied));
        view.set_state(denied, (denied.revision() << 1) | 1);
        view.begin(&index, "52", 3, false)?;
        assert_eq!(view.ordered.len(), 3);
        view.begin(&index, "k", 4, false)?;
        assert_eq!(view.ordered.len(), 1);
        view.begin(&index, "kel", 5, false)?;
        assert_eq!(view.ordered[0].slot, 4);
        // 原来命中的槽位改名，未命中的槽位被复用，末尾再追加两项。
        let v = &mut index.volumes[0];
        v.put_name(Some(10), 5, "other");
        v.unlink(13, 3);
        v.put_name(Some(20), 5, "52-new");
        v.put_name(Some(21), 5, "5");
        v.put_name(Some(22), 5, "52");
        for pass in 0..2 {
            for q in ["5", "52", "k", "a", "r", "5", "file:52"] {
                view.begin(&index, q, 6, false)?;
                let mut actual: Vec<_> = view.ordered.iter().map(|k| k.slot).collect();
                let mut expected: Vec<_> = index
                    .candidates(q, 0, 1)?
                    .iter()
                    .map(|c| c.position as u32)
                    .collect();
                actual.sort_unstable();
                expected.sort_unstable();
                assert_eq!(actual, expected, "{pass} {q}");
            }
            index.volumes[0].compact_names();
        }
        Ok(())
    }
    #[test]
    fn cached_prefixes_preserve_rank_and_recheck_reused_slots() -> io::Result<()> {
        let mut index = fixture();
        let mut view = View::new(1, 2, "prefixes".into());
        let mut cache = Vec::new();
        let v = &mut index.volumes[0];
        for (i, name) in ["Kelvin", "kel", "kel.txt", "aKel", "目录名称", "52新"]
            .iter()
            .enumerate()
        {
            v.put_name(Some(20 + i as u64), 5, name);
        }
        for pass in 0..3 {
            for q in [
                "k",
                "ke",
                "kel",
                "kelv",
                "kel",
                "ke",
                "file:kel",
                "目",
                "目录",
                "目录名",
                "目录",
                "5",
                "52",
                "52新",
                "52",
            ] {
                view.begin(&index, q, 1, false)?;
                let mut fresh = View::new(2, 2, "fresh".into());
                fresh.begin(&index, q, 1, false)?;
                assert!(view.ordered == fresh.ordered, "{pass} {q}");
                // 比较精排之前的完整分桶和游标，防止首批重排掩盖等级错误。
                let positions = index.filter_candidates(
                    &Query::new(q)?,
                    Some(&mut cache),
                    2,
                    Vec::new(),
                    |_, pos, _| pos,
                    |_| true,
                )?;
                let expected: Vec<_> = index
                    .candidates(q, 0, 1)?
                    .iter()
                    .map(|c| c.position)
                    .collect();
                assert_eq!(positions, expected, "{pass} {q}");
            }
            if pass == 0 {
                // 让短词缓存中的未命中变为命中，同时把命中项移出结果。
                index.volumes[0].put_name(Some(13), 5, "52新文件");
                index.volumes[0].put_name(Some(10), 5, "none");
                view.begin(&index, "52新文件", 2, false)?;
                assert_eq!(view.ordered.len(), 1);
                assert_eq!(view.ordered[0].slot, 3);
            } else {
                index.volumes[0].compact_names();
            }
        }
        Ok(())
    }
    #[test]
    fn tray_drops_results_but_keeps_shared_permissions() -> io::Result<()> {
        let mut index = fixture();
        let mut view = View::new(1, 2, "tray".into());
        view.begin(&index, "52", 1, false)?;
        let key = view.ordered[0];
        view.rights.borrow_mut().record(key, Ok((1, 2)), true);
        view.rights.borrow_mut().names.len = 5;
        view.rights.borrow_mut().numbers[0].len = 4;
        let mut other = View::new(2, 2, "large".into());
        other.rights = Rc::clone(&view.rights);
        other.ordered.resize(SORT_BLOCK, key);
        let mut small = View::new(3, 2, "small".into());
        small.rights = Rc::clone(&view.rights);
        small.ordered.push(key);
        let mut sessions = Sessions(vec![view, other, small], NameOrder::default());
        sessions.release(0);
        let view = &sessions.0[0];
        assert_eq!(view.ordered.capacity(), 0);
        assert!(view.query.is_empty() && view.transient);
        assert_eq!(view.rights.borrow().names.len, 5);
        assert_eq!(view.rights.borrow().numbers[0].len, 4);
        assert!(view.rights.borrow().supplemental(key).is_some());
        index.volumes[0].catalog.complete = true;
        view.rights.borrow_mut().release_completed(&index);
        sessions.release(1);
        let view = &sessions.0[2];
        assert!(view.ordered == [key]);
        assert_eq!(view.rights.borrow().names.len, 0);
        assert!(view.rights.borrow().letters.is_empty());
        assert_eq!(view.rights.borrow().numbers[0].len, 0);
        assert_eq!(view.rights.borrow().pending_attrs[2].blocks.capacity(), 0);
        assert_eq!(view.state(key), (key.revision() << 1) | 1);
        Ok(())
    }
    #[test]
    fn idle_page_releases_expired_access_without_interrupting_another_count() -> io::Result<()> {
        let index = fixture();
        let file = File::open(concat!(env!("CARGO_MANIFEST_DIR"), "/View.rs"))?;
        let pid = std::process::id();
        let mut page = View::new(pid, 2, "page".into());
        let keys = page.begin(&index, "52", 1, false)?;
        for &k in &keys {
            page.set_state(k, k.revision() << 1 | 1);
        }
        page.finish_pending(&keys);
        page.positions = vec![2, 1, 0];
        page.last -= META_TTL;
        let mut counting = View::new(pid, 2, "count".into());
        counting.begin(&index, "52", 1, false)?;
        counting.rights = Rc::clone(&page.rights);
        counting.last = page.last;
        let old = Rc::downgrade(&page.rights);
        let mut sessions = Sessions(vec![page, counting], NameOrder::default());
        sessions.expire();
        assert_eq!(old.strong_count(), 2);
        for view in &mut sessions.0 {
            view.checked -= ACCESS_TTL;
        }
        sessions.expire();
        assert_eq!(old.strong_count(), 1);
        let page = &mut sessions.0[0];
        assert!(page.ordered == keys);
        assert_eq!(page.positions, [2, 1, 0]);
        assert!(page.changed(&file, &index)?);
        assert_eq!(page.begin(&index, "52", 2, false)?.len(), 3);
        assert_eq!(sessions.0[1].advance(&file, &index)?, b"[3,1,0]");
        sessions.expire();
        assert!(old.upgrade().is_none());
        Ok(())
    }
    #[test]
    fn expired_tray_does_not_evict_active_pages() {
        let pid = std::process::id();
        let mut tray = View::new(pid, 1, "tray".into());
        tray.release_results();
        let mut page = View::new(pid, 1, "page".into());
        page.transient = true;
        page.query = "missing".into();
        let mut sessions = Sessions(vec![tray, page], NameOrder::default());
        sessions.expire();
        assert_eq!(sessions.0.len(), 2);
        for v in &mut sessions.0 {
            v.checked -= ACCESS_TTL;
        }
        sessions.expire();
        assert_eq!(sessions.0.len(), 1);
        assert_eq!(sessions.0[0].session, "page");
    }
    #[test]
    fn batch_sessions_keep_other_windows_and_retire_dead_clients_first() {
        let mut sessions = Sessions(Vec::new(), NameOrder::default());
        let start = Instant::now();
        for (name, pid) in [("window", 1), ("old", 2), ("new", 2), ("closed", 0)] {
            let mut view = View::new(pid, 2, name.into());
            view.last = start + Duration::from_millis(sessions.0.len() as u64);
            sessions.0.push(view);
        }
        sessions.make_room(2);
        assert_eq!(sessions.0.len(), 3);
        assert!(sessions.0.iter().all(|v| v.pid != 0));
        let mut latest = View::new(2, 2, "latest".into());
        latest.last = start + Duration::from_millis(4);
        sessions.0.push(latest);
        sessions.make_room(2);
        assert_eq!(sessions.0.len(), 3);
        assert!(sessions.0.iter().any(|v| v.session == "window"));
        assert!(sessions.0.iter().all(|v| v.session != "old"));
        sessions.0.push(View::new(3, 2, "another".into()));
        sessions.make_room(4);
        assert!(sessions.0.iter().all(|v| v.session != "window"));
    }
    #[test]
    fn sparse_recheck_continues_past_empty_slots() -> io::Result<()> {
        let mut index = fixture();
        let v = &mut index.volumes[0];
        v.catalog.complete = true;
        while v.rows.len() <= Access::RECHECK_VISITS {
            v.put(
                None,
                Node {
                    parent: 5,
                    name: "sample".into(),
                },
            );
        }
        let i = Access::RECHECK_VISITS;
        let k = Key::new(b'C', i as u32, v.rows[i].revision);
        let mut view = View::new(1, 2, "sparse".into());
        view.checked -= ACCESS_TTL / 2;
        view.rights.borrow_mut().states[2][0].resize(v.rows.len());
        view.set_state(k, (k.revision() << 1) | 1);
        let file = File::open(concat!(env!("CARGO_MANIFEST_DIR"), "/View.rs"))?;
        assert_eq!(view.recheck(&file, &index)?, b"[0]");
        let mut access = view.rights.borrow_mut();
        assert!(access.recheck_batch(&index, 10).unwrap() == [k]);
        assert!(access.recheck_batch(&index, 10).is_none());
        Ok(())
    }
    #[test]
    fn recheck_budget_tracks_remaining_slots_and_expiry() {
        let mut access = Access::default();
        let early = ACCESS_STEP;
        let late = ACCESS_STEP * 2;
        for drive in [2, 3] {
            access.states[drive][0].resize(1_280_000);
        }
        assert_eq!(access.recheck_limit(early), 2048);
        assert_eq!(access.recheck_limit(late), 3200);
        assert_eq!(access.recheck_limit(ACCESS_TTL), 4096);
        access.rechecking[2][0] = 1_280_000;
        assert_eq!(access.recheck_limit(late), 2048);
        access.states[2][0].resize(0);
        assert_eq!(access.recheck_limit(late), 2048);
    }
    #[test]
    fn recheck_requires_fresh_access_and_matching_versions() -> io::Result<()> {
        let mut index = fixture();
        index.volumes[0].catalog.complete = true;
        let mut view = View::new(1, 2, "recheck".into());
        let keys = view.begin(&index, "52", 1, false)?;
        let [same, revoked, restored] = keys[..] else {
            panic!()
        };
        for k in [same, revoked, restored] {
            view.set_state(k, (k.revision() << 1) | u64::from(k != restored));
        }
        let file = File::open(concat!(env!("CARGO_MANIFEST_DIR"), "/View.rs"))?;
        assert_eq!(view.recheck(&file, &index)?, b"[1]");
        {
            let mut access = view.rights.borrow_mut();
            assert_eq!(access.recheck_batch(&index, 2).unwrap().len(), 2);
            assert_eq!(access.recheck_batch(&index, 2).unwrap().len(), 1);
            assert!(access.recheck_batch(&index, 2).is_none());
            assert!(access.confirm_access(same, Ok((4, 3)), ACCESS_STEP));
            assert!(!access.confirm_access(revoked, Err(ReadFailure::Unavailable), ACCESS_STEP));
            assert!(!access.confirm_access(restored, Ok((4, 3)), ACCESS_STEP));
        }
        view.checked -= ACCESS_TTL;
        assert_eq!(view.recheck(&file, &index)?, b"[1]");
        let pending = view.begin(&index, "52", 2, false)?;
        assert_eq!(pending.len(), 2);
        assert!(pending.contains(&revoked) && pending.contains(&restored));
        assert!(view.rights.borrow_mut().recheck_batch(&index, 3).unwrap() == [same]);
        assert!(!view.rights.borrow_mut().confirm_access(
            same,
            Err(ReadFailure::Locked),
            ACCESS_STEP
        ));
        assert_eq!(view.state(same), 0);
        view.set_state(same, (same.revision() << 1) | 1);
        index.volumes[0].rows[same.access().2].attributes_changed();
        let mut access = view.rights.borrow_mut();
        access.rechecking = [[0; 2]; 26];
        assert!(access.recheck_batch(&index, 3).is_none());
        Ok(())
    }
    #[test]
    fn access_rotation_never_renews_a_hit_or_a_shared_table() -> io::Result<()> {
        let index = fixture();
        let mut v = View::new(1, 2, "rotate".into());
        let keys = v.begin(&index, "52", 1, false)?;
        let [old, recent, denied] = keys[..] else {
            panic!()
        };
        for k in [old, recent, denied] {
            v.set_state(k, (k.revision() << 1) | u64::from(k != denied));
        }
        for k in [recent, denied] {
            v.rights.borrow_mut().states[2][0].mark_recent(k.access().2, ACCESS_TTL / 2);
        }
        v.checked -= ACCESS_TTL;
        let at = v.checked;
        let pending = v.begin(&index, "52", 2, false)?;
        assert!(pending == [old]);
        assert_eq!(v.checked, at + ACCESS_STEP);
        assert_eq!(v.ordered.len(), 2);
        assert_eq!(v.state(denied), denied.revision() << 1);
        v.checked -= ACCESS_STEP;
        assert_eq!(v.begin(&index, "52", 3, false)?.len(), 3);
        for (shared, force, age) in [
            (true, false, ACCESS_TTL),
            (false, true, ACCESS_TTL / 2),
            (false, false, ACCESS_TTL + ACCESS_TTL / 2),
        ] {
            v.set_state(recent, (recent.revision() << 1) | 1);
            v.rights.borrow_mut().states[2][0].mark_recent(recent.access().2, ACCESS_TTL / 2);
            let other = shared.then(|| Rc::clone(&v.rights));
            v.checked -= age;
            assert_eq!(v.begin(&index, "52", 4, force)?.len(), 3);
            if let Some(other) = other {
                assert_eq!(
                    other.borrow().states[2][0].get(recent.access().2),
                    (recent.revision() << 1) | 1
                );
            }
        }
        Ok(())
    }
    #[test]
    fn only_verified_slots_survive_their_own_access_window() {
        let mut states = AccessStates::default();
        states.resize(130);
        let ages = [
            ACCESS_STEP - Duration::from_millis(1),
            ACCESS_STEP,
            ACCESS_STEP * 2 - Duration::from_millis(1),
            ACCESS_STEP * 2,
            ACCESS_TTL - Duration::from_millis(1),
        ];
        for (i, age) in ages.into_iter().enumerate() {
            states.set(i, 7);
            states.mark_recent(i, age);
        }
        for i in [63, 64, 129] {
            states.set(i, 6);
            states.mark_recent(i, ACCESS_STEP * 2);
        }
        states.set(64, 9);
        states.resize(129);
        states.resize(130);
        states.set(129, 9);
        states.retain_recent();
        assert_eq!(
            (0..5).map(|i| states.get(i)).collect::<Vec<_>>(),
            [0, 7, 7, 7, 7]
        );
        assert_eq!((states.get(63), states.get(64), states.get(129)), (6, 0, 0));
        states.retain_recent();
        assert_eq!(
            (0..5).map(|i| states.get(i)).collect::<Vec<_>>(),
            [0, 0, 0, 7, 7]
        );
        assert_eq!(states.get(63), 6);
        states.retain_recent();
        assert_eq!(states.len(), 0);
        assert_eq!(ACCESS_STEP * 3, ACCESS_TTL);
    }
    #[test]
    fn recent_bits_do_not_survive_truncation_or_restore_high_versions() {
        let mut states = AccessStates::default();
        states.resize(130);
        for i in [0, 1, 63, 64, 65, 129] {
            states.set(i, (1 << 46) + 7);
            if i != 1 {
                states.mark_recent(i, ACCESS_TTL / 2);
            }
        }
        states.resize(65);
        states.resize(180);
        states.set(65, 7);
        states.set(129, 7);
        states.retain_recent();
        for i in 0..180 {
            assert_eq!(
                states.get(i),
                if matches!(i, 0 | 63 | 64) {
                    (1 << 46) + 7
                } else {
                    0
                }
            );
        }
        states.retain_recent();
        assert_eq!(states.len(), 0);
    }
    #[test]
    fn preview_keeps_stable_paging_across_denials_and_compaction() {
        let keys: Vec<_> = (0..100).map(|i| Key::new(b'C', i, 1)).collect();
        let mut p = Preview::new(vec![(90, keys[90]), (3, keys[3]), (60, keys[60])], 32);
        let mut ordered = keys.clone();
        let mut matched = 27;
        let mut wanted = vec![keys[90], keys[3], keys[60]];
        wanted.extend(keys[..matched].iter().copied().filter(|k| k.slot != 3));
        for (i, &key) in keys.iter().enumerate().skip(32) {
            let ok = i % 4 != 0;
            let key = if i == 90 { Key::new(b'C', 90, 2) } else { key };
            p.advance(i, matched, ok.then_some(key));
            if i == 60 {
                wanted.remove(2);
            } else if i == 90 {
                wanted[0] = key;
            }
            if ok {
                ordered[matched] = key;
                matched += 1;
                if i != 90 {
                    wanted.push(key);
                }
            }
            assert!((0..matched).all(|j| p.at(&ordered, j) == wanted[j]));
        }
        assert_eq!(matched, wanted.len());
        assert!(!wanted.contains(&keys[60]));
    }
    #[test]
    fn scan_preview_survives_unrelated_notifications_but_not_reused_rows() -> io::Result<()> {
        let mut index = fixture();
        let mut v = Volume {
            letter: 'C',
            ..Default::default()
        };
        v.catalog.complete = true;
        let mut view = View::new(1, 2, "scan".into());
        for i in 0..4 {
            v.put_name(None, 5, &format!("sample{i}"));
            v.catalog.attrs.set(i, (i as i64 + 1, 10 - i as u64));
            view.ordered
                .push(Key::new(b'C', i as u32, v.rows[i].revision));
        }
        index.volumes[0] = v;
        view.loaded = generations(&index);
        view.stamp = stamp(&index);
        view.matched = 2;
        view.scanned = 2;
        index.volumes[0].catalog.updates += 1;
        assert_ne!(view.stamp, stamp(&index));
        assert_eq!(
            view.preview_candidates(&index, 2, true, true)?,
            [3, 2, 1, 0]
        );
        assert_eq!(
            view.preview_candidates(&index, 2, false, false)?,
            [3, 2, 1, 0]
        );
        index.volumes[0].rows[3].revision = new_revision();
        assert_eq!(view.preview_candidates(&index, 2, true, true)?, [2, 1, 0]);
        index.volumes[0].cursor = Some((2, 3));
        assert!(view.preview_candidates(&index, 2, true, true)?.is_empty());
        index.volumes[0].cursor = None;
        index.volumes[0].generation = Default::default();
        assert!(view.preview_candidates(&index, 2, true, true)?.is_empty());
        Ok(())
    }
    #[test]
    fn preview_ranks_valid_files_and_skips_the_compaction_gap() -> io::Result<()> {
        let mut index = fixture();
        let v = &mut index.volumes[0];
        for i in 0..SORT_BLOCK + 19 {
            v.put_name(Some(100 + i as u64), 5, "same");
        }
        v.catalog.attrs = (0..v.rows.len())
            .map(|i| ((i % 47) as i64, (i % 53) as u64))
            .collect();
        let keys: Vec<_> = v
            .rows
            .iter()
            .enumerate()
            .map(|(i, r)| Key::new(b'C', i as u32, r.revision))
            .collect();
        v.rows[52].revision = new_revision();
        for (bytes, desc) in [(false, true), (false, false), (true, true), (true, false)] {
            let mut expected: Vec<_> = (0..keys.len())
                .filter(|&i| i != 52 && !(7..40).contains(&i) && i % 53 != 0)
                .collect();
            expected.sort_by_key(|&i| {
                let n = if bytes { i % 47 } else { i % 53 };
                if desc {
                    !n
                } else {
                    n
                }
            });
            assert_eq!(
                preview_indices(&index, &keys, 7, 40, 30, bytes, desc)?,
                expected[..30]
            );
        }
        Ok(())
    }
    #[test]
    fn short_warmup_bounds_work_and_cannot_grant_access_without_a_caller() -> io::Result<()> {
        let mut index = fixture();
        for i in 0..2000 {
            index.volumes[0].put_name(Some(100 + i), 5, "52-other");
        }
        let file = File::open(concat!(env!("CARGO_MANIFEST_DIR"), "/View.rs"))?;
        for (short, expected) in [(true, 1025), (false, 2004)] {
            let mut view = View::new(1, 2, "warm".into());
            view.preparing[2] = index.volumes[0].generation.0;
            view.offsets[2][0] = 1;
            // 普通文件无法模拟管道调用者，已领取的批次不能留下允许记录。
            assert!(view.prepare(&file, &index, short).is_err());
            assert_eq!(view.offsets[2][0], expected);
            let rights = view.rights.borrow();
            assert!((0..2004).all(|slot| rights.states[2][0].get(slot) == 0));
        }
        Ok(())
    }
    #[test]
    fn warmed_access_expires_and_stays_with_its_login() -> io::Result<()> {
        let index = fixture();
        let file = File::open(concat!(env!("CARGO_MANIFEST_DIR"), "/View.rs"))?;
        let mut v = View::new(1, 2, "warm".into());
        v.context = vec![1, 2];
        v.begin(&index, "52", 1, false)?;
        for key in v.ordered.clone() {
            v.set_state(key, key.revision() << 1 | u64::from(key.slot != 2));
        }
        assert_eq!(v.advance(&file, &index)?, b"[2,1,0]");
        v.offsets[2][0] = 4;
        v.preparing[2] = index.volumes[0].generation.0;
        let since = v.checked;
        assert_eq!(v.prepare(&file, &index, false)?, b"[1,4,4]");
        assert_eq!(v.checked, since);
        let mut sessions = Sessions(vec![v], NameOrder::default());
        assert!(sessions.shared_access(3, &[1, 2]).is_none());
        assert!(sessions.shared_access(2, &[1, 3]).is_none());
        assert!(sessions.shared_access(2, &[1, 2]).is_some());
        sessions.0[0].checked -= ACCESS_TTL;
        assert!(sessions.shared_access(2, &[1, 2]).is_none());
        let v = &mut sessions.0[0];
        assert!(v.changed(&file, &index)?);
        assert_eq!(v.begin(&index, "52", 2, false)?.len(), 3);
        assert_eq!(v.offsets[2], [0, 0]);
        Ok(())
    }
    #[test]
    fn expired_session_reuses_only_fresh_matching_access_without_extending_it() -> io::Result<()> {
        let index = fixture();
        let mut stale = View::new(1, 2, "stale".into());
        stale.context = vec![1];
        stale.checked -= ACCESS_TTL;
        stale.offsets[2][0] = 4;
        let mut fresh = View::new(2, 2, "fresh".into());
        fresh.context = vec![2];
        let keys = fresh.begin(&index, "52", 1, false)?;
        for &k in &keys {
            fresh.set_state(k, k.revision() << 1 | 1);
        }
        fresh.checked -= Duration::from_secs(1);
        let since = fresh.checked;
        let mut sessions = Sessions(vec![stale, fresh], NameOrder::default());
        sessions.reuse_after_expiry(0);
        assert_eq!(sessions.0[0].state(keys[0]), 0);
        sessions.0[1].context = vec![1];
        sessions.reuse_after_expiry(0);
        let page = &mut sessions.0[0];
        assert_eq!(page.checked, since);
        assert_eq!(page.offsets[2], [0, 0]);
        assert!(page.begin(&index, "52", 2, false)?.is_empty());
        assert_eq!(page.matched, keys.len());
        assert_eq!(page.begin(&index, "52", 3, true)?.len(), keys.len());
        assert_ne!(sessions.0[1].state(keys[0]), 0);
        Ok(())
    }
    #[test]
    fn active_session_and_separate_refresh() -> io::Result<()> {
        let index = fixture();
        let mut first = View::new(std::process::id(), 2, "a".into());
        first.begin(&index, "52", 1, false)?;
        let key = first.ordered[0];
        first.set_state(key, (key.revision() << 1) | 1);
        let mut second = View::new(std::process::id(), 2, "b".into());
        second.rights = Rc::clone(&first.rights);
        assert_eq!(second.state(key), (key.revision() << 1) | 1);
        second.begin(&index, "52", 1, true)?;
        assert_eq!(second.state(key), 0);
        assert_eq!(first.state(key), (key.revision() << 1) | 1);
        let mut sessions = Sessions(vec![first, second], NameOrder::default());
        sessions.expire();
        assert!(sessions.in_use());
        // 刚开机时单调时钟可能不足半小时，向前模拟时间以免回拨下溢。
        sessions.expire_at(Instant::now() + Duration::from_secs(1801));
        assert!(!sessions.in_use());
        Ok(())
    }
    #[test]
    fn partial_query_survives_volume_replacement() -> io::Result<()> {
        let mut index = fixture();
        let mut old = View::new(std::process::id(), 2, "a".into());
        old.begin(&index, "52", 1, false)?;
        let mut new = View::new(std::process::id(), 2, "b".into());
        new.rights = Rc::clone(&old.rights);
        index.volumes[0] = Volume {
            letter: 'C',
            cursor: Some((3, 4)),
            ..Default::default()
        };
        new.begin(&index, "52", 2, false)?;
        let handle = File::open(concat!(env!("CARGO_MANIFEST_DIR"), "/View.rs"))?;
        assert_eq!(old.advance(&handle, &index)?, b"[0,1,0]");
        Ok(())
    }
    #[test]
    fn changes_invalidate_cached_access() -> io::Result<()> {
        let mut index = fixture();
        let mut view = View::new(1, 2, "test".into());
        view.begin(&index, "52", 1, false)?;
        let k = view.ordered[0];
        view.set_state(k, (k.revision() << 1) | 1);
        view.metadata.insert(
            k.revision(),
            Metadata {
                size: 1,
                modified: 2,
                at: Instant::now(),
            },
        );
        view.begin(&index, "52", 2, false)?;
        assert_eq!(view.state(k) & 1, 1);
        index.volumes[0].put(
            Some(11),
            Node {
                parent: 5,
                name: "52changed".into(),
            },
        );
        assert!(k.get(&index).is_none());
        view.begin(&index, "52", 3, false)?;
        let changed = view
            .ordered
            .iter()
            .find(|r| r.slot == k.slot)
            .copied()
            .unwrap();
        assert_ne!(view.state(changed) >> 1, changed.revision());
        assert!(!view.metadata.contains_key(&changed.revision()));
        index.volumes[0].cursor = None;
        view.begin(&index, "52", 4, false)?;
        assert_eq!(view.state(k), 0);
        view.set_state(k, 1);
        view.begin(&index, "52", 5, true)?;
        assert!(view.metadata.is_empty());
        assert_eq!(view.state(k), 0);
        Ok(())
    }
}
