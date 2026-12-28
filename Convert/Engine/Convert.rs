mod animation;
mod archive;
mod data;
mod document;
mod external;
mod fixed;
mod font;
mod media;
mod package;
mod pdf;
mod picture;
mod sheet;
mod slides;
mod subtitle;
mod table;
mod xlsx;
use serde_json::json;
use std::{
    env,
    error::Error,
    fs,
    io::{self, BufRead, BufWriter, Write},
    path::{Path, PathBuf},
    process::ExitCode,
};
use tempfile::{NamedTempFile, TempPath};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
const FORMATS: &str = include_str!("Formats.txt");
const HELP: &str = concat!(
    "ZZConvert ",
    env!("CARGO_PKG_VERSION"),
    " · 图片、文档、数据、音视频等文件转换\n\
    ZZConvert.exe --to jpg [-o 输出目录] [--quality 85] [--jobs 1-4] [--json] 文件路径...\n\
    --jobs 默认为 1，按内存估算并发处理常用图片、CSV 和文本编码任务。\n\
    ZZConvert.exe --formats [--builtin]   查看输入、目标和所需引擎\n\
    ZZConvert.exe --builtin --merge --to pdf 图片或 PDF...\n\
    ZZConvert.exe --to extract --pages 1,3-5 文档.pdf（也可选 split、compress、shrink）\n\
    ZZConvert.exe --to frames 动画.webp（也支持 GIF、APNG 互转）\n\
    ZZConvert.exe --to utf8 [--from-encoding big5] 文本文件...\n\
    保留原件，重名编号。--builtin 禁止调用 Filee 和 FFmpeg。"
);

fn extension(path: &Path) -> String {
    let name = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase();
    for key in ["tgz", "txz", "tbz2", "tzst"] {
        if name.ends_with(&format!(".{}", archive::suffix(key))) {
            return key.into();
        }
    }
    match name.rsplit_once('.').map_or("", |(_, ext)| ext) {
        "jpeg" => "jpg",
        "tif" => "tiff",
        other => other,
    }
    .to_owned()
}

fn routes() -> impl Iterator<Item = (&'static str, &'static str, &'static str)> {
    FORMATS.lines().filter_map(|line| {
        let mut row = line.split_ascii_whitespace();
        Some((row.next()?, row.next()?, row.next()?))
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Engine {
    External(&'static str),
    Extract,
    Archive,
    Media,
    Fixed,
    Sheet,
    Write(Writer),
}

// 只写单个文件的引擎共用缓冲、临时文件和发布流程。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Writer {
    Image,
    Pdf,
    Document,
    Font,
    Subtitle,
    Encoding,
    Data,
    Table,
}

struct Route {
    engine: Engine,
    inputs: Vec<&'static str>,
    targets: Vec<&'static str>,
}

fn catalog() -> &'static [Route] {
    use std::sync::OnceLock;
    static CATALOG: OnceLock<Vec<Route>> = OnceLock::new();
    CATALOG.get_or_init(|| {
        routes()
            .map(|(name, from, to)| Route {
                engine: match name {
                    "filee" | "ffmpeg" => Engine::External(name),
                    "extract" => Engine::Extract,
                    "archive" => Engine::Archive,
                    "media" => Engine::Media,
                    "fixed" => Engine::Fixed,
                    "sheet" => Engine::Sheet,
                    "image" => Engine::Write(Writer::Image),
                    "pdf" => Engine::Write(Writer::Pdf),
                    "document" => Engine::Write(Writer::Document),
                    "font" => Engine::Write(Writer::Font),
                    "subtitle" => Engine::Write(Writer::Subtitle),
                    "encoding" => Engine::Write(Writer::Encoding),
                    "data" => Engine::Write(Writer::Data),
                    "table" => Engine::Write(Writer::Table),
                    _ => panic!("格式表中存在未知引擎 {name}"),
                },
                inputs: from.split(',').collect(),
                targets: to.split(',').collect(),
            })
            .collect()
    })
}

fn route(source: &str, target: &str) -> Option<Engine> {
    catalog()
        .iter()
        .find(|r| {
            (r.engine == Engine::Write(Writer::Image) || source != target)
                && r.inputs.contains(&source)
                && r.targets.contains(&target)
        })
        .map(|r| r.engine)
}

struct Success {
    outputs: Vec<PathBuf>,
    notice: String,
}
impl Success {
    fn single(path: PathBuf) -> Self {
        Self {
            outputs: vec![path],
            notice: String::new(),
        }
    }
}

struct Options {
    jobs: usize,
    builtin: bool,
    merge: bool,
    pages: Option<String>,
    encoding: Option<String>,
    target: String,
    quality: u8,
    folder: Option<PathBuf>,
    inputs: Vec<PathBuf>,
}

fn prompt(message: &str) -> Result<String> {
    print!("{message}");
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    let text = line.trim().trim_matches('"');
    if text.is_empty() {
        return Err("未输入内容".into());
    }
    Ok(text.to_owned())
}

fn parse(args: &[String], interactive: bool) -> Result<Options> {
    let mut target = None;
    let mut encoding = None;
    let mut builtin = false;
    let mut jobs = 1;
    let mut merge = false;
    let mut pages = None;
    let mut folder = None;
    let mut quality = None;
    let mut inputs = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--to" => target = Some(iter.next().ok_or("缺少目标格式")?.clone()),
            "-o" => {
                let dir = iter
                    .next()
                    .filter(|v| !v.is_empty() && !v.starts_with('-'))
                    .ok_or("缺少输出目录")?;
                folder = Some(PathBuf::from(dir));
            }
            "--quality" => quality = Some(iter.next().ok_or("缺少质量参数")?.parse::<u8>()?),
            "--from-encoding" => {
                encoding = Some(iter.next().ok_or("缺少源编码")?.to_ascii_lowercase())
            }
            "--jobs" => {
                jobs = iter.next().ok_or("缺少并发数")?.parse::<usize>()?;
                if !(1..=4).contains(&jobs) {
                    return Err("并发数范围为 1 到 4".into());
                }
            }
            "--builtin" => builtin = true,
            "--merge" => merge = true,
            "--pages" => pages = Some(iter.next().ok_or("缺少页码")?.clone()),
            "--json" => (),
            "--" => {
                inputs.extend(iter.map(PathBuf::from));
                break;
            }
            s if s.starts_with('-') => return Err(format!("未知参数 {s}").into()),
            s => inputs.push(PathBuf::from(s)),
        }
    }
    if interactive {
        println!("{HELP}");
        if inputs.is_empty() {
            inputs.push(prompt("文件路径 > ")?.into());
        }
        let ext = extension(&inputs[0]);
        for (engine, from, to) in routes().filter(|row| row.1.split(',').any(|s| s == ext)) {
            println!("{engine}  {from} → {to}");
        }
        target = Some(prompt("目标格式 > ")?);
    }
    let target = target.ok_or("请用 --to 指定目标格式")?.to_ascii_lowercase();
    let all_pdf = inputs.iter().all(|p| extension(p) == "pdf");
    let target = match target.as_str() {
        "pdf" if merge && all_pdf => "merge".into(),
        "pdf" if pages.is_some() && all_pdf => "extract".into(),
        "jpeg" => "jpg".into(),
        "tif" => "tiff".into(),
        "tar.gz" => "tgz".into(),
        "tar.xz" => "txz".into(),
        "tar.zst" => "tzst".into(),
        "tar.bz2" => "tbz2".into(),
        _ => target,
    };
    if !catalog()
        .iter()
        .any(|r| r.targets.contains(&target.as_str()))
    {
        return Err("未知目标格式，请用 --formats 查看清单".into());
    }
    if inputs.is_empty() {
        return Err("请指定文件路径".into());
    }
    if quality
        .is_some_and(|q| !matches!(target.as_str(), "jpg" | "shrink") || !(1..=100).contains(&q))
    {
        return Err("质量只适用于 JPG 或 shrink，范围为 1 到 100".into());
    }
    if encoding.is_some()
        && !catalog().iter().any(|r| {
            r.engine == Engine::Write(Writer::Encoding) && r.targets.contains(&target.as_str())
        })
    {
        return Err("--from-encoding 仅用于编码转换".into());
    }
    if (target == "extract") != pages.is_some() {
        return Err("提取 PDF 页需指定 --pages 1,3-5".into());
    }
    if target == "merge" {
        if !all_pdf || inputs.len() < 2 {
            return Err("合并至少需要两份 PDF".into());
        }
        merge = true;
    } else if merge
        && (target != "pdf"
            || inputs
                .iter()
                .any(|p| route(&extension(p), "pdf") != Some(Engine::Write(Writer::Pdf))))
    {
        return Err("--merge 仅限多张图片合并为 PDF".into());
    }
    Ok(Options {
        jobs,
        pages,
        builtin,
        merge,
        encoding,
        target,
        quality: quality.unwrap_or(85),
        folder,
        inputs,
    })
}

