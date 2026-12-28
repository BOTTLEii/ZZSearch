use super::{finish, publish_group, Document, File, Object, Path, Result, Success};
use crate::Options;
use lopdf::{ObjectId, Stream};
use std::{
    collections::HashSet,
    io::{BufWriter, Write},
};

fn load(path: &Path, buf: &mut Vec<u8>) -> Result<Document> {
    crate::read_limited_into(path, 64, buf)?;
    let d = Document::load_mem(buf)?;
    if d.is_encrypted() {
        return Err("不处理加密 PDF".into());
    }
    if d.get_pages().is_empty() {
        return Err("未找到页面".into());
    }
    Ok(d)
}

fn selected(spec: &str, count: u32) -> Result<Vec<u32>> {
    let mut pages = Vec::new();
    let mut seen = HashSet::new();
    for range in spec.split([',', '，']) {
        let (a, b) = range.split_once('-').unwrap_or((range, range));
        let a = a.trim().parse::<u32>()?;
        let b = b.trim().parse::<u32>()?;
        if a == 0 || b < a || b > count {
            return Err(format!("页码无效，共 {count} 页").into());
        }
        for n in a..=b {
            if !seen.insert(n) {
                return Err("重复指定页码".into());
            }
            pages.push(n);
        }
    }
    Ok(pages)
}

fn references(obj: &Object, stack: &mut Vec<ObjectId>) {
    match obj {
        Object::Reference(id) => stack.push(*id),
        Object::Array(items) => {
            for v in items {
                references(v, stack)
            }
        }
        Object::Dictionary(d) => {
            for (_, v) in d.iter() {
                references(v, stack)
            }
        }
        Object::Stream(s) => {
            for (_, v) in s.dict.iter() {
                references(v, stack)
            }
        }
        _ => (),
    }
}

// 12 是 1、2、3、4 的公倍数，可覆盖灰度、RGB、CMYK 等重复像素。
const PERIOD: usize = 12;
const WINDOW: usize = 32 * 1024;

// 只记住本次输出中的对象号。压缩数据随页面保留，混合图也不需要额外复制一份。
struct ImageCandidate {
    id: ObjectId,
    len: usize,
    sample: [[u8; PERIOD]; 3],
    periodic: bool,
}

impl ImageCandidate {
    fn matches(&self, other: &Self, pixels: &[u8], encoded: &[u8]) -> Result<bool> {
        use std::io::Read;
        if self.len != other.len || self.sample != other.sample || self.periodic != other.periodic {
            return Ok(false);
        }
        // 两边已逐字节验证周期，长度和首个周期相同即整图相同。
        if self.periodic {
            return Ok(true);
        }
        // 非周期图片只用采样排除不匹配，仍须逐块核对本次生成的压缩流。
        let mut decoder = flate2::bufread::ZlibDecoder::new(encoded);
        let mut buf = [0; WINDOW];
        for chunk in pixels.chunks(WINDOW) {
            decoder.read_exact(&mut buf[..chunk.len()])?;
            if buf[..chunk.len()] != *chunk {
                return Ok(false);
            }
        }
        Ok(true)
    }
}
#[derive(Default)]
struct ResourceBuffers {
    input: Vec<u8>,
    last_image: Option<ImageCandidate>,
}

// 合并、提取和拆分不要求最小体积。大位图的多个区域都无法压缩时，原样写出。
// 已编码流保持原有滤镜，显式 compress 和 shrink 仍执行完整压缩。
fn compress_resource(
    stream: &mut Stream,
    id: ObjectId,
    out: &Document,
    buffers: &mut ResourceBuffers,
) -> Result<()> {
    if !stream.allows_compression || stream.dict.has(b"Filter") {
        return Ok(());
    }
    let bytes = &stream.content;
    if bytes.len() >= 1024 * 1024
        && stream.dict.get(b"Subtype").and_then(Object::as_name).ok() == Some(b"Image")
    {
        use flate2::{write::ZlibEncoder, Compression};
        // 每段覆盖一个 DEFLATE 滑动窗口，分别查看首尾和中间三个位置。
        let len = bytes.len();
        let windows = (0..=4).map(|i| {
            let start = (len - WINDOW) * i / 4;
            &bytes[start..start + WINDOW]
        });
        // 各段都有短周期时跳过试压，否则至少有一段能压缩才处理整图。
        let simple = windows.clone().all(|w| w[PERIOD..] == w[..WINDOW - PERIOD]);
        if !simple {
            let mut compressible = false;
            for window in windows {
                let mut probe = ZlibEncoder::new(Vec::new(), Compression::best());
                probe.write_all(window)?;
                if probe.finish()?.len() < WINDOW {
                    compressible = true;
                    break;
                }
            }
            if !compressible {
                return Ok(());
            }
            // 混合内容可能产生较大的压缩流，先释放源文件缓冲。
            buffers.input = Vec::new();
        }
        let image = ImageCandidate {
            id,
            len,
            sample: [
                bytes[..PERIOD].try_into()?,
                bytes[len / 2..len / 2 + PERIOD].try_into()?,
                bytes[len - PERIOD..].try_into()?,
            ],
            periodic: simple && bytes[PERIOD..] == bytes[..len - PERIOD],
        };
        if let Some(previous) = &buffers.last_image {
            let encoded = &out.get_object(previous.id)?.as_stream()?.content;
            if previous.matches(&image, bytes, encoded)? {
                stream.dict.set("Filter", "FlateDecode");
                stream.set_content(encoded.clone());
                return Ok(());
            }
        }
        stream.compress()?;
        if stream.dict.has(b"Filter") {
            buffers.last_image = Some(image);
        }
    } else {
        stream.compress()?;
    }
    Ok(())
}

