# ZZSearch 内置转换引擎

源自 ZZConvert 0.5.3（733644f）。在仓库根目录运行 `pwsh -NoProfile -File ./DesktopSearch/Build.ps1 -Standalone`，生成单文件窗口和 `Convert/target/release/ZZConvert.exe`。引擎使用独立的 Cargo.lock，构建和运行都无需相邻仓库。

## 0.5.3 单 EXE 转换

窗口默认勾选「仅内置」。命令行用 `--builtin` 禁止调用 Filee、FFmpeg，即使本机已配置这两个程序也生效。运行时不联网，不需 Office、Python 或独立编解码程序。部分音视频使用 Windows 自带 Media Foundation，取决于系统版本、媒体组件和文件内实际编码。Windows 精简版或 N 版可能缺少这些组件。

| 类别 | 无外部程序可用的主要方向 | 边界 |
| --- | --- | --- |
| 静态图片 | PNG、JPG/JPEG、JFIF、BMP、WebP、GIF、ICO、TIFF、TGA、DDS、HDR、EXR、QOI、AVIF。另读 PSD、SVG、SVGZ、HEIC/HEIF | 动图转静态图取首帧，TIFF 取首页、PSD 合成图，DDS 取主图，ICO 最长边缩到 256。SVG 不加载外部图片。HEIF 限解码器支持的 HEVC 静态图 |
| 动图 | GIF、APNG、动画 WebP 互转，可读取 .png 扩展名的 APNG | 指定 APNG 才输出动画 PNG。WebP 无损逐帧写入。GIF 有调色板、透明度和 10 毫秒精度限制，循环次数和播放效果可能因播放器不同而变化 |
| 图片拆分 | GIF、APNG、动画 WebP → FRAMES，TIFF → PAGES，PSD → LAYERS。输出 PNG，多张时按顺序编号放入新目录 | 动图取合成帧，多帧文件名含毫秒延时。TIFF 支持 8/16 位灰度、RGB 和透明通道。PSD 导出画布大小的像素图层，含隐藏层，不还原混合、调整或智能对象。每次最多一万张、累计 5 亿像素 |
| PDF | 图片转 PDF，多图合并 PDF，PDF 逐页转 PNG/JPG、生成图片型 PPTX、按文字位置提取 XLSX 表格或转正文文档 | 不做 OCR，不支持加密文件。PDF 单文件限 64 MiB，渲染每页限 1600 万像素。XLSX 按页顺序写入同一张表，页间空行。请核对空格、错列、旋转文字和复杂表头 |
| PDF 操作 | MERGE 合并、SPLIT 拆单页、EXTRACT 指定顺序提取、COMPRESS 清理与无损压缩、SHRINK 压缩常见 RGB 图片 | 合并输入总计限 256 MiB。合并、拆页、提取重建页树，表单、批注和书签不保留。压缩结果更大时保留原内容。所有重写操作都可能使签名失效 |
| PPTX、OFD | 逐页渲染到 PNG、JPG 或图片型 PDF，提取正文 TXT。PPTX 还支持 Markdown、DOCX | 支持常见文字、基础图形及内嵌 PNG/JPG。PPTX 使用常见配色、占位符和简表，OFD 读取常见模板和路径。字形、精确换行、母版、图表、动画和电子签章可能不同或缺失，不验证签章，不用于票据验真。文档解压单项限 32 MiB，累计限 128 MiB |
| 表格 | XLSX、XLS、ODS → CSV、TSV、JSON、JSONL、HTML；表格和 JSON 行数据 → XLSX、ODS | XLS 只读。每张非空表单独导出，公式取缓存，按文本写入，不执行宏 |
| 表格打印 | XLSX、XLS、ODS、CSV、TSV 转 PDF。XLSX 导出 HTML、PDF 时读取常见合并区域、行高、列宽、字号、粗体、对齐、字体颜色和底色 | PDF 每组最多 8 列，跨页合并区域可能拆开。每张表打印限 50 万格、2 MiB 正文。不复刻 Excel 打印区域、图表或条件格式 |
| 结构化数据 | CSV、TSV、JSON 数组、JSONL 互转。JSON、YAML、TOML、INI、XML 结构转换。JSON 排版或压缩 | INI 仅一层分节，XML 输出采用 root 和 item，读取时属性加 @、重复节点变数组，无法保证双向还原。JSONL 输出需数组 |
| 正文和电子书 | TXT、LOG、Markdown、HTML、DOCX、RTF、ODT、EPUB、FB2、MOBI、EML → TXT、MD、HTML、DOCX、RTF、ODT、PDF、EPUB、FB2 | MOBI、EML、LOG 只读。下列 DOCX 路线之外主要转换正文。不处理附件、外部资源和 DRM。PDF 文字排版用本机宋体、微软雅黑或 Arial 子集，缺字时报错 |
| DOCX 排版 | HTML、PDF 支持常见样式继承、缩进、段距、基础列表编号、分页和简单表格。HTML 还保留行内强调、颜色和横向合并。两者均支持内嵌 PNG、JPEG、GIF。Markdown 输出标题与强调 | PDF 以段落首个文字块的字号、粗细和颜色为主，位图独占一行。页眉页脚、多级编号、浮动对象、嵌套表格和精确分页可能变化。文档 XML 与引用的图片解压累计限 32 MiB |
| 编码 | UTF-8、带 BOM 的 UTF-8、UTF-16 LE/BE、GBK、Big5，LF/CRLF 换行转换 | 保持原扩展名。按 BOM、严格 UTF-8、GBK 顺序识别，Big5 或无 BOM 的 UTF-16 请用命令行指定源编码。换行转换输出 UTF-8 |
| 归档 | ZIP、7Z、TAR、TAR.GZ、TAR.XZ、TAR.BZ2、TAR.ZST 互转，RAR 只读；常见单文件可压成 GZ、XZ、BZ2、ZST，再用 unpack 还原 | 不保留时间、权限和注释。拒绝特殊条目、加密和多卷。最多一万项、总解压数据限 1 GiB，需预留中间文件空间 |
| 字幕和记录 | SRT、VTT、ASS、SSA、LRC 互转或导出 TXT。VCF、ICS → CSV、TSV、JSON、JSONL | 只保留字幕时间与正文，歌词推算结束时间。联系人、日历以文本字段导出，不展开重复事件或解码附件 |
| 字体 | TTF/OTF ↔ WOFF/WOFF2，两种 Web 字体互转 | 保留轮廓类型，不做 TrueType 和 CFF 轮廓互换。仅处理获准转换的独立字体 |
| 音频 | MP3、WAV、FLAC、AAC、M4A、OGG Vorbis、AIFF、Ogg Opus 转换，另读 WMA、APE、AIF 和部分 AIFC | AIFF 读写 8/16/24/32 位整数 PCM，AIFC 仅读 NONE、twos、sowt。APE 仅读常见 3.95 及以上版本的单声道或立体声整数音频。OGG 编码、Opus 编解码限单声道或立体声。Opus 解码到 48 kHz，部分输入编码前使用 Windows 重采样 |
| 视频与动图 | 常见视频转 GIF，GIF 转无声 MP4、WebM | 视频转 GIF 使用 Windows 解码，约每秒 12 帧，最长边不超过 720 像素，限一万帧或 5 亿输出像素。GIF 转视频时透明区域铺白，奇数宽高补齐，MP4 使用系统 H.264，WebM 使用内置 VP8 |
| 视频 | MP4、MKV、MOV、WebM、AVI、WMV、M4V → MP4、AVI、MKV、MOV、WebM 或提取音轨 | MOV 直封装限 H.264 / HEVC 视频和 AAC 音频，保留原采样表。WebM 优先直接封装 VP8/VP9/AV1 与 Vorbis/Opus。H.264 等需 Windows 可解码为 NV12，宽高均为 2～4096 的偶数。逐帧 VP8 输出可能较大，主音轨转为 Vorbis，需预留临时 WAV 和 OGG 空间。AVI 为未压缩视频，文件可能很大。多轨、旋转、字幕、附件、时间轴需核对 |

