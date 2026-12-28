use std::time::Instant;
use zz_file_index::Index;
fn main() -> std::io::Result<()> {
    println!("正在建立本地磁盘索引，请稍候…");
    let start = Instant::now();
    let mut index = Index::build()?;
    println!("{:?} {:?}", start.elapsed(), index.status());
    if !std::env::args().any(|arg| arg == "--bench") {
        use std::io::{self, Write};
        loop {
            print!("输入文件或文件夹查询条件，:refresh 重建索引，直接回车退出 > ");
            io::stdout().flush()?;
            let mut line = String::new();
            io::stdin().read_line(&mut line)?;
            let key = line.trim();
            if key.is_empty() {
                break;
            }
            if key == ":refresh" {
                index = Index::build()?;
                println!("{:?}", index.status());
                continue;
            }
            if let Err(e) = index.sync() {
                eprintln!("{e}");
                continue;
            }
            let lower = key.to_ascii_lowercase();
            if lower.contains("size:") || lower.contains("dm:") {
                index.prepare_properties()?;
            }
            let t = Instant::now();
            let hits = index.find(key);
            println!(
                "显示 {} 条，最多 50 条，查询耗时 {:?}",
                hits.len(),
                t.elapsed()
            );
            for path in hits {
                println!("{}", path.display())
            }
        }
        return Ok(());
    }
    for q in [
        "Everything.exe",
        "ZZSearch.exe",
        "notepad.exe",
        "合同",
        "unlikely_72c1b6f_file",
        "photo",
    ] {
        let t = Instant::now();
        let hits = index.find(q);
        println!(
            "{} {:?} {} exact={} {}",
            q,
            t.elapsed(),
            hits.len(),
            hits.iter()
                .filter(|p| p.file_name().unwrap().eq_ignore_ascii_case(q))
                .count(),
            hits.iter().all(|p| p.is_absolute())
        );
    }
    index.sync()
}
