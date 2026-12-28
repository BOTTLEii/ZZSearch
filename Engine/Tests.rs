use super::*;
fn record(id: u64, parent: u64, name: &str, dir: bool, reason: u32) -> Vec<u8> {
    let mut r = vec![0; 60];
    for c in name.encode_utf16() {
        r.extend(c.to_le_bytes())
    }
    let len = r.len() as u32;
    r[..4].copy_from_slice(&len.to_le_bytes());
    r[4] = 2;
    r[8..16].copy_from_slice(&id.to_le_bytes());
    r[16..24].copy_from_slice(&parent.to_le_bytes());
    r[40..44].copy_from_slice(&reason.to_le_bytes());
    if dir {
        r[52] = 16
    }
    r[56..58].copy_from_slice(&((len - 60) as u16).to_le_bytes());
    r[58] = 60;
    r
}
fn wrap(v: Volume) -> Index {
    Index {
        volumes: vec![v],
        last: Instant::now(),
    }
}
#[test]
fn interactive_batches_join_on_error_and_keep_results_separate() -> io::Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let calls = AtomicUsize::new(0);
    run_interactive(0, || panic!("空任务不应执行"))?;
    let failed = run_interactive(8, || {
        if calls.fetch_add(1, Ordering::Relaxed) == 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(())
    });
    assert_eq!(failed.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    let expected = interactive_team().map_or(8, |team| team.current_num_threads().min(8));
    assert_eq!(calls.load(Ordering::Relaxed), expected);

    // 漏领、重复领取或把上一批的错误带到下一批都应使测试失败。
    let seen: Vec<_> = (0..1027).map(|_| AtomicUsize::new(0)).collect();
    for lanes in [1, 2, 6, 16] {
        compute(lanes, seen.iter(), |n| {
            n.fetch_add(1, Ordering::Relaxed);
        })?;
    }
    assert!(seen.iter().all(|n| n.load(Ordering::Relaxed) == 4));
    Ok(())
}

#[test]
fn ranked_segments_track_file_and_folder_changes_per_session() -> io::Result<()> {
    let mut v = Volume {
        letter: 'D',
        ..Default::default()
    };
    let names = [
        "ap",
        "aP.txt",
        "App",
        "app.exe",
        "xApL",
        "重庆银行.K",
        "abc",
        "no",
        "xa",
        "ax",
    ];
    for i in 0..query::LOCATION_SEGMENT + 3 {
        let name = names[i % names.len()];
        v.put_name(Some(i as u64 + 100), 5, name);
        v.put_dir_name(i as u64 + 100_000, 5, name);
    }
    let mut index = wrap(v);
    let mut first = Vec::new();
    let mut second = Vec::new();
    let check =
        |index: &Index, cache: &mut Vec<query::NameCache>, cases: &[&str]| -> io::Result<()> {
            for &q in cases {
                let query = Query::new(q)?;
                let list = |cache: Option<&mut Vec<query::NameCache>>| {
                    index.filter_candidates(
                        &query,
                        cache,
                        4,
                        Vec::new(),
                        |_, pos, rev| (pos, rev),
                        |_| true,
                    )
                };
                let expected = list(None)?;
                for _ in 0..2 {
                    assert_eq!(list(Some(cache))?, expected, "{q}");
                }
            }
            Ok(())
        };
    let words = ["a", "ap", "app", "appl"];
    check(&index, &mut first, &words)?;
    check(&index, &mut second, &words)?;
    let v = &mut index.volumes[0];
    v.put_name(Some(107), 5, "Appl");
    v.put_dir_name(100_007, 5, "Appl");
    let end = query::LOCATION_SEGMENT;
    v.unlink(100 + end as u64, end);
    v.records(&record(100_000 + end as u64, 5, "ap", true, 0x200), true)?;
    check(&index, &mut first, &words)?;
    let v = &mut index.volumes[0];
    v.put_name(Some(40_001), 5, "appl.exe");
    v.put_name(Some(40_002), 5, "new-APP");
    v.put_dir_name(200_001, 5, "APPL");
    v.put_dir_name(200_002, 5, "new-app");
    for cache in [&mut first, &mut second] {
        check(
            &index,
            cache,
            &["ap", "appl", "file:ap", "folder:app", "ap !ext:txt"],
        )?;
        // 缓存不能把表达式同文的大小写、正则、拼音或扩展名结果混用。
        check(
            &index,
            cache,
            &[
                "case:App",
                "regex:App",
                "case:App",
                "whole:app",
                "fuzzy:appl",
                "smart:app",
                "auto: app",
                "jp:cq",
                "py:cq",
                "py:chongqing",
                "ext:k;txt",
                "*a*p*",
                "file:ap !dir:temp",
                "ap size:>1",
                "file:ap",
                "ap | !a",
                "regex:^a | case:App | jp:cq",
                "regex:^a | app | ap",
                "ap a | x",
                "ap | a x",
                "ap | folder:x",
                "folder:x | file:ap",
                "a x",
                "x a",
                "a x !ext:js",
            ],
        )?;
    }
    // 先在索引范围外建立命中位图，再开放范围，不能把被遮挡的名称记成未命中。
    index.volumes[0].mask = Some(scope::Mask::default());
    check(&index, &mut first, &words)?;
    index.volumes[0].mask = None;
    check(&index, &mut first, &words)?;
    index.volumes[0].compact_names();
    check(&index, &mut second, &words)?;
    index.volumes[0].catalog.attrs.set(0, (50, 1));
    let properties = ["file:ap size:>30", "file: size:>30 | file:x", "ap"];
    check(&index, &mut first, &properties)?;
    index.volumes[0].catalog.attrs.set(0, (20, 1));
    check(&index, &mut first, &properties)?;
    Ok(())
}

#[test]
fn attribute_filters_follow_segment_updates_for_each_session() -> io::Result<()> {
    let mut v = Volume {
        letter: 'D',
        ..Default::default()
    };
    let end = query::LOCATION_SEGMENT;
    for _ in 0..end {
        v.put_name(None, 5, "one.txt");
    }
    let mut index = wrap(v);
    let mut first = Vec::new();
    let mut second = Vec::new();
    let verify = |index: &Index, cache: &mut Vec<query::NameCache>, big: usize| -> io::Result<()> {
        for text in [
            "size:>1kb",
            "!size:>1kb",
            "dm:>2024-02-29",
            "file:one size:>1kb | file:two",
        ] {
            let q = Query::new(text)?;
            let list = |c: Option<&mut Vec<query::NameCache>>| {
                index.filter_candidates(&q, c, 3, vec![], |_, pos, _| pos, |_| true)
            };
            let expected = list(None)?;
            if text == "size:>1kb" {
                assert_eq!(expected.len(), big);
            }
            assert_eq!(list(Some(cache))?, expected, "{text}");
            assert_eq!(list(Some(cache))?, expected, "{text}");
        }
        Ok(())
    };
    verify(&index, &mut first, 0)?;
    verify(&index, &mut second, 0)?;
    // 已有行补齐属性，下一段新增大文件。未知的大小或时间不满足否定条件。
    let attrs = &mut index.volumes[0].catalog.attrs;
    attrs.set(0, (4096, 1));
    attrs.set(1, (-1, 134_000_000_000_000_000));
    attrs.set(2, (4096, 0));
    index.volumes[0].put_name(None, 5, "two.bin");
    index.volumes[0]
        .catalog
        .attrs
        .set(end, (1i64 << 34, 134_000_000_000_000_000));
    verify(&index, &mut first, 2)?;
    index.volumes[0].catalog.attrs.set(0, (16, 1));
    verify(&index, &mut second, 1)?;
    verify(&index, &mut first, 1)?;
    index.volumes[0].catalog.attrs.set(end, (0, 0));
    verify(&index, &mut first, 0)?;
    verify(&index, &mut second, 0)
}

#[test]
#[ignore = "内存中生成百万行，核对大目录换词的结果顺序和匹配耗时"]
fn sidebar_dense_benchmark() -> io::Result<()> {
    for coverage in [1, 4, 7] {
        let mut v = Volume {
            letter: 'D',
            ..Default::default()
        };
        v.records(&record(44, 5, "目标", true, 0), false)?;
        for i in 0..1_048_589 {
            let parent = if i % 8 < coverage { 44 } else { 5 };
            v.put_name(
                None,
                parent,
                if i % 97 == 0 { "test.zip" } else { "other.txt" },
            );
        }
        let index = wrap(v);
        let mut cache = Vec::new();
        for word in ["ext:zip", "file: missing", "file: test | file: ext:zip"] {
            let query = Query::scoped(word, &[r"D:\目标".into()])?;
            let list = |c: Option<&mut Vec<query::NameCache>>| {
                index.filter_candidates(&query, c, 8, Vec::new(), |_, pos, _| pos, |_| true)
            };
            let expected = list(None)?;
            assert_eq!(list(Some(&mut cache))?, expected);
            let mut times = Vec::new();
            for _ in 0..31 {
                let start = Instant::now();
                let rows = list(Some(&mut cache))?;
                times.push(start.elapsed());
                assert_eq!(rows, expected);
            }
            times.sort_unstable();
            eprintln!(
                "coverage={coverage}/8 word={word} hits={} p50={:?} p95={:?}",
                expected.len(),
                times[15],
                times[29]
            );
        }
    }
    Ok(())
}