// 重建页树，只保留选中页面实际引用的资源。先补齐从父节点继承的页面属性。
struct Pages {
    out: Document,
    root: ObjectId,
    kids: Vec<Object>,
    pending: Vec<ObjectId>,
    buffers: ResourceBuffers,
}
impl Pages {
    fn new() -> Self {
        let mut out = Document::with_version("1.7");
        let root = out.new_object_id();
        Self {
            out,
            root,
            kids: vec![],
            pending: vec![],
            buffers: ResourceBuffers::default(),
        }
    }
    fn add(&mut self, src: &Document, id: ObjectId) -> Result<()> {
        let mut page = src.get_dictionary(id)?.clone();
        let mut parent = page.remove(b"Parent");
        for _ in 0..64 {
            let Some(p) = parent else { break };
            let ancestor = src.dereference(&p)?.1.as_dict()?;
            for key in ["Resources", "MediaBox", "CropBox", "Rotate"] {
                if !page.has(key.as_bytes()) {
                    if let Ok(v) = ancestor.get(key.as_bytes()) {
                        page.set(key, v.clone());
                    }
                }
            }
            parent = ancestor.get(b"Parent").ok().cloned();
        }
        if !page.has(b"MediaBox") {
            return Err("缺少 PDF 页面尺寸".into());
        }
        for k in ["Annots", "AA", "B", "StructParents"] {
            page.remove(k.as_bytes());
        }
        for (_, v) in page.iter() {
            references(v, &mut self.pending)
        }
        page.set("Parent", self.root);
        self.out.objects.insert(id, page.into());
        self.out.max_id = self.out.max_id.max(src.max_id);
        self.kids.push(id.into());
        Ok(())
    }
    // 同一源文件的页面继承处理完再取资源，避免提前移走父节点和共享字典。
    fn resources(&mut self, mut get: impl FnMut(ObjectId) -> Option<Object>) -> Result<()> {
        while let Some(key) = self.pending.pop() {
            if !self.out.objects.contains_key(&key) {
                let mut obj = get(key).ok_or("PDF 资源引用无效")?;
                references(&obj, &mut self.pending);
                // 在加载下一份源 PDF 前压缩本次选中的流，避免累积多份未压缩位图。
                if let Object::Stream(stream) = &mut obj {
                    compress_resource(stream, key, &self.out, &mut self.buffers)?;
                }
                self.out.objects.insert(key, obj);
            }
        }
        Ok(())
    }
    fn save(mut self, writer: &mut impl Write) -> Result<Document> {
        let mut writer = BufWriter::with_capacity(64 * 1024, writer);
        finish(&mut self.out, self.root, self.kids, &mut writer)?;
        writer.flush()?;
        Ok(self.out)
    }
    fn save_split(mut self, src: &mut Document, writer: &mut impl Write) -> Result<()> {
        // 只移走流。后续页仍需从原页树读取继承属性和共享资源字典。
        self.resources(|key| {
            let obj = src.objects.get(&key)?;
            if matches!(obj, Object::Stream(_)) {
                src.objects.remove(&key)
            } else {
                Some(obj.clone())
            }
        })?;
        // 把流按原编号放回。即使试压后决定保留原始数据，后续页也无需再次试压。
        for (key, mut obj) in self.save(writer)?.objects {
            if let Object::Stream(stream) = &mut obj {
                stream.allows_compression = false;
                src.objects.insert(key, obj);
            }
        }
        Ok(())
    }
}

