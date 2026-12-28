using System;
using System.Collections.Generic;
using System.Collections.ObjectModel;
using System.Collections.Specialized;
using System.ComponentModel;
using System.Diagnostics;
using System.IO;
using System.IO.Compression;
using System.Linq;
using System.Text;
using System.Threading;
using System.Threading.Tasks;
using System.Runtime.Serialization;
using System.Runtime.Serialization.Json;
using System.Security.Cryptography;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Markup;
using Forms=System.Windows.Forms;

partial class Search {
    ConvertPanel converter;

    void BindConversion(){
        var button=Get<Button>("ConvertFiles");
        button.Visibility=Visibility.Visible;
        button.Click+=delegate{
            // 没有选区或暂时不能读取选区时，仍可打开面板手动添加文件。
            if(SelectionCount==0 || copying || sorting || (converter!=null && converter.Running))OpenConversion(null);
            else ConvertSelection();
        };
        grid.ContextMenu.Items.Add(Entry("转换格式…",ConvertSelection,icon:"\uE8AB"));
        ConvertPanel.AcceptDrops(win,OpenConversion);
        win.Closing+=(s,e)=>{
            if(!exiting || converter==null || !converter.Running)return;
            // 从托盘退出时等待当前文件完成和引擎回收，再结束 WPF 消息循环。
            e.Cancel=true;
            converter.Window.Closed+=delegate{win.Dispatcher.BeginInvoke(new Action(ExitSearch));};
            converter.Window.Close();
        };
    }
    void OpenConversion(string[] paths){
        if(converter==null){
            converter=new ConvertPanel(win);
            converter.Window.Closed+=delegate{converter=null;};
        }
        if(paths!=null)converter.Add(paths);
        if(win.IsVisible){
            converter.Window.Show();
            if(converter.Window.WindowState==WindowState.Minimized)converter.Window.WindowState=WindowState.Normal;
            converter.Window.Activate();
        }
    }
    async void ConvertSelection(){
        if(copying || sorting || SelectionCount==0)return;
        if(SelectionCount>ConvertPanel.Limit){
            Text("Selected","单批最多 "+ConvertPanel.Limit.ToString("N0")+" 项，请缩小搜索范围。");
            return;
        }
        copying=true;Selection();
        string message=null;
        try{
            string paths=await SelectedPaths();
            if(!closed)OpenConversion(paths.Split(new[]{Environment.NewLine},StringSplitOptions.RemoveEmptyEntries));
        }catch(OperationCanceledException){message="选择已变更，已取消添加。";}
        catch(Exception e){LocalDiagnostics.Error(DiagnosticEvent.AddFiles,e);message="添加失败，"+e.Message;}
        finally{
            copying=false;
            if(!closed){Selection();if(message!=null)Text("Selected",message);}
        }
    }
}

