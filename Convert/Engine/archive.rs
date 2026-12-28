use super::{publish, Result, Success};
use sevenz_rust2::{ArchiveEntry, ArchiveReader, ArchiveWriter, Password};
use std::{
    collections::HashSet,
    fs::File,
    io::{self, BufReader, Read, Seek, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;
use zip::{write::SimpleFileOptions, ZipArchive, ZipWriter};
const MAX: u64 = 1024 * 1024 * 1024;

pub fn suffix(ext: &str) -> &str {
    match ext {
        "tgz" => "tar.gz",
        "txz" => "tar.xz",
        "tbz2" => "tar.bz2",
        "tzst" => "tar.zst",
        _ => ext,
    }
}
fn decode(file: File, src: &str) -> Result<Box<dyn Read>> {
    let b = BufReader::new(file);
    Ok(match src {
        "gz" | "tgz" => Box::new(flate2::read::MultiGzDecoder::new(b)),
        "bz2" | "tbz2" => Box::new(bzip2::read::MultiBzDecoder::new(b)),
        "xz" | "txz" => Box::new(lzma_rust2::XzReader::new(b, true)),
        "zst" | "tzst" => {
            let mut d = zstd::Decoder::with_buffer(b)?;
            d.window_log_max(27)?;
            Box::new(d)
        }
        "tar" => Box::new(b),
        _ => return Err("未知压缩算法".into()),
    })
}
fn encode(input: &mut impl Read, to: &str, w: &mut File) -> Result<()> {
    match to {
        "gz" | "tgz" => {
            let mut enc = flate2::write::GzEncoder::new(w, flate2::Compression::fast());
            io::copy(input, &mut enc)?;
            enc.finish()?;
        }
        "bz2" | "tbz2" => {
            let mut enc = bzip2::write::BzEncoder::new(w, bzip2::Compression::fast());
            io::copy(input, &mut enc)?;
            enc.finish()?;
        }
        "xz" | "txz" => {
            let mut enc = lzma_rust2::XzWriter::new(w, lzma_rust2::XzOptions::with_preset(2))?;
            io::copy(input, &mut enc)?;
            enc.finish()?;
        }
        "zst" | "tzst" => {
            zstd::stream::copy_encode(input, w, 3)?;
        }
        _ => return Err("未知压缩算法".into()),
    }
    Ok(())
}

struct Entry {
    name: String,
    file: PathBuf,
    dir: bool,
    size: u64,
}
struct Stage {
    root: tempfile::TempDir,
    entries: Vec<Entry>,
    seen: HashSet<String>,
    size: u64,
}
impl Stage {
    // 临时路径只用内部编号，归档内的名称永不直接写入文件系统。
    fn reserve(&mut self, name: &str, dir: bool, size: u64) -> Result<PathBuf> {
        if self.entries.len() >= 10000
            || size > MAX - self.size
            || name.len() > 4096
            || dir && size != 0
        {
            return Err("归档条目或解压大小超限".into());
        }
        let name = rar_reader::sanitize_path(name.trim_end_matches(['/', '\\']))?;
        if !self.seen.insert(name.to_lowercase()) {
            return Err("归档存在同名条目".into());
        }
        self.size += size;
        let file = self.root.path().join(self.entries.len().to_string());
        self.entries.push(Entry {
            name,
            file: file.clone(),
            dir,
            size,
        });
        Ok(file)
    }
    fn add(&mut self, name: &str, dir: bool, size: u64, src: &mut dyn Read) -> Result<()> {
        let file = self.reserve(name, dir, size)?;
        if !dir && io::copy(&mut src.take(size + 1), &mut File::create(file)?)? != size {
            return Err("归档条目大小不符".into());
        }
        Ok(())
    }
    fn load(&mut self, file: File, src: &str) -> Result<()> {
        match src {
            "zip" => {
                let mut z = ZipArchive::new(file)?;
                for i in 0..z.len() {
                    let mut e = z.by_index(i)?;
                    if e.is_symlink() {
                        return Err("不支持链接条目".into());
                    }
                    let name = e.name()?.into_owned();
                    self.add(&name, e.is_dir(), e.size(), &mut e)?;
                }
            }
            "7z" => {
                let mut z = ArchiveReader::new(file, Password::empty())?;
                z.for_each_entries(|e, r| {
                    if e.is_anti_item() || e.windows_attributes & 0x400 != 0 {
                        return Err(io::Error::other("不支持链接或删除条目").into());
                    }
                    self.add(e.name(), e.is_directory(), e.size(), r)
                        .map_err(|e| io::Error::other(e.to_string()))?;
                    Ok(true)
                })?;
            }
            "rar" => {
                let mut z = rar_reader::Archive::new(file)?;
                for i in 0..z.entries().len() {
                    let e = &z.entries()[i];
                    if !e.is_file() && !e.is_dir() {
                        return Err("不支持特殊 RAR 条目".into());
                    }
                    let path = self.reserve(&e.name, e.is_dir(), e.size)?;
                    if e.is_file() {
                        let mut out = File::create(path)?;
                        z.extract(i, &mut out)?;
                    }
                }
            }
            _ => {
                let mut stream = decode(file, src)?.take(MAX + 64 * 1024 * 1024);
                let mut tar = tar::Archive::new(&mut stream);
                for e in tar.entries()? {
                    let mut e = e?;
                    let kind = e.header().entry_type();
                    if !kind.is_file() && !kind.is_dir() {
                        return Err("不支持 TAR 链接或特殊文件".into());
                    }
                    let name = e.path()?.to_str().ok_or("归档路径非 UTF-8")?.to_owned();
                    if kind.is_dir() && matches!(name.as_str(), "." | "./") {
                        continue;
                    }
                    self.add(
                        name.strip_prefix("./").unwrap_or(&name),
                        kind.is_dir(),
                        e.size(),
                        &mut e,
                    )?;
                }
                io::copy(&mut stream, &mut io::sink())?;
                if stream.limit() == 0 {
                    return Err("TAR 解压超限".into());
                }
            }
        }
        if self.entries.is_empty() {
            return Err("空归档".into());
        }
        Ok(())
    }
    fn save(&self, to: &str, out: &mut File) -> Result<()> {
        match to {
            "zip" => {
                let mut z = ZipWriter::new(out);
                for e in &self.entries {
                    let opts = SimpleFileOptions::default();
                    if e.dir {
                        z.add_directory(&e.name, opts)?
                    } else {
                        z.start_file(&e.name, opts)?;
                        io::copy(&mut File::open(&e.file)?, &mut z)?;
                    }
                }
                z.finish()?;
            }
            "7z" => {
                let mut z = ArchiveWriter::new(out)?;
                z.set_content_methods(vec![
                    sevenz_rust2::encoder_options::Lzma2Options::from_level(2).into(),
                ]);
                for e in &self.entries {
                    let mut entry = ArchiveEntry::new();
                    entry.name = e.name.clone();
                    entry.is_directory = e.dir;
                    z.push_archive_entry(
                        entry,
                        if e.dir {
                            None
                        } else {
                            Some(File::open(&e.file)?)
                        },
                    )?;
                }
                z.finish()?;
            }
            _ => {
                let mut tmp = tempfile::tempfile()?;
                let mut tar = tar::Builder::new(&mut tmp);
                for e in &self.entries {
                    let mut h = tar::Header::new_gnu();
                    h.set_size(e.size);
                    h.set_mode(if e.dir { 0o755 } else { 0o644 });
                    h.set_entry_type(if e.dir {
                        tar::EntryType::Directory
                    } else {
                        tar::EntryType::Regular
                    });
                    h.set_cksum();
                    if e.dir {
                        tar.append_data(&mut h, &e.name, io::empty())?
                    } else {
                        tar.append_data(&mut h, &e.name, File::open(&e.file)?)?
                    }
                }
                tar.finish()?;
                drop(tar);
                tmp.rewind()?;
                if to == "tar" {
                    io::copy(&mut tmp, out)?;
                } else {
                    encode(&mut tmp, to, out)?;
                }
            }
        }
        Ok(())
    }
}
pub fn convert(path: &Path, src: &str, to: &str, folder: &Path, stem: &str) -> Result<Success> {
    let mut tmp = NamedTempFile::new_in(folder)?;
    let mut file = File::open(path)?;
    let mut name = stem.to_owned();
    let mut ext = suffix(to);
    if to == "unpack" {
        if io::copy(&mut decode(file, src)?.take(MAX + 1), &mut tmp)? > MAX {
            return Err("解压超过 1 GiB".into());
        }
        ext = "";
    } else if matches!(to, "gz" | "xz" | "bz2" | "zst") {
        name = path
            .file_name()
            .ok_or("缺少文件名")?
            .to_string_lossy()
            .into_owned();
        encode(&mut file, to, tmp.as_file_mut())?;
    } else {
        let mut stage = Stage {
            root: tempfile::tempdir_in(folder)?,
            entries: vec![],
            seen: HashSet::new(),
            size: 0,
        };
        stage.load(file, src)?;
        stage.save(to, tmp.as_file_mut())?;
    }
    tmp.flush()?;
    Ok(Success::single(publish(
        folder,
        &name,
        ext,
        tmp.into_temp_path(),
    )?))
}
#[test]
fn roundtrip_archives() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("test.zip");
    for name in ["中文/空.txt", "../坏.txt"] {
        let mut z = ZipWriter::new(File::create(&path)?);
        z.start_file(name, SimpleFileOptions::default())?;
        z.write_all(b"abc")?;
        z.finish()?;
        if name.starts_with('.') {
            assert!(convert(&path, "zip", "tar", dir.path(), "a").is_err());
            continue;
        }
        for ext in ["tar", "7z", "tgz", "txz", "tbz2", "tzst"] {
            let x = convert(&path, "zip", ext, dir.path(), "a")?;
            let y = convert(&x.outputs[0], ext, "zip", dir.path(), "back")?;
            let mut z = ZipArchive::new(File::open(&y.outputs[0])?)?;
            assert_eq!(io::read_to_string(z.by_name(name)?)?, "abc");
        }
    }
    Ok(())
}