实际映射见 [Formats.txt](Engine/Formats.txt)，三列为组件、输入扩展名、目标扩展名。除图片外不做同格式重编码。TGZ、TXZ、TBZ2、TZST 分别对应上述四种压缩 TAR。外部补充路线标记为 filee 或 ffmpeg，取消「仅内置」才显示。旧版 DOC、PPT、ODP 等另需组件。

## 在 ZZSearch 里试用

运行仓库根目录下的 `Packages/ZZSearch.exe`。先从托盘退出旧版。转换在普通用户进程中运行。

1. 在搜索结果中单选、多选或全选，点顶部「转换」或右键「转换格式…」，将所选文件追加到待转换列表。未选中时也可点「转换」打开面板手动添加文件，或把文件拖到搜索窗口或转换面板。每批最多 10,000 项，按完整路径去重，不展开目录。
2. 选择共同的目标格式。仅内置模式没有目标时可取消勾选查看外部路线。若没有共同目标，用「移除所选」分批处理。选择 MERGE 按列表顺序合并多份 PDF，选择 EXTRACT 后填写页码。JPG 和 SHRINK 可调质量。选择保存目录或使用各自的原目录，点「开始转换」。转换时可以继续搜索。
3. 悬停文件行查看路径、输出或错误。点「取消」会在当前文件完成后暂停。面板会等其余预取任务清理临时文件，继续时保留已完成项。失败可重试。更新进度和重试时保留列表选区。选中成功项后点「打开目录」定位文件。「再次转换」会生成新副本。关闭转换面板会停止后续文件并清空本次列表。

