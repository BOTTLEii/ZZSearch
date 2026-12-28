# ZZSearch

ZZSearch 是一款 Windows 本地文件搜索工具。可以用拼音、首字母和中文条件找文件，预览搜索结果，查看目录占用的磁盘空间，或者批量转换文件格式。

[使用指南](GUIDE.md) · [查询语法](GUIDE.md#查询语法) · [格式转换](Convert/README.md) · [版本记录](CHANGELOG.md) · [MIT 许可证](LICENSE)

## 下载与运行

在本仓库的 **Releases** 中下载 **`ZZSearch.exe`**，双击即可使用。支持 Windows x64，需要 .NET Framework 4.8。若尚无发布附件，可[从源码构建](#从源码构建)。

- 首次启动需要建立索引。普通权限下直接扫描可访问的目录，已有管理员权限时使用 NTFS 极速索引。两种本地模式均在 ZZSearch 进程内运行。
- 如果已安装并启动 `ZZSearchIndex`，程序会优先使用共享服务。日常使用无需安装服务。
- 关闭窗口会收到系统托盘。要完全退出，右键单击托盘图标，选择「退出 ZZ Search」。

Beta 版未签名。启动时的离线自检可以发现文件损坏，无法验证发布者身份。索引快照会在本机保存路径、大小和修改时间，详见[缓存位置与清理方式](DesktopSearch/README.md#单文件版)。

遇到闪退、启动或索引异常时，可从窗口「选项 → 本地诊断」导出 ZIP。日志仅保存在本机，不记录搜索词或文件路径。详见[记录范围与故障排查](DesktopSearch/README.md#本地诊断)。

## 搜索示例

| 输入 | 查找内容 |
| --- | --- |
| `jp:cqyh` | 名称匹配“重庆银行”等拼音首字母的文件或文件夹 |
| `找:昨天修改的PDF` | 昨天修改过的 PDF 文件 |
| `找:D盘超过1GB的视频` | D 盘中大于 1 GB 的视频 |

在侧栏选择盘符或目录，点击「空间分析」查看大文件。下图使用示例数据。

![空间分析按文件大小展示目录和文件，右侧列出各项占用](DesktopSearch/SpacePreview.png)

## 从源码构建

在 Windows x64 上准备 PowerShell 7.4 或更高版本、Rust MSVC 工具链、Visual Studio C++ 构建工具、Windows SDK 和 CMake。在仓库根目录运行以下命令。

```powershell
cargo fetch --locked --manifest-path Engine/Cargo.toml
cargo fetch --locked --manifest-path Convert/Cargo.toml --target x86_64-pc-windows-msvc
./DesktopSearch/Build.ps1 -Standalone
```

单文件版输出到 `Packages/ZZSearch.exe`。根目录的同名程序是可选的命令行客户端，详见[运行方式](GUIDE.md#选择运行方式)和[测试说明](GUIDE.md#构建和测试)。

## 反馈与许可

遇到问题时，请通过 **Issues** 提供软件版本、Windows 版本和复现步骤。提交截图或日志前请遮盖私人文件名、完整路径和账号信息。

项目自有代码采用 [MIT 许可证](LICENSE)。第三方依赖遵循各自的许可证，构建时会将许可文本嵌入单文件版。另见[第三方声明](Convert/Notices.txt)。
