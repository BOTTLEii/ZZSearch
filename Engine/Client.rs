use std::{
    io::{self, Write},
    time::Instant,
};
use zz_file_index::pipe;
fn status(refresh: bool) -> io::Result<()> {
    let t = Instant::now();
    for (letter, count, skipped, mode) in pipe::prepare(refresh)? {
        println!("{letter} {count} 项，跳过 {skipped} 项，{mode}")
    }
    println!("服务响应 {:.2?}", t.elapsed());
    Ok(())
}
fn run() -> io::Result<()> {
    println!("ZZ 文件搜索 · 正在连接本机索引服务…");
    status(false)?;
    if std::env::args().any(|s| s == "--bench") {
        let mut times = Vec::new();
        for _ in 0..5 {
            for q in [
                "Everything.exe",
                "ZZSearch.exe",
                "notepad.exe",
                "合同",
                "unlikely_72c1b6f_file",
                "photo",
            ] {
                let t = Instant::now();
                let hits = pipe::search(q)?;
                let elapsed = t.elapsed();
                times.push(elapsed);
                println!("{q}  {} 条  {elapsed:.2?}", hits.len());
            }
        }
        times.sort();
        println!(
            "30 次端到端查询  P50 {:.2?}  P95 {:.2?}",
            times[14], times[28]
        );
        return Ok(());
    }
    loop {
        print!(
            "搜索文件和目录（如 D: 报告 ext:pdf、folder:下载、*.txt），:refresh 刷新，回车退出 > "
        );
        io::stdout().flush()?;
        let mut line = String::new();
        io::stdin().read_line(&mut line)?;
        let q = line.trim();
        if q.is_empty() {
            break;
        }
        if q == ":refresh" {
            status(true)?;
            continue;
        }
        let t = Instant::now();
        let hits = pipe::search(q)?;
        println!(
            "显示 {} 条，最多 50 条，耗时 {:.2?}",
            hits.len(),
            t.elapsed()
        );
        for path in hits {
            println!("{}", path.display())
        }
    }
    Ok(())
}
fn main() {
    if let Err(e) = run() {
        eprintln!("{e}");
        if std::env::args().len() == 1 {
            let _ = io::stdin().read_line(&mut String::new());
        }
        std::process::exit(1)
    }
}