sealed class ConvertPanel {
    internal const int Limit=10000;
    const int BatchSize=256;
    internal readonly Window Window;
    [DataContract]
    internal sealed class Item : INotifyPropertyChanged {
        public event PropertyChangedEventHandler PropertyChanged;
        // 保持列表项和选择不变，只通知已经绑定到该项的可见行。
        internal void SetResult(Item result){
            Outputs=result==null?null:result.Outputs;
            Notice=result==null?null:result.Notice;
            Error=result==null?null:result.Error;
            var changed=PropertyChanged;
            if(changed!=null)changed(this,new PropertyChangedEventArgs(String.Empty));
        }
        internal string Source;
        [DataMember(Name="queued")] internal int Queued {get;set;}
        [DataMember(Name="failure")] internal int Failure {get;set;}
        [DataMember(Name="error")] internal string Error {get;set;}
        [DataMember(Name="notice")] internal string Notice {get;set;}
        [DataMember(Name="outputs")] internal string[] Outputs {get;set;}
        internal string Output {get{return Outputs==null?null:Outputs[0];}}
        public string Name {get{return Path.GetFileName(Source);}}
        public bool? Succeeded {get{return Error!=null?false:Output!=null?true:(bool?)null;}}
        public string State {get{return Error!=null?"失败 · 查看原因":Output==null?"待处理":"已生成 "+
            (Outputs.Length>1?Outputs.Length+" 个 ":"")+Extension(Output)+(String.IsNullOrEmpty(Notice)?"":" · 有提示");}}
        public string Detail {get{return Source+(Error!=null?"\n"+Error:Output!=null?"\n→ "+String.Join("\n→ ",Outputs):"")+
            (String.IsNullOrEmpty(Notice)?"":"\n"+Notice);}}
    }
    internal sealed class FileList : ObservableCollection<Item> {
        // 批量变更只触发一次列表刷新，保留原有项的引用和相对顺序。
        internal void Batch(IEnumerable<Item> rows,bool append){
            CheckReentrancy();
            if(!append)Items.Clear();
            foreach(var row in rows)Items.Add(row);
            OnPropertyChanged(new PropertyChangedEventArgs("Count"));
            OnPropertyChanged(new PropertyChangedEventArgs("Item[]"));
            OnCollectionChanged(new NotifyCollectionChangedEventArgs(NotifyCollectionChangedAction.Reset));
        }
    }
    internal readonly FileList Files=new FileList();
    readonly HashSet<string> paths=new HashSet<string>(StringComparer.OrdinalIgnoreCase);
    readonly CheckBox builtin;
    readonly ComboBox format;
    readonly ListBox list;
    readonly Button engine;
    readonly Dictionary<string,Dictionary<string,string>> routes=new Dictionary<string,Dictionary<string,string>>();
    readonly Dictionary<string,string> programs=new Dictionary<string,string>();
    string[] sources=new string[0];
    readonly Button start;
    readonly ProgressBar progress;
    string folder,lastOutput;
    int done,failed;
    bool closeAfter;
    internal bool Running {get;private set;}
    volatile bool cancel;
    internal T Get<T>(string name) where T:class {return (T)Window.FindName(name);}