#[derive(Debug, PartialEq, Eq)]
enum ConversionError {
    Unsupported(String, String),
    ExternalDisabled(String, String),
    InputTooLarge(u64),
}

impl std::fmt::Display for ConversionError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Self::Unsupported(src, dst) => write!(f, "不支持 {src} → {dst}"),
            Self::ExternalDisabled(src, dst) => write!(f, "{src} → {dst} 需外部组件，已禁用"),
            Self::InputTooLarge(mib) => write!(f, "文件超过 {mib} MiB"),
        }
    }
}

impl Error for ConversionError {}

// 限制真实读取量，防止检查完文件长度后又有内容追加。
fn limited_reader(file: fs::File, mib: u64) -> Result<(io::Take<fs::File>, usize)> {
    use io::Read;
    let max = mib * 1024 * 1024;
    let size = file.metadata()?.len();
    if size > max {
        return Err(ConversionError::InputTooLarge(mib).into());
    }
    Ok((file.take(max + 1), size.try_into()?))
}

fn read_limited(path: &Path, mib: u64) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    read_limited_into(path, mib, &mut buf)?;
    Ok(buf)
}

fn read_limited_into(path: &Path, mib: u64, buf: &mut Vec<u8>) -> Result<()> {
    use io::Read;
    let (mut reader, size) = limited_reader(fs::File::open(path)?, mib)?;
    // 留一个字节探测 EOF，避免文件恰好填满缓冲时扩容。
    buf.clear();
    buf.try_reserve_exact(size + 1)?;
    reader.read_to_end(buf)?;
    if reader.limit() == 0 {
        return Err(ConversionError::InputTooLarge(mib).into());
    }
    Ok(())
}

// 编码与发布分开，批量任务始终按输入顺序分配文件名。
enum Prepared {
    Published(Success),
    File {
        folder: PathBuf,
        stem: String,
        suffix: String,
        tmp: TempPath,
        notice: String,
    },
}

#[derive(Default)]
struct OutputNames {
    last: PathBuf,
    next: usize,
}

impl OutputNames {
    fn finish(&mut self, item: Prepared) -> Result<Success> {
        match item {
            Prepared::Published(result) => Ok(result),
            Prepared::File {
                folder,
                stem,
                suffix,
                tmp,
                notice,
            } => {
                // 只缓存本批连续同名项的下一个候选编号，最终仍原子地拒绝覆盖。
                let key = folder.join(format!("{stem}.{suffix}"));
                if key != self.last {
                    self.last = key;
                    self.next = 0;
                }
                let path = publish_next(&folder, &stem, &suffix, tmp, &mut self.next)?;
                Ok(Success {
                    outputs: vec![path],
                    notice,
                })
            }
        }
    }
}