多页或多表输出整组放入新目录，悬停查看路径和缺字等提示。重名自动追加编号，源文件不变。仅处理可信来源的文件，尤其是复杂文档和归档。

## 配置可选组件

在窗口取消「仅内置」或命令行省略 --builtin 后，可选用格式表中明确标为外部的路线。外部组件和本机配置不随单文件版分发。未配置时可在面板点「Filee…」或「FFmpeg…」，选择可信的 `filee-cli.exe` 或 `ffmpeg*.exe`，仅对本次面板有效。命令行可设置当前进程环境变量 `ZZCONVERT_FILEE`、`ZZCONVERT_FFMPEG`，填可执行文件的绝对路径。窗口手选优先于环境变量，环境变量优先于本地配置。

如需在新机器持久配置，可在程序旁新建 `ZZConvert.engines.json`，保存为 UTF-8 无 BOM。只写已准备的组件即可。文件中包含本机路径，不随 Git 提交。请核对配置指向的可执行文件来源，勿从不可信目录加载。仅移动 EXE 不会自动复制配置、Filee 目录或 FFmpeg。

```json
{
  "filee": "D:/Tools/Filee/filee-cli.exe",
  "ffmpeg": "D:/Tools/ffmpeg.exe"
}
```

Filee 默认使用临时设置目录，不读取日常偏好。若需要使用另外安装的 LibreOffice 等引擎，可设置 `ZZCONVERT_FILEE_DATA` 指向已配置的可信 Filee 数据目录。实际能否转换以对应版本的 `filee-cli formats 扩展名 --json` 为准。FFmpeg 测试使用 `imageio-ffmpeg==0.6.0` 的 Windows x64 版本，需包含对应编解码器。组件缺失会单项报错，无自动下载安装。

## 本机试用

在 Convert/target/release 下运行以下命令。

```powershell
.\ZZConvert.exe --help
.\ZZConvert.exe --formats --builtin
.\ZZConvert.exe --builtin --jobs 2 --to jpg "D:\图片\封面.png" "D:\图片\插图.png"
.\ZZConvert.exe --builtin --merge --to pdf "D:\资料\封面.pdf" "D:\资料\正文.pdf"
.\ZZConvert.exe --builtin --to extract --pages "3,1-2" "D:\资料\报告.pdf"
.\ZZConvert.exe --builtin --to shrink --quality 78 "D:\资料\报告.pdf"
.\ZZConvert.exe --builtin --to xlsx "D:\资料\文字表格.pdf"
.\ZZConvert.exe --builtin --to pdf "D:\资料\表格.xlsx" "D:\资料\演示.pptx" "D:\资料\票据.ofd"
.\ZZConvert.exe --builtin --to apng "D:\图片\动画.gif"
.\ZZConvert.exe --builtin --to mp4 "D:\图片\动画.gif"
.\ZZConvert.exe --builtin --to opus "D:\音乐\歌曲.ape"
.\ZZConvert.exe --builtin --to layers "D:\图片\海报.psd"
.\ZZConvert.exe --builtin --to frames "D:\图片\动画.gif"
.\ZZConvert.exe --builtin --to pages "D:\图片\扫描.tif"
.\ZZConvert.exe --builtin --to html "D:\文档\图文.docx"
.\ZZConvert.exe --builtin --to webm "D:\视频\片段.mp4"
.\ZZConvert.exe --builtin --merge --to pdf "D:\图片\1.png" "D:\图片\2.jpg"
.\ZZConvert.exe --builtin --from-encoding big5 --to utf8 "D:\文档\旧文件.txt"
.\ZZConvert.exe --builtin --to pretty "D:\数据\配置.json"
.\ZZConvert.exe --builtin --to minify "D:\数据\配置.json"
.\ZZConvert.exe --builtin --to xlsx "D:\表格\清单.csv"
.\ZZConvert.exe --to jpg --quality 85 -o ".\输出" "D:\图片\示例 1.png" "D:\图片\示例 2.png"
.\ZZConvert.exe --to json --json "D:\表格\清单.csv"
.\ZZConvert.exe --to pdf "D:\文档\报告.docx"
.\ZZConvert.exe --to png --json "D:\文档\报告.pdf"
.\ZZConvert.exe --to mp3 "D:\视频\示例.mp4"
```

