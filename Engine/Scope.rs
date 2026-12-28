use super::*;
use std::path::Path;

// 仅从受安装目录权限保护的配置读取。正规则是白名单，负规则始终优先。
#[derive(Default, PartialEq)]
pub(super) struct Scope {
    include: Vec<PathBuf>,
    exclude: Vec<PathBuf>,
}
impl Scope {
    pub fn load(root: &Path) -> io::Result<Self> {
        match fs::read_to_string(root.join("Scope.txt")) {
            Ok(text) => Self::parse(&text),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(err),
        }
    }
    fn parse(text: &str) -> io::Result<Self> {
        let mut rules = Self::default();
        for (i, line) in text.trim_start_matches('\u{feff}').lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let bad = || {
                io::Error::other(format!(
                    "索引范围 Scope.txt 第 {} 行无效，使用 +D:\\资料 或 -D:\\缓存",
                    i + 1
                ))
            };
            let list = match line.as_bytes()[0] {
                b'+' => &mut rules.include,
                b'-' => &mut rules.exclude,
                _ => return Err(bad()),
            };
            let s = line[1..].trim();
            if s.len() < 3
                || !s.as_bytes()[0].is_ascii_alphabetic()
                || s.get(1..3) != Some(":\\")
                || s[3..].contains(['*', '?', ':', '/', '"', '\0'])
                || s[3..].split('\\').any(|p| p == "." || p == "..")
                || list.len() >= 128
            {
                return Err(bad());
            }
            list.push(PathBuf::from(s.to_lowercase()));
        }
        Ok(rules)
    }
    pub fn drive(&self, letter: char) -> bool {
        let root = PathBuf::from(format!("{}:\\", letter.to_ascii_lowercase()));
        (self.include.is_empty() || self.include.iter().any(|path| path.starts_with(&root)))
            && !self.exclude.contains(&root)
    }
    fn accepts(&self, path: &Path) -> bool {
        (self.include.is_empty() || self.include.iter().any(|p| path.starts_with(p)))
            && !self.exclude.iter().any(|p| path.starts_with(p))
    }
    pub fn restricted(&self, letter: char) -> bool {
        let root = PathBuf::from(format!("{}:\\", letter.to_ascii_lowercase()));
        !self.accepts(&root) || self.exclude.iter().any(|p| p.starts_with(&root))
    }
}

#[derive(Default)]
pub(super) struct Mask {
    pub(super) pending: Vec<usize>,
    dirs: Vec<bool>,
    root: bool,
}
impl Volume {
    pub fn apply_scope(&mut self, rules: &Scope) {
        if !rules.restricted(self.letter) {
            self.mask = None;
            return;
        }
        let root = PathBuf::from(format!("{}:\\", self.letter.to_ascii_lowercase()));
        self.mask = Some(Mask {
            pending: (0..self.folders.len()).collect(),
            dirs: Vec::new(),
            root: rules.accepts(&root),
        });
        self.refresh_scope(rules);
    }
    pub fn refresh_scope(&mut self, rules: &Scope) {
        if self.mask.as_ref().is_none_or(|m| m.pending.is_empty()) {
            return;
        }
        let mut mask = self.mask.take().unwrap();
        mask.dirs.resize(self.folders.len(), false);
        let mut pending = std::mem::take(&mut mask.pending);
        pending.sort_unstable();
        pending.dedup();
        for i in pending {
            let row = &self.folders[i];
            let included = row.node.name.len() != 0
                && self
                    .path(&row.node)
                    .and_then(|p| p.to_str().map(|s| PathBuf::from(s.to_lowercase())))
                    .is_some_and(|p| rules.accepts(&p));
            mask.dirs[i] = included;
        }
        self.mask = Some(mask);
    }
    pub fn included(&self, folder: bool, slot: usize, parent: u64) -> bool {
        let Some(mask) = &self.mask else { return true };
        let i = if folder {
            slot
        } else if parent & 0xffff_ffff_ffff == 5 {
            return mask.root;
        } else if let Some(&i) = self.dirs.get(&parent) {
            i
        } else {
            return false;
        };
        mask.dirs.get(i).copied().unwrap_or(false)
    }
    pub fn scoped_count(&self) -> usize {
        let Some(mask) = &self.mask else {
            return self.rows.len() - self.free.len() + self.dirs.len();
        };
        mask.dirs.iter().filter(|&&x| x).count()
            + self
                .rows
                .iter()
                .filter(|r| r.node.name.len() != 0 && self.included(false, 0, r.node.parent))
                .count()
    }
}