    internal ConvertPanel(Window owner){
        using(var data=typeof(Search).Assembly.GetManifestResourceStream("ConvertPanel.xaml"))
            Window=(Window)XamlReader.Load(data);
        Window.Icon=owner.Icon;
        if(owner.IsVisible)Window.Owner=owner;
        Window.Resources.MergedDictionaries.Add(owner.Resources);
        Service.TrackTitleBar(Window);
        Service.EditMenu(Window,Get<TextBox>("PageRange"));
        list=Get<ListBox>("Files");
        list.ItemsSource=Files;
        list.SelectionChanged+=delegate{
            Get<Button>("Remove").IsEnabled=!Running && list.SelectedItems.Count>0;
            var item=list.SelectedItem as Item;
            if(!Running && item!=null && (item.Error!=null || !String.IsNullOrEmpty(item.Notice)))
                Message(item.Error??item.Notice);
        };
        engine=Get<Button>("Engine");
        engine.Click+=delegate{
            var dialog=new Microsoft.Win32.OpenFileDialog{Title="选择可信的 Filee CLI 或 FFmpeg",Filter="转换组件|filee-cli.exe;ffmpeg*.exe"};
            if(dialog.ShowDialog(Window)!=true)return;
            string name=Path.GetFileName(dialog.FileName);
            string key=name.Equals("filee-cli.exe",StringComparison.OrdinalIgnoreCase)?"FILEE":
                name.StartsWith("ffmpeg",StringComparison.OrdinalIgnoreCase) && name.EndsWith(".exe",StringComparison.OrdinalIgnoreCase)?"FFMPEG":null;
            if(key==null){Message("请选择 filee-cli.exe 或 ffmpeg*.exe");return;}
            programs["ZZCONVERT_"+key]=dialog.FileName;
            Message("已为本次窗口选择 "+name);
        };
        using(var reader=new StreamReader(typeof(Search).Assembly.GetManifestResourceStream("Formats.txt"))){
            string line;
            while((line=reader.ReadLine())!=null){
                var fields=line.ToUpperInvariant().Split(' ');
                foreach(var source in fields[1].Split(',')){
                    if(!routes.ContainsKey(source))routes[source]=new Dictionary<string,string>();
                    foreach(var target in fields[2].Split(','))
                        if(source!=target || fields[0]=="IMAGE")routes[source].Add(target,fields[0]);
                }
            }
        }
        builtin=Get<CheckBox>("Builtin");
        builtin.Click+=delegate{RefreshFormats();};
        format=Get<ComboBox>("Format");
        format.SelectionChanged+=delegate{Describe();};
        progress=Get<ProgressBar>("Progress");
        start=Get<Button>("Start");
        start.Click+=async delegate{if(Running)Cancel();else await Run();};
        Get<Button>("Clear").Click+=delegate{
            Files.Clear();paths.Clear();RefreshFormats();
        };
        Get<Button>("Remove").Click+=delegate{
            if(list.SelectedItems.Count==Files.Count){Files.Clear();paths.Clear();}
            else if(list.SelectedItems.Count<BatchSize){
                foreach(var item in list.SelectedItems.Cast<Item>().ToArray()){
                    paths.Remove(item.Source);Files.Remove(item);
                }
            }else{
                var removed=new HashSet<Item>(list.SelectedItems.Cast<Item>());
                foreach(var row in removed)paths.Remove(row.Source);
                Files.Batch(Files.Where(item=>!removed.Contains(item)).ToArray(),append:false);
            }
            RefreshFormats();
        };
        Get<Button>("Add").Click+=delegate{
            string patterns=String.Join(";",routes.Keys.Select(k=>"*."+k))+";*.tar.gz";
            var dialog=new Microsoft.Win32.OpenFileDialog{Multiselect=true,Filter="支持的文件|"+patterns+"|全部文件|*.*"};
            if(dialog.ShowDialog(Window)==true)Add(dialog.FileNames);
        };
        Get<Button>("Browse").Click+=delegate{
            using(var dialog=new Forms.FolderBrowserDialog{Description="选择转换结果目录",SelectedPath=folder??""})
                if(dialog.ShowDialog()==Forms.DialogResult.OK)SetFolder(dialog.SelectedPath);
        };
        Get<Button>("Original").Click+=delegate{SetFolder(null);};
        Get<Button>("Locate").Click+=delegate{
            var item=list.SelectedItem as Item;
            string path=item!=null && item.Output!=null?item.Output:lastOutput;
            try{
                if(path==null || !File.Exists(path))throw new IOException("结果文件已移动或不可访问");
                Process.Start("explorer.exe","/select,\""+path+"\"");
            }catch(Exception e){FileActions.Report("Open",e);Message(e.Message);}
        };
        Window.Closing+=(s,e)=>{
            if(Running){e.Cancel=true;closeAfter=true;Cancel();}
        };
        AcceptDrops(Window,Add);
        SetFolder(null);
        RefreshFormats();
    }
    static string Extension(string path){
        if(path.EndsWith(".tar.gz",StringComparison.OrdinalIgnoreCase))return "TGZ";
        if(path.EndsWith(".tar.xz",StringComparison.OrdinalIgnoreCase))return "TXZ";
        if(path.EndsWith(".tar.bz2",StringComparison.OrdinalIgnoreCase))return "TBZ2";
        if(path.EndsWith(".tar.zst",StringComparison.OrdinalIgnoreCase))return "TZST";
        string ext=Path.GetExtension(path).TrimStart('.').ToUpperInvariant();
        return ext=="JPEG"?"JPG":ext=="TIF"?"TIFF":ext;
    }
    void RefreshFormats(){
        string previous=(string)format.SelectedItem;
        sources=Files.Select(f=>Extension(f.Source)).Distinct().ToArray();
        var targets=sources.Length==0?new string[0]:routes[sources[0]].Keys
            .Where(t=>sources.All(s=>routes[s].ContainsKey(t) && (builtin.IsChecked!=true ||
                (routes[s][t]!="FILEE" && routes[s][t]!="FFMPEG")))).ToArray();
        format.ItemsSource=targets;
        format.SelectedItem=targets.Contains(previous)?previous:targets.FirstOrDefault(t=>!sources.Contains(t))??targets.FirstOrDefault();
        done=Files.Count(f=>f.Output!=null);failed=Files.Count(f=>f.Error!=null);
        lastOutput=Files.Where(f=>f.Output!=null).Select(f=>f.Output).LastOrDefault();
        Describe();Update();
    }
    void Describe(){
        string target=(string)format.SelectedItem;
        Get<StackPanel>("PageRow").Visibility=target=="EXTRACT"?Visibility.Visible:Visibility.Collapsed;
        Get<StackPanel>("QualityRow").Visibility=target=="JPG" || target=="SHRINK"?Visibility.Visible:Visibility.Collapsed;
        string[] backends=target==null?new string[0]:sources.Select(s=>routes[s][target]).Distinct().ToArray();
        bool filee=backends.Contains("FILEE"),media=backends.Contains("FFMPEG");
        engine.Visibility=filee||media?Visibility.Visible:Visibility.Collapsed;
        engine.Content=filee&&media?"选择组件…":filee?"Filee…":"FFmpeg…";
        string note="保留原文件，重名自动编号。";
        if(target==null)note+=sources.Length==0?"添加文件后显示可用目标。":"没有共同目标，可分批转换或取消「仅内置」。";
        else if(media)note+="音视频使用 FFmpeg，默认取首条音轨，视频不保留字幕。";
        else if(filee && sources.Any(s=>new[]{"DOC","PPT","ODP"}.Contains(s)))note+="旧版文档需为 Filee 另配 LibreOffice。";
        else if(target=="XLSX" && sources.Contains("PDF"))note+="按文字层坐标推断行列，请核对错列。扫描件不做 OCR。";
        else if(target=="PPTX" && sources.Contains("PDF"))note+="每页作为一张图片幻灯片，文字不可编辑。";
        else if(target=="PDF" && backends.Contains("DOCUMENT") && backends.Contains("PDF"))note+="文档和图片将分别生成 PDF 文件。";
        else if(target=="PDF" && backends.Contains("SHEET"))note+="按缓存值排版，每张表独立生成 PDF，宽表按 8 列分页。";
        else if(target=="MERGE")note+="按列表顺序合并两份或更多 PDF，不保留表单、批注和目录。";
        else if(target=="EXTRACT")note+="按页码提取为 PDF，支持 1,3-5。表单、批注和目录不保留。";
        else if(target=="SPLIT")note+="每页拆成单独的 PDF，不保留表单、批注和目录。";
        else if(target=="COMPRESS")note+="无损压缩数据流并清理未引用对象，签名可能失效。";
        else if(target=="SHRINK")note+="有损压缩常见 RGB 位图，最长边缩至 1600，签名可能失效。";
        else if(backends.Contains("IMAGE") && (target=="GIF" || target=="WEBP" || target=="APNG"))note+="支持 GIF、动画 WebP 和 APNG 逐帧转换。GIF 有颜色与透明度限制。";
        else if(backends.Contains("EXTRACT"))note+=target=="LAYERS"?"逐层导出 PNG，含隐藏层，不计算混合和调整效果。":target=="PAGES"?"逐页导出 PNG，支持 8/16 位灰度和 RGB。":"按播放顺序导出 PNG，文件名含帧延时。";
        else if(backends.Contains("ENCODING"))note+="保留扩展名。源编码按 BOM、UTF-8、GBK 识别，LF/CRLF 输出 UTF-8。";
        else if(backends.Contains("MEDIA") && sources.Contains("GIF"))note+="按帧时序输出无声视频，透明区域铺白，奇数宽高补齐为偶数。";
        else if(backends.Contains("MEDIA") && target=="OPUS")note+="输出 Ogg Opus 单声道或立体声，部分输入需要 Windows 重采样。";
        else if(backends.Contains("MEDIA"))note+=target=="GIF"?"输出无声动图，最长边 720 像素，约每秒 12 帧。":target=="WEBM"?"兼容流直接重封装。其他视频由 Windows 解码后转逐帧 VP8，主音轨转 Vorbis，文件可能较大。":target=="AVI"?"AVI 为未压缩视频，输出可能很大。":"使用内置封装或 Windows 编解码器，支持情况取决于实际媒体流。";
        else if(sources.Contains("DOCX") && (target=="HTML" || target=="PDF" || target=="MD"))note+=target=="MD"?"保留常见标题和文字强调，不导出图片。":"DOCX 保留常见标题、简单表格和内嵌位图，排版和分页可能变化。";
        else if(backends.Contains("FIXED"))note+="按页渲染常见文字、图形和图片。PDF 为图片页，复杂排版和特效可能丢失，正文导出不做 OCR。";
        else if(backends.Contains("DOCUMENT"))note+="仅转换正文，不保留复杂排版、图片和附件。";
        else if(backends.Contains("ARCHIVE"))note+="转换普通文件与目录，压缩包不保留权限、时间和注释。";
        else if(backends.Contains("FONT"))note+="不改变字体轮廓类型，解压时请匹配 TTF 或 OTF。";
        else if(backends.Contains("SUBTITLE"))note+="仅保留时间与正文，歌词结束时间按下一句估算。";
        else if(backends.Contains("DATA"))note+="使用 UTF-8。不同数据格式的字段类型和层级可能变化。";
        else if(sources.Any(s=>s=="XLSX"||s=="XLS"||s=="ODS"))note+="按工作表导出。公式依赖已保存的计算结果，请核对数值。";
        else if(sources.Contains("PDF"))note+="多页图片单独存放。文字或版式可能丢失，扫描件不做 OCR。";
        else if(filee)note+="由 Filee 转换，请核对版式、动画帧和字体。";
        else if(backends.Contains("TABLE") || backends.Contains("SHEET"))note+="使用 UTF-8。表格转 JSON 时首行作为列名，值按文本保留。";
        else note+="静态图片。JPG 和 BMP 将透明区域填白。";
        Get<TextBlock>("Notes").Text=note;
    }
    internal static void AcceptDrops(Window window,Action<string[]> add){
        window.AllowDrop=true;
        window.PreviewDragOver+=(s,e)=>{
            if(!e.Data.GetDataPresent(DataFormats.FileDrop))return;
            e.Effects=e.AllowedEffects & DragDropEffects.Copy;e.Handled=true;
        };
        window.PreviewDrop+=(s,e)=>{
            if(!e.Data.GetDataPresent(DataFormats.FileDrop))return;
            e.Handled=true;
            e.Effects=e.AllowedEffects & DragDropEffects.Copy;
            if(e.Effects!=DragDropEffects.None)ReadDrop(e.Data,add);
        };
    }
    internal static void ReadDrop(IDataObject data,Action<string[]> add){
        var paths=data.GetData(DataFormats.FileDrop) as string[];
        if(paths!=null && paths.Length>0)add(paths);
    }
    internal void SetFolder(string path){
        folder=path;
        var label=Get<TextBlock>("Folder");
        label.Text=folder??"各自的原目录";label.ToolTip=folder;
        Get<Button>("Original").IsEnabled=folder!=null;
    }
    void Message(string text){
        var label=Get<TextBlock>("Message");
        label.Text=text;label.ToolTip=text;
    }
    internal void Add(string[] inputs){
        if(Running){Message("请等待当前批次结束后再添加。");return;}
        if(inputs.Length>Limit-Files.Count){Message("单批最多 "+Limit.ToString("N0")+" 项，请拆分添加。");return;}
        int before=Files.Count;
        // 多线程只读格式表和当前路径集合，窗口线程按原始下标去重、添加。
        var invalid=Path.GetInvalidPathChars();
        var accepted=new bool[inputs.Length];
        Action<int> check=i=>{
            string path=inputs[i];
            if(String.IsNullOrEmpty(path) || path.IndexOfAny(invalid)>=0)return;
            accepted[i]=routes.ContainsKey(Extension(path)) && !paths.Contains(path) && !Directory.Exists(path);
        };
        if(inputs.Length<BatchSize){for(int i=0;i<inputs.Length;i++)check(i);}
        else Parallel.For(0,inputs.Length,new ParallelOptions{MaxDegreeOfParallelism=Math.Min(16,Environment.ProcessorCount)},check);
        var batch=new List<Item>(inputs.Length);
        for(int i=0;i<inputs.Length;i++)
            if(accepted[i] && paths.Add(inputs[i]))batch.Add(new Item{Source=inputs[i]});
        // 追加会影响已选条目的容器，小批量逐项通知更快。
        if(batch.Count<2048)foreach(var row in batch)Files.Add(row);
        else Files.Batch(batch,append:true);
        RefreshFormats();
        int skipped=inputs.Length-(Files.Count-before);
        if(skipped>0)Message("跳过 "+skipped+" 项重复或不支持的文件");
    }
    void Update(){
        int count=Files.Count,left=count-done-failed;
        Get<TextBlock>("TitleText").Text=count==0?"文件转换":"文件转换  ·  "+count.ToString("N0")+" 项";
        Get<StackPanel>("Hint").Visibility=count==0?Visibility.Visible:Visibility.Collapsed;
        Get<StackPanel>("Settings").IsEnabled=!Running;
        Get<Button>("Add").IsEnabled=!Running;
        Get<Button>("Clear").IsEnabled=!Running && count>0;
        Get<Button>("Remove").IsEnabled=!Running && list.SelectedItems.Count>0;
        Get<Button>("Locate").IsEnabled=lastOutput!=null;
        start.IsEnabled=format.SelectedItem!=null && !(Running && cancel);
        if(Running)start.Content=cancel?"正在停止…":"取消";
        else if(left==0 && failed>0)start.Content="重试失败项";
        else if(done>0)start.Content=left>0?"继续转换":"再次转换";
        else start.Content="开始转换";
        progress.Maximum=Math.Max(count,1);
        progress.Value=done+failed;
        Message(count==0?"支持批量添加，悬停可查看详情":String.Format("成功 {0}    失败 {1}    待处理 {2}",done,failed,left));
    }
    internal void Cancel(){
        cancel=true;Update();Message("当前文件完成后停止");
    }
    internal async Task Run(){
        if(Running || format.SelectedItem==null)return;
        string target=(string)format.SelectedItem;
        int quality=(int)Get<Slider>("Quality").Value;
        bool merge=target=="MERGE";
        if(merge && Files.Count<2){Message("合并至少需要两份 PDF");return;}
        bool repeat=merge || done==Files.Count;
        if(repeat)done=0;
        failed=0;
        for(int i=0;i<Files.Count;i++)
            if(repeat || Files[i].Error!=null)Files[i].SetResult(null);
        cancel=false;Running=true;Update();
        string error=null;
        var failures=new int[7];
        try{
            var args=new List<string>{"--to",target};
            if(builtin.IsChecked==true)args.Add("--builtin");
            if(target=="EXTRACT")args.AddRange(new[]{"--pages",Get<TextBox>("PageRange").Text});
            if(target=="JPG" || target=="SHRINK")args.AddRange(new[]{"--quality",quality.ToString()});
            if(folder!=null)args.AddRange(new[]{"-o",folder});
            args.Add("--");
            var pending=Files.Select((item,index)=>new {item.Source,item.Output,index}).Where(x=>x.Output==null).ToArray();
            if(merge)args.AddRange(pending.Select(x=>x.Source));
            await Task.Run(()=>Service.WithWorker(programs,(writer,reader)=>{
                var request=new DataContractJsonSerializer(typeof(string[]));
                var response=new DataContractJsonSerializer(typeof(Item));
                int lanes=Math.Min(4,Environment.ProcessorCount),queued=0;
                for(int i=0;i<(merge?1:pending.Length);i++){
                    if(cancel)break;
                    var file=pending[i];
                    // 等上一次的进度和取消操作返回后，才允许引擎把下一份临时结果保存到磁盘。
                    int offered=merge?1:Math.Min(lanes,pending.Length-i);
                    var command=new List<string>();
                    if(queued>0)command.Add("--next");
                    else{
                        if(offered>1)command.Add("--prefetch");
                        command.AddRange(args);
                        if(!merge)for(int j=0;j<offered;j++)command.Add(pending[i+j].Source);
                    }
                    using(var buffer=new MemoryStream()){
                        request.WriteObject(buffer,command.ToArray());
                        writer.WriteLine(Encoding.UTF8.GetString(buffer.GetBuffer(),0,(int)buffer.Length));
                    }
                    string line=reader.ReadLine();
                    if(line==null)throw new IOException("转换引擎意外退出");
                    Item item;
                    using(var buffer=new MemoryStream(Encoding.UTF8.GetBytes(line)))item=(Item)response.ReadObject(buffer);
                    if(item.Queued<0 || item.Queued>=offered || (queued>0 && item.Queued!=queued-1))
                        throw new InvalidDataException("转换引擎返回的待保存数量不符");
                    queued=item.Queued;
                    if(item.Error==null && (item.Outputs==null || item.Outputs.Length==0))
                        throw new InvalidDataException("转换引擎未返回结果");
                    item.Source=file.Source;
                    Window.Dispatcher.Invoke(new Action(delegate{
                        if(merge){
                            foreach(var row in pending)Files[row.index].SetResult(item);
                        }else Files[file.index].SetResult(item);
                        int count=merge?pending.Length:1;
                        if(item.Error==null){done+=count;lastOutput=item.Output;}
                        else{
                            failed+=count;
                            failures[item.Failure>=0 && item.Failure<failures.Length?item.Failure:0]+=count;
                        }
                        progress.Value=done+failed;
                        Message((done+failed)+" / "+Files.Count+"    "+item.Name);
                    }));
                }
                return queued>0;
            }));
        }catch(Exception e){LocalDiagnostics.Error(DiagnosticEvent.Conversion,e);error=e.Message;}
        finally{
            for(int i=0;i<failures.Length;i++)
                if(failures[i]>0)LocalDiagnostics.Error(DiagnosticEvent.ConversionFailed,null,i,failures[i]);
            Running=false;Update();
            if(error!=null)Message("转换中断，"+error);
            else if(cancel && done+failed<Files.Count)Message("已取消，已完成 "+done+" 项，可继续未完成项。");
            else if(Files.Count==1 && failed>0)Message(Files[0].Error);
            if(closeAfter)Window.Close();
        }
    }

}