fn prepare(input: &Path, options: &Options) -> Result<Prepared> {
    // 隔离第三方解析器的异常，避免单个损坏文件中断整个批次。
    std::panic::catch_unwind(|| convert_one(input, options))
        .unwrap_or_else(|_| Err("文件解析异常，已跳过该项".into()))
}
fn convert_one(input: &Path, options: &Options) -> Result<Prepared> {
    if !input.is_file() {
        return Err("请输入现有的普通文件".into());
    }
    let source = extension(input);
    let ext = options.target.as_str();
    let engine = route(&source, ext)
        .ok_or_else(|| ConversionError::Unsupported(source.clone(), ext.into()))?;
    if options.builtin && matches!(engine, Engine::External(_)) {
        return Err(ConversionError::ExternalDisabled(source, ext.into()).into());
    }
    let folder = options
        .folder
        .as_deref()
        .or_else(|| input.parent().filter(|p| !p.as_os_str().is_empty()))
        .unwrap_or(Path::new("."));
    let stem = input.file_stem().ok_or("缺少文件名")?.to_string_lossy();
    let stem = if matches!(source.as_str(), "tgz" | "txz" | "tbz2" | "tzst")
        && stem.to_ascii_lowercase().ends_with(".tar")
    {
        &stem[..stem.len() - 4]
    } else {
        &stem
    };
    fs::create_dir_all(folder)?;
    let writer = match engine {
        Engine::External(name) => {
            return external::convert(name, input, options, folder, stem).map(Prepared::Published)
        }
        Engine::Extract => {
            return picture::extract(input, folder, stem, ext).map(Prepared::Published)
        }
        Engine::Archive => {
            return archive::convert(input, &source, ext, folder, stem).map(Prepared::Published)
        }
        Engine::Media => {
            return media::convert(input, &source, ext, folder, stem).map(Prepared::Published)
        }
        Engine::Fixed => {
            return fixed::convert(input, ext, folder, stem, options.quality)
                .map(Prepared::Published)
        }
        Engine::Sheet => {
            return sheet::convert(input, &source, ext, folder, stem).map(Prepared::Published)
        }
        Engine::Write(Writer::Pdf)
            if matches!(ext, "merge" | "split" | "extract" | "compress" | "shrink") =>
        {
            return pdf::tools::convert(input, folder, stem, options).map(Prepared::Published)
        }
        Engine::Write(Writer::Pdf) if matches!(ext, "png" | "jpg") => {
            return pdf::render(input, folder, stem, ext, options.quality).map(Prepared::Published)
        }
        Engine::Write(w) => w,
    };
    let mut tmp = NamedTempFile::new_in(folder)?;
    {
        let mut output = BufWriter::with_capacity(64 * 1024, tmp.as_file_mut());
        match writer {
            Writer::Pdf => match ext {
                "xlsx" => pdf::table::convert(input, &mut output)?,
                "pptx" => slides::from_pdf(input, &mut output)?,
                "txt" => output.write_all(pdf::extract(input)?.as_bytes())?,
                "pdf" if options.merge => pdf::images(&options.inputs, &mut output)?,
                "pdf" => pdf::images(&[input.to_path_buf()], &mut output)?,
                _ => return Err("未知 PDF 目标".into()),
            },
            Writer::Document => document::convert(input, &source, ext, &mut output)?,
            Writer::Font => font::convert(input, &source, ext, &mut output)?,
            Writer::Subtitle => subtitle::convert(input, &source, ext, &mut output)?,
            Writer::Encoding => data::recode(input, options.encoding.as_deref(), ext, &mut output)?,
            Writer::Data => data::convert(input, &source, ext, &mut output)?,
            Writer::Table => table::write(input, &source, ext, &mut output)?,
            Writer::Image => picture::write(input, ext, options.quality, &mut output)?,
        }
        output.flush()?;
    }
    let suffix = match writer {
        Writer::Encoding => source.as_str(),
        Writer::Data if matches!(ext, "pretty" | "minify") => "json",
        _ => ext,
    };
    let mut notice = String::new();
    if source == "pdf" && ext == "xlsx" {
        notice = "按文字层坐标推断行列，页间留空行。请核对错列，扫描件不做 OCR。".into()
    }
    if source == "pdf" && ext == "pptx" {
        notice = "每页转为一张图片幻灯片，文字不可编辑。".into()
    }
    if writer == Writer::Document {
        notice = match (source.as_str(), ext) {
            ("docx", "html") => "保留常见文字样式、表格与内嵌位图，浮动布局和页眉页脚可能丢失。",
            ("docx", "pdf") => "按标题、段落、简单表格与内嵌位图重排，分页可能不同。",
            ("docx", "md") => "保留常见标题和文字强调，不导出图片和复杂版式。",
            _ => "按正文转换，不保留复杂排版、图片、附件或交互内容。",
        }
        .into()
    }
    if (writer == Writer::Image || (writer == Writer::Pdf && ext == "pdf"))
        && matches!(
            source.as_str(),
            "gif"
                | "tiff"
                | "ico"
                | "psd"
                | "svg"
                | "svgz"
                | "exr"
                | "hdr"
                | "dds"
                | "avif"
                | "heic"
                | "heif"
        )
    {
        notice = "只导出首帧、首页、主图或合成图，矢量图不读取外部资源，动态范围可能变化。".into();
    }
    if writer == Writer::Image && matches!(source.as_str(), "gif" | "apng") {
        notice = if matches!(ext, "gif" | "webp" | "apng") {
            "动图按帧转换，GIF 颜色、透明度及帧时长精度有限。"
        } else {
            "动图仅取首帧，导出全部帧请选 frames。"
        }
        .into()
    }
    Ok(Prepared::File {
        folder: folder.to_owned(),
        stem: stem.to_owned(),
        suffix: suffix.to_owned(),
        tmp: tmp.into_temp_path(),
        notice,
    })
}

