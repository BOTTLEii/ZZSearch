use super::{data::decode, read_limited, Result};
use std::{io::Write, path::Path};
struct Cue {
    start: u64,
    end: u64,
    text: String,
}
fn time(s: &str) -> Result<u64> {
    let (clock, frac) = s.split_once([',', '.']).unwrap_or((s, "0"));
    let fields = clock
        .split(':')
        .map(str::parse::<u64>)
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let seconds = match fields.as_slice() {
        [h, m, s] if *h < 10000 && *m < 60 && *s < 60 => h * 3600 + m * 60 + s,
        [m, s] if *m < 600000 && *s < 60 => m * 60 + s,
        _ => return Err("非法字幕时间".into()),
    };
    if frac.is_empty() || frac.len() > 3 {
        return Err("时间精度超过毫秒".into());
    }
    Ok(seconds * 1000 + frac.parse::<u64>()? * 10u64.pow(3 - frac.len() as u32))
}
fn stamp(t: u64, to: &str) -> String {
    let (h, m, s, ms) = (t / 3600000, t / 60000 % 60, t / 1000 % 60, t % 1000);
    match to {
        "lrc" => format!("{:02}:{s:02}.{:02}", t / 60000, ms / 10),
        "ass" | "ssa" => format!("{h}:{m:02}:{s:02}.{:02}", ms / 10),
        _ => format!(
            "{h:02}:{m:02}:{s:02}{}{ms:03}",
            if to == "vtt" { '.' } else { ',' }
        ),
    }
}
fn parse(src: &str, s: &str) -> Result<Vec<Cue>> {
    let mut cues = Vec::new();
    match src {
        "lrc" => {
            for line in s.lines() {
                let mut rest = line.trim();
                let mut times = vec![];
                while let Some((tag, next)) = rest.strip_prefix('[').and_then(|v| v.split_once(']'))
                {
                    if tag.starts_with(|c: char| c.is_ascii_digit()) {
                        times.push(time(tag)?)
                    }
                    rest = next;
                }
                for start in times {
                    cues.push(Cue {
                        start,
                        end: start + 3000,
                        text: rest.to_owned(),
                    })
                }
            }
            cues.sort_by_key(|c| c.start);
            for i in 1..cues.len() {
                if cues[i].start > cues[i - 1].start {
                    cues[i - 1].end = cues[i].start
                }
            }
        }
        "ass" | "ssa" => {
            for line in s.lines().filter_map(|l| l.trim().strip_prefix("Dialogue:")) {
                let f: Vec<_> = line.splitn(10, ',').collect();
                if f.len() != 10 {
                    return Err("无效 ASS 对白".into());
                }
                let mut text = String::new();
                let mut tag = false;
                for c in f[9].chars() {
                    match c {
                        '{' => tag = true,
                        '}' => tag = false,
                        _ if !tag => text.push(c),
                        _ => (),
                    }
                }
                cues.push(Cue {
                    start: time(f[1].trim())?,
                    end: time(f[2].trim())?,
                    text: text.replace("\\N", "\n").replace("\\n", "\n"),
                })
            }
        }
        _ => {
            let mut lines = s.lines();
            while let Some(line) = lines.next() {
                let Some((a, b)) = line.split_once("-->") else {
                    continue;
                };
                let start = time(a.trim())?;
                let end = time(b.split_whitespace().next().ok_or("缺少结束时间")?)?;
                let text = lines
                    .by_ref()
                    .take_while(|l| !l.trim().is_empty())
                    .collect::<Vec<_>>()
                    .join("\n");
                cues.push(Cue { start, end, text });
            }
        }
    }
    if cues.is_empty() || cues.iter().any(|c| c.start >= c.end) {
        return Err("没有有效字幕或时间倒置".into());
    }
    Ok(cues)
}
pub fn convert(path: &Path, src: &str, to: &str, mut out: impl Write) -> Result<()> {
    let s = decode(&read_limited(path, 16)?, None)?;
    let cues = parse(src, &s)?;
    if to == "vtt" {
        writeln!(out, "WEBVTT\n")?
    }
    if matches!(to, "ass" | "ssa") {
        let (ver, key) = if to == "ass" {
            ("v4.00+", "Layer")
        } else {
            ("v4.00", "Marked")
        };
        writeln!(out,"[Script Info]\nScriptType: {ver}\n\n[Events]\nFormat: {key}, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text")?
    }
    for (i, c) in cues.iter().enumerate() {
        let a = stamp(c.start, to);
        let b = stamp(c.end, to);
        match to {
            "txt" => writeln!(out, "{}", c.text)?,
            "lrc" => writeln!(out, "[{a}]{}", c.text.replace('\n', " "))?,
            "ass" | "ssa" => writeln!(
                out,
                "Dialogue: {},{a},{b},Default,,0,0,0,,{}",
                if to == "ass" { "0" } else { "Marked=0" },
                c.text.replace('\n', "\\N")
            )?,
            _ => writeln!(out, "{}\n{a} --> {b}\n{}\n", i + 1, c.text)?,
        }
    }
    Ok(())
}
#[test]
fn timed_text() -> Result<()> {
    let p = tempfile::NamedTempFile::new()?;
    std::fs::write(
        p.path(),
        "1\r\n00:01:02,340 --> 00:01:05,200\r\n中文,one\r\ntwo\r\n",
    )?;
    for ext in ["ass", "ssa", "lrc", "vtt"] {
        let mut buf = vec![];
        convert(p.path(), "srt", ext, &mut buf)?;
        let cues = parse(ext, &String::from_utf8(buf)?)?;
        assert_eq!(cues[0].start, 62340);
        assert!(cues[0].text.contains("中文,one"));
    }
    assert!(parse("srt", "00:00:03,000 --> 00:00:01,000\nbad").is_err());
    Ok(())
}