// 跳过带调色板、蒙版、特殊解码参数的图片，避免改变透明区或色彩含义。
fn reduce_image(s: &mut Stream, quality: u8) -> Result<bool> {
    use image::ImageDecoder;
    let name = |k: &[u8]| s.dict.get(k).and_then(Object::as_name).ok();
    let num = |k: &[u8]| s.dict.get(k).and_then(Object::as_i64).unwrap_or(0);
    if name(b"Subtype") != Some(b"Image")
        || name(b"ColorSpace") != Some(b"DeviceRGB")
        || num(b"BitsPerComponent") != 8
        || [
            "SMask",
            "Mask",
            "Decode",
            "DecodeParms",
            "ImageMask",
            "Alternates",
        ]
        .iter()
        .any(|k| s.dict.has(k.as_bytes()))
    {
        return Ok(false);
    }
    let (w, h) = (num(b"Width"), num(b"Height"));
    let (Ok(w), Ok(h)) = (u32::try_from(w), u32::try_from(h)) else {
        return Ok(false);
    };
    if crate::picture::check(w, h).is_err() || w * h < 65536 {
        return Ok(false);
    }
    let rgb = match name(b"Filter") {
        Some(b"DCTDecode") => {
            let jpeg = image::codecs::jpeg::JpegDecoder::new(std::io::Cursor::new(&s.content))?;
            if jpeg.dimensions() != (w, h) {
                return Ok(false);
            }
            image::DynamicImage::from_decoder(jpeg)?.into_rgb8()
        }
        Some(b"FlateDecode") | None
            if !s.dict.has(b"Filter") || name(b"Filter") == Some(b"FlateDecode") =>
        {
            let size = (w * h * 3) as usize;
            let bytes = s.get_plain_content_with_limit(size)?;
            if bytes.len() != size {
                return Ok(false);
            }
            image::RgbImage::from_raw(w, h, bytes).ok_or("无效的 RGB 数据")?
        }
        _ => return Ok(false),
    };
    let rgb = if w.max(h) > 1600 {
        let scale = 1600. / w.max(h) as f64;
        image::imageops::resize(
            &rgb,
            ((w as f64 * scale) as u32).max(1),
            ((h as f64 * scale) as u32).max(1),
            image::imageops::FilterType::Triangle,
        )
    } else {
        rgb
    };
    let mut data = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut data, quality).encode_image(&rgb)?;
    if data.len() >= s.content.len() {
        return Ok(false);
    }
    s.dict.set("Filter", "DCTDecode");
    s.dict.set("Width", rgb.width());
    s.dict.set("Height", rgb.height());
    s.set_content(data);
    Ok(true)
}

