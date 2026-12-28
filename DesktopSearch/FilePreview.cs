using System;
using System.Collections.Generic;
using System.IO;
using System.IO.Compression;
using System.Linq;
using System.Text;
using System.Threading;
using System.Threading.Tasks;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Input;
using System.Windows.Media;
using System.Windows.Media.Imaging;
using System.Xml;
using System.Xml.Linq;
#if PDF_PREVIEW
using Windows.Data.Pdf;
#endif

partial class Search {
    // 普通无窗口回归会选中真实搜索结果，只在交互窗口和专用样本测试中读取正文。
    bool previewActive;
    CancellationTokenSource previewRequest;
    string previewPath;
    DateTime previewDate;
    long previewBytes;
    readonly System.Diagnostics.Stopwatch previewIdle=System.Diagnostics.Stopwatch.StartNew();
    readonly SemaphoreSlim previewGate=new SemaphoreSlim(1);

    void SetupPreview(){
        var sidebar=Get<DockPanel>("Sidebar");
        var locations=Get<ScrollViewer>("LocationScroll");
        var enabled=Get<CheckBox>("PreviewEnabled");
        Action resize=delegate{
            bool on=enabled.IsChecked==true;
            // 位置较少时把余下空间都留给预览，目录较多或窗口较矮时单独滚动。
            locations.MaxHeight=Math.Max(0,sidebar.ActualHeight-(on?Math.Max(106,sidebar.ActualHeight*.35):44));
            Show("PreviewBody",on);
            Show("ExpandPreview",on);
            Get<Border>("PreviewFrame").VerticalAlignment=on?VerticalAlignment.Stretch:VerticalAlignment.Top;
        };
        sidebar.SizeChanged+=delegate{resize();};
        enabled.Checked+=delegate{resize();UpdatePreview();};
        enabled.Unchecked+=delegate{resize();ClearPreview();};
        enabled.Click+=delegate{SaveSettings();};
        Get<Button>("ExpandPreview").Click+=delegate{
            var picture=Get<Image>("PreviewPicture").Source;
            var text=Get<TextBlock>("PreviewText").Text;
            if(picture==null && text.Length==0)return;
            var dialog=new Window{Owner=win,Title="ZZSearch  ·  文件预览",MinWidth=280,MinHeight=180,
                Width=Math.Min(880,SystemParameters.WorkArea.Width*.9),Height=Math.Min(720,SystemParameters.WorkArea.Height*.9),
                WindowStartupLocation=WindowStartupLocation.CenterOwner,Background=win.Background,Icon=win.Icon};
            dialog.Resources.MergedDictionaries.Add(win.Resources);
            Service.TrackTitleBar(dialog);
            var frame=new ContentControl{Template=(ControlTemplate)win.Resources["ExpandedPreview"],Tag=Path.GetFileName(previewPath),
                FontFamily=win.FontFamily,FontSize=win.FontSize,Foreground=win.Foreground,Focusable=false};
            dialog.Content=frame;
            if(picture!=null)frame.Content=new Image{Source=picture,Stretch=Stretch.Uniform,Margin=new Thickness(12)};
            else frame.Content=new TextBox{Text=text,IsReadOnly=true,TextWrapping=TextWrapping.Wrap,
                FontFamily=Get<TextBlock>("PreviewText").FontFamily,FontSize=16,Padding=new Thickness(16),
                BorderThickness=new Thickness(0),VerticalScrollBarVisibility=ScrollBarVisibility.Auto};
            if(frame.Content is TextBox)Service.EditMenu(dialog,(TextBox)frame.Content);
            dialog.PreviewKeyDown+=(s,e)=>{if(e.Key==Key.Escape)dialog.Close();};
            dialog.ShowDialog();
        };
    }
    void ClearPreview(string message=""){
        if(previewRequest!=null)previewRequest.Cancel();
        previewRequest=null;
        previewPath=null;
        Get<Image>("PreviewPicture").Source=null;
        Text("PreviewText","");
        Get<ScrollViewer>("PreviewScroll").ScrollToTop();
        Show("PreviewScroll",false);
        Get<Button>("ExpandPreview").IsEnabled=false;
        Text("PreviewHint",message);
    }
    void UpdatePreview(){
        if(!previewActive || closed || inTray || Get<CheckBox>("PreviewEnabled").IsChecked!=true)return;
        var item=Current;
        if(SelectionCount!=1 || item==null || item.Full==null || item.IsFolder){
            ClearPreview(SelectionCount>1?"多选时不显示预览":item==null?"选择一个文件查看内容":
                item.IsFolder?"文件夹不支持内容预览":item.Ready?"文件不可访问":"正在获取文件信息…");
            return;
        }
        // 视口加载其他行也会触发 Selection，避免重复读取和重置文本滚动位置。
        if(previewPath==item.Full && previewDate==item.Date && previewBytes==item.Bytes)return;
        // 单次选择尽快显示。连续切换、滚动或输入期间仍等选区稳定后再读取。
        bool settled=previewIdle.ElapsedMilliseconds>=300 && idleInput.ElapsedMilliseconds>=250 && !Scrolling && !loading && !sorting;
        previewIdle.Restart();
        ClearPreview("正在加载…");
        previewPath=item.Full;
        previewDate=item.Date;
        previewBytes=item.Bytes;
        previewRequest=new CancellationTokenSource();
        LoadPreview(previewPath,previewRequest,settled?56:160);
    }
    async void LoadPreview(string path,CancellationTokenSource request,int delay){
        try{
            var token=request.Token;
            await Task.Delay(delay,token);
            // 无法中断的系统解码同一时间只允许一份。过期请求不得更新新选区。
            await previewGate.WaitAsync(token);
            FilePreview result;
            try{result=await Task.Run(()=>FilePreview.Read(path,token),token);}
            finally{previewGate.Release();}
            if(request!=previewRequest)return;
            Get<Image>("PreviewPicture").Source=result.Picture;
            Text("PreviewText",result.Content??"");
            Show("PreviewScroll",result.Content!=null);
            Get<Button>("ExpandPreview").IsEnabled=result.Picture!=null || result.Content!=null;
            Text("PreviewHint",result.Message??"");
        }catch(Exception error){
            if(request==previewRequest){
                LocalDiagnostics.Error(DiagnosticEvent.Preview,error);
                Text("PreviewHint",FilePreview.Error(error));
            }
        }finally{
            if(request==previewRequest)previewRequest=null;
            request.Dispose();
        }
    }
}