#[test]
fn scope_boundaries_and_rename() -> io::Result<()> {
    let rules = Scope::parse("+D:\\资料\n-D:\\资料\\temp\\\n")?;
    assert!(!rules.drive('C') && rules.drive('D'));
    assert!(!Scope::parse("-D:\\")?.drive('D'));
    assert!(Scope::parse("+D:\\..\\资料").is_err());
    let mut v = Volume {
        letter: 'D',
        ..Default::default()
    };
    let node = |parent, name: &str| Node {
        parent,
        name: name.into(),
    };
    v.put_dir(6, node(5, "资料"));
    v.put_dir(7, node(6, "Temp"));
    v.put_dir(8, node(6, "Template"));
    v.put(Some(9), node(7, "a.txt"));
    v.put(Some(10), node(8, "b.txt"));
    v.apply_scope(&rules);
    assert_eq!(v.scoped_count(), 3);
    let mut index = Index {
        volumes: vec![v],
        last: Instant::now(),
    };
    assert_eq!(
        index.find("txt"),
        [PathBuf::from(r"D:\资料\Template\b.txt")]
    );
    assert!(index.find("folder:whole:temp").is_empty());
    let v = &mut index.volumes[0];
    v.put_dir(11, node(8, "子目录"));
    v.put(Some(12), node(11, "c.txt"));
    v.refresh_scope(&rules);
    assert_eq!(v.scoped_count(), 5);
    v.put_dir(8, node(5, "Template"));
    v.changed_dirs.push(8);
    v.invalidate_subtrees();
    v.refresh_scope(&rules);
    assert!(index.find("ext:txt").is_empty());
    let v = &mut index.volumes[0];
    v.put_dir(8, node(6, "移回"));
    v.changed_dirs.push(8);
    v.invalidate_subtrees();
    v.refresh_scope(&rules);
    assert_eq!(
        index.find("c.txt"),
        [PathBuf::from(r"D:\资料\移回\子目录\c.txt")]
    );
    Ok(())
}

#[test]
fn scoped_name_cache_respects_scope_and_changed_candidates() -> io::Result<()> {
    let mut v = Volume {
        letter: 'D',
        ..Default::default()
    };
    v.put_dir_name(6, 5, "选择");
    v.put_dir_name(7, 6, "子目录");
    v.put_dir_name(8, 5, "其他");
    for (id, parent, name) in [
        (10, 6, "app.txt"),
        (11, 7, "A.txt"),
        (12, 7, "mapple.txt"),
        (13, 8, "app.exe"),
    ] {
        v.put_name(Some(id), parent, name);
    }
    let mut index = Index {
        volumes: vec![v],
        last: Instant::now(),
    };
    let mut cache = Vec::new();
    let mut check = |index: &Index, word: &str, omit: bool, n: usize| -> io::Result<()> {
        let mut q = Query::scoped(word, &[r"D:\选择".into()])?;
        if omit {
            q.exclude(&[r"D:\选择\子目录".into()])?;
        }
        let search = |cached: Option<&mut Vec<query::NameCache>>| {
            index.filter_candidates(
                &q,
                cached,
                2,
                Vec::new(),
                |_, pos, rev| (pos, rev),
                |_| true,
            )
        };
        let expected = search(None)?;
        assert_eq!(expected.len(), n, "{word}");
        assert_eq!(search(Some(&mut cache))?, expected, "{word}");
        let denied = index.filter_candidates(
            &q,
            Some(&mut cache),
            2,
            Vec::new(),
            |_, pos, rev| (pos, rev),
            |_| false,
        )?;
        assert!(denied.is_empty());
        assert_eq!(search(Some(&mut cache))?, expected, "{word}");
        Ok(())
    };
    // 缩小目录范围后建立的位图也必须覆盖暂时不可见的候选，恢复时重新核验范围。
    index.volumes[0].apply_scope(&Scope::parse(r"-D:\选择\子目录")?);
    check(&index, "a", false, 1)?;
    index.volumes[0].apply_scope(&Scope::default());
    check(&index, "a", false, 3)?;
    check(&index, "ap", false, 2)?;
    check(&index, "ext:txt a", false, 3)?;
    check(&index, "ext:txt ap", false, 2)?;
    check(&index, "!a ext:txt", false, 0)?;
    check(&index, "!ap ext:txt", false, 1)?;
    check(&index, "app", true, 1)?;
    check(&index, "app", false, 2)?;
    index.volumes[0].put_name(Some(11), 7, "apple.txt");
    check(&index, "app", false, 3)?;
    // 属性变更不改变文件名。带有旧属性条件的短词结果不能用于排除新命中项。
    check(&index, "a size:>1kb", false, 0)?;
    index.volumes[0].catalog.attrs.set(1, (4096, 1));
    check(&index, "ap size:>1kb", false, 1)?;
    index.volumes[0].put_dir_name(7, 8, "子目录");
    check(&index, "app", false, 1)?;
    Ok(())
}