- [Rust 引擎](Engine/Convert.rs) 的命令行默认逐文件串行处理，一项失败仍继续。内置图片输出 JPG、JFIF、BMP 和 PDF 时透明区域合成到白底，读取图像方向后应用旋转。JPEG 质量范围为 1～100，默认 85。WebP 使用无损编码。动画 PNG 和动画 WebP 转静态图时只取首帧。图片尺寸检查限制单边 16384、最多 4000 万像素，常规图片解码器分配限制设为 256 MiB，部分解码器会在检查前分配内存，进程总内存可能更高。
- 命令行可选 `--jobs 1` 到 `--jobs 4`，含主线程。支持 PNG、JPEG、BMP 输入转 PNG、JPG、JFIF、BMP，CSV/TSV 表格互转及导出 JSON/JSONL，以及文本编码转换。根据尺寸和文件长度估算每组额外开销，预算 160 MiB。它只影响排队，无法保证进程实际内存低于 160 MiB。大文件、探测失败、合并、工作簿、音视频和其他复杂转换串行执行。
- 转换面板沿用上述格式和预算，根据可用处理器数一次最多预取 4 项。首项完成即可显示进度，后续文件等面板确认再按列表顺序保存。预取会增加峰值内存，首项完成时间也可能增加。
- [动画转换](Engine/animation.rs) 对解码后一帧占 64 KiB 到 8 MiB 的动画，允许在编码当前帧时解码下一帧。两端直接交接，仍按原顺序写入。其他尺寸逐帧串行处理。
- 批量结果按输入顺序发布，连续同名的单文件输出从上次成功编号之后继续尝试，不覆盖已有文件。面板在同一批次的各个预取组之间沿用编号。批次内若手动删除已发布的文件，编号可能留空，取消后重新开始时会重新检查空号。
- [内置数据](Engine/table.rs) 使用 UTF-8。转 JSON 时表格首行需有非空且唯一的列名，值保留为字符串。转表格或 JSONL 时 JSON 文件需为数组，JSONL 每行一个值，输入上限 16 MiB。转表格需要字段一致的扁平对象，按键排序，null 写为空。用电子表格打开外来 CSV 前注意公式和自动类型推断。
- JSON 数组和 JSONL 可逐条转换为 CSV、TSV、XLSX、ODS 或 HTML。美化和压缩 JSON 顶层数组时保留输入字节，逐个解析数组元素。单条大记录、顶层对象或转 YAML、XML 等配置格式仍可能需要较多内存。
- 生成 XLSX、ODS 时按行写入，单元格最多 32767 个 UTF-16 码元。大型工作簿可在一个文件内并行生成和压缩 XML。压缩级别不变，分块方式会影响 ZIP 字节和大小。
- XLSX 按非空单元格的实际矩形范围检查 400 万格上限，非空单元格、共享字符串和需要的样式仍占内存。XLS、ODS 受解码器限制，可能在项目检查前分配整表。
- PDF 合并、拆分和选页遇到至少 1 MiB 的未编码位图时，先对分布在首尾及中间的 5 段数据各试压 32 KiB。如果都没有变小，则原样保留图像流。此策略保留像素，可能错过局部可压缩的内容，导致部分文件比原算法大。明确指定 compress、shrink 时仍执行完整压缩。拆分时只在本次内存文档中复用页面共用的流，避免重复试压同一张图片。三个页面操作都在发布前检查缓冲写入结果。
- 直接转换带文字的 SVG 时首次加载系统字体，后续任务共享字体库。安装或删除字体后重启常驻进程即可刷新。
- [外部组件](Engine/external.rs) 在临时目录转换。扫描件、复杂排版、字体、公式结果和动画帧请人工核对，缺字体等提示会随结果返回。Excel 公式依赖工作簿已保存的计算缓存。视频取首个视频流和首条可选音轨，音频提取要求存在音轨，不保留字幕和附件。外部 GIF 路线使用 12 帧每秒，宽度最高 720 像素。取消在文件边界生效，长视频需要等当前文件结束。
- 这是本地验证版，未签名。会重新编码，不保证保留 EXIF、ICC、时间戳等元数据。适合用副本试验，不用于档案保真转换。
- `--json` 输出 `converted`、`failed` 和逐文件 `files`。成功项包含 `outputs` 数组和 `notice`，失败项包含 `error`。退出码 0 全部成功，1 存在失败文件，2 参数错误。