fn publish_group(
    stage: tempfile::TempDir,
    folder: &Path,
    stem: &str,
    ext: &str,
    mut result: Success,
) -> Result<Success> {
    if result.outputs.is_empty() {
        return Err("没有可导出的内容".into());
    }
    let dir = stage.path();
    if let [path] = result.outputs.as_mut_slice() {
        *path = publish(folder, stem, ext, TempPath::try_from_path(path.clone())?)?;
    } else {
        // 多页或多工作表按目录整体发布，文件名和顺序沿用组件清单。
        let dest = destination(folder, &format!("{stem}-{ext}"), "", &mut 0, |path| {
            if path.try_exists()? {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            fs::rename(dir, path)
        })?;
        let _ = stage.keep();
        for path in &mut result.outputs {
            *path = dest.join(path.file_name().ok_or("缺少结果名称")?);
        }
    }
    Ok(result)
}

fn publish(folder: &Path, stem: &str, ext: &str, file: TempPath) -> Result<PathBuf> {
    publish_next(folder, stem, ext, file, &mut 0)
}

fn publish_next(
    folder: &Path,
    stem: &str,
    ext: &str,
    file: TempPath,
    next: &mut usize,
) -> Result<PathBuf> {
    let mut pending = Some(file);
    destination(folder, stem, ext, next, |path| {
        pending
            .take()
            .expect("仍有待发布的文件")
            .persist_noclobber(path)
            .map_err(|e| {
                pending = Some(e.path);
                e.error
            })
    })
}

fn destination(
    folder: &Path,
    stem: &str,
    ext: &str,
    next: &mut usize,
    mut save: impl FnMut(&Path) -> io::Result<()>,
) -> Result<PathBuf> {
    // 同目录临时文件写完后再发布，避免并发任务在检查重名与写入之间互相覆盖。
    let suffix = if ext.is_empty() {
        String::new()
    } else {
        format!(".{ext}")
    };
    for n in *next..10000 {
        let name = if n == 0 {
            format!("{stem}{suffix}")
        } else {
            format!("{stem} ({n}){suffix}")
        };
        let path = folder.join(name);
        // 首次冲突后先跳过已存在的文件，避免对每个旧编号都调用一次重命名。
        // 仍用 persist_noclobber 发布，探测结束后出现的并发写入也不会被覆盖。
        if n > *next && !ext.is_empty() && path.try_exists()? {
            continue;
        }
        match save(&path) {
            Ok(()) => {
                *next = n + 1;
                return Ok(path);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Err("同名文件过多".into())
}

fn worker_options(args: Vec<String>) -> Result<Options> {
    let prefetch = args.first().is_some_and(|s| s == "--prefetch");
    let mut options = parse(&args[usize::from(prefetch)..], false)?;
    if prefetch {
        if options.merge || options.inputs.len() > 4 {
            return Err("预取只支持至多四个独立文件".into());
        }
        options.jobs = options.inputs.len();
    } else if !options.merge && options.inputs.len() != 1 {
        return Err("每次只接受一个文件或一组合并输入".into());
    }
    Ok(options)
}

// 仅把有限的错误分类交给窗口统计，详细错误仍只用于单项提示。
fn failure_code(error: &(dyn Error + 'static)) -> u8 {
    match error.downcast_ref::<ConversionError>() {
        Some(ConversionError::Unsupported(..)) => 1,
        Some(ConversionError::ExternalDisabled(..)) => 2,
        Some(ConversionError::InputTooLarge(..)) => 3,
        None => match error.downcast_ref::<io::Error>().map(io::Error::kind) {
            Some(io::ErrorKind::PermissionDenied) => 4,
            Some(io::ErrorKind::NotFound) => 5,
            Some(_) => 6,
            None => 0,
        },
    }
}

// 窗口逐项确认输出。首项完成就发送进度，不等待整组中最慢的文件。
fn worker(input: impl BufRead, mut output: impl Write) -> io::Result<()> {
    let mut send = |result: Result<Success>, queued: usize| {
        let mut reply = match result {
            Ok(item) => {
                json!({"output":item.outputs[0],"outputs":item.outputs,"notice":item.notice})
            }
            Err(err) => json!({"error":err.to_string(), "failure":failure_code(err.as_ref())}),
        };
        if queued > 0 {
            reply["queued"] = json!(queued);
        }
        writeln!(output, "{reply}")?;
        output.flush()
    };
    let mut requests = input
        .lines()
        .map(|line| line.map(|s| serde_json::from_str::<Vec<String>>(&s)))
        .peekable();
    // 面板每批启动一个工作进程。跨预取组沿用候选编号，避免重复扫描已经发布的同名文件。
    let mut names = OutputNames::default();
    while let Some(request) = requests.next() {
        let options = match request?.map_err(Into::into).and_then(worker_options) {
            Ok(options) => options,
            Err(err) => {
                send(Err(err), 0)?;
                continue;
            }
        };
        // 复杂格式和探测失败时只处理当前文件，后续项由窗口重新提交。
        let count = if options.merge {
            1
        } else {
            batch_len(&options.inputs, &options)
        };
        let mut left = count;
        let mut status = Ok(());
        prepare_group(&options.inputs[..count], &options, |_, item| {
            if left == 0 || status.is_err() {
                return;
            }
            // 关闭输入或改发新请求即放弃本组剩余临时文件，新请求留给外层处理。
            if left != count
                && requests
                    .next_if(|r| matches!(r, Ok(Ok(args)) if args.as_slice() == ["--next"]))
                    .is_none()
            {
                left = 0;
                names = OutputNames::default();
                return;
            }
            left -= 1;
            status = send(item.and_then(|item| names.finish(item)), left);
        });
        status?;
    }
    Ok(())
}

// 估算的是并发任务的额外开销。大文件、未知格式和需要整组发布的任务串行运行。
const BATCH_BUDGET: u64 = 160 * 1024 * 1024;

fn estimated_bytes(input: &Path, target: &str) -> Option<u64> {
    use image::{ImageFormat, ImageReader};
    let source = extension(input);
    let meta = input.metadata().ok()?;
    if !meta.is_file() || meta.len() > 32 * 1024 * 1024 {
        return None;
    }
    let working = match route(&source, target)? {
        Engine::Write(Writer::Table) if matches!(source.as_str(), "csv" | "tsv") => meta.len() * 32,
        Engine::Write(Writer::Encoding) => meta.len() * 12,
        Engine::Write(Writer::Image)
            if matches!(source.as_str(), "png" | "jpg" | "bmp")
                && matches!(target, "png" | "jpg" | "bmp" | "jfif") =>
        {
            let reader = ImageReader::open(input).ok()?.with_guessed_format().ok()?;
            if !matches!(
                reader.format(),
                Some(ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::Bmp)
            ) {
                return None;
            }
            let (w, h) = reader.into_dimensions().ok()?;
            picture::check(w, h).ok()?;
            u64::from(w * h) * 16 + meta.len()
        }
        _ => return None,
    };
    Some(8 * 1024 * 1024 + working)
}

fn batch_len(inputs: &[PathBuf], options: &Options) -> usize {
    if options.jobs == 1 || inputs.len() < 2 {
        return 1;
    }
    let mut left = BATCH_BUDGET;
    let mut count = 0;
    for input in inputs.iter().take(options.jobs) {
        // 探测也会调用图片解码器。探测失败交给串行转换报告具体错误。
        let Ok(Some(cost)) = std::panic::catch_unwind(|| estimated_bytes(input, &options.target))
        else {
            break;
        };
        if cost > left {
            break;
        }
        left -= cost;
        count += 1;
    }
    count.max(1)
}

fn prepare_group(
    group: &[PathBuf],
    options: &Options,
    mut finish: impl FnMut(&Path, Result<Prepared>),
) {
    if group.len() == 1 {
        finish(&group[0], prepare(&group[0], options));
        return;
    }
    std::thread::scope(|scope| {
        // 主线程参与转换。跨线程只带回临时文件和错误文本。
        let tasks: Vec<_> = group[1..]
            .iter()
            .map(|input| {
                std::thread::Builder::new().spawn_scoped(scope, move || {
                    prepare(input, options).map_err(|e| e.to_string())
                })
            })
            .collect();
        finish(&group[0], prepare(&group[0], options));
        for (input, task) in group[1..].iter().zip(tasks) {
            let result = match task {
                Ok(handle) => match handle.join() {
                    Ok(result) => result.map_err(Into::into),
                    Err(_) => Err("转换线程异常".into()),
                },
                // 线程资源不足时在主线程继续。
                Err(_) => prepare(input, options),
            };
            finish(input, result);
        }
    });
}

fn batch(options: &Options, mut report: impl FnMut(&Path, Result<Success>)) {
    let mut names = OutputNames::default();
    let mut remaining = if options.merge {
        &options.inputs[..1]
    } else {
        &options.inputs[..]
    };
    while !remaining.is_empty() {
        let (group, rest) = remaining.split_at(batch_len(remaining, options));
        remaining = rest;
        prepare_group(group, options, |input, result| {
            report(input, result.and_then(|item| names.finish(item)));
        });
    }
}

fn main() -> ExitCode {
    let args: Vec<_> = env::args().skip(1).collect();
    if args == ["--formats", "--builtin"] || args == ["--builtin", "--formats"] {
        for (engine, src, to) in routes().filter(|(e, _, _)| !matches!(*e, "filee" | "ffmpeg")) {
            println!("{engine} {src} {to}")
        }
        return ExitCode::SUCCESS;
    }
    if args == ["--formats"] {
        print!("{FORMATS}");
        return ExitCode::SUCCESS;
    }
    if args == ["--preview-pdf"] {
        return match pdf::preview(io::stdin().lock(), io::stdout().lock()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => ExitCode::FAILURE,
        };
    }
    if args == ["--worker"] {
        return match worker(io::stdin().lock(), io::stdout().lock()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("转换通信失败，{err}");
                ExitCode::FAILURE
            }
        };
    }
    if args
        .iter()
        .take_while(|s| *s != "--")
        .any(|s| s == "--help" || s == "-h")
    {
        println!("{HELP}");
        return ExitCode::SUCCESS;
    }
    let interactive = !args.iter().any(|s| s.starts_with('-'));
    let json_output = args
        .iter()
        .take_while(|s| *s != "--")
        .any(|s| s == "--json");
    let code = match parse(&args, interactive) {
        Ok(options) => {
            let mut files = Vec::new();
            let mut failed = 0;
            batch(&options, |input, result| match result {
                Ok(item) => {
                    if !json_output {
                        for path in &item.outputs {
                            println!("已生成 {}", path.display());
                        }
                        if !item.notice.is_empty() {
                            eprintln!("{}", item.notice);
                        }
                    } else {
                        files.push(json!({"source":input, "state":"done", "outputs":item.outputs,"notice":item.notice}));
                    }
                }
                Err(err) => {
                    failed += 1;
                    if !json_output {
                        eprintln!("{} 转换失败，{err}", input.display());
                    } else {
                        files.push(json!({"source":input,"state":"failed","outputs":[],"error":err.to_string()}));
                    }
                }
            });
            if json_output {
                println!(
                    "{}",
                    json!({"converted":files.len()-failed,"failed":failed,"files":files})
                );
            }
            u8::from(failed != 0)
        }
        Err(err) => {
            if json_output {
                println!("{}", json!({"error":err.to_string()}));
            } else {
                eprintln!("{err}");
            }
            2
        }
    };
    if interactive {
        println!("按回车退出");
        let _ = io::stdin().read_line(&mut String::new());
    }
    ExitCode::from(code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{RgbImage, Rgba, RgbaImage};

    fn convert(input: &Path, options: &Options) -> Result<Success> {
        OutputNames::default().finish(prepare(input, options)?)
    }

    #[test]
    fn routes_are_unique_and_exclude_unrelated_types() {
        let mut pairs = std::collections::HashSet::new();
        for ((_, from, to), row) in routes().zip(catalog()) {
            for input in from.split(',') {
                for output in to.split(',') {
                    if input != output || row.engine == Engine::Write(Writer::Image) {
                        assert_eq!(route(input, output), Some(row.engine));
                    }
                    assert!(
                        !input.is_empty() && !output.is_empty() && pairs.insert((input, output))
                    );
                }
            }
        }
        assert_eq!(extension(Path::new("中文.TAR.GZ")), "tgz");
        assert_eq!(route("docx", "mp3"), None);
        assert_eq!(route("xlsx", "xlsx"), None);
        assert_eq!(route("mp4", "mp3"), Some(Engine::Media));
        assert_eq!(route("pdf", "png"), Some(Engine::Write(Writer::Pdf)));
        for src in ["pptx", "ofd"] {
            for target in ["pdf", "png", "jpg", "txt"] {
                assert_eq!(route(src, target), Some(Engine::Fixed));
            }
        }
        assert_eq!(route("pdf", "xlsx"), Some(Engine::Write(Writer::Pdf)));
        assert_eq!(route("gif", "webm"), Some(Engine::Media));
        assert_eq!(route("ape", "opus"), Some(Engine::Media));
    }

    #[test]
    fn quotes_bom_multiline_and_long_numbers_survive() -> Result<()> {
        let root = tempfile::tempdir()?;
        let input = root.path().join("表.csv");
        fs::write(&input, "\u{feff}编码,说明\r\n0001,\"甲,\n\"\"乙\"\"\"\r\n")?;
        let mut out = Vec::new();
        table::write(&input, "csv", "jsonl", &mut out)?;
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&out)?,
            json!({"编码":"0001","说明":"甲,\n\"乙\""})
        );
        fs::write(&input, "[{\"id\":123456789012345678901234567890}]")?;
        out.clear();
        table::write(&input, "json", "csv", &mut out)?;
        assert_eq!(out, b"id\n123456789012345678901234567890\n");
        Ok(())
    }

    #[test]
    fn limited_reads_cover_boundary_and_growth() -> Result<()> {
        use io::Read;
        let file = NamedTempFile::new()?;
        let size = 1024 * 1024;
        file.as_file().set_len(size)?;
        let mut buf = read_limited(file.path(), 1)?;
        assert_eq!(buf.len(), size as usize);
        let address = buf.as_ptr();
        fs::write(file.path(), b"next")?;
        read_limited_into(file.path(), 1, &mut buf)?;
        assert_eq!(buf, b"next");
        assert_eq!(buf.as_ptr(), address);
        file.as_file().set_len(size)?;
        let (mut reader, _) = limited_reader(file.reopen()?, 1)?;
        file.as_file().set_len(size + 32)?;
        assert_eq!(reader.read_to_end(&mut Vec::new())?, size as usize + 1);
        assert_eq!(reader.limit(), 0);
        assert_eq!(
            read_limited(file.path(), 1).unwrap_err().downcast_ref(),
            Some(&ConversionError::InputTooLarge(1))
        );
        Ok(())
    }

    #[test]
    fn bad_data_leaves_no_partial_output() -> Result<()> {
        let root = tempfile::tempdir()?;
        for (ext, target, contents) in [
            ("csv", "json", "a,a\n1,2"),
            ("tsv", "jsonl", "a\tb\n1\t2\n3"),
            ("json", "csv", r#"[{"id":1},{"name":2}]"#),
            ("json", "tsv", r#"[{"id":[1]}]"#),
            ("jsonl", "csv", "{}\ninvalid"),
        ] {
            let input = root.path().join(format!("test.{ext}"));
            fs::write(&input, contents)?;
            let opts = Options {
                jobs: 1,
                builtin: true,
                merge: false,
                pages: None,
                encoding: None,
                target: target.into(),
                quality: 85,
                inputs: vec![],
                folder: None,
            };
            assert!(convert(&input, &opts).is_err());
            assert_eq!(fs::read_to_string(&input)?, contents);
            fs::remove_file(input)?;
            assert_eq!(fs::read_dir(root.path())?.count(), 0);
        }
        Ok(())
    }

    #[test]
    fn worker_recovers_after_invalid_requests() -> Result<()> {
        let root = tempfile::tempdir()?;
        let source = root.path().join("样本 [01] & a.png");
        RgbImage::new(8, 12).save(&source)?;
        let valid = json!(["--to", "jpg", "--quality", "90", "--", source]);
        let multiple = json!(["--to", "bmp", source, source]);
        let prefetch = json!(["--prefetch", "--to", "png", "--", source, source]);
        let lines = format!("bad\n{multiple}\n{prefetch}\n{valid}\n[\"--next\"]\n");
        let mut out = Vec::new();
        worker(lines.as_bytes(), &mut out)?;
        let replies = String::from_utf8(out)?
            .lines()
            .map(serde_json::from_str::<serde_json::Value>)
            .collect::<std::result::Result<Vec<_>, _>>()?;
        assert_eq!(replies.len(), 5);
        assert!(replies[..2].iter().all(|v| v["error"].is_string()));
        assert!(!source.with_extension("bmp").exists());
        assert_eq!(replies[2]["queued"], 1);
        assert_eq!(replies[3]["output"], json!(source.with_extension("jpg")));
        assert!(replies[4]["error"].is_string());
        assert_eq!(fs::read_dir(root.path())?.count(), 3);
        assert_eq!(
            image::image_dimensions(source.with_extension("jpg"))?,
            (8, 12)
        );
        Ok(())
    }

    #[test]
    fn worker_prefetch_publishes_only_confirmed_files_in_order() -> Result<()> {
        let root = tempfile::tempdir()?;
        let out = root.path().join("输出");
        let mut images = Vec::new();
        for n in 1..=4 {
            let dir = root.path().join(n.to_string());
            fs::create_dir(&dir)?;
            let path = dir.join("相同.png");
            RgbImage::new(32 + n, 16).save(&path)?;
            images.push(path);
        }
        let run = |inputs: &[PathBuf], next: usize| -> Result<Vec<serde_json::Value>> {
            let mut args = vec![
                "--prefetch",
                "--to",
                "jpg",
                "-o",
                out.to_str().unwrap(),
                "--",
            ];
            args.extend(inputs.iter().map(|p| p.to_str().unwrap()));
            let request = format!("{}\n{}", json!(args), "[\"--next\"]\n".repeat(next));
            let mut log = Vec::new();
            worker(request.as_bytes(), &mut log)?;
            Ok(String::from_utf8(log)?
                .lines()
                .map(serde_json::from_str)
                .collect::<std::result::Result<_, _>>()?)
        };
        // 模拟第二项后关闭输入。其余两项不能提前发布，也不能遗留中间文件。
        let first = run(&images, 1)?;
        assert_eq!(first[0]["queued"], 3);
        assert_eq!(first[1]["queued"], 2);
        assert_eq!(fs::read_dir(&out)?.count(), 2);
        let rest = run(&images[2..], 2)?;
        assert!(rest[2]["error"].is_string());
        for (i, reply) in first.iter().chain(&rest[..2]).enumerate() {
            let dest = reply["output"].as_str().unwrap();
            assert_eq!(image::image_dimensions(dest)?, (33 + i as u32, 16));
        }
        assert_eq!(fs::read_dir(&out)?.count(), 4);
        // 探测不通过时不受理该文件及其后缀，仍然能转换队首。
        fs::write(&images[1], b"bad")?;
        let single = run(&images, 1)?;
        assert!(single[0]["output"].is_string() && single[0].get("queued").is_none());
        assert!(single[1]["error"].is_string());
        assert_eq!(fs::read_dir(&out)?.count(), 5);
        Ok(())
    }

    #[test]
    fn worker_prefetch_preserves_the_queue_after_an_error() -> Result<()> {
        let root = tempfile::tempdir()?;
        let [first, bad, last] = ["first.csv", "bad.csv", "last.csv"].map(|p| root.path().join(p));
        fs::write(&first, "id\n1")?;
        fs::write(&bad, "id,id\n2,2")?;
        fs::write(&last, "id\n3")?;
        // 表头冲突只能在转换时发现。队中失败仍要占一个回复，后续项必须等下一次确认。
        let group = json!(["--prefetch", "--to", "json", "--", first, bad, last]);
        let mut log = Vec::new();
        let requests = format!("{group}\n[\"--next\"]\n[\"--next\"]\n");
        worker(requests.as_bytes(), &mut log)?;
        let replies = String::from_utf8(log)?
            .lines()
            .map(serde_json::from_str::<serde_json::Value>)
            .collect::<std::result::Result<Vec<_>, _>>()?;
        assert_eq!(replies.len(), 3);
        assert_eq!(replies[0]["queued"], 2);
        assert_eq!(replies[1]["queued"], 1);
        assert!(replies[1]["error"].is_string());
        assert_eq!(replies[1]["failure"], 0);
        assert_eq!(failure_code(&ConversionError::InputTooLarge(1)), 3);
        assert_eq!(failure_code(&io::Error::from(io::ErrorKind::NotFound)), 5);
        assert!(replies[2].get("queued").is_none());
        assert!(!bad.with_extension("json").exists());
        for (i, path, id) in [(0, first, "1"), (2, last, "3")] {
            let dest = path.with_extension("json");
            assert_eq!(replies[i]["output"], json!(dest));
            let rows: serde_json::Value = serde_json::from_slice(&fs::read(dest)?)?;
            assert_eq!(rows, json!([{"id": id}]));
        }
        assert_eq!(fs::read_dir(root.path())?.count(), 5);
        Ok(())
    }

    #[test]
    fn static_picture_roundtrips() -> Result<()> {
        let root = tempfile::tempdir()?;
        let svg = root.path().join("彩色.svg");
        fs::write(
            &svg,
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="13" height="9"><rect width="13" height="9" fill="red"/></svg>"#,
        )?;
        for target in [
            "png", "gif", "ico", "tiff", "tga", "exr", "hdr", "qoi", "jfif", "webp", "avif", "dds",
        ] {
            let opts = Options {
                jobs: 1,
                builtin: true,
                merge: false,
                pages: None,
                encoding: None,
                target: target.into(),
                quality: 85,
                inputs: vec![],
                folder: None,
            };
            let img = picture::decode(&convert(&svg, &opts)?.outputs[0])?.into_rgb8();
            assert_eq!(img.dimensions(), (13, 9), "{target}");
            assert!(img.get_pixel(0, 0)[0] > 220, "{target}");
        }
        Ok(())
    }

    #[test]
    fn builtin_prevents_external_dispatch() -> Result<()> {
        let d = tempfile::tempdir()?;
        let p = d.path().join("legacy.doc");
        fs::write(&p, [])?;
        let opts = parse(
            &[
                "--builtin".into(),
                "--to".into(),
                "docx".into(),
                p.to_string_lossy().into_owned(),
            ],
            false,
        )?;
        assert!(convert(&p, &opts)
            .err()
            .is_some_and(|e| e.to_string().contains("已禁用")));
        Ok(())
    }

    #[test]
    fn validates_options_before_writing() {
        for args in [
            "--to jpg --jobs 0 x.png",
            "--to jpg --jobs 5 x.png",
            "--to jpg --jobs",
            "--to jpg -o --json x.png",
            "--to png --quality 80 x.jpg",
            "--to jpg --quality 0 x.png",
            "--to jpg --quality 101 x.png",
            "--to unknown x.jpg",
            "--to png",
        ] {
            let values: Vec<_> = args.split_whitespace().map(str::to_owned).collect();
            assert!(parse(&values, false).is_err(), "{args}");
        }
    }

    #[test]
    fn writes_white_matte_without_replacing_existing_files() -> Result<()> {
        let root = tempfile::tempdir()?;
        let source = root.path().join("半透明 01.png");
        let old = source.with_extension("bmp");
        let pixels = RgbaImage::from_fn(3, 1, |x, _| Rgba([0, 0, 255, [0, 128, 255][x as usize]]));
        pixels.save(&source)?;
        fs::write(&old, b"existing")?;
        let options = Options {
            jobs: 1,
            builtin: true,
            merge: false,
            pages: None,
            encoding: None,
            target: "bmp".into(),
            quality: 85,
            folder: None,
            inputs: vec![],
        };
        let output = convert(&source, &options)?.outputs.remove(0);
        assert_eq!(fs::read(old)?, b"existing");
        assert_eq!(image::open(source)?.into_rgba8(), pixels);
        assert_eq!(
            image::open(output)?.into_rgb8().as_raw(),
            &[255, 255, 255, 127, 127, 255, 0, 0, 255]
        );
        Ok(())
    }

    #[test]
    fn batch_obeys_estimated_memory_budget() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let input = dir.path().join("wide.csv");
        let file = fs::File::create(&input)?;
        let inputs = vec![input; 4];
        let options = parse(
            &[
                "--to".into(),
                "json".into(),
                "--jobs".into(),
                "4".into(),
                "file.csv".into(),
            ],
            false,
        )?;
        file.set_len(2 * 1024 * 1024)?;
        assert_eq!(batch_len(&inputs, &options), 2);
        file.set_len(6 * 1024 * 1024)?;
        assert_eq!(batch_len(&inputs, &options), 1);
        Ok(())
    }

    #[test]
    fn jobs_preserve_order_and_isolate_failures() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut options = parse(
            &[
                "--to".into(),
                "json".into(),
                "--jobs".into(),
                "4".into(),
                "file.csv".into(),
            ],
            false,
        )?;
        options.folder = Some(root.path().to_owned());
        options.inputs.clear();
        for (i, data) in ["id\n1", "id,id\n2,2", "id\n3", "id\n4"].iter().enumerate() {
            let dir = root.path().join(i.to_string());
            fs::create_dir(&dir)?;
            let src = dir.join("item.csv");
            fs::write(&src, data)?;
            options.inputs.push(src);
        }
        assert_eq!(batch_len(&options.inputs, &options), 4);
        let mut results = Vec::new();
        batch(&options, |input, result| {
            assert_eq!(input, options.inputs[results.len()]);
            results.push(result);
        });
        assert_eq!(results.len(), 4);
        assert!(results[1].is_err());
        for (index, name) in [(0, "item.json"), (2, "item (1).json"), (3, "item (2).json")] {
            let path = &results[index].as_ref().unwrap().outputs[0];
            assert_eq!(*path, root.path().join(name));
            let value: serde_json::Value = serde_json::from_slice(&fs::read(path)?)?;
            assert_eq!(value[0]["id"], (index + 1).to_string());
        }
        options.jobs = 1;
        assert_eq!(batch_len(&options.inputs, &options), 1);
        options.jobs = 4;
        options.target = "pdf".into();
        assert_eq!(batch_len(&options.inputs, &options), 1);
        Ok(())
    }

    #[test]
    fn batch_numbers_skip_intervening_writers() -> Result<()> {
        let root = tempfile::tempdir()?;
        let folder = root.path();
        let mut next = 0;
        let mut put = || {
            publish_next(
                folder,
                "same",
                "jpg",
                NamedTempFile::new_in(folder)?.into_temp_path(),
                &mut next,
            )
        };
        assert_eq!(put()?, folder.join("same.jpg"));
        fs::write(folder.join("same (1).jpg"), b"keep")?;
        assert_eq!(put()?, folder.join("same (2).jpg"));
        assert_eq!(fs::read(folder.join("same (1).jpg"))?, b"keep");
        Ok(())
    }

    #[test]
    fn gaps_in_existing_names_remain_available() -> Result<()> {
        let root = tempfile::tempdir()?;
        let folder = root.path();
        for name in ["same.jpg", "same (1).jpg", "same (3).jpg"] {
            fs::write(folder.join(name), b"keep")?;
        }
        let put = || {
            publish(
                folder,
                "same",
                "jpg",
                NamedTempFile::new_in(folder)?.into_temp_path(),
            )
        };
        assert_eq!(put()?, folder.join("same (2).jpg"));
        assert_eq!(put()?, folder.join("same (4).jpg"));
        assert_eq!(fs::read(folder.join("same (3).jpg"))?, b"keep");
        Ok(())
    }

    #[test]
    fn concurrent_writers_get_distinct_complete_outputs() -> Result<()> {
        let root = tempfile::tempdir()?;
        let source = root.path().join("sample.png");
        RgbImage::new(8, 8).save(&source)?;
        let options = Options {
            jobs: 1,
            builtin: true,
            merge: false,
            pages: None,
            encoding: None,
            target: "png".into(),
            quality: 85,
            folder: None,
            inputs: vec![],
        };
        let run = || convert(&source, &options).unwrap().outputs.remove(0);
        let (a, b) = std::thread::scope(|scope| {
            let other = scope.spawn(run);
            (run(), other.join().unwrap())
        });
        assert_ne!(a, b);
        assert_ne!(a, source);
        assert_ne!(b, source);
        assert_eq!(image::open(a)?, image::open(b)?);
        Ok(())
    }
}