pub(crate) fn convert(input: &Path, folder: &Path, stem: &str, opt: &Options) -> Result<Success> {
    let stage = tempfile::tempdir_in(folder)?;
    let mut result = Success {
        outputs: vec![],
        notice: "保留页面内容，不迁移表单、批注、签名或目录。".into(),
    };
    let file = stage.path().join("result.pdf");
    match opt.target.as_str() {
        "compress" | "shrink" => {
            let mut doc = load(input, &mut Vec::new())?;
            doc.prune_objects();
            let mut changed = 0;
            if opt.target == "shrink" {
                for o in doc.objects.values_mut() {
                    if let Object::Stream(s) = o {
                        if reduce_image(s, opt.quality)? {
                            changed += 1
                        }
                    }
                }
            }
            doc.compress();
            doc.save(&file)?;
            result.notice = if file.metadata()?.len() >= input.metadata()?.len() {
                std::fs::copy(input, &file)?;
                "未能进一步缩小，已保留原始内容。".into()
            } else {
                format!(
                    "已清理未使用的对象并压缩数据流，有损重编码 {changed} 张图片，原签名可能失效。"
                )
            };
        }
        "split" => {
            let mut doc = load(input, &mut Vec::new())?;
            doc.renumber_objects_with(2);
            let mut total = 0;
            for (n, id) in doc.get_pages() {
                if n > 10000 {
                    return Err("拆分超过一万页".into());
                }
                let mut pages = Pages::new();
                pages.add(&doc, id)?;
                let path = stage.path().join(format!("page-{n:05}.pdf"));
                pages.save_split(&mut doc, &mut File::create(&path)?)?;
                total += path.metadata()?.len();
                if total > 1024 * 1024 * 1024 {
                    return Err("拆分结果超过 1 GiB".into());
                }
                result.outputs.push(path);
            }
        }
        _ => {
            let mut out = Pages::new();
            let mut total = 0;
            let others = if opt.merge { &opt.inputs[1..] } else { &[] };
            let paths = std::iter::once(input).chain(others.iter().map(|p| p.as_path()));
            for (index, path) in paths.enumerate() {
                let size = path.metadata()?.len();
                total += size;
                if total > 256 * 1024 * 1024 {
                    return Err("合并源 PDF 超过 256 MiB".into());
                }
                // 连续合并时复用读取缓冲。切换到小文件时释放大块内存，最后一份解析完即释放。
                let buf = &mut out.buffers.input;
                if buf.capacity() as u64 > size * 2 {
                    *buf = Vec::new();
                }
                let mut doc = load(path, buf)?;
                if index == others.len() || buf.capacity() > 16 * 1024 * 1024 {
                    *buf = Vec::new();
                }
                doc.renumber_objects_with(out.out.max_id.checked_add(1).ok_or("PDF 对象过多")?);
                let pages = doc.get_pages();
                if let Some(spec) = &opt.pages {
                    for n in selected(spec, pages.len() as u32)? {
                        out.add(&doc, pages[&n])?
                    }
                } else {
                    for id in pages.values() {
                        out.add(&doc, *id)?
                    }
                }
                out.resources(|key| doc.objects.remove(&key))?;
            }
            out.save(&mut File::create(&file)?)?;
        }
    }
    if result.outputs.is_empty() {
        result.outputs.push(file)
    }
    publish_group(stage, folder, stem, "pdf", result)
}

#[test]
fn ranges() -> Result<()> {
    assert_eq!(selected("4, 1-2", 4)?, [4, 1, 2]);
    for v in ["0", "2-1", "1-5", "1,1", ""] {
        assert!(selected(v, 4).is_err())
    }
    Ok(())
}

#[test]
fn shares_streams_when_extracting_multiple_pages() -> Result<()> {
    use lopdf::dictionary;
    let mut doc = Document::new();
    doc.max_id = 1;
    let stream =
        doc.add_object(Stream::new(dictionary! {}, vec![42; 4096]).with_compression(false));
    let bitmap = doc.add_object(Stream::new(dictionary! {}, vec![1; 4096]));
    let address = doc.get_object(stream)?.as_stream()?.content.as_ptr();
    let parent =
        doc.add_object(dictionary! {"MediaBox"=>vec![0.into(),0.into(),100.into(),100.into()]});
    let mut pages = Pages::new();
    for _ in 0..2 {
        let page =
            doc.add_object(dictionary! {"Type"=>"Page", "Parent"=>parent, "Contents"=>vec![stream.into(),bitmap.into()]});
        pages.add(&doc, page)?;
    }
    pages.resources(|key| doc.objects.remove(&key))?;
    assert_eq!(
        pages.out.get_object(stream)?.as_stream()?.content.as_ptr(),
        address
    );
    let image = pages.out.get_object(bitmap)?.as_stream()?;
    assert!(image.content.len() < 4096);
    assert_eq!(image.decompressed_content_with_limit(4096)?, vec![1; 4096]);
    assert_eq!(pages.out.objects.len(), 4);
    Ok(())
}

#[test]
fn split_restores_shared_resources_and_reports_buffered_write_failures() -> Result<()> {
    use lopdf::dictionary;
    let mut doc = Document::new();
    doc.max_id = 1;
    let compressed = doc.add_object(Stream::new(dictionary! {}, vec![42; 4096]));
    let raw = doc.add_object(Stream::new(dictionary! {}, vec![0, 1, 2]));
    let data = doc.get_object(raw)?.as_stream()?.content.as_ptr();
    let resources = doc.add_object(dictionary! {"XObject"=>dictionary! {"Raw"=>raw}});
    let parent = doc.add_object(dictionary! {
        "MediaBox"=>vec![0.into(),0.into(),100.into(),100.into()], "Resources"=>resources
    });
    for _ in 0..2 {
        let page =
            doc.add_object(dictionary! {"Type"=>"Page","Parent"=>parent,"Contents"=>compressed});
        let mut pages = Pages::new();
        pages.add(&doc, page)?;
        let mut bytes = vec![];
        pages.save_split(&mut doc, &mut bytes)?;
        let saved = Document::load_mem(&bytes)?;
        let image = saved.get_object(compressed)?.as_stream()?;
        assert!(image.content.len() < 4096);
        assert_eq!(image.decompressed_content_with_limit(4096)?, vec![42; 4096]);
        assert_eq!(saved.get_object(raw)?.as_stream()?.content, [0, 1, 2]);
        let restored = doc.get_object(raw)?.as_stream()?;
        assert_eq!(restored.content.as_ptr(), data);
        assert!(!restored.allows_compression);
    }
    let page = doc.add_object(dictionary! {"Type"=>"Page","Parent"=>parent});
    let mut pages = Pages::new();
    pages.add(&doc, page)?;
    let mut short = [0; 12];
    assert!(pages
        .save_split(&mut doc, &mut short.as_mut_slice())
        .is_err());
    Ok(())
}

