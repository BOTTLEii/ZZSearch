use super::{extension, Options, Result, Success};
use serde_json::Value;
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

fn executable(engine: &str) -> Result<PathBuf> {
    let key = format!("ZZCONVERT_{}", engine.to_ascii_uppercase());
    let mut path = env::var_os(&key).map(PathBuf::from);
    if path.is_none() {
        let config = match env::var_os("ZZCONVERT_CONFIG") {
            Some(path) => PathBuf::from(path),
            None => env::current_exe()?.with_file_name("ZZConvert.engines.json"),
        };
        if config.try_exists()? {
            let data: Value = serde_json::from_slice(&fs::read(config)?)?;
            path = data[engine].as_str().map(PathBuf::from);
        }
    }
    path.filter(|p| p.is_absolute() && extension(p) == "exe" && p.is_file())
        .ok_or_else(|| format!("缺少 {engine}，请配置 {key} 或在面板选择组件").into())
}

fn filee(cmd: &mut Command, input: &Path, options: &Options, dir: &Path) -> Result<Success> {
    let data = tempfile::tempdir()?;
    let settings = env::var_os("ZZCONVERT_FILEE_DATA").map(PathBuf::from);
    if settings
        .as_ref()
        .is_some_and(|dir| !dir.is_absolute() || !dir.is_dir())
    {
        return Err("ZZCONVERT_FILEE_DATA 需要已存在的绝对目录".into());
    }
    cmd.env("FILEE_DATA_DIR", settings.as_deref().unwrap_or(data.path()))
        .env("TEMP", data.path())
        .env("TMP", data.path())
        .arg("convert")
        .arg(input)
        .arg("--to")
        .arg(&options.target)
        .arg("-o")
        .arg(dir)
        .arg("--json");
    if options.target == "jpg" {
        cmd.arg("--quality").arg(options.quality.to_string());
    }
    // Filee 的标准错误流是逐项事件，最终结果和警告由标准输出给出。
    let result = cmd.stderr(Stdio::null()).output()?;
    let report: Value = serde_json::from_slice(&result.stdout)
        .map_err(|_| format!("Filee 未返回可读结果，退出状态 {}", result.status))?;
    let file = &report["files"][0];
    if !result.status.success() || report["converted"] != 1 || file["state"] != "done" {
        let message = file["error"]
            .as_str()
            .or(report["error"].as_str())
            .unwrap_or("转换失败");
        let mut reason = format!("Filee · {message}");
        if let Some(engines) = file["needsEngines"].as_array() {
            reason.push_str(&format!("，需要组件 {}", strings(engines)));
        }
        return Err(reason.into());
    }
    let mut warnings = Vec::new();
    if let Some(msg) = file["notice"].as_str() {
        warnings.push(msg.to_owned());
    }
    if let Some(fonts) = file["missingFonts"].as_array() {
        warnings.push(format!("缺少字体 {}", strings(fonts)));
    }
    let outputs = file["outputs"]
        .as_array()
        .ok_or("Filee 未返回输出列表")?
        .iter()
        .map(|v| v.as_str().map(PathBuf::from).ok_or("Filee 输出路径无效"))
        .collect::<std::result::Result<_, _>>()?;
    Ok(Success {
        outputs,
        notice: warnings.join("，"),
    })
}

fn strings(list: &[Value]) -> String {
    list.iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join("、")
}

fn media(cmd: &mut Command, input: &Path, target: &str, dir: &Path) -> Result<Success> {
    let output = dir.join(format!("media.{target}"));
    cmd.args([
        "-nostdin",
        "-hide_banner",
        "-loglevel",
        "error",
        "-n",
        "-protocol_whitelist",
        "file",
        "-i",
    ])
    .arg(input);
    // 明确选择流，避免把封面当视频或为无音轨影片生成空音频。
    match target {
        "mp4" | "mkv" | "mov" | "webm" => {
            cmd.args([
                "-map",
                "0:V:0",
                "-map",
                "0:a:0?",
                "-vf",
                "pad=ceil(iw/2)*2:ceil(ih/2)*2",
                "-pix_fmt",
                "yuv420p",
            ]);
            if target == "webm" {
                cmd.args([
                    "-c:v",
                    "libvpx-vp9",
                    "-crf",
                    "32",
                    "-b:v",
                    "0",
                    "-c:a",
                    "libopus",
                ]);
            } else {
                cmd.args([
                    "-c:v", "libx264", "-preset", "veryfast", "-crf", "22", "-c:a", "aac",
                ]);
            }
        }
        "gif" => {
            cmd.args([
                "-map",
                "0:V:0",
                "-an",
                "-vf",
                "fps=12,scale=min(720\\,iw):-1:flags=lanczos",
                "-loop",
                "0",
            ]);
        }
        _ => {
            let codec = match target {
                "mp3" => "libmp3lame",
                "wav" => "pcm_s16le",
                "flac" => "flac",
                "ogg" => "libvorbis",
                "opus" => "libopus",
                "aac" | "m4a" => "aac",
                _ => return Err("不支持的音频目标".into()),
            };
            cmd.args(["-map", "0:a:0", "-vn", "-c:a", codec]);
        }
    }
    let result = cmd.arg(&output).stdout(Stdio::null()).output()?;
    if !result.status.success() {
        let msg = String::from_utf8_lossy(&result.stderr);
        return Err(format!(
            "FFmpeg · {}",
            msg.trim().chars().take(500).collect::<String>()
        )
        .into());
    }
    Ok(Success::single(output))
}

pub fn convert(
    engine: &str,
    input: &Path,
    options: &Options,
    folder: &Path,
    stem: &str,
) -> Result<Success> {
    let exe = executable(engine)?;
    let mut cmd = Command::new(&exe);
    cmd.current_dir(exe.parent().ok_or("组件目录无效")?)
        .stdin(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    let stage = tempfile::tempdir_in(std::path::absolute(folder)?)?;
    let dir = stage.path();
    let input = std::path::absolute(input)?;
    let result = match engine {
        "filee" => filee(&mut cmd, &input, options, dir)?,
        "ffmpeg" => media(&mut cmd, &input, &options.target, dir)?,
        _ => return Err("未知转换组件".into()),
    };
    // 只接收本轮临时目录的普通文件。全部验证通过后再发布，禁止接受外部路径。
    if result.outputs.is_empty() || fs::read_dir(dir)?.count() != result.outputs.len() {
        return Err("组件返回的文件清单与实际输出不符".into());
    }
    let mut seen = std::collections::HashSet::new();
    for path in &result.outputs {
        if path.parent() != Some(dir) || !seen.insert(path) || extension(path) != options.target {
            return Err("组件返回了异常输出路径或格式".into());
        }
        let meta = fs::symlink_metadata(path)?;
        if !meta.is_file() || meta.len() == 0 {
            return Err("没有生成有效文件".into());
        }
    }
    let ext = if options.target == "tgz" {
        "tar.gz"
    } else {
        &options.target
    };
    super::publish_group(stage, folder, stem, ext, result)
}