#[test]
fn sidebar_updates_each_session_after_file_slot_changes() -> io::Result<()> {
    let mut v = Volume {
        letter: 'D',
        ..Default::default()
    };
    v.records(&record(44, 5, "接收", true, 0), false)?;
    v.put_name(Some(101), 5, "outside.txt");
    for _ in 1..query::LOCATION_SEGMENT {
        v.put_name(None, 5, "other.txt");
    }
    v.put_name(Some(102), 44, "inside.txt");
    let mut index = wrap(v);
    let mut a = Vec::new();
    let mut b = Vec::new();
    let check =
        |index: &Index, cache: &mut Vec<query::NameCache>, expected: usize| -> io::Result<()> {
            let query = Query::scoped("file:", &[r"D:\接收".into()])?;
            let list =
                |c| index.filter_candidates(&query, c, 2, Vec::new(), |_, pos, _| pos, |_| true);
            let got = list(Some(cache))?;
            assert_eq!(got, list(None)?);
            assert_eq!(got.len(), expected);
            Ok(())
        };
    check(&index, &mut a, 1)?;
    check(&index, &mut b, 1)?;
    index.volumes[0].put_name(Some(101), 44, "moved.txt");
    check(&index, &mut a, 2)?;
    index.volumes[0].unlink(102, query::LOCATION_SEGMENT);
    check(&index, &mut a, 1)?;
    index.volumes[0].put_name(Some(103), 44, "reuse.txt");
    index.volumes[0].put_name(Some(104), 44, "new.txt");
    check(&index, &mut b, 3)?;
    check(&index, &mut a, 3)?;
    index.volumes[0].compact_names();
    index.volumes[0].put_name(Some(103), 5, "move_out.txt");
    check(&index, &mut b, 2)?;
    Ok(())
}

#[test]
fn sidebar_subtrees_distinguish_shared_ancestors_and_parent_collisions() -> io::Result<()> {
    let mut v = Volume {
        letter: 'D',
        ..Default::default()
    };
    for (id, parent, name) in [
        (6, 5, "用户"),
        (7, 6, "接收副本"),
        (1031, 6, "接收"),
        (9, 1031, "2026"),
        (10, 6, "其他"),
        (11, 10, "Été"),
        (12, 11, "子目录"),
        (13, 7, "接收"),
        (14, 9999, "孤立"),
        (15, 16, "环"),
        (16, 15, "环"),
    ] {
        v.records(&record(id, parent, name, true, 0), false)?;
        v.put_name(None, id, "a.txt");
    }
    let index = wrap(v);
    let roots = [
        r"D:\用户\其他\été",
        r"C:\用户",
        r"d:\用户\接收",
        r"D:\用户\接收\2026",
    ]
    .map(String::from);
    let mut cache = Vec::new();
    for word in ["file:", "", "folder:", "a | b", "file:"] {
        let query = Query::scoped(word, &roots)?;
        let list = |c| index.filter_candidates(&query, c, 2, Vec::new(), |_, pos, _| pos, |_| true);
        let got = list(Some(&mut cache))?;
        assert_eq!(got, list(None)?);
        assert_eq!(
            got.len(),
            match word {
                "" => 6,
                "folder:" => 2,
                _ => 4,
            }
        );
    }
    Ok(())
}

#[test]
fn sidebar_first_filter_does_not_limit_later_results() -> io::Result<()> {
    let mut v = Volume {
        letter: 'D',
        ..Default::default()
    };
    v.records(&record(44, 5, "收件", true, 0), false)?;
    v.records(&record(45, 44, "子目录", true, 0), false)?;
    v.records(&record(46, 5, "收件副本", true, 0), false)?;
    for (id, parent, name) in [(101, 44, "A.txt"), (102, 45, "B.zip"), (103, 46, "A.txt")] {
        v.put_name(Some(id), parent, name);
    }
    let mut index = wrap(v);
    for first in ["file: missing", "A | B", "ext:zip", "folder:", ""] {
        let mut cache = Vec::new();
        for (i, word) in [first, "", "file:", "B | A", "ext:zip", "folder:"]
            .into_iter()
            .enumerate()
        {
            let mut query = Query::scoped(word, &[r"D:\收件".into()])?;
            if i == 0 {
                query.exclude(&[r"D:\收件\子目录".into()])?;
            }
            index.volumes[0].mask = (i == 0 || i == 3).then(scope::Mask::default);
            let list =
                |c| index.filter_candidates(&query, c, 2, Vec::new(), |_, pos, _| pos, |_| true);
            let got = list(Some(&mut cache))?;
            assert_eq!(got, list(None)?);
            assert_eq!(got.len(), [0, 3, 2, 0, 1, 1][i]);
        }
    }
    Ok(())
}

#[test]
fn sidebar_cache_tracks_path_changes_and_rechecks_candidates() -> io::Result<()> {
    let mut v = Volume {
        letter: 'D',
        ..Default::default()
    };
    v.records(&record(44, 5, "目录", true, 0), false)?;
    v.records(&record(45, 44, "子目录", true, 0), false)?;
    v.records(&record(46, 5, "目录副本", true, 0), false)?;
    for (id, parent, name) in [(101, 44, "A.txt"), (102, 45, "B.txt"), (103, 46, "C.txt")] {
        v.put_name(Some(id), parent, name);
    }
    let mut index = wrap(v);
    let mut cache = Vec::new();
    let mut check = |index: &Index, word: &str, allow: bool, expected: usize| -> io::Result<()> {
        let query = Query::scoped(word, &[r"D:\目录".into()])?;
        let list = |c| {
            index.filter_candidates(&query, c, 3, Vec::new(), |_, pos, _| pos as u32, |_| allow)
        };
        let got = list(Some(&mut cache))?;
        assert_eq!(got, list(None)?);
        assert_eq!(got.len(), expected);
        Ok(())
    };
    // 首次收集时的权限拒绝不能让之后重新获准的项永久消失。
    check(&index, "", false, 0)?;
    check(&index, "", true, 3)?;
    check(&index, "A | B", true, 2)?;
    check(&index, "!dir:子目录 file:", true, 1)?;
    check(&index, "", false, 0)?;
    index.volumes[0].records(&record(101, 44, "A.txt", false, 0x200), true)?;
    check(&index, "file:", true, 1)?;
    index.volumes[0].put_name(Some(104), 46, "outside.txt");
    check(&index, "", true, 2)?;
    index.volumes[0].records(&record(46, 44, "迁入", true, 0x2000), true)?;
    check(&index, "", true, 5)?;
    index.volumes[0].records(&record(45, 5, "迁出", true, 0x2000), true)?;
    check(&index, "ext:txt", true, 2)?;
    index.volumes[0].compact_names();
    check(&index, "", true, 3)?;
    for _ in 0..1100 {
        index.volumes[0].put_name(None, 44, "dense.txt");
    }
    check(&index, "file:", true, 1102)?;
    check(&index, "dense", true, 1100)?;
    Ok(())
}

