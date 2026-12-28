use super::Result;
use roxmltree::{Document, Node};
use std::{collections::HashMap, fs::File, io::Read, path::Path};
use zip::ZipArchive;

pub fn attr<'a>(n: Node<'a, '_>, name: &str) -> Option<&'a str> {
    n.attributes().find(|a| a.name() == name).map(|a| a.value())
}
pub fn child<'a, 'b>(n: Node<'a, 'b>, name: &str) -> Option<Node<'a, 'b>> {
    n.children().find(|x| x.tag_name().name() == name)
}
pub fn xml(s: &str) -> Result<Document<'_>> {
    Ok(Document::parse_with_options(
        s,
        roxmltree::ParsingOptions {
            nodes_limit: 1_000_000,
            ..Default::default()
        },
    )?)
}
pub fn resolve(base: &str, target: &str) -> Result<String> {
    // 关系仅在压缩包内解析，允许相对上级目录，禁止越过包根目录。
    if target.contains([':', '\\', '\0']) {
        return Err("包内路径无效".into());
    }
    let mut parts = if target.starts_with('/') {
        Vec::new()
    } else {
        base.rsplit_once('/')
            .map_or_else(Vec::new, |(dir, _)| dir.split('/').collect())
    };
    for entry in target.split('/') {
        match entry {
            "" | "." => (),
            ".." => {
                parts.pop().ok_or("包内路径越界")?;
            }
            _ => parts.push(entry),
        }
    }
    Ok(parts.join("/"))
}

pub struct Package {
    zip: ZipArchive<File>,
    left: u64,
}
impl Package {
    pub fn new(path: &Path) -> Result<Self> {
        let file = File::open(path)?;
        if file.metadata()?.len() > 128 * 1024 * 1024 {
            return Err("文档超过 128 MiB".into());
        }
        Ok(Self {
            zip: ZipArchive::new(file)?,
            left: 128 * 1024 * 1024,
        })
    }
    pub fn has(&self, path: &str) -> bool {
        self.zip.index_for_name(path).is_some()
    }
    pub fn bytes(&mut self, path: &str) -> Result<Vec<u8>> {
        let limit = self.left.min(32 * 1024 * 1024);
        let mut data = vec![];
        self.zip
            .by_name(path)?
            .take(limit + 1)
            .read_to_end(&mut data)?;
        if data.len() as u64 > limit {
            return Err("文档解压超过单项 32 MiB 或累计 128 MiB".into());
        }
        self.left -= data.len() as u64;
        Ok(data)
    }
    pub fn text(&mut self, path: &str) -> Result<String> {
        Ok(String::from_utf8(self.bytes(path)?)?)
    }
    pub fn links(&mut self, path: &str) -> Result<HashMap<String, String>> {
        let (folder, file) = path.rsplit_once('/').ok_or("缺少关系目录")?;
        let rels = format!("{folder}/_rels/{file}.rels");
        let mut links = HashMap::new();
        if !self.has(&rels) {
            return Ok(links);
        }
        let text = self.text(&rels)?;
        for n in xml(&text)?
            .root_element()
            .children()
            .filter(Node::is_element)
        {
            if n.attribute("TargetMode").is_some_and(|s| s != "Internal") {
                continue;
            }
            if let (Some(id), Some(dest)) = (n.attribute("Id"), n.attribute("Target")) {
                if let Ok(key) = resolve(path, dest) {
                    links.insert(id.to_string(), key);
                }
            }
        }
        Ok(links)
    }
}