#[test]
fn image_probes_preserve_pixels_and_detect_mixed_content() -> Result<()> {
    use lopdf::dictionary;
    let mut seed = 12345u32;
    let mut noise: Vec<u8> = (0..1024 * 1024)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed as u8
        })
        .collect();
    let mut buffers = ResourceBuffers::default();
    let mut out = Document::new();
    buffers.input.reserve(noise.len());
    let mut stream = Stream::new(dictionary! {"Subtype"=>"Image"}, noise.clone());
    compress_resource(&mut stream, (1, 0), &out, &mut buffers)?;
    assert!(!stream.dict.has(b"Filter"));
    assert_eq!(stream.content, noise);
    assert!(buffers.input.capacity() >= noise.len());
    noise[480_000..580_000].fill(0);
    stream.set_content(noise.clone());
    compress_resource(&mut stream, (2, 0), &out, &mut buffers)?;
    assert!(stream.dict.has(b"Filter"));
    assert_eq!(buffers.input.capacity(), 0);
    let compressed = stream.content.clone();
    compress_resource(&mut stream, (2, 0), &out, &mut buffers)?;
    assert_eq!(stream.content, compressed);
    assert_eq!(stream.decompressed_content_with_limit(noise.len())?, noise);
    out.objects.insert((2, 0), stream.into());
    let mut same = Stream::new(dictionary! {"Subtype"=>"Image"}, noise.clone());
    compress_resource(&mut same, (3, 0), &out, &mut buffers)?;
    assert_eq!(same.content, compressed);
    assert_eq!(buffers.last_image.as_ref().unwrap().id, (2, 0));
    // 首中尾采样都命中，只有完整解压比对才能发现改动。
    noise[720_000] ^= 1;
    let mut changed = Stream::new(dictionary! {"Subtype"=>"Image"}, noise.clone());
    compress_resource(&mut changed, (4, 0), &out, &mut buffers)?;
    assert_eq!(changed.decompressed_content_with_limit(noise.len())?, noise);
    assert_eq!(buffers.last_image.as_ref().unwrap().id, (4, 0));
    Ok(())
}

#[test]
fn repeated_images_require_matching_length_color_and_every_byte() -> Result<()> {
    use lopdf::dictionary;
    let rgb = [16, 32, 48].repeat(350_000);
    let mut changed = rgb.clone();
    *changed.last_mut().unwrap() += 1;
    // 这个差异位于两个采样窗口之间，必须经完整比对才能发现。
    let mut between = rgb.clone();
    between[100_000] += 1;
    let mut buffers = ResourceBuffers::default();
    let mut out = Document::new();
    for (i, pixels) in [
        rgb.clone(),
        rgb.clone(),
        changed,
        rgb.clone(),
        between,
        rgb.clone(),
        rgb[..rgb.len() - 1].to_vec(),
        [16, 32, 64].repeat(350_000),
        vec![7; rgb.len()],
        vec![7; rgb.len()],
    ]
    .into_iter()
    .enumerate()
    {
        let mut stream = Stream::new(
            dictionary! {"Subtype"=>"Image", "Width"=>i as i64},
            pixels.clone(),
        );
        let mut reference = stream.clone();
        reference.compress()?;
        let id = (i as u32 + 1, 0);
        compress_resource(&mut stream, id, &out, &mut buffers)?;
        assert_eq!(stream.content, reference.content);
        assert_eq!(stream.dict.get(b"Width")?.as_i64()?, i as i64);
        assert_eq!(
            stream.dict.get(b"Length")?.as_i64()?,
            stream.content.len() as i64
        );
        assert_eq!(
            stream.decompressed_content_with_limit(pixels.len())?,
            pixels
        );
        out.objects.insert(id, stream.into());
    }
    Ok(())
}