static partial class Service {
    internal static void WithWorker(Dictionary<string,string> programs,Func<StreamWriter,StreamReader,bool> work){
        WithConverter("--worker",programs,child=>{
            // 只由 StandardInput 关闭管道，否则重复刷新会跳过 WaitForExit。
            bool pending;
            using(var writer=new StreamWriter(child.StandardInput.BaseStream,new UTF8Encoding(false),4096,true){AutoFlush=true})
                pending=work(writer,child.StandardOutput);
            if(pending){
                // 等预取任务清理临时文件，避免在异常退出时无限期等待管道 EOF。
                child.StandardInput.Close();
                var end=child.StandardOutput.ReadLineAsync();
                if(!end.Wait(30000))throw new TimeoutException("取消后等待转换引擎清理超时");
                if(end.Result!=null)throw new InvalidDataException("取消后收到额外的转换结果");
            }
        });
    }
    internal static void PreviewPdf(byte[] input,Stream output,CancellationToken token){
        WithConverter("--preview-pdf",null,child=>{
            // 单独的预览子进程只处理这一页，超时或换行不会影响正在转换的任务。
            using(var stop=CancellationTokenSource.CreateLinkedTokenSource(token)){
                stop.CancelAfter(8000);
                using(stop.Token.Register(delegate{
                    try{if(!child.HasExited)child.Kill();}
                    catch(InvalidOperationException){return;}
                    catch(System.ComponentModel.Win32Exception e){LocalDiagnostics.Error(DiagnosticEvent.Preview,e,2);}
                })){
                    var stream=child.StandardInput.BaseStream;
                    stream.Write(BitConverter.GetBytes(input.Length),0,4);
                    stream.Write(input,0,input.Length);
                    // 标准输入有缓冲，尾部数据必须在等待子进程输出前送达。
                    stream.Flush();
                    child.StandardOutput.BaseStream.CopyTo(output);
                    token.ThrowIfCancellationRequested();
                    if(stop.IsCancellationRequested)throw new TimeoutException("PDF 预览超时");
                }
            }
        },token);
    }
    // 各段独立解压，写入时共用一个独占句柄，不在托管堆保留完整的转换程序。
    static void WriteConverter(FileStream output){
        output.SetLength(ConverterLength);
        Parallel.For(0,ConverterParts,i=>{
            long pos=(long)ConverterLength*i/ConverterParts,end=(long)ConverterLength*(i+1)/ConverterParts;
            using(var stream=typeof(Service).Assembly.GetManifestResourceStream("Convert"+i+".gz"))
            using(var zip=new GZipStream(stream,CompressionMode.Decompress)){
                var block=new byte[64*1024];
                int n;
                while((n=zip.Read(block,0,block.Length))!=0){
                    if(pos+n>end)throw new InvalidDataException("转换引擎资源过长");
                    lock(output){output.Position=pos;output.Write(block,0,n);}
                    pos+=n;
                }
                if(pos!=end)throw new InvalidDataException("转换引擎资源不完整");
            }
        });
    }
    static void VerifyConverter(Stream check){
        using(var hash=new SHA256Cng()){
            if(!hash.ComputeHash(check).SequenceEqual(Convert.FromBase64String(ConverterDigest)))
                throw new InvalidDataException("转换引擎校验失败");
        }
    }
    static void WithConverter(string mode,Dictionary<string,string> programs,Action<Process> work,CancellationToken cancel=default(CancellationToken)){
        string dir=Path.Combine(Path.GetTempPath(),"ZZConvert-"+Guid.NewGuid().ToString("N"));
#if ISOLATED_TEST
        LastConversionDirectory=dir;
#endif
        string exe=Path.Combine(dir,"ZZConvert.exe");
        if(!CreateDirectory(dir,IntPtr.Zero))throw new System.ComponentModel.Win32Exception();
        bool written=false;
        try{
            CheckDirectory(dir);
            using(var output=new FileStream(exe,FileMode.CreateNew,FileAccess.Write,FileShare.None)){
                written=true;
                WriteConverter(output);
            }
            var utf8=new UTF8Encoding(false);
            var info=new ProcessStartInfo(exe,mode){
                WorkingDirectory=Environment.SystemDirectory,UseShellExecute=false,CreateNoWindow=true,
                RedirectStandardInput=true,RedirectStandardOutput=true,StandardOutputEncoding=utf8
            };
            if(programs!=null){
                var config=Path.Combine(AppDomain.CurrentDomain.BaseDirectory,"ZZConvert.engines.json");
                if(File.Exists(config))info.EnvironmentVariables["ZZCONVERT_CONFIG"]=config;
                foreach(var pair in programs)info.EnvironmentVariables[pair.Key]=pair.Value;
            }
            using(var child=new Process{StartInfo=info}){
                // 用构建前的完整文件摘要比对落盘结果，持有只读句柄直至子进程启动。
                using(var check=new FileStream(exe,FileMode.Open,FileAccess.Read,FileShare.Read,64*1024,FileOptions.SequentialScan)){
                    VerifyConverter(check);
                    child.Start();
                }
                try{
                    work(child);
                }finally{
                    try{child.StandardInput.Close();}
                    finally{
                        if(!child.WaitForExit(5000)){child.Kill();child.WaitForExit();}
                        if(child.ExitCode!=0 && !cancel.IsCancellationRequested)
                            LocalDiagnostics.Error(mode=="--preview-pdf"?DiagnosticEvent.PreviewExit:DiagnosticEvent.ConversionExit,null,0,child.ExitCode);
                    }
                }
                if(child.ExitCode!=0)throw new IOException("转换引擎退出码 "+child.ExitCode);
            }
        }finally{Cleanup(dir,exe,true,written);}
    }
}