sealed class FilePreview {
    public BitmapSource Picture;
    public string Content,Message;
    const int TextLimit=16384,ImageLimit=24*1024*1024;
    static readonly string[] textTypes=("txt md markdown log csv tsv json jsonl xml yaml yml ini cfg conf toml properties srt ass lrc "+
        "cs rs go py js ts jsx tsx html htm css vue java c cpp cc h hpp sql ps1 bat cmd sh rb php lua xaml svg").Split(' ');

    public static string Error(Exception error){
        if(error is UnauthorizedAccessException || error is System.Security.SecurityException)return "没有读取权限";
        if(error is FileNotFoundException || error is DirectoryNotFoundException)return "文件已移动或删除";
        if(error is PathTooLongException)return "路径过长，无法预览";
        if(error is TimeoutException)return "预览超时，请稍后重试";
        if(error is DecoderFallbackException)return "无法识别文本编码";
        if((error.HResult & 65535)==32 || (error.HResult & 65535)==33)return "文件被占用，请稍后重试";
        return "无法预览，文件可能已损坏、加密或格式不受支持";
    }
    static FilePreview Hint(string message){return new FilePreview{Message=message};}
    static FilePreview Text(string content){
        return String.IsNullOrWhiteSpace(content)?Hint("没有可显示的文字"):new FilePreview{Content=content};
    }
    public static FilePreview Read(string path,CancellationToken token){
        if(path.Length<4 || path[1]!=':' || path[2]!='\\' || path.IndexOf(':',2)>=0 ||
            Path.GetFullPath(path)!=path)return Hint("仅预览本地普通文件");
        var drive=new DriveInfo(path.Substring(0,3));
        if(drive.DriveType!=DriveType.Fixed && drive.DriveType!=DriveType.Removable)return Hint("仅预览本地普通文件");
        string ext=Path.GetExtension(path).TrimStart('.').ToLowerInvariant();
        bool text=textTypes.Contains(ext) || ext=="";
        bool picture=ext=="jpg" || ext=="jpeg" || ext=="jfif" || ext=="png" || ext=="bmp" || ext=="gif";
        bool office=ext=="docx" || ext=="pptx" || ext=="xlsx";
        if(!text && !picture && !office && ext!="pdf")return Hint("暂不支持此格式");
        // 从盘符逐层检查，避免沿目录链接进入共享路径或触发云文件下载。
        for(int i=path.IndexOf('\\',3);;i=path.IndexOf('\\',i+1)){
            token.ThrowIfCancellationRequested();
            var flags=File.GetAttributes(i<0?path:path.Substring(0,i));
            const FileAttributes recall=(FileAttributes)(0x40000|0x400000);
            if((flags & (FileAttributes.Offline|recall))!=0)return Hint("请先将云端文件下载到本地");
            if((flags & FileAttributes.ReparsePoint)!=0)return Hint("不自动预览链接或占位文件");
            if(i<0)break;
        }
        byte[] bytes;
        bool truncated;
        using(var input=new FileStream(path,FileMode.Open,FileAccess.Read,FileShare.ReadWrite|FileShare.Delete)){
            long size=input.Length;
            if(size==0)return Hint("空文件");
            if(!text && size>(office?8*1024*1024:ImageLimit))return Hint("文件过大，已跳过预览");
            truncated=text && size>TextLimit;
            bytes=new byte[truncated?TextLimit:(int)size];
            for(int n=0;n<bytes.Length;){
                token.ThrowIfCancellationRequested();
                int read=input.Read(bytes,n,bytes.Length-n);
                if(read==0)return Hint("文件已变化，请刷新");
                n+=read;
            }
        }
        token.ThrowIfCancellationRequested();
        if(text)return DecodeText(bytes,truncated,ext!="");
        using(var stream=new MemoryStream(bytes,false)){
            if(picture)return Image(stream,ext,token);
            if(office)return Office(stream,ext,token);
#if PORTABLE
            using(var output=new MemoryStream()){
                Service.PreviewPdf(bytes,output,token);
                output.Position=0;
                return Image(output,"png",token);
            }
#elif PDF_PREVIEW
            try{return Pdf(stream,token).GetAwaiter().GetResult();}
            catch(TypeLoadException e){LocalDiagnostics.Error(DiagnosticEvent.Preview,e,1);return Hint("系统缺少 PDF 组件，请使用单文件版");}
#else
            return Hint("请使用单文件版预览 PDF");
#endif
        }
    }
    static FilePreview DecodeText(byte[] data,bool truncated,bool allowLegacy){
        Encoding encoding=new UTF8Encoding(false,true);
        int start=0;
        if(data.Length>=3 && data[0]==239 && data[1]==187 && data[2]==191)start=3;
        else if(data.Length>=2 && ((data[0]==255 && data[1]==254) || (data[0]==254 && data[1]==255))){
            start=2;
            encoding=new UnicodeEncoding(data[0]==254,false,true);
        }
        // 截断处的半个字符由解码器保留，不把有效 UTF-8 误判为本地编码。
        var chars=new char[data.Length];
        int count;
        try{count=encoding.GetDecoder().GetChars(data,start,data.Length-start,chars,0,!truncated);}
        catch(DecoderFallbackException){
            if(start!=0 || !allowLegacy)throw;
            encoding=Encoding.GetEncoding("GB18030",EncoderFallback.ExceptionFallback,DecoderFallback.ExceptionFallback);
            count=encoding.GetDecoder().GetChars(data,0,data.Length,chars,0,!truncated);
        }
        for(int i=0;i<count;i++)if(Char.IsControl(chars[i]) && "\r\n\t".IndexOf(chars[i])<0)return Hint("二进制内容无法预览");
        return Text(new string(chars,0,count)+(truncated?"\n…（仅显示开头）":""));
    }
    static FilePreview Image(Stream stream,string ext,CancellationToken token){
        const BitmapCreateOptions options=BitmapCreateOptions.IgnoreColorProfile;
        const BitmapCacheOption cache=BitmapCacheOption.OnDemand;
        BitmapDecoder decoder;
        switch(ext){
            // 只读取首帧一次，避免缓存整张原图。JPEG 和高位深 PNG 改用此模式会改变缩放后的像素。
            case "bmp":decoder=new BmpBitmapDecoder(stream,options,BitmapCacheOption.None);break;
            case "gif":decoder=new GifBitmapDecoder(stream,options,BitmapCacheOption.None);break;
            case "png":decoder=new PngBitmapDecoder(stream,options,cache);break;
            default:decoder=new JpegBitmapDecoder(stream,options,cache);break;
        }
        var frame=decoder.Frames[0];
        int width=frame.PixelWidth,height=frame.PixelHeight;
        if(width>16384 || height>16384 || (long)width*height>24000000)return Hint("图片尺寸过大");
        token.ThrowIfCancellationRequested();
        double scale=Math.Min(1,1280.0/Math.Max(width,height));
        var transform=new TransformGroup();
        transform.Children.Add(new ScaleTransform(scale,scale));
        if(decoder is JpegBitmapDecoder){
            var metadata=frame.Metadata as BitmapMetadata;
            object orientation=metadata==null?null:metadata.GetQuery("/app1/ifd/{ushort=274}");
            int direction=orientation is ushort?(ushort)orientation:1;
            if(direction==2 || direction==4 || direction==5 || direction==7)transform.Children.Add(new ScaleTransform(-1,1));
            if(direction==3 || direction==4)transform.Children.Add(new RotateTransform(180));
            if(direction==5 || direction==8)transform.Children.Add(new RotateTransform(-90));
            if(direction==6 || direction==7)transform.Children.Add(new RotateTransform(90));
        }
        // 只跨线程传递独立的小位图，不让 WPF 延迟读取已关闭的原文件。
        BitmapSource source=transform.Value.IsIdentity?frame:(BitmapSource)new TransformedBitmap(frame,transform);
        if(source.Format!=PixelFormats.Pbgra32)source=new FormatConvertedBitmap(source,PixelFormats.Pbgra32,null,0);
        int stride=source.PixelWidth*4;
        var pixels=new byte[stride*source.PixelHeight];
        source.CopyPixels(pixels,stride,0);
        token.ThrowIfCancellationRequested();
        var bitmap=BitmapSource.Create(source.PixelWidth,source.PixelHeight,96,96,PixelFormats.Pbgra32,null,pixels,stride);
        bitmap.Freeze();
        return new FilePreview{Picture=bitmap};
    }
#if PDF_PREVIEW
    static async Task<FilePreview> Pdf(Stream input,CancellationToken token){
        using(var src=input.AsRandomAccessStream()){
            var doc=await PdfDocument.LoadFromStreamAsync(src).AsTask(token);
            using(var page=doc.GetPage(0))
            using(var output=new MemoryStream())
            using(var dest=output.AsRandomAccessStream()){
                var size=page.Size;
                double scale=1280/Math.Max(size.Width,size.Height);
                if(!(size.Width*scale>=1 && size.Height*scale>=1))return Hint("PDF 页面尺寸异常");
                var options=new PdfPageRenderOptions{DestinationWidth=(uint)(size.Width*scale),DestinationHeight=(uint)(size.Height*scale)};
                await page.RenderToStreamAsync(dest,options).AsTask(token);
                output.Position=0;
                return Image(output,"png",token);
            }
        }
    }
#endif
    static void Part(ZipArchive zip,string path,CancellationToken token,Func<XmlReader,bool> matches,Action<XElement> visit){
        var entry=zip.GetEntry(path);
        if(entry==null || entry.Length>1024*1024)throw new InvalidDataException();
        // 仅读取指定正文。超过预览范围后继续校验 XML 结构，不再构造元素树。
        var settings=new XmlReaderSettings{DtdProcessing=DtdProcessing.Prohibit,XmlResolver=null,MaxCharactersInDocument=1024*1024};
        using(var data=entry.Open())
        using(var reader=XmlReader.Create(data,settings)){
            while(!reader.EOF){
                if(reader.NodeType==XmlNodeType.Element && reader.Depth>0){
                    token.ThrowIfCancellationRequested();
                    if(matches(reader)){
                        visit((XElement)XNode.ReadFrom(reader));
                        continue;
                    }
                }
                reader.Read();
            }
        }
    }
    static string Runs(XElement element){
        // 单个文本节点最常见，直接沿唯一子项读取，富文本仍按文档顺序拼接所有片段。
        var child=element.FirstNode as XElement;
        while(child!=null && child.NextNode==null){
            if(child.Name.LocalName=="t"){
                if(!child.HasElements)return child.Value;
                break;
            }
            child=child.FirstNode as XElement;
        }
        return String.Concat(element.Descendants().Where(e=>e.Name.LocalName=="t").Select(e=>e.Value));
    }
    static void Sheet(ZipArchive zip,StringBuilder content,CancellationToken token){
        // 键为共享下标，负数表示直接使用原文，空引用单独标识行尾。
        var cells=new List<KeyValuePair<int,string>>();
        var shared=new Dictionary<int,string>();
        int rows=0;
        Part(zip,"xl/worksheets/sheet1.xml",token,r=>rows<80 && r.LocalName=="row",element=>{
            foreach(var row in element.DescendantsAndSelf().Where(e=>e.Name.LocalName=="row")){
                foreach(var cell in row.Elements().Where(e=>e.Name.LocalName=="c").Take(24)){
                    string value=(string)cell.Element(cell.Name.Namespace+"v")??Runs(cell);
                    int index;
                    if((string)cell.Attribute("t")=="s" && Int32.TryParse(value,out index) && index>=0)
                        shared[index]=null;
                    else index=-1;
                    cells.Add(new KeyValuePair<int,string>(index,value));
                }
                cells.Add(new KeyValuePair<int,string>(-1,null));
                if(++rows>=80)break;
            }
        });
        if(zip.GetEntry("xl/sharedStrings.xml")!=null){
            // 共享字符串表可能远大于首屏，只保留可见单元格引用的条目。
            int index=-1;
            Part(zip,"xl/sharedStrings.xml",token,r=>r.Depth==1 && shared.ContainsKey(++index),
                item=>shared[index]=Runs(item));
        }
        foreach(var cell in cells){
            if(cell.Value==null)content.AppendLine();
            else{
                string value=cell.Key<0?cell.Value:shared[cell.Key]??cell.Value;
                content.Append(value,0,Math.Min(512,value.Length)).Append("  ");
            }
            if(content.Length>=TextLimit)break;
        }
    }
    static FilePreview Office(Stream stream,string ext,CancellationToken token){
        using(var zip=new ZipArchive(stream,ZipArchiveMode.Read)){
            token.ThrowIfCancellationRequested();
            var content=new StringBuilder();
            if(ext=="xlsx")Sheet(zip,content,token);
            else Part(zip,ext=="docx"?"word/document.xml":"ppt/slides/slide1.xml",token,
                r=>content.Length<TextLimit && r.LocalName=="p",element=>{
                foreach(var paragraph in element.DescendantsAndSelf().Where(e=>e.Name.LocalName=="p")){
                    string text=Runs(paragraph);
                    content.Append(text,0,Math.Min(text.Length,TextLimit-content.Length)).AppendLine();
                    if(content.Length>=TextLimit)break;
                }
            });
            if(content.Length>TextLimit)content.Length=TextLimit;
            return Text(content.ToString());
        }
    }
}