#[test]
fn parent_paths_reuse_buffers_across_volumes_and_invalid_entries() -> io::Result<()> {
    let mut v = Volume {
        letter: 'D',
        ..Default::default()
    };
    v.records(&record(44, 5, "目录", true, 0), false)?;
    v.records(&record(88, 44, "下一级", true, 0), false)?;
    let mut parts = Vec::new();
    let mut path = String::new();
    v.write_path(88, None, &mut parts, &mut path).unwrap();
    assert_eq!(path, r"D:\目录\下一级");
    assert_eq!(v.path(v.directory(88).unwrap()), Some(PathBuf::from(&path)));
    assert!(v.write_path(99, None, &mut parts, &mut path).is_none());
    assert!(path.is_empty());
    let other = Volume {
        letter: 'C',
        ..Default::default()
    };
    other
        .write_path((7 << 48) | 5, None, &mut parts, &mut path)
        .unwrap();
    assert_eq!(path, r"C:\");
    v.write_path(44, None, &mut parts, &mut path).unwrap();
    assert_eq!(path, r"D:\目录");
    Ok(())
}
#[test]
fn changed_directory_rechecked_after_prefetch() -> io::Result<()> {
    let mut v = Volume::default();
    for id in 40..44 {
        v.records(&record(id, 5, &id.to_string(), true, 0), false)?;
    }
    // 40、41 发生跨目录改名，42 保持不变，43 未完成预读。
    v.catalog.verified.extend([40, 41, 42]);
    v.records(&record(80, 40, "old", false, 0), false)?;
    v.records(&record(80, 40, "old", false, 0x1000), true)?;
    v.records(&record(80, 41, "new", false, 0x2000), true)?;
    v.schedule_catalog();
    assert_eq!(v.catalog.pending, [43, 41, 40, 5]);
    assert!(v.catalog.verified.is_empty());
    assert_eq!(v.paths(80).count(), 1);
    Ok(())
}

#[test]
fn journal_events() {
    let mut v = Volume {
        letter: 'D',
        ..Default::default()
    };
    v.records(&record(44, 5, "旧", true, 0), false).unwrap();
    v.records(&record(88, 44, "测试.txt", false, 0x100), true)
        .unwrap();
    v.records(&record(44, 5, "新", true, 0x2000), true).unwrap();
    let mut i = wrap(v);
    assert_eq!(i.find("测试"), vec![PathBuf::from(r"D:\新\测试.txt")]);
    i.volumes[0]
        .records(&record(88, 5, "改名.txt", false, 0x2000), true)
        .unwrap();
    assert!(i.find("测试").is_empty());
    assert_eq!(i.find("改名"), vec![PathBuf::from(r"D:\改名.txt")]);
    i.volumes[0]
        .records(&record(88, 5, "改名.txt", false, 0x200), true)
        .unwrap();
    assert!(i.find(".txt").is_empty());
}
#[test]
fn split_link_rename_keeps_other_path() -> io::Result<()> {
    let mut v = Volume {
        letter: 'D',
        ..Default::default()
    };
    v.records(&record(10, 5, "a", true, 0), false)?;
    v.records(&record(11, 5, "b", true, 0), false)?;
    v.records(&record(20, 10, "original", false, 0), false)?;
    v.remember(
        20,
        Node {
            parent: 11,
            name: "alias".into(),
        },
        (10, 1),
    );
    v.records(&record(20, 11, "alias", false, 0x1000), true)?;
    // 模拟两次回放之间已消费了第一批目录对账任务。
    v.catalog.changes.clear();
    v.records(&record(20, 10, "moved", false, 0x2000), true)?;
    let index = wrap(v);
    assert_eq!(index.find("original"), [PathBuf::from(r"D:\a\original")]);
    assert_eq!(index.find("moved"), [PathBuf::from(r"D:\a\moved")]);
    Ok(())
}

#[test]
fn journal_preserves_path_only_for_attribute_changes() -> io::Result<()> {
    let mut v = Volume::default();
    let event = |reason| record(11, 5, "log.txt", false, reason);
    v.records(&event(0x100), true)?;
    let original = v.rows[0].revision;
    v.records(&event(0x8002), true)?;
    let written = v.rows[0].revision;
    assert_ne!(written, original);
    assert_eq!(written & ROW_ID_MASK, original);
    v.catalog.attrs.set(0, (20, 2));
    v.records(&event(0x8000_0100), true)?;
    assert_eq!(v.rows[0].revision & ROW_ID_MASK, original);
    assert_eq!(v.catalog.attrs.get(0), (0, 0));
    v.records(&event(0x801), true)?;
    assert_ne!(v.rows[0].revision & ROW_ID_MASK, original);
    let mut row = v.rows.remove(0);
    row.revision = (0xffff << 40) | original;
    row.attributes_changed();
    assert_ne!(row.revision & ROW_ID_MASK, original);
    Ok(())
}

#[test]
fn directory_time_invalidates_only_its_row() -> io::Result<()> {
    let mut v = Volume::default();
    v.records(&record(10, 5, "folder", true, 0), false)?;
    v.records(&record(11, 10, "child.txt", false, 0), false)?;
    let dir = v.folders[0].revision;
    let child = v.rows[0].revision;
    v.records(&record(10, 5, "folder", true, 0x8000), true)?;
    v.invalidate_subtrees();
    assert_ne!(dir, v.folders[0].revision);
    assert_eq!(child, v.rows[0].revision);
    let dir = v.folders[0].revision;
    v.records(&record(12, 10, "new.txt", false, 0x100), true)?;
    assert_ne!(dir, v.folders[0].revision);
    assert_eq!(child, v.rows[0].revision);
    let dir = v.folders[0].revision;
    v.records(&record(12, 10, "new.txt", false, 0x200), true)?;
    assert_ne!(dir, v.folders[0].revision);
    Ok(())
}

#[test]
fn invalid_record() {
    let mut v = Volume::default();
    let mut r = record(15, 5, "test", false, 0);
    r[58] = 255;
    assert!(v.records(&r, false).is_err());
    assert!(v.records(&[0; 60], false).is_err());
}
#[test]
fn limit_and_rank() {
    let mut v = Volume {
        letter: 'C',
        ..Default::default()
    };
    for i in 0..80 {
        v.put(
            None,
            Node {
                parent: 5,
                name: format!("{i}TEST").into(),
            },
        )
    }
    v.put(
        None,
        Node {
            parent: 5,
            name: "Test.txt".into(),
        },
    );
    v.put(
        None,
        Node {
            parent: 5,
            name: "Test".into(),
        },
    );
    let hits = wrap(v).find("esT");
    assert_eq!(hits.len(), 50);
    let mut v = Volume {
        letter: 'C',
        ..Default::default()
    };
    for name in ["01合同.pdf", "合同.pdf.bak", "合同.PDF"] {
        v.put(
            None,
            Node {
                parent: 5,
                name: name.into(),
            },
        )
    }
    assert_eq!(
        wrap(v).find("合同.pdf"),
        [r"C:\合同.PDF", r"C:\合同.pdf.bak", r"C:\01合同.pdf"].map(PathBuf::from)
    );
}
#[test]
fn shared_query_language() -> io::Result<()> {
    let mut v = Volume {
        letter: 'D',
        ..Default::default()
    };
    for (id, parent, name, dir) in [
        (11, 5, "Work Space", true),
        (12, 11, "项目", true),
        (13, 11, "图片.png", true),
        (20, 12, "项目 计划最终.PDF", false),
        (21, 12, "计划项目.docx", false),
        (22, 5, "计划项目.docx.bak", false),
        (23, 5, "猫🐾.PNG", false),
        (24, 5, "!原名", false),
    ] {
        v.records(&record(id, parent, name, dir, 0), false)?;
    }
    let mut index = wrap(v);
    let mut c = Volume {
        letter: 'C',
        ..Default::default()
    };
    c.records(&record(10, 5, "计划项目.docx", false, 0), false)?;
    index.volumes.insert(0, c);
    let pdf = r"D:\Work Space\项目\项目 计划最终.PDF";
    let doc = r"D:\Work Space\项目\计划项目.docx";
    let root = r"D:\Work Space\项目";
    let cat = r"D:\猫🐾.PNG";
    for (q, paths) in [
        ("auto: D: file:xm jh ext:pdf", vec![pdf]),
        ("auto: D: file:\"xm\" ext:pdf", vec![]),
        ("auto: D: xm !jh ext:pdf", vec![pdf]),
        ("auto: D: xm !py:jh ext:pdf", vec![]),
        ("filter:图片 计划 | 猫", vec![cat]),
        (
            "D: < 项目 | < 猫 | 计划 > > < ext:pdf | ext:png > ",
            vec![pdf, cat],
        ),
        ("D: case:PDF", vec![pdf]),
        ("D: case:pdf", vec![]),
        ("whole:png file:", vec![cat]),
        ("D: kind:图片", vec![cat]),
        ("找:D盘的图片", vec![cat]),
        ("folder:项目", vec![root]),
        ("folder:py:xiangmu", vec![root]),
        ("D: file:jp:xm ext:pdf;docx", vec![pdf, doc]),
        ("D: file:py:JiHua ext:docx", vec![doc]),
        ("D: py:xiangmu !folder: !jp:jhxm", vec![pdf]),
        (
            r#"D: regex:"^(项目 计划|计划项目).*\.((?i)pdf|docx)$""#,
            vec![pdf, doc],
        ),
        (r"D: file:regex:\D+\.PDF$", vec![pdf]),
        (r"D: regex:(?-i)\.pdf$", vec![]),
        (r"folder:regex:^项目$", vec![root]),
        (r"ext:png !regex:^猫", vec![]),
        ("folder: file:", vec![]),
        ("项目 !file:计划", vec![root]),
        ("file:*.p?f", vec![pdf]),
        ("!folder: *.png", vec![cat]),
        ("path:", vec![]),
        ("D: 项目 计划 !bak", vec![pdf, doc]),
        (r#""项目 计划""#, vec![pdf]),
        ("d: EXT:.pdf;DOCX", vec![pdf, doc]),
        ("ext:png", vec![cat]),
        ("file:猫?.p*g", vec![cat]),
        ("*.pNg", vec![cat, r"D:\Work Space\图片.png"]),
        ("ext:docx.bak", vec![]),
        ("??.PNG", vec![cat, r"D:\Work Space\图片.png"]),
        ("D: file:计划*.*x", vec![doc]),
        ("file:项目 计划 !D:", vec![r"C:\计划项目.docx"]),
        (r#""d:\work space\" ext:docx"#, vec![doc]),
        (r#""D:\Work Space\项目\项目 计划最终.PDF""#, vec![pdf]),
        (r"path:space\项目\ 计划", vec![doc, pdf]),
        (r"d:/work*/*.pdf", vec![pdf]),
        (r#"folder:项目|file:猫|file:猫"#, vec![root, cat]),
        (r#""!原名""#, vec![r"D:\!原名"]),
        ("D: ext:", vec![]),
        ("C: D:", vec![]),
        ("   ", vec![]),
    ] {
        let expected = paths.into_iter().map(PathBuf::from).collect::<Vec<_>>();
        assert_eq!(index.find(q), expected, "{q}");
        assert_eq!(
            index
                .page(q, 0, |_| Some((0, 1)))
                .1
                .into_iter()
                .map(|x| x.0)
                .collect::<Vec<_>>(),
            expected,
            "{q}"
        );
        assert_eq!(
            index
                .candidates(q, 0, 3)?
                .iter()
                .filter_map(Candidate::path)
                .collect::<Vec<_>>(),
            expected,
            "{q}"
        );
    }
    for invalid in [
        "D: < test | word",
        "a > b",
        "a < b | > c",
        "找:昨天下载的文件",
        "case:",
        "regex:(",
        "regex:",
        "regex:a regex:b regex:c regex:d regex:e",
        "regex:(a{10000}){10000}",
    ] {
        assert!(index.candidates(invalid, 0, 1).is_err());
        assert!(index.find(invalid).is_empty());
    }
    Ok(())
}
#[test]
fn highlights_recheck_each_alternative() -> io::Result<()> {
    let mut v = Volume {
        letter: 'D',
        ..Default::default()
    };
    v.records(&record(101, 5, "Docs", true, 0), false)?;
    v.records(&record(102, 101, "ReadMe.md", false, 0), false)?;
    let node = &v.rows[0].node;
    for (text, span) in [
        ("read dir:docs | me dir:missing", [0, 4]),
        ("read dir:other | me dir:docs", [4, 6]),
        ("read path:docs | me path:tmp", [0, 4]),
        ("regex:^never | regex:Me", [4, 6]),
        ("regex:Me | read regex:zz", [4, 6]),
        ("case:read | case:Me", [4, 6]),
    ] {
        let q = Query::new(text)?;
        assert!(q.scan(&v, false).rank(node, 0).is_some(), "{text}");
        assert_eq!(q.highlights(&v, node, 0, false), [span], "{text}");
    }
    Ok(())
}

#[test]
fn smart_queries_and_utf16_marks() -> io::Result<()> {
    let mut v = Volume {
        letter: 'D',
        ..Default::default()
    };
    for (n, name) in [
        "🐾重庆银行.pdf",
        "ReadMe.md",
        "上海计划.txt",
        "CQ.txt",
        "readme.md.bak",
    ]
    .iter()
    .enumerate()
    {
        v.records(&record(101 + n as u64, 5, name, false, 0), false)?;
    }
    let index = wrap(v);
    let v = &index.volumes[0];
    for (q, slot, marks) in [
        ("smart:cqyh", 0, vec![[2, 6]]),
        ("py:chongqing", 0, vec![[2, 4]]),
        ("py:zhongqing", 0, vec![[2, 4]]),
        ("py:重qingyh", 0, vec![[2, 6]]),
        ("py:chongq银行", 0, vec![[2, 6]]),
        ("jp:cqyh ext:pdf", 0, vec![[2, 10]]),
        (r"regex:重庆|ext:txt", 0, vec![[2, 4]]),
        (r"regex:🐾 !tmp", 0, vec![[0, 2]]),
        ("fuzzy:rdme ext:md", 1, vec![[0, 1], [3, 9]]),
        ("fuzzy:raedme ext:md", 1, vec![[0, 9]]),
        ("fuzzy:rexdme ext:md", 1, vec![[0, 9]]),
        ("fuzzy:reaadme ext:md", 1, vec![[0, 9]]),
        ("fuzzy:上计", 2, vec![[0, 1], [2, 3]]),
        ("read !ext:bak | plan ext:txt", 1, vec![[0, 4]]),
        ("read ext:txt | me ext:md", 1, vec![[4, 9]]),
    ] {
        let node = &v.rows[slot].node;
        let item = v.path(node).unwrap();
        let parsed = Query::new(q)?;
        assert_eq!(parsed.highlights(v, node, slot, false), marks, "{q}");
        let found = index.find(q);
        assert!(found.contains(&item), "{q}");
        assert_eq!(
            index
                .candidates(q, 0, 4)?
                .iter()
                .filter_map(Candidate::path)
                .collect::<Vec<_>>(),
            found,
            "{q}"
        );
        assert_eq!(
            index
                .page(q, 0, |_| Some((0, 1)))
                .1
                .into_iter()
                .map(|r| r.0)
                .collect::<Vec<_>>(),
            found,
            "{q}"
        );
    }
    for q in [
        "fuzzy:",
        "py:",
        "fuzzy:zzzz",
        "fuzzy:上划海",
        "jp:cq ext:txt",
        "fuzzy:rdme !read",
        "py:chongqing !jp:cq",
    ] {
        assert!(index.find(q).is_empty(), "{q}");
    }
    Ok(())
}
#[test]
fn parent_cache_survives_collisions_and_renames() -> io::Result<()> {
    let mut v = Volume {
        letter: 'D',
        ..Default::default()
    };
    for (id, parent, name) in [
        (10, 5, "Windows"),
        (11, 10, "System32"),
        (12, 11, "drivers"),
        (1036, 5, "other"),
    ] {
        v.records(&record(id, parent, name, true, 0), false)?;
    }
    for (id, parent, name) in [
        (50, 12, "abc"),
        (51, 1036, "abc"),
        (52, 12, "def"),
        (53, 1036, "system32.txt"),
    ] {
        v.records(&record(id, parent, name, false, 0), false)?;
    }
    let mut idx = wrap(v);
    let mut cache = Vec::new();
    let paths = |index: &Index, cache: &mut Vec<query::NameCache>, n: usize| -> io::Result<()> {
        for q in [
            "file:dir:system32",
            "file:path:system32 !ext:txt",
            r"file: D:\Windows\System32\",
            r"file:path:*\system32\*",
            "file:dir:system32 | file:dir:no_such_folder",
        ] {
            let query = Query::new(q)?;
            for _ in 0..2 {
                let matches = index.filter_candidates(
                    &query,
                    Some(cache),
                    3,
                    vec![],
                    |_, p, _| p,
                    |_| true,
                )?;
                assert_eq!(matches.len(), n, "{q}");
            }
        }
        Ok(())
    };
    paths(&idx, &mut cache, 2)?;
    for (q, n) in [
        (r"D:\Windows\System32\drivers\", 2),
        ("file:dir:system32", 2),
        ("file:path:system32", 3),
        ("file:dir:system", 0),
        ("file:path:D", 4),
        ("file:abc !dir:other", 1),
        ("file:path:system32 !ext:txt", 2),
        ("file:dir:system32 !dir:other", 2),
        ("file:path:system32 !path:drivers", 1),
        (
            "file:path:system32 !dir:other | file:dir:other !path:system32",
            3,
        ),
        (r"file: D:\Windows\ !dir:other", 2),
    ] {
        assert_eq!(idx.find(q).len(), n, "{q}");
        assert_eq!(idx.candidates(q, 0, 3)?.len(), n, "{q}");
    }
    idx.volumes[0].records(&record(11, 10, "new", true, 0x2000), true)?;
    paths(&idx, &mut cache, 0)?;
    assert_eq!(idx.find("file:dir:system32").len(), 0);
    assert_eq!(idx.find("file:dir:new").len(), 2);
    idx.volumes[0].put_dir_name(11, 10, "System32");
    paths(&idx, &mut cache, 2)?;
    idx.volumes[0].records(&record(11, 10, "System32", true, 0x200), true)?;
    paths(&idx, &mut cache, 0)?;
    idx.volumes[0].put_dir_name(211, 10, "System32");
    paths(&idx, &mut cache, 0)?;
    Ok(())
}
#[test]
fn mixed_cursor_and_reused_directory_slots() -> io::Result<()> {
    let mut v = Volume {
        letter: 'C',
        ..Default::default()
    };
    for n in 0..260 {
        v.records(&record(100 + n, 5, &format!("item{n}"), n >= 120, 0), false)?;
    }
    let mut i = wrap(v);
    let (cursor, mut page) = i.page("item", 0, |_| Some((0, 1)));
    assert_eq!(page.len(), 128);
    assert_ne!(cursor as u32 & FOLDER, 0);
    page.extend(i.page("item", cursor, |_| Some((0, 1))).1);
    assert_eq!(page.len(), 260);
    assert_eq!(i.candidates("item", cursor, 2)?.len(), 132);
    let v = &mut i.volumes[0];
    v.records(&record(220, 5, "item120", true, 0x200), true)?;
    assert_eq!(i.candidates("*", 0, 3)?.len(), 259);
    i.volumes[0].records(&record(401, 5, "new", true, 0x100), true)?;
    assert_eq!(i.volumes[0].folders.len(), 140);
    assert_eq!(i.find("folder:new"), [PathBuf::from(r"C:\new")]);
    Ok(())
}
#[test]
fn scan_wide_and_nested() -> io::Result<()> {
    let root = std::env::temp_dir().join(format!("ZZWalk-{}", std::process::id()));
    fs::create_dir(&root)?;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> io::Result<()> {
        let mut expected = HashMap::new();
        for i in 0..132 {
            let dir = root.join(format!("目录{i}"));
            fs::create_dir(&dir)?;
            let sub = dir.join("子目录");
            fs::create_dir(&sub)?;
            // 覆盖预读上限前后、空目录，以及超过在途窗口的多层目录。
            let count = match i {
                0 => 521,
                1 => 255,
                2 => 256,
                3 => 0,
                _ => 1,
            };
            for n in 0..count {
                let path = sub.join(format!("文件{n}.bin"));
                fs::write(&path, vec![0; (i + n) % 37])?;
                let meta = fs::metadata(&path)?;
                expected.insert(
                    PathBuf::from(r"D:\").join(path.strip_prefix(&root).unwrap()),
                    (meta.len() as i64, meta.last_write_time()),
                );
            }
        }
        // 从预读后的硬链接写入，不提前打开原名刷新其目录项。
        let source = root.join("初始文件");
        let alias = root.join(r"目录0\子目录\链接");
        let other = root.join(r"目录4\子目录\另一链接");
        fs::write(&source, b"old")?;
        fs::hard_link(&source, &alias)?;
        fs::hard_link(&source, &other)?;
        fs::write(&alias, b"current")?;
        let time = fs::metadata(&alias)?.last_write_time();
        for path in [source, alias, other] {
            expected.insert(
                PathBuf::from(r"D:\").join(path.strip_prefix(&root).unwrap()),
                (7, time),
            );
        }
        let v = Volume::walk('D', root.clone(), String::new());
        assert_eq!(v.skipped, 0);
        assert_eq!(v.folders.len(), 264);
        for (i, row) in v.rows.iter().enumerate() {
            let path = v.path(&row.node).ok_or_else(invalid)?;
            assert_eq!(expected.remove(&path), Some(v.catalog.attrs.get(i)));
        }
        assert!(expected.is_empty());
        for (i, folder) in v.folders.iter().enumerate() {
            assert_eq!(v.dirs.get(&(i as u64 + 6)), Some(&i));
            assert!(v.path(&folder.node).is_some());
        }
        // 缓冲区容不下一个原生记录，验证标准库回退没有重复或丢失预读边界的文件。
        let page = Volume::scan_batch(root.join(r"目录0\子目录"), &mut [0; 4])?;
        let Some(ScanRest::Standard(rest)) = page.rest else {
            panic!("预期使用标准目录枚举");
        };
        let mut names = std::collections::HashSet::new();
        for item in page.first.into_iter().chain(rest.map(scan_entry)) {
            let (name, _) = item.ok_or_else(invalid)?;
            assert!(names.insert(name));
        }
        assert_eq!(names.len(), 522);
        Ok(())
    }));
    fs::remove_dir_all(root)?;
    result.unwrap_or_else(|e| std::panic::resume_unwind(e))
}
#[test]
fn directory_fallback() -> io::Result<()> {
    let root = std::env::temp_dir().join(format!("ZZSearch-{}", std::process::id()));
    let sub = root.join("仅目录");
    fs::create_dir(&root)?;
    fs::create_dir(&sub)?;
    let file = sub.join("报告.PDF");
    fs::write(&file, [])?;
    let mut index = wrap(Volume::walk('D', root.clone(), "测试".into()));
    index.volumes[0].schedule_catalog();
    assert!(index.volumes[0].catalog.pending.is_empty());
    assert!(index.status()[0].3.contains("，0 条额外链接"));
    fs::remove_file(file)?;
    fs::remove_dir(sub)?;
    fs::remove_dir(&root)?;
    assert_eq!(
        index.find(" 告.p "),
        vec![PathBuf::from(r"D:\仅目录\报告.PDF")]
    );
    assert_eq!(index.find("仅目录"), [PathBuf::from(r"D:\仅目录")]);
    assert!(index.find("file:仅目录").is_empty());
    assert!(index.find("").is_empty());
    assert!(Volume::walk('D', root, "测试".into()).skipped > 0);
    Ok(())
}
#[test]
#[ignore = "需要可读取 NTFS 日志的权限，在当前目录创建独立测试文件"]
fn live_usn() -> io::Result<()> {
    let root = std::env::current_dir()?;
    let letter = root.to_string_lossy().chars().next().unwrap();
    let v = Volume::mft(letter)?;
    assert!(v.cursor.is_some());
    let mut index = wrap(v);
    let key = format!("ZZIndexProbe-{}", std::process::id());
    let a = root.join(format!("{key}.txt"));
    let verify = |index: &mut Index| -> io::Result<Vec<PathBuf>> {
        index.volumes[0].sync_for_query()?;
        Ok(index.find(&format!("file:{key}")))
    };
    let file = File::create_new(&a)?;
    drop(file);
    index.volumes[0].schedule_catalog();
    assert!(!index.volumes[0].catalog.pending.is_empty());
    let created = verify(&mut index);
    let created_empty = index.find(&format!("file:{key} size:0"));
    let target = root.join(format!("{key}-目录"));
    fs::create_dir(&target)?;
    let renamed = target.join("更新.txt");
    let moved = target.join(format!("{key}-新.txt"));
    fs::rename(&a, &renamed)?;
    fs::rename(&renamed, &moved)?;
    let changed = verify(&mut index);
    let folders = index.find(&format!("folder:{key}"));
    fs::remove_file(&moved)?;
    fs::remove_dir(&target)?;
    let deleted = verify(&mut index);
    assert_eq!(created_empty, std::slice::from_ref(&a));
    assert_eq!(created?, vec![a]);
    assert_eq!(changed?, vec![moved]);
    assert_eq!(folders, vec![target]);
    assert!(index.find(&format!("folder:{key}")).is_empty());
    assert!(deleted?.is_empty());
    Ok(())
}
#[test]
fn complete_pages() {
    let mut v = Volume {
        letter: 'C',
        ..Default::default()
    };
    for i in 0..2450 {
        v.put(
            None,
            Node {
                parent: 5,
                name: format!("report52-{i}.txt").into(),
            },
        );
    }
    for name in ["52.txt", "52", "other"] {
        v.put(
            None,
            Node {
                parent: 5,
                name: name.into(),
            },
        );
    }
    let index = wrap(v);
    let mut cursor = 0;
    let mut paths = vec![];
    loop {
        let (next, page) = index.page("52", cursor, |p| {
            if p.ends_with("report52-17.txt") {
                None
            } else {
                Some((-1, 0))
            }
        });
        paths.extend(page.into_iter().map(|r| r.0));
        if next == 0 {
            break;
        }
        assert!(next > cursor);
        cursor = next;
    }
    assert_eq!(paths.len(), 2451);
    assert!(paths[0].ends_with("52"));
    assert!(paths[1].ends_with("52.txt"));
    assert!(paths.last().unwrap().ends_with("report52-2449.txt"));
    paths.sort();
    paths.dedup();
    assert_eq!(paths.len(), 2451);
    assert!(index.page("no_match", 0, |_| Some((0, 0))).1.is_empty());
    assert!(index.page("52", u64::MAX, |_| Some((0, 0))).1.is_empty());
}
#[test]
fn relevance_and_stable_pages() -> io::Result<()> {
    let mut v = Volume {
        letter: 'C',
        ..Default::default()
    };
    let names = [
        "xreadme",
        "readme-old",
        "readme.txt",
        "readme.exe",
        "readme",
        "r123456eadme",
        "raedme",
        "re_ad_me",
        "重庆银行",
        "cqyh-old",
        "code重庆",
        "xcode-cq",
    ];
    for (i, name) in names.iter().enumerate() {
        v.records(&record(10 + i as u64, 5, name, false, 0), false)?;
    }
    let index = wrap(v);
    for (q, order) in [
        ("readme", vec![4, 3, 2, 1, 0]),
        ("smart:cqyh", vec![9, 8]),
        ("cqyh", vec![9]),
        ("auto: code cq", vec![11, 10]),
        ("fuzzy:readme", vec![4, 3, 2, 1, 0, 6, 7, 5]),
    ] {
        let expected: Vec<_> = order
            .iter()
            .map(|&i| PathBuf::from(r"C:\").join(names[i]))
            .collect();
        assert_eq!(index.find(q), expected, "{q}");
        assert_eq!(
            index
                .candidates(q, 0, 3)?
                .iter()
                .filter_map(Candidate::path)
                .collect::<Vec<_>>(),
            expected
        );
        assert_eq!(
            index
                .page(q, 0, |_| Some((0, 0)))
                .1
                .into_iter()
                .map(|x| x.0)
                .collect::<Vec<_>>(),
            expected
        );
    }
    Ok(())
}

#[test]
fn segment_offsets_preserve_filter_and_rank() -> io::Result<()> {
    let mut v = Volume {
        letter: 'C',
        ..Default::default()
    };
    // 单线程时每段恰好覆盖 u16 的完整范围，检查边界两侧以及不足一段的尾部。
    let stride = u16::MAX as usize + 1;
    for i in 0..stride * 8 + 1 {
        v.put_name(
            None,
            5,
            match i % stride {
                0 => "match",
                65_535 => "match.exe",
                1 => "match-more",
                _ => "other",
            },
        );
    }
    let index = wrap(v);
    let query = Query::new("match")?;
    let expected: Vec<_> = [0, 65_535, 1]
        .into_iter()
        .flat_map(|offset| (offset..stride * 8 + 1).step_by(stride))
        .filter(|&i| i != stride)
        .map(|i| (i, index.volumes[0].rows[i].revision))
        .collect();
    let mut cache = Vec::new();
    let single = Query::new("m")?;
    for workers in [1, 4] {
        let short = index.filter_candidates(
            &single,
            Some(&mut cache),
            workers,
            Vec::new(),
            |_, pos, _| pos as u32,
            |_| true,
        )?;
        assert_eq!(short.len(), expected.len() + 1);
        let hits = index.filter_candidates(
            &query,
            Some(&mut cache),
            workers,
            Vec::new(),
            |_, pos, revision| (pos as u32 as usize, revision),
            |(i, _)| i != stride,
        )?;
        assert_eq!(hits, expected);
    }
    Ok(())
}

#[test]
fn ranked_chunks_and_resume() {
    let mut index = Index {
        volumes: Vec::new(),
        last: Instant::now(),
    };
    for letter in ['C', 'D'] {
        let mut v = Volume {
            letter,
            ..Default::default()
        };
        for i in 0..36000 {
            let name = match i {
                7 => "中文52".to_owned(),
                3600 => "中文52.TXT".to_owned(),
                _ => format!("{i}中文52.jpg"),
            };
            v.put(
                None,
                Node {
                    parent: 5,
                    name: name.into(),
                },
            );
        }
        index.volumes.push(v);
    }
    let all = index.candidates("中文52", 0, 6).unwrap();
    assert_eq!(all.len(), 72000);
    assert!(all.windows(2).all(|w| w[0].position < w[1].position));
    assert_eq!(all[0].path().unwrap(), PathBuf::from(r"C:\中文52"));
    assert_eq!(all[2].path().unwrap(), PathBuf::from(r"C:\中文52.TXT"));
    let at = 20017;
    let resumed = index.candidates("中文52", all[at].position, 3).unwrap();
    assert!(all[at..]
        .iter()
        .map(|r| r.position)
        .eq(resumed.iter().map(|r| r.position)));
    assert!(index.candidates("missing", 0, 2).unwrap().is_empty());
    assert!(index.candidates(" ", 0, 2).unwrap().is_empty());

    // 拒绝整个首卷和次卷的尾部。首 50 条与旧分页都要跨过拒绝项，测试回调留在调用者线程。
    let mut expected = vec![PathBuf::from(r"D:\中文52"), PathBuf::from(r"D:\中文52.TXT")];
    expected.extend(
        (0..1250)
            .filter(|&n| n != 7)
            .map(|n| PathBuf::from(format!(r"D:\{n}中文52.jpg"))),
    );
    let allowed: std::collections::HashSet<_> = expected.iter().map(PathBuf::as_path).collect();
    let caller = std::thread::current().id();
    let visible = |p: &std::path::Path| {
        assert_eq!(caller, std::thread::current().id());
        allowed.contains(p)
    };
    let query = Query::new("中文52").unwrap();
    assert_eq!(index.find_visible(&query, visible).unwrap(), expected[..50]);
    let mut cursor = 0;
    let mut pages = Vec::new();
    for count in [128, 1024, 99] {
        let (next, page) = index.page("中文52", cursor, |p| visible(p).then_some((1, 2)));
        assert_eq!(page.len(), count);
        pages.extend(page.into_iter().map(|(p, _, _)| p));
        if next != 0 {
            assert!(next > cursor);
        }
        cursor = next;
    }
    assert_eq!(cursor, 0);
    assert_eq!(pages, expected);

    // 从中间位置继续。局部候选足够，但只有首尾各一项通过，余量要跨卷补足。
    let first_d = all[at..]
        .iter()
        .position(|c| c.volume.letter == 'D')
        .unwrap()
        + at;
    let mut previous = 0;
    let (next, page) = index
        .query_page(&query, all[at].position, |batch| {
            assert!(!batch.is_empty() && batch.len() <= 1024);
            let rows = batch
                .iter()
                .map(|item| {
                    assert!(item.position > previous);
                    previous = item.position;
                    (item.position == all[at].position
                        || item.position >= all[first_d - 1].position)
                        .then_some((1, item.position))
                })
                .collect();
            Ok(rows)
        })
        .unwrap();
    assert_eq!(page.len(), 1024);
    assert_eq!(page[0].0, all[at].path().unwrap());
    assert!(page[1..]
        .iter()
        .zip(&all[first_d - 1..])
        .all(|((path, _, pos), c)| *path == c.path().unwrap() && *pos == c.position));
    assert_eq!(next, page.last().unwrap().2 + 1);
    for (wrong_len, kind) in [
        (true, io::ErrorKind::InvalidData),
        (false, io::ErrorKind::PermissionDenied),
    ] {
        let err = index
            .query_page(&query, 0, |_| {
                if wrong_len {
                    Ok(Vec::new())
                } else {
                    Err(io::ErrorKind::PermissionDenied.into())
                }
            })
            .unwrap_err();
        assert_eq!(err.kind(), kind);
    }
}

#[test]
fn only_affected_subtree_expires() -> io::Result<()> {
    let mut v = Volume {
        letter: 'D',
        ..Default::default()
    };
    for (id, parent) in [(10, 5), (11, 10), (12, 11), (13, 5)] {
        v.records(&record(id, parent, "dir", true, 0), false)?;
        v.records(&record(100 + id, id, "52.txt", false, 0), false)?;
    }
    let old = v.rows.iter().map(|r| r.revision).collect::<Vec<_>>();
    let dirs = v.folders.iter().map(|r| r.revision).collect::<Vec<_>>();
    v.records(&record(11, 10, "dir", true, 0x800), true)?;
    v.invalidate_subtrees();
    assert_eq!(old[0], v.rows[0].revision);
    assert_ne!(old[1], v.rows[1].revision);
    assert_ne!(old[2], v.rows[2].revision);
    assert_eq!(old[3], v.rows[3].revision);
    assert_eq!(dirs[0], v.folders[0].revision);
    assert_ne!(dirs[1], v.folders[1].revision);
    assert_ne!(dirs[2], v.folders[2].revision);
    assert_eq!(dirs[3], v.folders[3].revision);
    // 权限变化仍需核验，但不能把同一路径当成改名。混合事件以路径变化为准。
    assert_eq!(old[2], v.rows[2].revision & ROW_ID_MASK);
    v.records(&record(10, 5, "dir", true, 0x800), true)?;
    v.records(&record(11, 10, "renamed", true, 0x2000), true)?;
    v.invalidate_subtrees();
    assert_eq!(old[0], v.rows[0].revision & ROW_ID_MASK);
    assert_ne!(old[2], v.rows[2].revision & ROW_ID_MASK);
    Ok(())
}

#[test]
#[ignore = "读取 NTFS 日志，验证同一编号在不同目录下的硬链接"]
fn live_links() -> io::Result<()> {
    let cwd = std::env::current_dir()?;
    let letter = cwd.to_string_lossy().chars().next().unwrap();
    let disk = open(letter)?;
    let (journal, _, pos) = journal(&disk)?;
    let mut v = Volume {
        letter,
        cursor: Some((journal, pos)),
        ..Default::default()
    };
    let root = cwd.join(format!("ZZLinkCheck-{}", std::process::id()));
    let dir = root.join("sub");
    let a = root.join("original.zztest");
    let b = dir.join("alias.zztest");
    let c = dir.join("renamed.zztest");
    let second = root.join("second.zztest");
    let alias = dir.join("second-link.zztest");
    fs::create_dir(&root)?;
    fs::create_dir(&dir)?;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> io::Result<()> {
        fs::write(&a, b"12345")?;
        v.sync()?;
        let (id, slot) = v
            .slots
            .iter()
            .find(|(_, i)| v.rows[*i].node.name.get(&v.names) == "original.zztest")
            .ok_or_else(invalid)?;
        let parent = v.rows[slot].node.parent;
        let sub = v
            .dirs
            .iter()
            .find(|(_, slot)| {
                let n = &v.folders[**slot].node;
                n.parent == parent && n.name.get(&v.names) == "sub"
            })
            .ok_or_else(invalid)?
            .0
            .to_owned();
        fs::write(&second, b"12")?;
        fs::hard_link(&a, &b)?;
        fs::hard_link(&second, &alias)?;
        v.sync()?;
        let second_id = v
            .slots
            .iter()
            .find(|(_, i)| v.rows[*i].node.name.get(&v.names) == "second.zztest")
            .ok_or_else(invalid)?
            .0;
        assert_eq!(v.paths(second_id).count(), 2);
        let live = v.paths(id).count();
        v.catalog.missed.insert(sub, (5, false));
        v.catalog.pending = vec![parent, sub];
        while !v.catalog.pending.is_empty() {
            v.catalog_step(&disk, 2);
        }
        assert!(v.catalog.missed.is_empty());
        assert_eq!(v.paths(id).count(), 2);
        assert!(v.paths(id).all(|i| v.catalog.attrs.get(i).0 == 5));
        let snapshot = root.join("roundtrip.idx");
        v.save(&snapshot, 1)?;
        let bytes = fs::read(&snapshot)?;
        fs::remove_file(snapshot)?;
        let restored = Volume::decode(letter, 1, &bytes)?;
        assert_eq!(restored.paths(id).count(), 2);
        assert!(restored
            .paths(id)
            .all(|i| restored.catalog.attrs.get(i).0 == 5));
        // 模拟已经入快照的过时属性。经过访问核验后，同一编号的两个路径都应被修正。
        let slot = v.slots.get(id).unwrap();
        let old = v.rows[slot].revision;
        v.catalog.attrs.set(slot, (4096, 1));
        let file = File::open(&a)?;
        let meta = file.metadata()?;
        assert_eq!(
            v.checked_file_attrs(slot, &file),
            Some((meta.len() as i64, meta.last_write_time()))
        );
        drop(file);
        assert!(!v.catalog.recheck.lock().unwrap().is_empty());
        v.refresh_attrs(&disk);
        assert_ne!(v.rows[slot].revision, old);
        assert!(v
            .paths(id)
            .all(|i| v.catalog.attrs.get(i).0 == 5 && v.catalog.attrs.get(i).1 > 1));
        fs::write(&b, b"updated")?;
        v.sync()?;
        assert!(v.paths(id).all(|i| v.catalog.attrs.get(i).1 == 0));
        while !v.catalog.dirty.is_empty() {
            v.refresh_attrs(&disk);
        }
        assert!(v
            .paths(id)
            .all(|i| v.catalog.attrs.get(i).0 == 7 && v.catalog.attrs.get(i).1 != 0));
        fs::rename(&b, &c)?;
        v.sync()?;
        assert_eq!(v.paths(id).count(), 2);
        assert!(v
            .paths(id)
            .any(|i| v.rows[i].node.name.get(&v.names) == "renamed.zztest"));
        // 在同一次回放中移除同目录下两个不同文件的别名，两个原名都应保留。
        fs::remove_file(&c)?;
        fs::remove_file(&alias)?;
        v.sync()?;
        assert_eq!(v.paths(id).count(), 1);
        assert_eq!(v.paths(second_id).count(), 1);
        assert_eq!(
            v.rows[v.slots.get(second_id).unwrap()]
                .node
                .name
                .get(&v.names),
            "second.zztest"
        );
        assert_eq!(
            v.rows[v.slots.get(id).unwrap()].node.name.get(&v.names),
            "original.zztest"
        );
        assert_eq!(live, 2, "增量新建硬链接");
        // 目录曾被拒绝访问，错过移除别名的日志。下一轮完整核查应清除旧路径。
        v.remember(
            id,
            Node {
                parent: sub,
                name: "removed.zztest".into(),
            },
            (7, 1),
        );
        v.catalog.missed.insert(sub, (5, false));
        v.catalog.pending.push(sub);
        v.catalog_step(&disk, 1);
        assert!(v.catalog.missed.is_empty());
        assert_eq!(v.paths(id).collect::<Vec<_>>(), [slot]);
        Ok(())
    }));
    for file in [&a, &b, &c, &second, &alias, &root.join("roundtrip.idx")] {
        if file.exists() {
            fs::remove_file(file)?;
        }
    }
    fs::remove_dir(dir)?;
    fs::remove_dir(root)?;
    result.unwrap_or_else(|e| std::panic::resume_unwind(e))
}

#[test]
#[ignore = "在 NTFS 卷验证首次并行补扫、大目录回退、读取失败和硬链接属性"]
fn live_catalog_batches() -> io::Result<()> {
    let cwd = std::env::current_dir()?;
    let letter = cwd.to_string_lossy().chars().next().ok_or_else(invalid)?;
    let disk = open(letter)?;
    let (journal, _, pos) = journal(&disk)?;
    let mut v = Volume {
        letter,
        cursor: Some((journal, pos)),
        ..Default::default()
    };
    let name = format!("ZZBatch-{}", std::process::id());
    let root = cwd.join(&name);
    fs::create_dir(&root)?;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> io::Result<()> {
        let source = root.join(&name);
        fs::write(&source, b"test")?;
        for i in 0..66 {
            fs::create_dir(root.join(i.to_string()))?;
        }
        v.sync()?;
        let (id, first) = v
            .slots
            .iter()
            .find(|(_, i)| v.rows[*i].node.name.get(&v.names) == name)
            .ok_or_else(invalid)?;
        let parent = v.rows[first].node.parent;
        let mut dirs = vec![0; 66];
        for (&key, &slot) in &v.dirs {
            let node = &v.folders[slot].node;
            if node.parent == parent {
                let i = node.name.get(&v.names).parse::<usize>().unwrap();
                dirs[i] = key;
            }
        }
        assert!(!dirs.contains(&0));
        // 不再回放日志，确保新增路径只能来自目录核查。末尾两个目录最先出队。
        fs::remove_dir(root.join("65"))?;
        for i in 0..1025 {
            File::create_new(root.join("64").join(i.to_string()))?;
        }
        // 让别名排在首个 64 KiB 页面之后，同时保持在预读条数上限内。
        for i in 0..768 {
            File::create_new(root.join("63").join(i.to_string()))?;
        }
        for i in 0..65 {
            fs::hard_link(&source, root.join(i.to_string()).join("alias"))?;
        }
        let removed = dirs[65];
        let large_id = dirs[64];
        v.catalog.pending = dirs;
        while !v.catalog.pending.is_empty() {
            v.catalog_step(&disk, 1024);
        }
        assert!(v.catalog.complete);
        assert_eq!(v.catalog.missed.len(), 1);
        assert!(v.catalog.missed.contains_key(&removed));
        let aliases = v.paths(id).filter(|&i| i != first).collect::<Vec<_>>();
        assert_eq!(aliases.len(), 65);
        assert!(aliases.iter().all(|&i| v.catalog.attrs.get(i).0 == 4));

        // 强制每次只读一页，验证同一目录跨批次时不会提前完成或漏掉末页的别名。
        v.sync()?;
        let large = root.join("64");
        v.catalog.complete = false;
        v.catalog.pending.push(large_id);
        for alias in ["!first", "zlast"] {
            fs::hard_link(&source, large.join(alias))?;
        }
        v.catalog_until(&disk, 1, Instant::now());
        assert_eq!(v.catalog.pending, [large_id]);
        assert!(!v.catalog.complete);
        assert_eq!(v.paths(id).count(), 67);
        for _ in 0..10 {
            if v.catalog.complete {
                break;
            }
            v.catalog_until(&disk, 1, Instant::now());
        }
        assert!(v.catalog.complete);
        assert_eq!(v.paths(id).count(), 68);
        // 续读期间回放改名和删除日志，整目录核对不能与续读共用位置。
        v.sync()?;
        v.catalog.complete = false;
        v.catalog.pending.push(large_id);
        v.catalog_until(&disk, 1, Instant::now());
        fs::rename(large.join("!first"), large.join("!new"))?;
        fs::remove_file(large.join("zlast"))?;
        v.sync()?;
        while !v.catalog.complete {
            v.catalog_step(&disk, 1);
        }
        let mut names = v
            .paths(id)
            .filter_map(|i| {
                let node = &v.rows[i].node;
                (node.parent == large_id).then(|| node.name.get(&v.names))
            })
            .collect::<Vec<_>>();
        names.sort_unstable();
        assert_eq!(names, ["!new", "alias"]);
        Ok(())
    }));
    fs::remove_dir_all(root)?;
    result.unwrap_or_else(|e| std::panic::resume_unwind(e))
}

#[test]
fn mft_batches_preserve_order_and_stop_on_error() -> io::Result<()> {
    let mut next = 0;
    let mut seen = 0;
    let error = Volume::stream_mft(
        &mut [|buf: &mut [u8]| {
            if next == 32 {
                return Err(io::Error::from_raw_os_error(5));
            }
            next += 1;
            buf[..next].fill(next as u8);
            Ok(Some(next))
        }],
        |batch| {
            seen += 1;
            assert_eq!(batch, vec![seen as u8; seen]);
            Ok(())
        },
    )
    .unwrap_err();
    assert_eq!(seen, 32);
    assert_eq!(error.raw_os_error(), Some(5));
    // 消费端拒绝首批时不能等待生产端读完整卷，也不能卡在缓冲区回收上。
    let mut reads = 0;
    let error = Volume::stream_mft(
        &mut [|_: &mut [u8]| {
            reads += 1;
            Ok(Some(1))
        }],
        |_| Err(invalid()),
    )
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!((1..=2).contains(&reads));
    Volume::stream_mft(&mut [|_: &mut [u8]| Ok(None)], |_| {
        panic!("空卷不应产生批次")
    })
}

#[test]
fn mft_split_keeps_whole_records_with_reused_numbers() -> io::Result<()> {
    let first = record((55 << 48) | 81, 5, "a", false, 0);
    let second = record((2 << 48) | 95, 5, "目录", true, 0);
    let mut page = first.clone();
    page.extend(second);
    assert_eq!(Volume::mft_prefix(&page, 81)?, 0);
    assert_eq!(Volume::mft_prefix(&page, 89)?, first.len());
    assert_eq!(Volume::mft_prefix(&page, 95)?, first.len());
    assert_eq!(Volume::mft_prefix(&page, 96)?, page.len());
    page.pop();
    assert!(Volume::mft_prefix(&page, 96).is_err());
    Ok(())
}

#[test]
fn mft_growth_keeps_sparse_ids_sequences_and_utf16_boundaries() -> io::Result<()> {
    let mut v = Volume::default();
    let old = (1u64 << 48) | 12000;
    let new = (2u64 << 48) | 12000;
    let mut bytes = record(old, 5, "早到的记录", false, 0);
    bytes.extend(record(u64::MAX, 5, "稀疏", false, 0));
    let mut broken = record(31, 5, "abc", false, 0);
    broken[64..66].copy_from_slice(&0xd800u16.to_le_bytes());
    bytes.extend(broken);
    bytes.extend(record(32, 5, "资料📁", true, 0));
    for id in 100..5300 {
        bytes.extend(record(id, 32, "x", false, 0));
    }
    bytes.extend(record(new, 5, "新序列🚀", false, 0));
    v.records(&bytes, false)?;
    assert_eq!(v.skipped, 1);
    assert_eq!(v.folders[0].node.name.get(&v.names), "资料📁");
    assert_eq!(v.slots.len(), 5203);
    assert_eq!(v.slots.iter().count(), v.slots.len());
    assert_eq!(v.slots.dense.len(), 12001);
    for (id, expected) in [
        (old, "早到的记录"),
        (new, "新序列🚀"),
        (u64::MAX, "稀疏"),
        (100, "x"),
    ] {
        assert_eq!(
            v.rows[v.slots.get(id).unwrap()].node.name.get(&v.names),
            expected
        );
    }
    v.records(&record(old, 5, "早到的记录", false, 0x200), true)?;
    assert!(v.slots.get(old).is_none());
    assert!(v.slots.get(new).is_some());
    Ok(())
}

#[test]
fn file_records_preserve_full_ids_and_reused_slots() -> io::Result<()> {
    let mut table = FileRecords::new((0..6000).map(|i| i as u64))?;
    let old = (1u64 << 48) | 25;
    let next = (2u64 << 48) | 25;
    let mut expected = std::collections::HashMap::new();
    assert_eq!(table.dense.len(), 6000);
    // 初建时只登记首条路径。同一记录号下的不同序列和表外编号分别保留。
    for (id, first) in [(old, 0), (next, 65535), (u64::MAX, 65536)] {
        assert_eq!(table.insert_initial(id, first), None);
        assert_eq!(table.insert_initial(id, first + 1), Some(first));
        assert_eq!(table.get(id), Some(first));
        expected.insert(id, first);
    }
    assert_eq!(table.len(), expected.len());
    for (id, slot) in [
        (old, 0),
        (next, 65535),
        (u64::MAX, 4),
        (6, 3456789),
        (0, 0),
        (old, 7),
    ] {
        table.insert(id, slot);
        expected.insert(id, slot);
    }
    assert_eq!(table.remove(old), Some(7));
    expected.remove(&old);
    assert_eq!(table.get(old), None);
    assert_eq!(table.get(next), Some(65535));
    // 记录号相同的项从备用表回到密集表时，只保留一个映射。
    table.insert(next, 70000);
    expected.insert(next, 70000);
    assert_eq!(table.len(), expected.len());
    assert_eq!(
        table.iter().collect::<std::collections::HashMap<_, _>>(),
        expected
    );
    for (id, i) in expected {
        assert_eq!(table.remove(id), Some(i));
    }
    assert!(table.is_empty());
    let mut sparse = FileRecords::new((0..6000).map(|i| u64::MAX - i as u64))?;
    assert!(sparse.dense.is_empty());
    assert_eq!(sparse.insert_initial(u64::MAX, 0), None);
    assert_eq!(sparse.insert_initial(u64::MAX, 1), Some(0));
    Ok(())
}

#[test]
fn literal_offsets_match_scalar_search_at_block_edges() {
    // 相邻字节相差 1 时，整字减法的借位可能多标一个候选。中间字节仍须比较。
    for key in [
        "",
        "a",
        "5",
        ".",
        "ap",
        "aa",
        "a1a",
        "1a",
        "aZ",
        "Zz0",
        "é",
        "文a",
        "a😀",
        "很长的查询.dat",
    ] {
        let matcher = Matcher::new(key);
        let needle = key.as_bytes();
        let check = |bytes: &[u8]| {
            let expected = if needle.is_empty() {
                Some(0)
            } else {
                bytes.windows(needle.len()).position(|window| {
                    if needle.iter().any(u8::is_ascii_lowercase) {
                        window.eq_ignore_ascii_case(needle)
                    } else {
                        window == needle
                    }
                })
            };
            assert_eq!(matcher.find_bytes(bytes), expected, "{key:?} {bytes:?}");
        };
        for len in 0..=68 {
            let mut bytes = b"ba\x60{A_5.04!09\xc3\xa9"
                .iter()
                .copied()
                .cycle()
                .take(len)
                .collect::<Vec<_>>();
            check(&bytes);
            for i in 0..=len {
                let end = i + needle.len();
                if end > len {
                    break;
                }
                let old = bytes[i..end].to_vec();
                bytes[i..end].copy_from_slice(needle);
                if i % 2 != 0 {
                    bytes[i..end].make_ascii_uppercase();
                }
                check(&bytes);
                bytes[i..end].copy_from_slice(&old);
            }
        }
    }
}

#[test]
fn packed_name_flags_and_offsets_are_independent() {
    let mut pool = String::new();
    let longest = "a".repeat(Name::MAX);
    for text in ["", "A", "中", "É", "İ", "K", "🗂", &longest, "a.文"] {
        let start = pool.len();
        let n = Name::push(&mut pool, text);
        assert_eq!(n.range(), start..pool.len());
        assert_eq!(n.get(&pool), text);
        assert_eq!(n.is_ascii(), text.is_ascii());
        assert_eq!(n.needs_fold(), matches!(text, "É" | "İ" | "K"));
    }
}

#[test]
fn compact_names_preserve_case_and_match_order() -> io::Result<()> {
    let mut v = Volume {
        letter: 'C',
        ..Default::default()
    };
    v.records(&record(11, 5, "原目录", true, 0), false)?;
    v.records(&record(11, 5, "Dir", true, 0x2000), true)?;
    for (id, name) in ["aBC52.TXT", "AbC52", "前缀ABC52", "İKÉ.txt", "丢弃"]
        .iter()
        .enumerate()
    {
        v.records(&record(20 + id as u64, 11, name, false, 0), false)?;
    }
    v.unlink(24, 4);
    let live = v.names.len() - v.dead;
    v.compact_names();
    assert_eq!(v.names.len(), live);
    assert_eq!(v.dead, 0);
    assert_eq!(std::mem::size_of::<Row>(), 24);
    let index = wrap(v);
    for query in ["aBc52", "52.TXt", "前缀aBC", "i\u{307}ké", "K", "丢弃", "5"] {
        let expected = index.find(query);
        assert_eq!(
            index
                .page(query, 0, |_| Some((0, 1)))
                .1
                .into_iter()
                .map(|r| r.0)
                .collect::<Vec<_>>(),
            expected
        );
        assert_eq!(
            index
                .candidates(query, 0, 2)?
                .iter()
                .filter_map(Candidate::path)
                .collect::<Vec<_>>(),
            expected
        );
    }
    assert_eq!(
        index.find("abC52"),
        [r"C:\Dir\AbC52", r"C:\Dir\aBC52.TXT", r"C:\Dir\前缀ABC52"].map(PathBuf::from)
    );
    assert_eq!(index.find("ké"), [PathBuf::from(r"C:\Dir\İKÉ.txt")]);
    assert!(index.find("丢弃").is_empty());
    Ok(())
}

#[test]
#[ignore = "需要运行新版索引服务，验证搜索分页、拼音和旧版本游标"]
fn live_search_pages() -> io::Result<()> {
    let id = std::process::id();
    let session = format!("{id:032x}");
    let dir = std::env::current_dir()?.join(format!("ZZPageProbe-{id}"));
    fs::create_dir(&dir)?;
    let paths: Vec<_> = (0..137)
        .map(|i| dir.join(format!("🐾重庆银行-{i}.txt")))
        .collect();
    let result = std::panic::catch_unwind(|| -> io::Result<()> {
        for path in &paths {
            File::create_new(path)?;
        }
        pipe::prepare(true)?;
        let q = format!(r#""{}\" file:smart:cqyh"#, dir.display());
        let mut cursor = None;
        let mut seen = std::collections::HashSet::new();
        let mut old = None;
        for _ in 0..10 {
            let (hits, next) = pipe::search_page(&session, 1, &q, cursor)?;
            assert!(hits.len() <= 50);
            for (path, marks) in hits {
                assert_eq!(marks, [[2, 6]]);
                assert!(seen.insert(path));
            }
            if cursor.is_none() {
                old = next;
            }
            cursor = next;
            if cursor.is_none() {
                break;
            }
        }
        assert!(cursor.is_none());
        assert_eq!(seen, paths.iter().cloned().collect());
        assert!(old.is_some());
        let empty = format!(r#""{}\" missing"#, dir.display());
        assert!(pipe::search_page(&session, 2, &empty, None)?.0.is_empty());
        assert!(pipe::search_page(&session, 1, &q, old).is_err());
        let (partial, next) = pipe::search_page_with_progress(&session, 3, &q, None, true)?;
        assert_eq!(partial.len(), 50);
        let live = format!("{q} content:sample");
        assert_eq!(
            pipe::search_page_with_progress(&session, 4, &live, None, true)?,
            (vec![], None)
        );
        assert!(next.is_some());
        assert!(pipe::search_page_with_progress(&session, 3, &q, next, true).is_err());
        let (complete, second) = pipe::search_page(&session, 5, &q, None)?;
        assert_eq!(partial, complete);
        // 计数后移除第二页开头的 16 项，补位后继续到末页，不得重复读取补过的路径。
        let (original, _) = pipe::search_page(&session, 5, &q, second)?;
        assert_eq!(original.len(), 50);
        for (path, _) in &original[..16] {
            assert!(paths.contains(path));
            fs::remove_file(path)?;
            assert!(seen.remove(path));
        }
        let (filled, tail) = pipe::search_page(&session, 5, &q, second)?;
        assert_eq!(filled.len(), 50);
        assert_eq!(filled[..34], original[16..]);
        assert!(tail.is_some());
        let (last, end) = pipe::search_page(&session, 5, &q, tail)?;
        assert_eq!(last.len(), 21);
        assert!(end.is_none());
        for (path, _) in complete.into_iter().chain(filled).chain(last) {
            assert!(seen.remove(&path));
        }
        assert!(seen.is_empty());
        Ok(())
    });
    for path in &paths {
        if path.exists() {
            fs::remove_file(path)?;
        }
    }
    fs::remove_dir(dir)?;
    result.unwrap_or_else(|e| std::panic::resume_unwind(e))
}

#[test]
#[ignore = "只读同一份卷快照，对比两组模糊检索的候选数和中位时间"]
fn snapshot_fuzzy_benchmark() -> io::Result<()> {
    let Some(root) = std::env::var_os("ZZ_SNAPSHOT_CHECK") else {
        return Ok(());
    };
    let mut volumes = Vec::new();
    for letter in ['C', 'D'] {
        let bytes = fs::read(PathBuf::from(&root).join(format!("{letter}.idx")))?;
        let serial = u32::from_le_bytes(number(&bytes, 8)?);
        volumes.push(Volume::decode(letter, serial, &bytes)?);
    }
    let index = Index {
        volumes,
        last: Instant::now(),
    };
    let workers = std::thread::available_parallelism()?.get().min(12);
    for word in ["fuzzy:rdme", "file:fuzzy:raedme"] {
        let mut elapsed = Vec::new();
        let mut count = None;
        for i in 0..16 {
            let start = Instant::now();
            let hits = index.candidates(word, 0, workers)?;
            if i != 0 {
                elapsed.push(start.elapsed());
            }
            assert_eq!(*count.get_or_insert(hits.len()), hits.len());
        }
        elapsed.sort_unstable();
        println!(
            "{word}: {} candidates, median {:?}",
            count.unwrap(),
            elapsed[7]
        );
    }
    Ok(())
}
