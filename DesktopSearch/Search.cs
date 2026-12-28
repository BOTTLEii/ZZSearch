using System;
using System.IO;
using System.Collections;
using System.ComponentModel;
using System.IO.Pipes;
using System.Collections.Generic;
using System.Diagnostics;
using System.Linq;
using System.Runtime.InteropServices;
using System.Security.Principal;
using System.Text;
using System.Threading;
using System.Threading.Tasks;
using System.Runtime.Serialization.Json;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Automation.Peers;
using PlacementMode=System.Windows.Controls.Primitives.PlacementMode;
using ScrollBar=System.Windows.Controls.Primitives.ScrollBar;
using System.Windows.Input;
using System.Windows.Interop;
using System.Windows.Markup;
using System.Windows.Media;
using System.Windows.Media.Imaging;
using Microsoft.Win32.SafeHandles;

static partial class Service {
    static Service(){
        // 旧版编译器未生成目标框架属性，显式启用 .NET 4.8 自带的原生解压。
        AppContext.SetSwitch("Switch.System.IO.Compression.DoNotUseNativeZipLibraryForDecompression",false);
    }
    internal static void EditMenu(Window owner,TextBox field){
        var menu=new ContextMenu();
        menu.Resources.MergedDictionaries.Add(owner.Resources);
        Action<string,RoutedCommand,string,string> add=(title,command,shortcut,icon)=>{
            menu.Items.Add(new MenuItem{Header=title,Command=command,CommandTarget=field,InputGestureText=shortcut,Icon=icon});
        };
        if(!field.IsReadOnly){
            add("撤销",ApplicationCommands.Undo,"Ctrl+Z","\uE7A7");
            add("重做",ApplicationCommands.Redo,"Ctrl+Y","\uE7A6");
            menu.Items.Add(new Separator());
            add("剪切",ApplicationCommands.Cut,"Ctrl+X","\uE8C6");
        }
        add("复制",ApplicationCommands.Copy,"Ctrl+C","\uE8C8");
        if(!field.IsReadOnly){
            add("粘贴",ApplicationCommands.Paste,"Ctrl+V","\uE77F");
            add("删除",System.Windows.Documents.EditingCommands.Delete,"Delete","\uE74D");
            var remove=(MenuItem)menu.Items[menu.Items.Count-1];
            menu.Opened+=delegate{remove.IsEnabled=field.SelectionLength>0;};
        }
        menu.Items.Add(new Separator());
        add("全选",ApplicationCommands.SelectAll,"Ctrl+A","\uE8B3");
        field.ContextMenu=menu;
    }
    static readonly Lazy<BitmapFrame> appIcon=new Lazy<BitmapFrame>(delegate{
        // 保留 ICO 的多尺寸帧，供 WPF 分别选择标题栏和任务栏图标。
        using(var stream=typeof(Service).Assembly.GetManifestResourceStream("ZZSearch.ico"))
            return BitmapFrame.Create(stream,BitmapCreateOptions.PreservePixelFormat,BitmapCacheOption.OnLoad);
    });
#if !PORTABLE
    internal const string Preferences=@"Software\ZZSearch\Search";
#endif
    internal static void ApplyPalette(Window window,bool dark){
        var palette=(ResourceDictionary)window.Resources[dark?"DarkPalette":"LightPalette"];
        var merged=window.Resources.MergedDictionaries;
        var previous=merged.Count==0?null:merged[0];
        if(previous==palette)return;
        if(previous==null)merged.Add(palette);
        else merged[0]=palette;
        // 自动生成的工具提示在独立的弹出层中，只能从应用资源查找颜色。
        var app=Application.Current;
        if(app!=null && app.MainWindow==window){
            var shared=app.Resources.MergedDictionaries;
            if(previous!=null)shared.Remove(previous);
            shared.Add(palette);
        }
    }
    internal static Window LoadWindow(string name){
        Window window;
        var context=new ParserContext();
        context.XmlnsDictionary.Add("local","clr-namespace:;assembly="+typeof(Service).Assembly.GetName().Name);
        using(var stream=typeof(Service).Assembly.GetManifestResourceStream(name))
            window=(Window)XamlReader.Load(stream,context);
        window.Icon=appIcon.Value;
        if(window.WindowStyle!=WindowStyle.None)TrackTitleBar(window);
        KeyboardFocusBorder.Track(window);
        window.SourceInitialized+=delegate{SetTaskbarGroup(window);};
        return window;
    }
    [DllImport("kernel32", SetLastError=true)] static extern bool GetNamedPipeServerProcessId(SafePipeHandle h,out uint id);
#if ISOLATED_TEST
    const string ServiceName="ZZSearchIntegrationCheck";
#else
    const string ServiceName="ZZSearchIndex";
#endif
#if !PORTABLE
    const string PipeName=ServiceName+".v1";
#endif
    [DllImport("advapi32",CharSet=CharSet.Unicode,SetLastError=true)] static extern IntPtr OpenSCManager(string host,string db,uint rights);
    [DllImport("advapi32",CharSet=CharSet.Unicode,SetLastError=true)] static extern IntPtr OpenService(IntPtr manager,string name,uint rights);
    [DllImport("advapi32")] static extern bool CloseServiceHandle(IntPtr h);
    [DllImport("advapi32")] static extern bool QueryServiceStatusEx(IntPtr h,int level,[Out] uint[] status,int size,out int needed);
    static void Verify(NamedPipeClientStream pipe) {
#if PORTABLE
        if(!UsingService){VerifyLocal(pipe);return;}
#endif
        IntPtr manager = OpenSCManager(null,null,1), svc=IntPtr.Zero;
        try {
            if(manager!=IntPtr.Zero) svc=OpenService(manager,ServiceName,4);
            uint pid; int needed; var s=new uint[9];
            if(svc==IntPtr.Zero || !QueryServiceStatusEx(svc,0,s,36,out needed) || s[1]!=4 ||
               !GetNamedPipeServerProcessId(pipe.SafePipeHandle,out pid) || pid==0 || s[7]!=pid)
                throw new IOException("无法验证索引服务，请检查 ZZSearchIndex。");
        } finally {
            if(svc!=IntPtr.Zero) CloseServiceHandle(svc);
            if(manager!=IntPtr.Zero) CloseServiceHandle(manager);
        }
    }
    static NamedPipeClientStream NewPipe(){
        return new NamedPipeClientStream(".",PipeName,(PipeAccessRights)0x12008b,
            PipeOptions.None,TokenImpersonationLevel.Impersonation,HandleInheritability.None);
    }
    static readonly byte[] acknowledge={1,0,0,0,107};
    static class Reply<T> {
        [ThreadStatic] static DataContractJsonSerializer reader;
        public static T Read(byte[] data){
            if(reader==null)reader=new DataContractJsonSerializer(typeof(T));
            using(var input=new MemoryStream(data,1,data.Length-1,false))
                return (T)reader.ReadObject(input);
        }
    }
    public static T Call<T>(byte command,string keyword,Action<int> mark=null,Func<bool> stale=null) {
        var probe=new LocalDiagnostics.PipeProbe();
        return Call<T>(command,keyword,mark,stale,ref probe);
    }
    internal static T Call<T>(byte command,string keyword,Action<int> mark,Func<bool> stale,ref LocalDiagnostics.PipeProbe probe){
        // 服务端的 4097 字节请求上限还包括一个命令字节。
        int bytes=Encoding.UTF8.GetByteCount(keyword);
        if(bytes>4096)throw new IOException("查询条件过长，请缩短查询或移除部分目录。");
        // 核对服务进程后才发送关键词，读取一帧并确认接收。
        // 查询可能在等待工作线程或管道期间被取代。只在写入前取消，已发送的帧必须读完并确认。
        if(stale!=null && stale())throw new OperationCanceledException();
        probe.Enter(1);
        using(var p=NewPipe()) {
            p.Connect(3500);
            probe.Enter(2);
            if(mark!=null)mark(1);
            Verify(p);
            probe.Enter(3);
            if(mark!=null)mark(2);
            if(stale!=null && stale())throw new OperationCanceledException();
            // 长度、命令和查询一次写入。响应状态码与正文共用缓冲区，完成确认后才反序列化。
            var frame=new byte[bytes+5];
            Buffer.BlockCopy(BitConverter.GetBytes(bytes+1),0,frame,0,4);
            frame[4]=command;
            Encoding.UTF8.GetBytes(keyword,0,keyword.Length,frame,5);
            p.Write(frame,0,frame.Length);
            probe.Enter(4);
            var r=new BinaryReader(p);
            int len=r.ReadInt32();
            probe.Enter(5);
            if(mark!=null)mark(3);
            if(len<1 || len>8388608) throw new InvalidDataException("服务响应长度错误");
            byte[] data=r.ReadBytes(len);
            if(data.Length!=len)throw new EndOfStreamException();
            p.Write(acknowledge,0,acknowledge.Length);
            if(data[0]!=0){
                probe.Reason=data[0]<=10?data[0]:1;
                throw new IOException(Encoding.UTF8.GetString(data,1,len-1));
            }
            probe.Enter(6);
            return Reply<T>.Read(data);
        }
    }
}

public sealed class KeyboardFocusBorder : Border {
    // 子窗口按 Esc 关闭后，WPF 会把还原焦点也当成键盘导航，重新创建提示框。
    // 等本窗口收到新的按键再允许显示，保留原控件的键盘焦点和 Tab 顺序。
    static readonly DependencyProperty Restoring=DependencyProperty.RegisterAttached(
        "Restoring",typeof(bool),typeof(KeyboardFocusBorder),new PropertyMetadata(false));
    internal static void Track(Window window){
        window.Deactivated+=delegate{window.SetValue(Restoring,true);};
        window.PreviewKeyDown+=delegate{window.ClearValue(Restoring);};
    }
    public KeyboardFocusBorder(){
        Loaded+=delegate{
            var window=Window.GetWindow(this);
            if(window!=null && (bool)window.GetValue(Restoring)){Visibility=Visibility.Hidden;return;}
            InputManager.Current.PreProcessInput+=OnInput;
        };
        Unloaded+=delegate{InputManager.Current.PreProcessInput-=OnInput;};
    }
    void OnInput(object sender,PreProcessInputEventArgs e){
        // 点回同一个控件时焦点没有转移，仍需隐藏已有的提示框。
        if(e.StagingItem.Input.RoutedEvent!=Mouse.PreviewMouseDownEvent)return;
        Visibility=Visibility.Hidden;
        InputManager.Current.PreProcessInput-=OnInput;
    }
}

// 列表长度变化会清空 WPF 自带的滚动回收队列。仅在刷新期间接收已经解绑的行。
public sealed class SearchGrid : DataGrid {
    protected override void OnDpiChanged(DpiScale oldDpi,DpiScale newDpi){
        base.OnDpiChanged(oldDpi,newDpi);
        // 跨屏时首屏的列宽即使没变，也要按新的像素密度重新取整和绘制。
        if(Tag as string=="first")Remeasure(this);
    }
    static void Remeasure(UIElement element){
        element.InvalidateMeasure();
        element.InvalidateVisual();
        for(int i=0;i<VisualTreeHelper.GetChildrenCount(element);i++){
            var child=VisualTreeHelper.GetChild(element,i) as UIElement;
            if(child!=null)Remeasure(child);
        }
    }
    internal readonly ResultValue.Cache drawings=new ResultValue.Cache();
    protected override void OnPropertyChanged(DependencyPropertyChangedEventArgs e){
        base.OnPropertyChanged(e);
        if((e.Property==TagProperty && e.OldValue as string=="first") ||
            (e.Property==ItemsSourceProperty && e.NewValue==null))drawings.Clear();
    }
    readonly Stack<DataGridRow> pool=new Stack<DataGridRow>();
    bool refreshing;
    // 快速输入期间首屏直接按列宽排版，仍使用真实行、完整数据源和原选区。
    // 辅助功能、键盘和表格交互需要原生单元格，空闲后也恢复原模板。
    [DllImport("user32.dll",EntryPoint="SystemParametersInfoW")]
    static extern bool SystemParametersInfo(uint action,uint param,out int value,uint flags);
    public void FirstPage(){
        const uint GetScreenReader=0x46;
        int reader;
        if(Tag as string=="all")return;
        bool interactive=IsKeyboardFocusWithin || IsMouseOver || IsStylusOver ||
            !SystemParametersInfo(GetScreenReader,0,out reader,0) || reader!=0;
        Tag=interactive?null:"first";
    }
    public void RestoreCells(){
        if(Tag as string=="first")Tag=null;
    }
    public void RefreshRows(bool detach=false){
        refreshing=true;
        // 清空搜索时仍解除数据源，只回收已经解绑的容器，供下一次输入使用。
        try{if(detach)ItemsSource=null;else Items.Refresh();}
        finally{refreshing=false;}
    }
    protected override void ClearContainerForItemOverride(DependencyObject element,object item){
        base.ClearContainerForItemOverride(element,item);
        if(refreshing && pool.Count<64)pool.Push((DataGridRow)element);
    }
    protected override DependencyObject GetContainerForItemOverride(){
        while(pool.Count>0){
            var row=pool.Pop();
            if(VisualTreeHelper.GetParent(row)==null && !(row.Item is Hit))return row;
        }
        // 回收期间行会短暂离开可视树，保留本表引用，避免列宽和首屏模板反复失效。
        var created=(DataGridRow)base.GetContainerForItemOverride();
        // Row.Tag 指向所属表格，表格自身的 Tag 决定是否启用首屏模板。
        created.Tag=this;
        return created;
    }
}

// 只为 WPF 实际访问的行建立占位符。列表长度来自服务端已核验的结果数。
sealed class ResultRows : IList {
    readonly Dictionary<int,Hit> items=new Dictionary<int,Hit>();
    public int Count {get;set;}
    public int? WheelTarget;
    public int WheelRemainder;
    public readonly Stopwatch WheelIdle=new Stopwatch();
    public object this[int i]{
        get{
            if(i<0||i>=Count)throw new ArgumentOutOfRangeException();
            Hit row;
            if(!items.TryGetValue(i,out row))items.Add(i,row=new Hit(i));
            return row;
        }
        set{throw new NotSupportedException();}
    }
    public bool Contains(object value){return IndexOf(value)>=0;}
    public int IndexOf(object value){
        var row=value as Hit;Hit existing;
        return row!=null && row.Index<Count && items.TryGetValue(row.Index,out existing) && existing==row ? row.Index : -1;
    }
    // 计数变化会触发整页重新绑定，直接替换旧行，避免在解绑前再更新一次旧控件。
    public void ClearBindings(){items.Clear();}
    public void Trim(HashSet<Hit> active,HashSet<DataGridRow> realized,IList selected){
        if(items.Count<=512)return;
        var keep=new HashSet<Hit>(active);
        foreach(var row in realized)keep.Add(row.Item as Hit);
        foreach(Hit item in selected)keep.Add(item);
        foreach(var key in items.Keys.Where(k=>!keep.Contains(items[k])).ToArray())items.Remove(key);
    }
    public void InvalidateOutside(int start,int end,bool reordered=false){
        foreach(var hit in items.Values)if(hit.Index<start || hit.Index>=end){
            if(reordered)hit.Load(null,-1,0);
            hit.Leave();
        }
    }
    public IEnumerator GetEnumerator(){for(int i=0;i<Count;i++)yield return this[i];}
    public void CopyTo(Array array,int offset){for(int i=0;i<Count;i++)array.SetValue(this[i],offset+i);}
    public bool IsReadOnly {get{return true;}}
    public bool IsFixedSize {get{return false;}}
    public object SyncRoot {get{return this;}}
    public bool IsSynchronized {get{return false;}}
    public void Clear(){throw new NotSupportedException();}
    public void Remove(object item){throw new NotSupportedException();}
    public void RemoveAt(int i){throw new NotSupportedException();}
    public void Insert(int i,object item){throw new NotSupportedException();}
    public int Add(object item){throw new NotSupportedException();}
}

// 回收行时保留同一个名称控件。换词只替换文字和高亮范围，不沿用上一行的匹配内容。
public sealed class ResultLabel : TextBlock {
    public static readonly DependencyProperty PartsProperty=DependencyProperty.Register(
        "Parts",typeof(Tuple<string,IList>),typeof(ResultLabel),
        new PropertyMetadata(null,(o,e)=>((ResultLabel)o).Display(e.NewValue as Tuple<string,IList>)));
    public Tuple<string,IList> Parts {
        get{return (Tuple<string,IList>)GetValue(PartsProperty);}
        set{SetValue(PartsProperty,value);}
    }
    readonly List<System.Windows.Documents.Run> runs=new List<System.Windows.Documents.Run>();
    void Write(int i,string text,bool highlight){
        if(i==runs.Count){
            var run=new System.Windows.Documents.Run(text);
            if(highlight){
                run.FontWeight=FontWeights.SemiBold;
                run.SetResourceReference(System.Windows.Documents.TextElement.BackgroundProperty,"Match");
                run.SetResourceReference(System.Windows.Documents.TextElement.ForegroundProperty,"MatchInk");
            }
            Inlines.Add(run);
            runs.Add(run);
        }else if(runs[i].Text!=text)runs[i].Text=text;
    }
    void Display(Tuple<string,IList> parts){
        string name=parts==null?"":parts.Item1;
        var spans=parts==null?null:parts.Item2;
        if(spans==null || spans.Count==0){
            if(runs.Count>0){Inlines.Clear();runs.Clear();}
            Text=name;
            return;
        }
        if(runs.Count==0)Text="";
        int at=0,n=0;
        foreach(IList pair in spans){
            int from=Convert.ToInt32(pair[0]),to=Convert.ToInt32(pair[1]);
            if(from<at || to<=from || to>name.Length)continue;
            Write(n++,name.Substring(at,from-at),false);
            Write(n++,name.Substring(from,to-from),true);
            at=to;
        }
        Write(n++,name.Substring(at),false);
        while(runs.Count>n){
            Inlines.Remove(runs[runs.Count-1]);
            runs.RemoveAt(runs.Count-1);
        }
    }
}

// 快速输入时只在首屏复用重复的文本绘制。列宽仍由原来的单元格边框决定。
public sealed class ResultValue : Control {
    public static readonly DependencyProperty TextProperty=DependencyProperty.Register(
        "Text",typeof(string),typeof(ResultValue),new FrameworkPropertyMetadata("",FrameworkPropertyMetadataOptions.AffectsRender));
    public string Text {get{return (string)GetValue(TextProperty);}set{SetValue(TextProperty,value);}}
    internal sealed class Cache : Dictionary<Tuple<string,Size,double,Typeface,double,Brush,
        Tuple<bool,FlowDirection,XmlLanguage,TextFormattingMode>>,DrawingGroup> {}
    protected override void OnRender(DrawingContext dc){
        string value=Text;
        if(RenderSize.Width<=0 || RenderSize.Height<=0 || Foreground==null || String.IsNullOrEmpty(value))return;
        var row=TemplatedParent as DataGridRow;
        var grid=row==null?null:row.Tag as SearchGrid;
        var dpi=VisualTreeHelper.GetDpi(this);
        var face=new Typeface(FontFamily,FontStyle,FontWeight,FontStretch);
        var mode=TextOptions.GetTextFormattingMode(this);
        bool right=HorizontalContentAlignment==HorizontalAlignment.Right;
        var key=Tuple.Create(value,RenderSize,dpi.PixelsPerDip,face,FontSize,Foreground,
            Tuple.Create(right,FlowDirection,Language,mode));
        // 不冻结可变的主题画刷，也不让超长路径长期留在缓存中。
        var cache=grid!=null && value.Length<=512 && Foreground.IsFrozen?grid.drawings:null;
        DrawingGroup cached;
        if(cache!=null && cache.TryGetValue(key,out cached)){
            dc.DrawDrawing(cached);
            return;
        }
        var text=new FormattedText(value,Language.GetSpecificCulture(),FlowDirection,
            face,FontSize,Foreground,null,mode,dpi.PixelsPerDip);
        text.MaxLineCount=1;
        text.MaxTextWidth=RenderSize.Width;
        text.Trimming=TextTrimming.CharacterEllipsis;
        if(right)text.TextAlignment=TextAlignment.Right;
        double top=Math.Round((RenderSize.Height-text.Height)*dpi.DpiScaleY/2)/dpi.DpiScaleY;
        var at=new Point(0,top);
        if(cache==null){dc.DrawText(text,at);return;}
        cached=new DrawingGroup();
        using(var pen=cached.Open())pen.DrawText(text,at);
        if(cached.CanFreeze){
            cached.Freeze();
            if(cache.Count>=96)cache.Clear();
            cache.Add(key,cached);
        }
        dc.DrawDrawing(cached);
    }
    protected override AutomationPeer OnCreateAutomationPeer(){return new ValuePeer(this);}
    sealed class ValuePeer : FrameworkElementAutomationPeer {
        public ValuePeer(ResultValue owner):base(owner){}
        protected override AutomationControlType GetAutomationControlTypeCore(){return AutomationControlType.Text;}
        protected override string GetNameCore(){return ((ResultValue)Owner).Text??"";}
    }
}


class Hit : INotifyPropertyChanged {
    public event PropertyChangedEventHandler PropertyChanged;
    public readonly int Index;
    public bool Ready {get;private set;}
    public void Leave(){Ready=false;}
    public Hit(int index){Index=index;Bytes=-1;}
    public bool IsFolder {get;private set;}
    static readonly string[] units={"B","KB","MB","GB","TB","PB"};
    IList spans;
    public void Load(string path,long bytes,long time,bool folder=false,IList highlights=null){
        DateTime date=DateTime.MinValue;
        if(time>0)try{date=DateTime.FromFileTime(time);}catch(ArgumentOutOfRangeException){date=DateTime.MinValue;}
        // 同一查询中路径不变时高亮也相同，避免重建未变化行的图标和文本控件。
        if(Ready && Full==path && Bytes==bytes && Date==date && IsFolder==folder)return;
        pendingType=null;
        spans=highlights;
        IsFolder=folder;
        Full=path;split=path==null?-1:path.LastIndexOf('\\');
        Bytes=bytes;Date=date;
        Ready=true;
        var changed=PropertyChanged;if(changed!=null)changed(this,new PropertyChangedEventArgs(""));
    }
    public string Full {get; private set;}
    int split;
    public string Name {get{return Full==null?(Ready?"项目已变更或不可访问":"…"):Full.Substring(split+1);}}
    public Tuple<string,IList> NameParts {get{return Tuple.Create(Name,spans);}}
#if !PORTABLE || ISOLATED_TEST
    public ResultLabel NameView {get{return new ResultLabel{Parts=NameParts};}}
#endif
    public string Folder {get{return Full==null?"":Full.Substring(0,split==2?3:split);}}
    public string Kind {get{return Full==null?"":TypeInfo().Item1;}}
    public long Bytes {get; private set;}
    public DateTime Date {get; private set;}
    public ImageSource Icon {get{return Full==null?null:TypeInfo().Item2;}}
    public string RowDescription {get{return String.Join("，",Name,Folder,Kind,Size,Modified);}}
    public string Modified {get{return Date==DateTime.MinValue?"—":Date.ToString("yyyy-MM-dd HH:mm:ss");}}
    public string Size {get{
        if(Bytes<0)return "—";
        int u=0; double n=Bytes;
        while(n>=1024 && u<units.Length-1){n/=1024;u++;}
        return n.ToString(u==0?"N0":"0.##")+" "+units[u];
    }}
    [StructLayout(LayoutKind.Sequential,CharSet=CharSet.Unicode)]
    struct FileData {
        public IntPtr icon; public int index; public uint flags;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst=260)] public string display;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst=80)] public string kind;
    }
    [DllImport("shell32",CharSet=CharSet.Unicode)] static extern IntPtr SHGetFileInfo(string path,uint attrs,out FileData data,uint size,uint opts);
    [DllImport("user32")] static extern bool DestroyIcon(IntPtr icon);
    // Shell 首次解析某些扩展名会阻塞几十毫秒。只为可见行发起请求，限制并行数并共享同一扩展名的在途任务。
    static readonly ConcurrentExclusiveSchedulerPair shell=new ConcurrentExclusiveSchedulerPair(
        TaskScheduler.Default,Math.Min(8,Math.Max(2,Environment.ProcessorCount/2)));
    static bool shellStarted;
    static readonly Dictionary<string,Task<Tuple<string,ImageSource>>> types=new Dictionary<string,Task<Tuple<string,ImageSource>>>(StringComparer.OrdinalIgnoreCase);
    Task<Tuple<string,ImageSource>> pendingType;
    internal static void ReleaseTypes(){types.Clear();}
    Tuple<string,ImageSource> TypeInfo(){
        int dot=Full.LastIndexOf('.');
        string ext=IsFolder?"\\":dot>split && dot<Full.Length-1 ? Full.Substring(dot):"";
        string kind=IsFolder?"文件夹":ext.Length==0?"文件":ext;
        Task<Tuple<string,ImageSource>> work;
        if(!types.TryGetValue(ext,out work)){
            if(types.Count>=4096)types.Clear();
            // 首次并发取图标时 Shell 可能只返回类型名。先独占初始化，随后并行读取不同扩展名。
            bool first=!shellStarted && ext.Length<64;
            work=types[ext]=Task.Factory.StartNew(()=>ReadType(ext,kind),CancellationToken.None,TaskCreationOptions.None,
                first?shell.ExclusiveScheduler:shell.ConcurrentScheduler);
            if(first)shellStarted=true;
        }
        if(work.Status==TaskStatus.RanToCompletion)return work.Result;
        if(pendingType!=work)PublishType(pendingType=work);
        return Tuple.Create(kind,(ImageSource)null);
    }
    async void PublishType(Task<Tuple<string,ImageSource>> work){
        // 即使任务恰好在属性读取期间结束，也要等绑定接收占位值后再通知。
        await Task.Yield();
        try{await work;}
        catch(Exception error){LocalDiagnostics.Error(DiagnosticEvent.FileType,error);return;}
        // 读取期间可能已经换词或滚出视口，不能把旧图标写到新文件上。
        if(pendingType!=work || !Ready)return;
        var changed=PropertyChanged;
        if(changed!=null){
            changed(this,new PropertyChangedEventArgs("Icon"));
            changed(this,new PropertyChangedEventArgs("Kind"));
            changed(this,new PropertyChangedEventArgs("RowDescription"));
        }
    }
#if !PORTABLE || ISOLATED_TEST
    internal async Task WaitForIcon(){
        if(Icon!=null || pendingType==null)return;
        var work=pendingType;
        if(await Task.WhenAny(work,Task.Delay(3000))!=work)throw new TimeoutException("读取系统图标超时");
        await work;
    }
#endif
    static Tuple<string,ImageSource> ReadType(string ext,string kind){
        bool folder=ext=="\\";
        ImageSource icon=null;
        if(ext.Length<64){
            FileData data;
            SHGetFileInfo(folder?"folder":"file"+ext,folder?16u:128u,out data,(uint)Marshal.SizeOf(typeof(FileData)),0x511);
            if(!folder && !String.IsNullOrEmpty(data.kind))kind=data.kind;
            if(data.icon!=IntPtr.Zero)try{
                icon=Imaging.CreateBitmapSourceFromHIcon(data.icon,Int32Rect.Empty,BitmapSizeOptions.FromEmptyOptions());
                icon.Freeze();
            }catch(ExternalException e){LocalDiagnostics.Error(DiagnosticEvent.FileType,e,1);icon=null;}
            finally{DestroyIcon(data.icon);}
        }
        return Tuple.Create(kind,icon);
    }
}

partial class Search {
    Window win;
    TextBox input;
    SearchGrid grid;
    volatile int version;
    bool connected,refresh,hasQuery;
    readonly SemaphoreSlim gate=new SemaphoreSlim(1);
    Hit Current {get{return grid.IsHitTestVisible?grid.SelectedItem as Hit:null;}}
    T Get<T>(string id) where T:class {return (T)win.FindName(id);}
    void Text(string id,string text){Get<TextBlock>(id).Text=text;}
    void Show(string id,bool show){Get<UIElement>(id).Visibility=show?Visibility.Visible:Visibility.Collapsed;}
    readonly string session=Guid.NewGuid().ToString("N");
    readonly HashSet<DataGridRow> realized=new HashSet<DataGridRow>();
    HashSet<Hit> onScreen=new HashSet<Hit>();
    HashSet<Hit> nextScreen=new HashSet<Hit>();
    ResultRows rows;
    bool resetCache;
    double firstBatch,firstDetails,countTime,gateTime,orderTime,tailTime;
#if !PORTABLE || ISOLATED_TEST
    double previewReadTime,sortRequestTime;
#endif
    bool previewed;
    TaskCompletionSource<bool> waitingSort;
    Stopwatch queryTime;
    int viewEpoch,requested,cacheHits,checkedFiles,matchedCount,tailChecks;
    bool pending,loading,sorting,closed,preparing;
    readonly Stopwatch rowRetry=new Stopwatch();
    Task typed,liveUpdate;
    string volumeStatus,rebuilding="";
    object[][] volumeRows=new object[0][];
    readonly string diagnosticSession=Guid.NewGuid().ToString("N");
    DateTime statusAt;
    double statusTime;
    string summary;
    string Args(int id,string arg){return session+"\n"+id.ToString(System.Globalization.CultureInfo.InvariantCulture)+"\n"+arg;}
    string settingsKey;
    DataGridColumn sortColumn;
    bool sortDescending=true;
    DataGridColumn DateColumn {get{return grid.Columns.First(c=>c.SortMemberPath=="Date");}}
    readonly List<string> favorites=new List<string>(),history=new List<string>();
    bool remember,watch=true,polling,fileActionActive,autoPinyin,preferRecent;
    readonly List<string> excluded=new List<string>(),recent=new List<string>();
    readonly List<string> pinned=new List<string>();
    readonly Dictionary<string,int> frequency=new Dictionary<string,int>(StringComparer.OrdinalIgnoreCase);
    string lastRecorded;
    string mode="always";
    const int WatchMs=250;
#if PORTABLE
    // 本地索引已启动，首次连接和窗口构造可并行。只交给首次非刷新查询。
    static Task<object[][]> startupVolumes;
#endif
    readonly System.Windows.Threading.DispatcherTimer timer=new System.Windows.Threading.DispatcherTimer{Interval=TimeSpan.FromMilliseconds(WatchMs)};
    readonly Stopwatch idleInput=Stopwatch.StartNew();
    bool openingEmpty;
    readonly Stopwatch resultIdle=new Stopwatch();
    int nextCollection=8;
    long nextTrim;
    void TrimWindow(){
        // 大量换页后，WPF 已丢弃的控件和临时字符串可能一直等到下次输入才回收。
        // 仅在一轮交互结束后检查一次，空闲轮询不续期，也不在每次换词后强制回收。
        resultIdle.Reset();
        Marshal.CleanupUnusedObjectsInCurrentContext();
        if(GC.CollectionCount(0)<nextCollection || Stopwatch.GetTimestamp()<nextTrim)return;
        GC.Collect(GC.MaxGeneration,GCCollectionMode.Forced,true);
        nextCollection=GC.CollectionCount(0)+8;
        nextTrim=Stopwatch.GetTimestamp()+30*Stopwatch.Frequency;
    }
    bool DarkMode {get{return (bool)win.FindResource("IsDark");}}
    void ToggleTheme(){
        Service.ApplyPalette(win,!DarkMode);
        SaveSettings();
    }
    void ReadSettings(){
        try{
            using(var key=Microsoft.Win32.Registry.CurrentUser.OpenSubKey(settingsKey)){
                if(key==null)return;
                Service.ApplyPalette(win,Equals(key.GetValue("DarkMode"),1));
                ReadWindowSize(key,win,"Window");
                Get<CheckBox>("PreviewEnabled").IsChecked=!Equals(key.GetValue("FilePreview"),0);
                ReadPlaces(key);
                remember=Equals(key.GetValue("HistoryEnabled"),1);
                useHotkey=Equals(key.GetValue("GlobalHotkey"),1);
                watch=!Equals(key.GetValue("Watch"),0);
                autoPinyin=Equals(key.GetValue("AutoPinyin"),1);
                preferRecent=Equals(key.GetValue("PreferRecent"),1);
                string order=key.GetValue("SortOrder") as string;
                if(order=="Relevance")sortColumn=null;
                else{
                    // 只接受界面已知的列，旧配置或损坏值沿用修改时间降序。
                    var column=grid.Columns.FirstOrDefault(c=>order==c.SortMemberPath+":asc" || order==c.SortMemberPath+":desc");
                    sortColumn=column??DateColumn;
                    sortDescending=column==null || order.EndsWith(":desc",StringComparison.Ordinal);
                }
                var folders=key.GetValue("ExcludedFolders") as string[];
                excluded.Clear();
                if(folders!=null)excluded.AddRange(folders.Distinct(StringComparer.OrdinalIgnoreCase).Take(8));
                string saved=key.GetValue("Retention") as string;
                if(saved=="120"||saved=="600"||saved=="always")mode=saved;
                foreach(var pair in new[]{new{Key="Favorites",List=favorites},new{Key="History",List=history}}){
                    var items=key.GetValue(pair.Key) as string[];
                    pair.List.Clear();
                    if(items!=null)pair.List.AddRange(items.Where(x=>x.Length>0 && x.Length<=512).Distinct().Take(pair.List==history?30:100));
                }
            }
        }catch(Exception e){LocalDiagnostics.Error(DiagnosticEvent.Settings,e,1);Text("Selected","无法读取搜索选项，"+e.Message);}
    }
    void SaveSettings(){
        // 无窗口自检不写用户配置。读写测试会显式指定隔离的注册表项。
        if(settingsKey==null)return;
        try{
            using(var key=Microsoft.Win32.Registry.CurrentUser.CreateSubKey(settingsKey)){
                SavePlaces(key);
                key.SetValue("DarkMode",DarkMode?1:0);
                key.SetValue("FilePreview",Get<CheckBox>("PreviewEnabled").IsChecked==true?1:0);
                key.SetValue("HistoryEnabled",remember?1:0);
                key.SetValue("GlobalHotkey",useHotkey?1:0);
                key.SetValue("Watch",watch?1:0);
                key.SetValue("AutoPinyin",autoPinyin?1:0);
                key.SetValue("PreferRecent",preferRecent?1:0);
                key.SetValue("SortOrder",sortColumn==null?"Relevance":sortColumn.SortMemberPath+(sortDescending?":desc":":asc"));
                key.SetValue("ExcludedFolders",excluded.ToArray());
                key.SetValue("Retention",mode);
                key.SetValue("Favorites",favorites.ToArray());
                key.SetValue("History",history.ToArray());
            }
        }catch(Exception e){LocalDiagnostics.Error(DiagnosticEvent.Settings,e,2);Text("Selected","无法保存搜索选项，"+e.Message);}
    }
    void Remember(){
        historyIndex=-1;draft=null;
        string q=input.Text.Trim();
        if(!remember || q.Length==0 || lastRecorded==q || history.FirstOrDefault()==q)return;
        lastRecorded=q;
        history.Remove(q);history.Insert(0,q);
        if(history.Count>30)history.RemoveAt(30);
        SaveSettings();
    }
    void Favorite(){
        string q=input.Text.Trim();
        if(q.Length==0)return;
        if(favorites.Remove(q))Text("Selected","已取消收藏");
        else{
            if(favorites.Count>=100){Text("Selected","最多收藏 100 条查询，请先取消部分收藏。");return;}
            favorites.Insert(0,q);Text("Selected","已收藏当前查询");
        }
        SaveSettings();
    }
    ContextMenu CommandMenu(FrameworkElement anchor,PlacementMode placement=PlacementMode.Bottom){
        // 弹出层和隐藏到托盘的窗口没有共同的可视树，显式共享窗口资源。
        var menu=new ContextMenu{PlacementTarget=anchor,Placement=placement};
        menu.Resources.MergedDictionaries.Add(win.Resources);
        return menu;
    }
    static MenuItem Entry(string title,Action action,bool check=false,string icon=null){
        var item=new MenuItem{Icon=icon,Header=new TextBlock{Text=title,MaxWidth=480,TextTrimming=TextTrimming.CharacterEllipsis},IsChecked=check,IsEnabled=action!=null};
        if(action!=null)item.Click+=delegate{action();};
        return item;
    }
    async void ApplyMode(string value,bool save){
        try{
            await Request<bool>(12,value);
            mode=value;
            if(save)SaveSettings();
        }catch(Exception e){LocalDiagnostics.Error(DiagnosticEvent.Settings,e,3);Text("IndexStatus","驻留设置失败，"+e.Message);}
    }
    string SearchRequest(string q){
        var roots=Roots();
        bool legacy=legacyLocations && roots.Length!=0;
        if(legacy || Locations.Apps.Contains(location))
            q=LocationQuery(q,legacy?roots:null,Locations.Apps.Contains(location));
        if(legacy)roots=new string[0];
        var category=Get<ComboBox>("Category");
        if(category.SelectedIndex>0){
            string type=(string)((ComboBoxItem)category.SelectedItem).Content;
            q=q.Length==0?"kind:"+type:"filter:"+type+" "+q;
        }
        if(autoPinyin && q.Length>0)q="auto: "+q;
        if(roots.Length==0 && excluded.Count==0 && recent.Count==0 && pinned.Count==0)return (resetCache?"1":rebuilding.Length>0?"progress":"0")+"\n"+q;
        var serializer=new DataContractJsonSerializer(typeof(object[]),new[]{typeof(string[])});
        var prefix=(resetCache?"options-refresh":rebuilding.Length>0?"options-progress":"options")+"\n";
        var folders=excluded.ToArray();
        var paths=pinned.Concat(recent.OrderByDescending(p=>frequency[p])).Distinct(StringComparer.OrdinalIgnoreCase).Take(8).ToList();
        while(true){
            using(var stream=new MemoryStream()){
                serializer.WriteObject(stream,roots.Length==0?new object[]{q,folders,paths.ToArray()}:new object[]{q,folders,paths.ToArray(),roots});
                if(prefix.Length+stream.Length<=4050)
                    return prefix+Encoding.UTF8.GetString(stream.GetBuffer(),0,(int)stream.Length);
            }
            if(paths.Count==0)throw new IOException("查询条件过长，请缩短查询或移除部分目录。");
            paths.RemoveAt(paths.Count-1);
        }
    }
    static bool IsBuilding(object[] item){
        string state=Convert.ToString(item[3]);
        return state=="正在重建" || state=="正在核查缓存";
    }
    async Task RebuildVolume(string drive){
        await gate.WaitAsync();
        try{
            var drives=await Request<object[][]>(14,drive.Substring(0,1));
            ShowVolumes(drives,true);
        }finally{gate.Release();}
        await Update(false,true);
    }
    async Task<string> Diagnose(string path){
        string drive=Path.GetPathRoot(path).TrimEnd('\\');
        var drives=await Request<object[][]>(0,"progress");
        var row=drives.FirstOrDefault(x=>String.Equals(Convert.ToString(x[0]),drive,StringComparison.OrdinalIgnoreCase));
        if(row==null)return "该磁盘未列入索引，请检查盘符、连接状态和索引范围。";
        if(IsBuilding(row))return drive+" 正在核查或重建，请在完成后重试。";
        if(Convert.ToString(row[3]).Contains("卷不可用"))return drive+" "+row[3];
        if(excluded.Any(x=>path.StartsWith(x.TrimEnd('\\')+"\\",StringComparison.OrdinalIgnoreCase)))
            return "文件位于本窗口排除的目录中，可在选项中恢复搜索。";
        // 单独会话按完整路径核验，不改当前查询、排序和历史，不读取文件内容。
        string prefix=diagnosticSession+"\n1\n";
        string request=prefix+"page-progress\n\""+path+"\"";
        if(Encoding.UTF8.GetByteCount(request)>4096)return "完整路径过长，无法通过搜索接口核对。";
        var result=await Request<int[]>(5,request);
        while(result[1]==0)result=await Request<int[]>(6,prefix);
        for(int at=0;at<result[0];at+=64){
            var batch=await Request<object[]>(7,prefix+at+"\n"+Math.Min(64,result[0]-at));
            foreach(var hit in batch.OfType<IList>())
                if(hit.Count>0 && String.Equals(Convert.ToString(hit[0]),path,StringComparison.OrdinalIgnoreCase))
                    return "索引可以找到此文件。请检查当前分类和查询条件，搜索父目录名可用 path:关键词。";
        }
        return "未找到可访问的匹配项。请检查目录访问权限、重解析点和索引范围，必要时单独重建 "+drive+" 索引。";
    }
    MenuItem IndexMenu(){
        var menu=Entry("索引状态与修复",null);
        menu.IsEnabled=connected;
        menu.Items.Add(Entry("上次查询索引状态  "+statusAt.ToString("HH:mm:ss"),null));
        foreach(var row in volumeRows){
            string drive=Convert.ToString(row[0]);
            var item=Entry(String.Format("{0}    {1:N0} 条路径    跳过 {2:N0} 项",drive,row[1],row[2]),null);
            item.IsEnabled=true;
            var info=Entry(Convert.ToString(row[3]),null);
            ((TextBlock)info.Header).TextWrapping=TextWrapping.Wrap;
            item.Items.Add(info);
            var repair=Entry("重新建立 "+drive+" 索引",async delegate{
                try{await RebuildVolume(drive);}
                catch(Exception e){LocalDiagnostics.Error(DiagnosticEvent.Rebuild,e);Dialogs.Info(e.Message+"\n使用后台服务时请确认服务已升级到支持分盘重建的版本。","无法重建 "+drive,win);}
            });
            repair.IsEnabled=!IsBuilding(row);
            item.Items.Add(repair);
            menu.Items.Add(item);
        }
        menu.Items.Add(new Separator());
        menu.Items.Add(Entry("检查文件为何搜不到…",async delegate{
            var dialog=new Microsoft.Win32.OpenFileDialog{Title="选择要检查的文件",CheckFileExists=true};
            try{
                if(dialog.ShowDialog(win)==true)Dialogs.Info(await Diagnose(dialog.FileName),"文件索引检查",win);
            }
            catch(Exception e){LocalDiagnostics.Error(DiagnosticEvent.Diagnose,e);Dialogs.Info(e.Message,"检查失败",win);}
        }));
        return menu;
    }
    ContextMenu BuildMenu(bool saved){
        var button=Get<Button>(saved?"Saved":"Options");
        var menu=CommandMenu(button);
        if(saved){
            string q=input.Text.Trim();
            var toggle=Entry(favorites.Contains(q)?"取消收藏当前查询":"收藏当前查询",Favorite);
            toggle.IsEnabled=q.Length>0;toggle.InputGestureText="Ctrl+D";menu.Items.Add(toggle);
            foreach(var list in new[]{favorites,history}){
                menu.Items.Add(new Separator());
                menu.Items.Add(Entry((list==favorites?"收藏":"最近搜索")+"  "+list.Count,null));
                foreach(var word in list){
                    var value=word;
                    menu.Items.Add(Entry(value,delegate{input.Text=value;input.Focus();input.SelectAll();}));
                }
            }
            if(history.Count>0)menu.Items.Add(Entry("清空历史记录",delegate{history.Clear();historyIndex=-1;draft=null;lastRecorded=input.Text.Trim();SaveSettings();}));
        }else{
            menu.Items.Add(Entry("深色模式",ToggleTheme,DarkMode));
            menu.Items.Add(Entry("全局唤起窗口    Ctrl+Alt+空格",delegate{Hotkey(!useHotkey,true);},hotkeySource!=null));
            menu.Items.Add(Entry("为英文关键词补充拼音结果",delegate{autoPinyin=!autoPinyin;SaveSettings();Run(false,true);},autoPinyin));
            menu.Items.Add(Entry("按相关性排序",async delegate{await ToggleRelevance();},sortColumn==null));
            menu.Items.Add(Entry("优先显示本窗口常用和最近打开的项目",delegate{preferRecent=!preferRecent;recent.Clear();frequency.Clear();SaveSettings();Run(false,true);},preferRecent));
            var selected=Current;
            if(selected!=null && selected.Full!=null && !pinned.Contains(selected.Full) && pinned.Count<8){
                string path=selected.Full;
                menu.Items.Add(Entry("同级优先显示  "+path,delegate{pinned.Insert(0,path);Run(false,true);}));
            }
            foreach(var path in pinned){
                string value=path;
                menu.Items.Add(Entry("取消优先  "+value,delegate{pinned.Remove(value);Run(false,true);}));
            }
            if(selected!=null && selected.IsFolder && selected.Full!=null && excluded.Count<8 && !excluded.Contains(selected.Full,StringComparer.OrdinalIgnoreCase)){
                string folder=selected.Full;
                menu.Items.Add(Entry("排除此目录下的内容  "+folder,delegate{excluded.Add(folder);SaveSettings();Run(false,true);}));
            }
            foreach(var folder in excluded){
                string value=folder;
                menu.Items.Add(Entry("恢复搜索  "+value,delegate{excluded.Remove(value);SaveSettings();Run(false,true);}));
            }
            menu.Items.Add(Entry("自动更新搜索结果",delegate{watch=!watch;SaveSettings();},watch));
            menu.Items.Add(Entry("记录最近 30 次搜索",delegate{remember=!remember;SaveSettings();},remember));
            menu.Items.Add(new Separator());
            menu.Items.Add(IndexMenu());
            menu.Items.Add(DiagnosticsMenu());
#if PORTABLE
            menu.Items.Add(ManagementMenu());
#if !ISOLATED_TEST
            menu.Items.Add(UpdateMenu());
#endif
            if(Service.UsingService){
#endif
            menu.Items.Add(Entry("关闭窗口后的索引驻留时间",null));
            menu.Items.Add(Entry("节能 · 2 分钟",delegate{ApplyMode("120",true);},mode=="120"));
            menu.Items.Add(Entry("平衡 · 10 分钟",delegate{ApplyMode("600",true);},mode=="600"));
            menu.Items.Add(Entry("极速 · 始终驻留",delegate{ApplyMode("always",true);},mode=="always"));
#if PORTABLE
            }
#endif
        }
        return menu;
    }
    long nextCheck;
    static bool ExpiredView(Exception error){
        return error is IOException && (error.Message=="结果已过期，请刷新" || error.Message=="搜索已变更，请刷新");
    }
    async Task<bool> ResultsChanged(int id){
        try{return await Request<bool>(11,Args(id,"progress"));}
        catch(IOException e){
            // 服务只保留有限个视图。被其他查询挤出或服务重启后，按原词重查，不能重用旧页码。
            if(ExpiredView(e))return true;
            throw;
        }
    }
    async Task CheckChanges(bool scheduled=false){
        if(polling || closed || inTray || copying || !connected || sorting || loading || Scrolling || fileActionActive ||
            gate.CurrentCount==0 || grid.ContextMenu.IsOpen || SelectionCount>1 || win.WindowState==WindowState.Minimized)return;
        bool incomplete=rebuilding.Length>0;
        if(scheduled && !preparing && !pending && resultIdle.ElapsedMilliseconds>=2000)TrimWindow();
        // 连续换词会短暂经过空输入。只在空闲且未选择类别时释放旧页，保留已核验的权限。
        if(scheduled && hasQuery && rows==null && idleInput.ElapsedMilliseconds>=2000 &&
            EmptySearch){
            await ReleaseQuery(version);
            return;
        }
        if(scheduled && !incomplete && Stopwatch.GetTimestamp()<nextCheck)return;
        if(!incomplete && (rows==null || EmptySearch))return;
        if(rows!=null && historyIndex<0 && idleInput.ElapsedMilliseconds>=1200)Remember();
        if(!incomplete && !watch)return;
        int id=version;
        polling=true;
        long started=Stopwatch.GetTimestamp();
        try{
            // 首次恢复即使未输入关键词也更新卷状态。每批卷就绪后补全当前查询。
            bool changed=incomplete || await ResultsChanged(id);
            if(!changed || id!=version || closed || Scrolling)return;
            var drives=await Request<object[][]>(0,"progress");
            if(id!=version || gate.CurrentCount==0 || loading || copying || SelectionCount>1 || sorting || closed || Scrolling || fileActionActive || grid.ContextMenu.IsOpen)return;
            string previous=rebuilding;
            ShowVolumes(drives);
            if(incomplete){
                if(previous==rebuilding)return;
                if(rows==null && EmptySearch){
                    if(rebuilding.Length==0)StartPrepare();
                    return;
                }
            }
            if(rows==null)await Update(false,true);
            else{
                await RefreshResults();
                // 宽查询重排较慢，给前台和索引补扫留出空隙，避免每个时钟周期都在重排。
                if(scheduled && !incomplete && version==id+1){
                    long now=Stopwatch.GetTimestamp();
                    nextCheck=now+Math.Min((now-started)*3,Stopwatch.Frequency*3/2);
                }
            }
            if(incomplete && rebuilding.Length==0)StartPrepare();
        }catch(Exception e){
            if(id==version){LocalDiagnostics.Error(DiagnosticEvent.Refresh,e);Text("IndexStatus","自动更新中断，请按 F5 刷新");Get<TextBlock>("IndexStatus").ToolTip=e.Message;}
        }finally{polling=false;}
    }
    Task RefreshResults(){return HoldRows(Update(false,true,true));}
    async Task HoldRows(Task update){
        // 同一会话的行号在重查期间会变化，等新视口就绪后再放行滚轮、排序和复制。
        liveUpdate=update;
        try{await liveUpdate;}
        finally{liveUpdate=null;Schedule();}
    }
    // 滚动时优先读取目标行，停稳后再处理索引变化。
    bool Scrolling {get{return rows!=null && (rows.WheelTarget.HasValue || (rows.WheelIdle.IsRunning && rows.WheelIdle.ElapsedMilliseconds<350));}}
    ScrollViewer Viewer {get{return grid.Template.FindName("DG_ScrollViewer",grid) as ScrollViewer;}}
    int ViewRows {get{return Math.Max(0,(int)Math.Ceiling((grid.ActualHeight-grid.ColumnHeaderHeight)/grid.RowHeight));}}
    bool OnVerticalBar(object source){
        var visual=source as Visual;
        var viewer=Viewer;
        if(visual==null || viewer==null)return false;
        var bar=viewer.Template.FindName("PART_VerticalScrollBar",viewer) as ScrollBar;
        return bar!=null && (visual==bar || bar.IsAncestorOf(visual));
    }
    void ScrollToRow(object sender,ExecutedRoutedEventArgs e){
        if(rows==null || e.Handled)return;
        var viewer=Viewer;
        if(viewer==null || (e.OriginalSource!=viewer && !OnVerticalBar(e.OriginalSource)))return;
        // 点击轨道或箭头时，命令从滚动条内部的 RepeatButton 发出。按住时从待显示位置累计位移。
        double offset=rows.WheelTarget??(int)viewer.VerticalOffset;
        if(e.Command==ScrollBar.PageDownCommand)offset+=viewer.ViewportHeight;
        else if(e.Command==ScrollBar.PageUpCommand)offset-=viewer.ViewportHeight;
        else if(e.Command==ScrollBar.LineDownCommand)offset++;
        else if(e.Command==ScrollBar.LineUpCommand)offset--;
        else if(e.Command==ScrollBar.ScrollToVerticalOffsetCommand && e.Parameter is double)offset=(double)e.Parameter;
        else return;
        e.Handled=true;
        if(!sorting && !Double.IsNaN(offset))QueueScroll(viewer,offset);
    }
    void QueueScroll(ScrollViewer viewer,double offset){
        rows.WheelTarget=(int)Math.Max(0,Math.Min(viewer.ScrollableHeight,offset));
        rows.WheelIdle.Restart();
        resultIdle.Restart();
        Schedule();
    }
    void Wheel(object sender,MouseWheelEventArgs e){
        if(rows==null || sorting || e.Handled || e.Delta==0)return;
        var viewer=Viewer;
        if(viewer==null || viewer.ScrollableHeight<=0 || viewer.ViewportHeight<1)return;
        e.Handled=true;
        // 按系统设置累计滚轮刻度。服务尚未返回时，后续输入只更新目标，不逐条排队。
        int lines=SystemParameters.WheelScrollLines;
        if(lines<0)lines=(int)viewer.ViewportHeight;
        long delta=rows.WheelRemainder-(long)e.Delta*lines;
        rows.WheelRemainder=(int)(delta%Mouse.MouseWheelDeltaForOneLine);
        long steps=delta/Mouse.MouseWheelDeltaForOneLine;
        if(steps==0)return;
        int start=rows.WheelTarget??(int)viewer.VerticalOffset;
        QueueScroll(viewer,start+steps);
    }
    void Schedule(){
        if(pending||rows==null||sorting)return;
        pending=true;
        win.Dispatcher.BeginInvoke(new Action(LoadVisible),rows.WheelTarget.HasValue?
            System.Windows.Threading.DispatcherPriority.Input:System.Windows.Threading.DispatcherPriority.Background);
    }
    List<Hit> Visible(){
        var result=new List<Hit>();
        foreach(var row in realized){
            var hit=row.Item as Hit;
            if(hit==null || rows==null || !rows.Contains(hit) || row.ActualHeight<=0)continue;
            DependencyObject parent=VisualTreeHelper.GetParent(row);
            while(parent!=null && !(parent is ScrollContentPresenter))parent=VisualTreeHelper.GetParent(parent);
            var panel=parent as ScrollContentPresenter;
            if(panel==null)continue;
            double top=row.TranslatePoint(new Point(0,0),panel).Y;
            if(top<panel.ActualHeight && top+row.ActualHeight>0)result.Add(hit);
        }
        result.Sort((a,b)=>a.Index.CompareTo(b.Index));
        return result;
    }
    void Bind(Hit hit,object value){
        var item=value as IList;
        if(item==null){hit.Load(null,-1,0);return;}
        if((bool)item[3])cacheHits++;
        hit.Load((string)item[0],Convert.ToInt64(item[1]),Convert.ToInt64(item[2]),item.Count>4 && (bool)item[4],item.Count>5?item[5] as IList:null);
    }
    async void LoadVisible(){
        pending=false;
        if(loading||rows==null||sorting||liveUpdate!=null||!connected)return;
        int epoch=viewEpoch, id=version;
        int? target=rows.WheelTarget;
        loading=true;
        try{
            var visible=Visible();
            var needed=visible;
            if(target.HasValue){
                var viewer=Viewer;
                if(viewer!=null)target=rows.WheelTarget=Math.Min(target.Value,(int)viewer.ScrollableHeight);
                if(viewer==null || viewer.VerticalOffset==target.Value)target=rows.WheelTarget=null;
                else{
                    // 首次布局时滚动条可能消失，按无横向滚动条时的高度覆盖最下方的半行。
                    int count=Math.Min(rows.Count-target.Value,ViewRows);
                    needed=new List<Hit>(count);
                    for(int n=0;n<count;n++)needed.Add((Hit)rows[target.Value+n]);
                }
            }
            // 保留当前屏直到目标屏就绪。离开这两屏的行再次进入时仍要复核访问权。
            // 复用两屏的集合，只有行缓存超限时才枚举选择项和已生成的控件。
            nextScreen.UnionWith(visible);
            if(target.HasValue)nextScreen.UnionWith(needed);
            foreach(var h in onScreen)if(!nextScreen.Contains(h))h.Leave();
            var previous=onScreen;
            onScreen=nextScreen;
            nextScreen=previous;
            nextScreen.Clear();
            rows.Trim(onScreen,realized,grid.SelectedItems);
            // 快速拖动时只请求最后停留的视口，不把跳过的中间行带进来。
            for(int i=0;i<needed.Count;){
                if(needed[i].Ready){i++;continue;}
                int start=i++;
                while(i<needed.Count && i-start<64 && !needed[i].Ready && needed[i].Index==needed[i-1].Index+1)i++;
                int count=i-start;
                var data=await Request<object[]>(7,Args(id,needed[start].Index+"\n"+count+"\nmarks"));
                if(epoch!=viewEpoch||id!=version)return;
                if(data.Length!=count)throw new InvalidDataException("文件信息数量不一致");
                requested+=count;
                for(int n=0;n<count;n++)Bind(needed[start+n],data[n]);
                if(firstDetails==0)firstDetails=queryTime.Elapsed.TotalMilliseconds;
                Selection();
                if(i<needed.Count){Schedule();break;}
            }
            // 目标屏有失效路径时先保留当前屏，让服务同步本轮变更后按路径恢复选择。
            // 连续失效时合并到下一次核查，不能在限频期间直接丢掉最后一次通知。
            if(watch && !polling && !copying && !fileActionActive && SelectionCount<=1 && gate.CurrentCount!=0 &&
                needed.Any(h=>h.Ready && h.Full==null)){
                int delay=rowRetry.IsRunning?(int)Math.Max(110,WatchMs-rowRetry.ElapsedMilliseconds):110;
                await Task.Delay(delay);
                if(closed || inTray || id!=version || epoch!=viewEpoch || target!=rows.WheelTarget)return;
                rowRetry.Restart();
                if(await ResultsChanged(id) && id==version && epoch==viewEpoch &&
                    gate.CurrentCount!=0 && !copying && !fileActionActive && SelectionCount<=1){
                    await RefreshResults();
                    Schedule();
                    return;
                }
                if(id!=version || epoch!=viewEpoch)return;
            }
            if(target.HasValue){
                // 持续滚动时可以先显示同方向上已备好的中间屏，反向或取消后不再跳到旧位置。
                var viewer=Viewer;
                int? latest=rows.WheelTarget;
                if(viewer!=null && latest.HasValue && needed.Count<Math.Min(rows.Count-target.Value,ViewRows)){
                    Schedule();
                }else if(viewer!=null && latest.HasValue && needed.All(h=>h.Ready) &&
                   target.Value>=Math.Min(viewer.VerticalOffset,latest.Value) &&
                   target.Value<=Math.Max(viewer.VerticalOffset,latest.Value)){
                    viewer.ScrollToVerticalOffset(target.Value);
                }
                return;
            }
        }catch(Exception ex){
            if(epoch==viewEpoch && id==version){
                LocalDiagnostics.Error(DiagnosticEvent.Page,ex);
                rows.WheelTarget=null;
                Text("IndexStatus",ex.Message+"  F5 刷新");
                foreach(var h in Visible())if(!h.Ready)h.Load(null,-1,0);
            }
        }finally{
            loading=false;
            if(epoch!=viewEpoch || id!=version || (rows!=null && target!=rows.WheelTarget))Schedule();
            else if(rows!=null && !target.HasValue && Visible().Any(h=>!h.Ready))Schedule();
        }
    }
    bool legacyPreview;
    async Task<object[]> ReadFirst(int id,int count,bool replace,bool preview){
        // 提前取回首屏，避免先布局整页占位符再逐行触发重新绑定。
        object[] first=null;
        if((rows==null || replace) && count>0){
            int n=Math.Min(Math.Min(count,64),ViewRows);
            if(n>0){
#if ISOLATED_TEST
                if(beforeFirstRead!=null)beforeFirstRead();
#endif
                string page=Args(id,"0\n"+n+"\nmarks");
                string field=sortColumn==null?"":sortColumn.SortMemberPath;
                if(preview && !legacyPreview && (field=="Date" || field=="Bytes")){
                    try{
                        first=await Request<object[]>(7,page+"\n"+field+(sortDescending?":desc":":asc"),()=>id!=version);
                    }catch(IOException e){
                        // 旧服务只识别末尾的 marks，拒绝扩展格式时回到普通首屏。
                        if(e.Message!="卷记录无效或日志已失效，请刷新")throw;
                        legacyPreview=true;
                    }
                }
                if(first==null && id==version)first=await Request<object[]>(7,page,()=>id!=version);
                if(id!=version)return null;
                if(first.Length!=n)throw new InvalidDataException("首屏行数不一致");
                requested+=n;
                if(firstDetails==0)firstDetails=queryTime.Elapsed.TotalMilliseconds;
            }
        }
        return first;
    }
    async Task ShowBatch(int id,int count,bool replace=false,bool preview=false,object[] ready=null){
        var first=ready??await ReadFirst(id,count,replace,preview);
        // 修改列表会触发整屏布局。先让队列中已有的输入更新版本，过时的首屏不再绑定。
        // 进行中的权限核验仍及时显示预览，换列和实时刷新保留原来的选择处理。
        if(id==version && !replace && !preview && rows==null)
            await System.Windows.Threading.Dispatcher.Yield(System.Windows.Threading.DispatcherPriority.Background);
        if(id!=version)return;
        if(replace){
            SelectEveryRow(false);grid.UnselectAll();onScreen.Clear();
            // 首屏换列时保留已经布局的控件。屏外旧行不再代表同一路径，重新进入时再核验。
            var viewer=Viewer;
            if(first!=null && first.Length>=Math.Min(count,ViewRows) && first.Length<=rows.Count && viewer!=null &&
                viewer.VerticalOffset==0 && !rows.WheelTarget.HasValue){
                rows.InvalidateOutside(0,first.Length,true);
            }else rows=null;
        }
        SetCount(count,first);
    }
    async Task<bool> FinishResults(int id,int count,bool live,bool retryFirst,object[] preview){
        // 切换列时服务仍持有完整结果，保留原始条数，避免沿用上一次的末页边界。
        matchedCount=count;
        OrderTiming sorted=null;
        if(sortColumn!=null && count>1){
            if(!live)Text("Status","正在按"+sortColumn.Header+"排序…");
            if(!live && rows==null)sorted=FirstOrder(sortColumn,count);
            var order=OrderResults(id,sortColumn,sortDescending,sorted);
            // 高负载时热排序可能超过一帧。先完成就直接交付，超出短等待窗口才布局第二次。
            if(preview!=null && !order.IsCompleted){
                await Task.WhenAny(order,Task.Delay(48));
                // 计时器先结束时，排序也可能已在等待 UI 线程期间完成。
                if(id==version && !order.IsCompleted)SetCount(count,preview);
            }
            count=await order;
            if(id!=version)return false;
        }
        // 旧列表曾收起失效末行时，换列必须重新计数。仍按换列规则选择新首行。
        bool replacing=live && sorting;
        if(replacing || (!live && (rows==null || sortColumn==null))){
            // 等待期间可能调整窗口或已展示预览，只有视口仍匹配时才接用同一版本的首屏。
            var ready=OrderedPage(sorted,count);
            if(ready!=null && firstDetails==0)firstDetails=queryTime.Elapsed.TotalMilliseconds;
            // 计数后首行可能已被移走或撤权。仅在尚未绑定任何行时重查一次，避免替换用户选择。
            if(retryFirst && rows==null && count>0){
                if(ready==null)ready=await ReadFirst(id,count,false,false);
                if(id!=version)return false;
                if(ready!=null && ready.Length>0 && ready[0]==null && await ResultsChanged(id))return true;
            }
            await ShowBatch(id,count,replacing,ready:ready);
            return false;
        }
        // 结果减少时最多向前挪到新的末页。整屏取齐前不改变列表长度、选中项或行内容。
        var viewer=Viewer;
        int start=viewer==null?0:Math.Min((int)viewer.VerticalOffset,Math.Max(0,count-(int)viewer.ViewportHeight));
        int length=Math.Min(count-start,ViewRows);
        var page=new object[length];
        for(int i=0;i<length;i+=64){
            int n=Math.Min(64,length-i);
            var part=await Request<object[]>(7,Args(id,(start+i)+"\n"+n+"\nmarks"));
            if(id!=version)return false;
            if(part.Length!=n)throw new InvalidDataException("文件信息数量不一致");
            part.CopyTo(page,i);
        }
        int previous=rows.Count;
        var selected=Current;
        string path=selected==null?null:selected.Full;
        int stamp=selectionVersion;
        // 选中行已滚出视口时，核对其原位置，防止新增、删除后误操作同一行号下的另一个文件。
        bool keep=false;
        if(path!=null && selected.Index<count && (selected.Index<start || selected.Index>=start+length)){
            var part=await Request<object[]>(7,Args(id,selected.Index+"\n1"));
            if(id!=version)return false;
            var entry=part.Length==1?part[0] as IList:null;
            keep=entry!=null && (string)entry[0]==path;
        }
        // 新增结果有可能把选中项挤到屏外。只在实时增长且当前页找不到原路径时，
        // 最多向后核对两页。不能按行号猜测，更不能让删除或撤权后的替代项继承选择。
        int moved=-1;
        object verified=null;
        if(live && count>previous && !keep && path!=null && !allRows && SelectionCount==1 &&
            !page.OfType<IList>().Any(item=>(string)item[0]==path)){
            int at=start+length;
            for(int batch=0;batch<2 && at<count;batch++){
                int n=Math.Min(64,count-at);
                var part=await Request<object[]>(7,Args(id,at+"\n"+n+"\nmarks"));
                if(id!=version)return false;
                if(part.Length!=n)throw new InvalidDataException("选中项复核行数不一致");
                requested+=n;
                if(stamp!=selectionVersion)break;
                int slot=Array.FindIndex(part,item=>item!=null && (string)((IList)item)[0]==path);
                if(slot>=0){moved=at+slot;verified=part[slot];break;}
                at+=n;
            }
        }
        if(Current!=selected || stamp!=selectionVersion){
            path=Current==null?null:Current.Full;keep=false;moved=-1;
        }
        if(grid.SelectedItems.Count>1){grid.UnselectAll();path=null;keep=false;}
        if(Current!=null && Current.Index>=count)grid.UnselectAll();
        rows.Count=count;
        rows.InvalidateOutside(start,start+length);
        onScreen.Clear();
        for(int i=0;i<length;i++){
            var hit=(Hit)rows[start+i];
            Bind(hit,page[i]);
            onScreen.Add(hit);
        }
        requested+=length;
        if(previous!=count){
            RefreshCount();
            if(allRows)selectionVersion++;
        }
        if(count>0 && (previous==0 || (!live && start==0 && grid.SelectedIndex==0))){
            if(Current!=null && Current.Full!=path)selectionVersion++;
            grid.SelectedIndex=0;
        }
        else if(moved>=0 && path!=null){
            var hit=(Hit)rows[moved];
            Bind(hit,verified);
            // 屏外路径只用来识别选择。滚动到这一行时按离屏行的规则重新核验。
            hit.Leave();
            grid.SelectedItem=hit;
        }
        else if(!keep)grid.SelectedItem=path==null?null:onScreen.FirstOrDefault(h=>h.Full==path);
        Show("Empty",count==0);
        Selection();
        return false;
    }
    void RefreshCount(){
        // WPF 重置视图时会逐行定位选中对象。先解除远处的选择，再用 IList.IndexOf 直接恢复。
        if(grid.SelectedItems.Count==1 && grid.SelectedIndex>=512){
            var selected=Current;
            grid.UnselectAll();
            grid.RefreshRows();
            if(rows.Contains(selected))grid.SelectedItem=selected;
        }else grid.RefreshRows();
    }
    void SetCount(int count,object[] first=null){
        // 新查询的首屏已通过核验，才把旧行控件交给新版本。即使路径相同也要重算高亮。
        var previous=grid.ItemsSource as ResultRows;
        if(rows==null && first!=null && count>=ViewRows && first.Length>=ViewRows)grid.FirstPage();
        else if(count<ViewRows)grid.RestoreCells();
        if(rows==null && previous!=null && !grid.IsHitTestVisible && first!=null &&
            first.Length<=previous.Count && first.Length>=Math.Min(count,ViewRows)){
            rows=previous;
            rows.WheelRemainder=0;
            rows.WheelIdle.Reset();
            if(rows.Count!=count)rows.ClearBindings();
            else{
                rows.InvalidateOutside(0,first.Length,true);
                for(int i=0;i<first.Length;i++)((Hit)rows[i]).Leave();
            }
        }
        bool created=rows==null;
        if(created)rows=new ResultRows{Count=count};
        if(first!=null)for(int i=0;i<first.Length;i++)Bind((Hit)rows[i],first[i]);
        if(created){
            grid.ItemsSource=rows;
            var viewer=Viewer;
            if(viewer!=null && viewer.VerticalOffset>0)viewer.ScrollToTop();
        }else if(rows.Count!=count){
            rows.Count=count;
            RefreshCount();
            // 权限核验可能继续追加行，不能把旧范围的复制结果当成新范围的全选。
            if(allRows){selectionVersion++;Selection();}
        }
        grid.IsHitTestVisible=true;
        if(count>0 && grid.SelectedIndex<0)grid.SelectedIndex=0;
        Show("Empty",count==0);
        Schedule();
    }
    void ShowSort(bool preview=false){
        foreach(var c in grid.Columns){
            if(preview || c!=sortColumn)c.SortDirection=null;
            else c.SortDirection=sortDescending?ListSortDirection.Descending:ListSortDirection.Ascending;
        }
    }
    Task ToggleRelevance(){
        sortColumn=sortColumn==null?DateColumn:null;
        sortDescending=true;
        SaveSettings();
        return Update(false,true);
    }
    volatile bool legacySortedPage;
    sealed class OrderTiming {
        public double Sort,Tail;
        public int Checks,First;
        public object[] Page;
    }
    OrderTiming FirstOrder(DataGridColumn column,int count){
        if(legacySortedPage || (column!=DateColumn && column.SortMemberPath!="Bytes"))return null;
        return new OrderTiming{First=Math.Min(64,Math.Min(count,ViewRows))};
    }
    object[] OrderedPage(OrderTiming sorted,int count){
        var ready=sorted==null?null:sorted.Page;
        if(ready==null || ready.Length!=Math.Min(64,Math.Min(count,ViewRows)))return null;
        requested+=ready.Length;
        return ready;
    }
    async Task<int> OrderResults(int id,DataGridColumn column,bool descending,OrderTiming timing=null){
        if(matchedCount<2)return matchedCount;
        if(timing==null)timing=new OrderTiming();
        var request=Args(id,column.SortMemberPath+"\n"+(descending?"desc":"asc"));
#if !PORTABLE || ISOLATED_TEST
        long beginSort=Stopwatch.GetTimestamp();
#endif
        int count=await SortAndTrim(id,matchedCount,request,timing);
        if(id==version){
#if !PORTABLE || ISOLATED_TEST
            // 服务端排序和末行时间不含工作线程调度、连接、首屏读取和回到窗口的等待。
            sortRequestTime=(Stopwatch.GetTimestamp()-beginSort)*1000.0/Stopwatch.Frequency;
#endif
            orderTime=timing.Sort;tailTime=timing.Tail;tailChecks+=timing.Checks;
        }
        return count;
    }
    // 排序和末页复核之间无需等待窗口布局。后台只读版本号和会话，统计随本次查询一起返回。
    async Task<int> SortAndTrim(int id,int count,string request,OrderTiming timing){
        long started=Stopwatch.GetTimestamp();
        int batch=1;
        if(timing.First>0){
            // 日期和大小排序合并末页核验与首屏。旧版没有这个操作码，仍走独立请求。
            object[] result=null;
            try{result=await Request<object[]>(33,request+"\n"+timing.First,()=>id!=version).ConfigureAwait(false);}
            catch(IOException ex){
                if(ex.Message!="卷记录无效或日志已失效，请刷新")throw;
                legacySortedPage=true;
            }
            if(id!=version)return count;
            if(result!=null){
                var page=result.Length==3?result[2] as object[]:null;
                if(page==null || (page.Length!=0 && page.Length!=timing.First))
                    throw new InvalidDataException("排序首屏行数不一致");
                timing.Sort=Convert.ToDouble(result[0])/1000;
                timing.Tail=Convert.ToDouble(result[1])/1000;
                timing.Checks++;
                if(page.Length!=0){timing.Page=page;return count;}
                count--;batch=4;
            }
        }
        if(batch==1){
            await Request<bool>(8,request,()=>id!=version).ConfigureAwait(false);
            timing.Sort=(Stopwatch.GetTimestamp()-started)*1000.0/Stopwatch.Frequency;
        }
        // 排序同步索引时，核验期间被改写或移除的记录会集中在末尾。通常只核对最后一行。
        // 仅收起连续的失效项，属性未知但仍有路径的项目保留。前面的行号与服务完全一致。
        while(id==version && count>0){
            int n=Math.Min(count,batch);
            var tail=await Request<object[]>(7,Args(id,(count-n)+"\n"+n),()=>id!=version).ConfigureAwait(false);
            timing.Tail=(Stopwatch.GetTimestamp()-started)*1000.0/Stopwatch.Frequency-timing.Sort;
            if(id!=version)break;
            if(tail.Length!=n)throw new InvalidDataException("末页行数不一致");
            timing.Checks+=n;
            for(int i=n-1;i>=0;i--){
                if(tail[i]!=null)return count;
                count--;
            }
            batch=Math.Min(64,batch*4);
        }
        return count;
    }
    void ShowTotal(bool live){
        string total=String.Format((rebuilding.Length==0?"共":"已就绪卷中有")+" {0:N0} 项",rows.Count);
        if(live && summary!=null && summary.StartsWith(total+" "))return;
        summary=total+String.Format("    计数 {0:0.0} ms",countTime);
        Text("Status",summary);
    }
    Task ToggleSort(DataGridColumn column){
        bool descending=column.SortDirection==null ? column.SortMemberPath=="Date" : column.SortDirection==ListSortDirection.Ascending;
        if(rows==null && EmptySearch){
            sortColumn=column;sortDescending=descending;
            ShowSort();SaveSettings();
            return Task.CompletedTask;
        }
        return Sort(column,descending);
    }
    async Task Sort(DataGridColumn column,bool descending){
        if(liveUpdate!=null){
            var source=version;
            await liveUpdate;
            if(source!=version || !connected)return;
        }
        if(rows==null||sorting||copying||!connected||!grid.CanUserSortColumns)return;
        int id=version,count=rows.Count;
        bool retry=false;
        sorting=true;viewEpoch++;
        Text("Status","正在对 "+count.ToString("N0")+" 项排序…");
        try{
            // 屏外失效项在换列后可能出现在中间。按原词重查，避免先清空再预览旧顺序。
            if(matchedCount!=count){
                sortColumn=column;sortDescending=descending;SaveSettings();
                await RefreshResults();
                return;
            }
            var sorted=FirstOrder(column,count);
            count=await OrderResults(id,column,descending,sorted);
            if(id!=version)return;
            await ShowBatch(id,count,true,ready:OrderedPage(sorted,count));
            if(id!=version)return;
            // 重建列表时 WPF 会清空排序方向，必须在更新行后设置列头。
            sortColumn=column;sortDescending=descending;
            ShowSort();SaveSettings();
            ShowTotal(false);
        }catch(Exception ex){
            if(id==version){
                if(ExpiredView(ex)){
                    sortColumn=column;sortDescending=descending;SaveSettings();
                    retry=true;
                }else{
                    LocalDiagnostics.Error(DiagnosticEvent.Sort,ex);
                    connected=false;
                    Text("Status","排序失败，按 F5 刷新。"+ex.Message);
                }
            }
        }
        finally{sorting=false;resultIdle.Restart();Schedule();}
        if(retry && id==version)await Update(false,true);
    }
    public Search(){
        // 文本服务每次改动选区都要跨 COM 边界。将此 STA 的包装对象清理移至空闲时间，
        // 避免退格、选区替换时同步等待释放，不改变输入法和辅助功能。
        Thread.CurrentThread.DisableComObjectEagerCleanup();
        win=Service.LoadWindow("Search.xaml");
        Service.ApplyPalette(win,false);
        // 首页用同一图标的最大尺寸帧，避免在高 DPI 屏幕上放大标题栏的小图。
        Get<Image>("WelcomeIcon").Source=((BitmapFrame)win.Icon).Decoder.Frames.OrderByDescending(frame=>frame.PixelWidth).First();
        input=Get<TextBox>("Query");grid=Get<SearchGrid>("Files");
#if PORTABLE
        BindConversion();
#endif
        if(Application.Current!=null)Application.Current.Resources[typeof(ToolTip)]=win.Resources[typeof(ToolTip)];
        Service.EditMenu(win,input);
        grid.ContextMenu.Resources.MergedDictionaries.Add(win.Resources);
        SetupSplitter();
        SetupPreview();
        DrawSidebar();
        sortColumn=DateColumn;
        CommandManager.AddPreviewExecutedHandler(grid,ScrollToRow);
        grid.PreviewMouseWheel+=Wheel;
        grid.MouseEnter+=delegate{grid.RestoreCells();};
        grid.PreviewTouchDown+=delegate{grid.RestoreCells();};
        grid.PreviewGotKeyboardFocus+=delegate{grid.RestoreCells();};
        grid.PreviewMouseDown+=(s,e)=>{
            if(rows!=null && rows.WheelTarget.HasValue && !OnVerticalBar(e.OriginalSource))rows.WheelTarget=null;
        };
        grid.SelectionChanged+=delegate{
            if(!grid.IsHitTestVisible && grid.SelectedIndex>=0){grid.UnselectAll();return;}
            selectionVersion++;Selection();
        };
        grid.PreviewMouseLeftButtonDown+=(s,e)=>{
            if(allRows && ItemsControl.ContainerFromElement(grid,e.OriginalSource as DependencyObject) is DataGridRow)SelectEveryRow(false);
        };
        grid.PreviewKeyDown+=delegate(object sender,KeyEventArgs e){
            if(!grid.IsHitTestVisible){e.Handled=true;return;}
            if(rows!=null)rows.WheelTarget=null;
            if(allRows && (e.Key==Key.Up || e.Key==Key.Down || e.Key==Key.Home || e.Key==Key.End || e.Key==Key.Space))SelectEveryRow(false);
        };
        grid.LoadingRow+=(s,e)=>{realized.Add(e.Row);Schedule();};
        grid.UnloadingRow+=(s,e)=>{realized.Remove(e.Row);Schedule();};
        grid.AddHandler(ScrollViewer.ScrollChangedEvent,new ScrollChangedEventHandler((s,e)=>Schedule()));
        grid.SizeChanged+=delegate{Schedule();};
        grid.Sorting+=async(s,e)=>{e.Handled=true;await ToggleSort(e.Column);};
        grid.MouseDoubleClick+=(s,e)=>{if(e.ChangedButton==MouseButton.Left && ItemsControl.ContainerFromElement(grid,e.OriginalSource as DependencyObject) is DataGridRow)Act("Open");};
        grid.PreviewMouseRightButtonDown+=(s,e)=>{
            var row=ItemsControl.ContainerFromElement(grid,e.OriginalSource as DependencyObject) as DataGridRow;
            if(row!=null && !allRows && !row.IsSelected)grid.SelectedItem=row.Item;
            if(row!=null)e.Handled=true;
        };
        grid.ContextMenuOpening+=(s,e)=>{
            // 鼠标点在表头或空白区时，不对上一条选中结果执行操作。键盘唤起没有鼠标坐标。
            if(SelectionCount==0 || (e.CursorLeft>=0 && !(ItemsControl.ContainerFromElement(grid,e.OriginalSource as DependencyObject) is DataGridRow)))e.Handled=true;
        };
        foreach(string id in new[]{"Open","Folder","Copy"})
            Get<Button>(id).Click+=delegate{Act(id);};
        foreach(var entry in grid.ContextMenu.Items.OfType<MenuItem>()){
            string id=entry.Tag as string;
            if(id!=null)entry.Click+=delegate{Act(id);};
        }
        grid.ContextMenu.Opened+=delegate{UpdateFileMenu(true);};
        SetupSpace();
        Get<Button>("Saved").Click+=delegate{BuildMenu(true).IsOpen=true;};
        Get<ComboBox>("Category").SelectionChanged+=delegate{Run(false,true);};
        Get<Button>("Options").Click+=delegate{BuildMenu(false).IsOpen=true;};
        Get<Button>("Theme").Click+=delegate{ToggleTheme();};
        win.Activated+=delegate{timer.Interval=TimeSpan.FromMilliseconds(WatchMs);};
        win.Deactivated+=delegate{timer.Interval=TimeSpan.FromMilliseconds(1500);};
        timer.Tick+=async delegate{
            if(gate.CurrentCount!=0 && resultIdle.ElapsedMilliseconds>=450)grid.RestoreCells();
            if(gate.CurrentCount!=0 && !Scrolling && idleInput.ElapsedMilliseconds>=750 &&
                (!resultIdle.IsRunning || resultIdle.ElapsedMilliseconds>=750) && Marshal.AreComObjectsAvailableForCleanup())
                Marshal.CleanupUnusedObjectsInCurrentContext();
            await CheckChanges(true);
        };
        var examples=Get<StackPanel>("Examples");
        foreach(Button b in examples.Children)
            b.Click+=(s,e)=>{input.Text=(string)((Button)s).Tag;input.Focus();input.SelectAll();};
        Get<Button>("Clear").Click+=delegate{input.Clear();input.Focus();};
        Get<Button>("Refresh").Click+=delegate{Run(true);};
        input.TextChanged+=delegate{if(!navigating){historyIndex=-1;draft=null;}lastRecorded=null;openingEmpty=false;idleInput.Restart();typed=Update(false,false);};
        win.PreviewKeyDown+=(s,e)=>{
            if(Get<ComboBox>("Category").IsDropDownOpen)return;
            bool ctrl=(Keyboard.Modifiers & ModifierKeys.Control)!=0;
            var key=e.Key==Key.System?e.SystemKey:e.Key;
            var copy=CopyShortcut(key,Keyboard.Modifiers);
            if(input.IsKeyboardFocused && Keyboard.Modifiers==ModifierKeys.Alt && (key==Key.Up || key==Key.Down))BrowseHistory(key==Key.Up?1:-1);
            else if(ctrl && e.Key==Key.A && grid.IsKeyboardFocusWithin && rows!=null)SelectEveryRow(true);
            else if(e.Key==Key.Escape && !input.IsKeyboardFocused && SelectionCount>1){
                SelectEveryRow(false);grid.UnselectAll();grid.SelectedIndex=0;
            }
            else if(ctrl && e.Key==Key.D)Favorite();
            else if(grid.IsKeyboardFocusWithin && Keyboard.Modifiers==ModifierKeys.None && key==Key.F2)Act("Rename");
            else if(grid.IsKeyboardFocusWithin && Keyboard.Modifiers==ModifierKeys.None && key==Key.Delete)Act("Recycle");
            else if(grid.IsKeyboardFocusWithin && Keyboard.Modifiers==ModifierKeys.Alt && key==Key.Enter)Act("Properties");
            else if(grid.IsKeyboardFocusWithin && Keyboard.Modifiers==ModifierKeys.Control && key==Key.X)Act("Cut");
            else if(grid.IsKeyboardFocusWithin && Keyboard.Modifiers==ModifierKeys.Control && key==Key.V)Act("Paste");
            else if(grid.IsKeyboardFocusWithin && copy!=null)Act(copy);
            else if(e.Key==Key.Escape){input.Clear();input.Focus();}
            else if(e.Key==Key.F5) Run(true);
            else if(ctrl && (e.Key==Key.L || e.Key==Key.F)){input.Focus();input.SelectAll();}
            else if(e.Key==Key.Down && input.IsKeyboardFocused && Current!=null){grid.RestoreCells();grid.UpdateLayout();grid.Focus();grid.CurrentCell=new DataGridCellInfo(Current,grid.Columns[0]);}
            else if(e.Key==Key.Enter && input.IsKeyboardFocused){if(ctrl)Act("Folder");else {Remember();Run(false,true);}}
            else if(e.Key==Key.Enter && grid.IsKeyboardFocusWithin)Act(ctrl?"Folder":"Open");
            else return;
            e.Handled=true;
        };
        win.SourceInitialized+=delegate{if(useHotkey)Hotkey(true,false);};
        inputPriority.Tick+=delegate{RestoreInputPriority();};
        win.IsVisibleChanged+=delegate{if(!win.IsVisible)RestoreInputPriority();};
        win.Closed+=delegate{closed=true;timer.Stop();RestoreInputPriority();version++;ClearPreview();};
        Text("Selected","双击打开，右键查看更多操作");
        Get<StackPanel>("Actions").IsEnabled=false;
    }
    // 前台只保留一个管道工作线程。超时的旧调用还在占用它时，新查询仍可使用原线程池。
    static class QueryWorker {
        static readonly object sync=new object();
        static Task current;
        static Thread worker;
        public static Task<T> Submit<T>(bool foreground,Func<T> call){
            if(!foreground)return Task.Run(call);
            lock(sync){
                if(current!=null)return Task.Run(call);
                if(worker==null){
                    try{
                        var start=new Thread(Run){IsBackground=true,Name="ZZSearch-Pipe",Priority=ThreadPriority.AboveNormal};
                        // 线程本身不保留首个查询的执行上下文，每个任务单独捕获。
                        if(ExecutionContext.IsFlowSuppressed())start.Start();
                        else using(ExecutionContext.SuppressFlow())start.Start();
                        worker=start;
                    }catch(Exception ex){
                        if(!(ex is ThreadStartException || ex is System.Security.SecurityException ||
                            ex is OutOfMemoryException || ex is System.Threading.ThreadStateException))throw;
                        LocalDiagnostics.Error(DiagnosticEvent.WorkerFallback,ex);
                        return Task.Run(call);
                    }
                }
                // 由发起方创建任务，以便按每次调用的执行上下文运行。
                var task=new Task<T>(call,TaskCreationOptions.DenyChildAttach);
                current=task;
                Monitor.Pulse(sync);
                return task;
            }
        }
        static void Run(){
            while(true){
                Task next;
                lock(sync){
                    while(current==null){
                        if(!Monitor.Wait(sync,30000) && current==null){worker=null;return;}
                    }
                    next=current;
                }
                next.RunSynchronously(TaskScheduler.Default);
                lock(sync)current=null;
            }
        }
    }
    // 服务忙碌时允许后续查询重试，避免窗口一直等候同一请求。
    static async Task<T> Request<T>(byte op,string q,Func<bool> stale=null){
        var probe=new LocalDiagnostics.PipeProbe();
        probe.Start();
#if !PORTABLE || ISOLATED_TEST
        var calls=Volatile.Read(ref pipeTimings);
        var work=calls==null?QueryWorker.Submit(stale!=null,()=>Service.Call<T>(op,q,null,stale,ref probe)):MeasureCall<T>(op,q,calls,stale);
#else
        var work=QueryWorker.Submit(stale!=null,()=>Service.Call<T>(op,q,null,stale,ref probe));
#endif
        using(var timeout=new CancellationTokenSource()){
            try{
                if(await Task.WhenAny(work,Task.Delay(30000,timeout.Token)).ConfigureAwait(false)!=work)
                    throw new TimeoutException("索引服务未在 30 秒内响应。");
                timeout.Cancel();
                var result=await work;
                probe.Completed(op);
                return result;
            }catch(Exception ex){
                probe.Failed(op,ex);
                throw;
            }
        }
    }
    const int PreviewInterval=140;
    // 首屏交给窗口后，在两次进度更新之间连续取批。后台只读查询版本和加载标记。
    async Task<int[]> ContinueCount(int id,Stopwatch clock,double deadline){
        string args=Args(id,"");
        int total=0;
        while(true){
            var batch=await Request<int[]>(6,args,()=>id!=version).ConfigureAwait(false);
            total+=batch[2];
            if(batch[1]!=0 || version!=id || Volatile.Read(ref loading) || clock.Elapsed.TotalMilliseconds>=deadline){
                batch[2]=total;
                return batch;
            }
        }
    }
    [DllImport("kernel32",CharSet=CharSet.Unicode)] static extern uint GetFileAttributesW(string path);
    void Act(string action){
        if(fileActionActive || !grid.IsHitTestVisible)return;
        if(action=="Copy" || action=="CopyName" || action=="CopyFiles" || action=="Cut"){CopySelection(action);return;}
        if(SelectionCount!=1)return;
        var item=Current;if(item==null||item.Full==null)return;
        string path=item.Full;
        fileActionActive=true;
        try{
            if(action=="Rename" || action=="Recycle" || action=="Paste"){
                if(copying || sorting || (action=="Paste" && !item.IsFolder))return;
                if(item.IsFolder!=Directory.Exists(path))throw new IOException("项目类型已变更或无法访问，请刷新。");
                bool changed=action=="Rename"?FileActions.RenameDialog(win,path):
                    action=="Recycle"?FileActions.Recycle(win,path):FileActions.Paste(win,path);
                if(changed)Run(true,true);
                return;
            }
            if(action=="Properties"){FileActions.ShowProperties(win,path);return;}
            if(action=="OpenWith"){FileActions.OpenWith(win,path);return;}
            if(action!="Folder" && action!="Open")return;
            Remember();
            if(GetFileAttributesW(@"\\?\"+item.Full)==UInt32.MaxValue)throw new IOException("项目已移动或无法访问，请刷新。");
            if(action=="Folder")Process.Start(Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.Windows),"explorer.exe"),"/select,\""+item.Full+"\"");
            else {
                Process.Start(new ProcessStartInfo(item.Full){UseShellExecute=true});
                if(preferRecent){
                    int opens;frequency.TryGetValue(item.Full,out opens);
                    frequency[item.Full]=opens+1;
                    recent.Remove(item.Full);recent.Insert(0,item.Full);
                    if(recent.Count>32){frequency.Remove(recent[32]);recent.RemoveAt(32);}
                }
            }
        }catch(Exception ex){FileActions.Report(action,ex);Dialogs.Info(ex.Message,"文件操作失败",win);}
        finally{fileActionActive=false;}
    }
    readonly Stopwatch recheckInterval=new Stopwatch();
    int completedChecks;
    long checkTicks;
    int rechecking;
    // 只在实际完成大范围搜索后触发。分批核验让出管道，收到托盘、关闭或长时间没有新查询就停止。
    void RecheckAccess(){
        if(preparing || (recheckInterval.IsRunning && recheckInterval.ElapsedMilliseconds<8000) ||
            Interlocked.CompareExchange(ref rechecking,1,0)!=0)return;
        recheckInterval.Restart();
        RecheckBatches(Args(0,"recheck"));
    }
    async void RecheckBatches(string request){
        var elapsed=Stopwatch.StartNew();
        long last=0;
        try{
            while(elapsed.ElapsedMilliseconds<20000){
                // 以请求开始时间为准。慢批已占用整个间隔时仍短暂让出管道，
                // 避免核验耗时和固定休眠叠加，导致权限到期前来不及完成。
                await Task.Delay((int)Math.Max(1,16-(elapsed.ElapsedMilliseconds-last))).ConfigureAwait(false);
                // 查询从计数到排序、取页共用同一入口。等它结束后立即交还入口，
                // 不在复核期间阻塞输入。如果队列里已有新查询，再让行一次，限制总等待。
                long until=elapsed.ElapsedMilliseconds+80;
                for(int i=0;i<2 && gate.CurrentCount==0;i++){
                    long remaining=until-elapsed.ElapsedMilliseconds;
                    if(remaining<=0 || !await gate.WaitAsync((int)remaining).ConfigureAwait(false))break;
                    gate.Release();
                }
                if(Volatile.Read(ref inTray) || Volatile.Read(ref closed) || Volatile.Read(ref preparing))return;
                // 旧版服务返回三项预热进度，不继续提交新协议的请求。
                last=elapsed.ElapsedMilliseconds;
                long start=Stopwatch.GetTimestamp();
                var result=await Request<int[]>(9,request).ConfigureAwait(false);
                Interlocked.Add(ref checkTicks,Stopwatch.GetTimestamp()-start);
                Interlocked.Increment(ref completedChecks);
                if(result.Length!=1 || result[0]!=0)return;
            }
        }catch(Exception ex){
            // 仅跳过本轮提前核验。普通查询仍会在原期限到达时丢弃旧记录。
            LocalDiagnostics.Error(DiagnosticEvent.Recheck,ex);
        }finally{Interlocked.Exchange(ref rechecking,0);}
    }
    // 小批次退让给前台。准备期间输入也可以得到已确认的结果。
    async Task Prepare(){
        if(preparing || !connected || rebuilding.Length>0)return;
        preparing=true;
        // 优先处理刚连接时已经到达的输入，不让整批后台权限请求排在首屏前面。
        var display=Stopwatch.StartNew();
        try{
            await Task.Yield();
            while(!closed && !inTray && rebuilding.Length==0){
                // 仅在刚打开的空窗口提前预热。输入或清空文字后仍留出换词时间。
                bool early=idleInput.ElapsedMilliseconds<250;
                if(gate.CurrentCount==0 || loading || sorting || (early && (!openingEmpty || !EmptySearch))){
                    await Task.Delay(40);continue;
                }
                var part=await Request<int[]>(9,Args(0,early?"short":""));
                if(part[0]!=0){
                    var drives=await Request<object[][]>(0,"progress");
                    // 已进入补查时由轮询统一接收完成状态，避免预热先消耗掉最后一次状态变化。
                    if(rebuilding.Length==0)ShowVolumes(drives);
                    return;
                }
                if(display.ElapsedMilliseconds>200){
                    Text("IndexStatus","后台核验 "+(100.0*part[1]/Math.Max(1,part[2])).ToString("0.0")+"%    "+volumeStatus);
                    display.Restart();
                }
            }
        }catch(Exception ex){
            LocalDiagnostics.Error(DiagnosticEvent.Prepare,ex);
            Text("IndexStatus","后台准备中断，按 F5 重试");
            Get<TextBlock>("IndexStatus").ToolTip=ex.Message;
            throw;
        }finally{preparing=false;}
    }
    void ShowVolumes(object[][] drives,bool manual=false){
        LocalDiagnostics.Volumes(drives,manual);
        var letters=drives.Select(x=>Convert.ToString(x[0]).TrimEnd('\\')+"\\").Distinct().OrderBy(x=>x).ToArray();
        if(!drivesShown.SequenceEqual(letters)){
            drivesShown=letters;
            DrawSidebar();
        }
        volumeRows=drives;statusAt=DateTime.Now;
        rebuilding=String.Join("  ",drives.Where(IsBuilding).Select(x=>x[0].ToString()));
        string info=rebuilding.Length==0?String.Join("  ",drives.Select(x=>x[0].ToString())):"正在重建 "+rebuilding+"，结果尚不完整";
        string unavailable=String.Join("  ",drives.Where(x=>Convert.ToString(x[3]).Contains("卷不可用")).Select(x=>x[0].ToString()));
        if(drives.Any(x=>Convert.ToString(x[3])=="正在核查缓存"))
            info="正在核查 "+rebuilding+"，结果尚不完整";
        if(unavailable.Length>0){
            info+="    "+unavailable+" 不可用，按 F5 重试";
        }
        if(drives.Any(x=>Convert.ToString(x[3]).Contains("监听不可用"))){
            info+="    监听中断，等待重试";
        }
        else if(drives.Any(x=>Convert.ToString(x[3]).Contains("按 F5 重新索引")))info+="    目录扫描 · 按 F5 重新索引";
        else if(drives.Any(x=>Convert.ToString(x[3]).Contains("实时监听")))info+="    实时监听";
#if PORTABLE
        if(Service.Scanning)info="目录扫描 · "+info;
#endif
        volumeStatus=info+"    已索引 "+drives.Sum(x=>Convert.ToInt64(x[1])).ToString("N0")+" 条路径";
        Text("IndexStatus",volumeStatus);
        Get<TextBlock>("IndexStatus").ToolTip=String.Join("\n",drives.Select(x=>String.Join("  ",x)));
    }
    async void StartPrepare(){
        try{await Prepare();}
        catch(Exception ex){Get<TextBlock>("IndexStatus").ToolTip=ex.Message;}
    }
    async void Run(bool force,bool immediate=false){
        if(force && (detection==null || detection.IsCompleted))detection=DetectLocations();
        await Update(force,immediate);
    }
    // 窗口还要处理最后一次输入和首屏布局。只在短交互期间提高本线程一级，空闲即恢复。
    readonly System.Windows.Threading.DispatcherTimer inputPriority=new System.Windows.Threading.DispatcherTimer(
        System.Windows.Threading.DispatcherPriority.Normal){Interval=TimeSpan.FromMilliseconds(120)};
    void PrioritizeInput(){
        if(!inputPriority.IsEnabled){
            try{
                if(Thread.CurrentThread.Priority!=ThreadPriority.Normal)return;
                Thread.CurrentThread.Priority=ThreadPriority.AboveNormal;
            }catch(Exception ex){
                if(!(ex is System.Security.SecurityException || ex is System.Threading.ThreadStateException))throw;
                LocalDiagnostics.Error(DiagnosticEvent.PriorityFallback,ex);return;
            }
        }else inputPriority.Stop();
        inputPriority.Start();
    }
    void RestoreInputPriority(){
        if(!inputPriority.IsEnabled)return;
        inputPriority.Stop();
        if(Thread.CurrentThread.Priority==ThreadPriority.AboveNormal)
            Thread.CurrentThread.Priority=ThreadPriority.Normal;
    }
    async Task Update(bool force,bool immediate,bool live=false){
        if(inTray || closed)return;
        var inputTimer=Stopwatch.StartNew();
        if(!live && !force)PrioritizeInput();
        int id=++version;
        if(waitingSort!=null)waitingSort.TrySetResult(true);
        string q=input.Text.Trim();
        refresh|=force;resetCache|=force;
        requested=cacheHits=checkedFiles=tailChecks=0;
        if(!live){
            nextCheck=0;
            SelectEveryRow(false);
            onScreen.Clear();
            Show("Hint",input.Text.Length==0);Show("Clear",input.Text.Length!=0);
            viewEpoch++;rows=null;summary=null;
            // 连续切盘和增删关键词时保留已布局的首屏，立刻撤销选择和交互，禁止操作旧版本文件。
            var previous=grid.ItemsSource as ResultRows;
            bool reuse=previous!=null && previous.Count>0 && !force && !EmptySearch &&
                !previous.WheelTarget.HasValue && Viewer!=null && Viewer.VerticalOffset==0;
            if(reuse){
                // 同时拦截鼠标、键盘和程序化选中。避免反复更改每个单元格的启用状态和辅助功能通知。
                grid.IsHitTestVisible=false;
                grid.UnselectAll();
            }else{
                if(!force && EmptySearch)grid.RefreshRows(detach:true);
                else grid.ItemsSource=null;
                grid.IsHitTestVisible=true;
            }
            ShowSort();
            Show("Examples",false);Show("Empty",!reuse);
            Text("Message",connected?"正在搜索…":"正在连接索引服务…");
            Text("Status","正在查询");Get<TextBlock>("Status").ToolTip=null;
        }
        // 合并当前调用栈内的变化，尽早发起异步查询，让服务计算与输入框布局重叠。
        if(!immediate && !force && !EmptySearch)
            await System.Windows.Threading.Dispatcher.Yield(System.Windows.Threading.DispatcherPriority.Normal);
        if(id!=version)return;
        double queued=inputTimer.Elapsed.TotalMilliseconds;
        await gate.WaitAsync();
        try{
            if(id!=version)return;
            gateTime=inputTimer.Elapsed.TotalMilliseconds-queued;
            orderTime=tailTime=0;
#if !PORTABLE || ISOLATED_TEST
            previewReadTime=sortRequestTime=0;
#endif
            if(!connected || refresh){
                byte op=refresh?(byte)1:(byte)0;
                Task<object[][]> initial=null;
#if PORTABLE
                initial=Interlocked.Exchange(ref startupVolumes,null);
#endif
                var drives=op==0 && initial!=null?await initial:await Request<object[][]>(op,op==0?"progress":"");
                if(id!=version)return;
                connected=true;refresh=false;
                ShowVolumes(drives);
#if PORTABLE
                if(rebuilding.Length>0)resetCache=false;
#endif
                if(force && q.Length!=0)StartPrepare();
            }
            if(EmptySearch){
                grid.CanUserSortColumns=true;
                Text("Message","输入文件名或路径，或选择下方的快捷搜索");Show("Examples",true);Text("Status","就绪");return;
            }
            firstDetails=0;previewed=false;
            var sw=queryTime=Stopwatch.StartNew();
            if(!live)grid.CanUserSortColumns=false;
            if(resetCache && !force)StartPrepare();
            if(Locations.Apps.Contains(location) && detection!=null){
                await detection;
                if(id!=version)return;
            }
            // 手动保存的位置可能已迁移。切换或刷新时核对一次，连续输入不重复访问磁盘。
            string folder;
            if(!overrides.TryGetValue(location,out folder) && !Locations.Apps.Contains(location))folder=location;
            if(folder!=null && folder.Length>3 && folder!=verifiedFolder){
                bool exists=await Task.Run(()=>Directory.Exists(folder));
                if(id!=version)return;
                if(!exists)throw new IOException("查询条件中的目录已移动或不可访问，请重新指定。");
                verifiedFolder=folder;
            }
            int[] result=null;
            try{result=await Request<int[]>(5,Args(id,SearchRequest(q)),()=>id!=version);}
            catch(IOException error){
                if(id!=version)return;
                if(location=="" || legacyLocations || !error.Message.StartsWith("trailing characters",StringComparison.Ordinal))throw;
                legacyLocations=true;
            }
            if(result==null)result=await Request<int[]>(5,Args(id,SearchRequest(q)),()=>id!=version);
            hasQuery=true;
            if(id!=version)return;
            resetCache=false;
            firstBatch=sw.Elapsed.TotalMilliseconds;
            // 短查询直接展示排好序的首屏。长查询在核验期间按原有批次节奏预览可访问行。
            double updated=sortColumn==null?-PreviewInterval:0;
            bool retryFirst=!live;
            while(id==version){
                if(result.Length==4 && result[3]==1){
                    SetCount(0);
                    Text("Message","正在等待所有卷就绪，随后执行实时筛选");
                    Text("Status","等待索引");
                    return;
                }
                bool done=result[1]!=0;
                checkedFiles+=result[2];
                if(!live && !done && result[0]==0 && sw.ElapsedMilliseconds>=200)
                    Text("Status",String.Format("正在筛选，已检查 {0:N0} 项…",checkedFiles));
                if(!live && !done && result[0]>0 &&
                    (sw.Elapsed.TotalMilliseconds-updated>=PreviewInterval || (rows==null && result[0]>=ViewRows))){
                    if(rows==null && sortColumn!=null)ShowSort(true);
                    await ShowBatch(id,result[0],preview:true);if(id!=version)return;
                    updated=sw.Elapsed.TotalMilliseconds;
                    Text("Status",String.Format("已确认 {0:N0} 项，",result[0])+
                        (sortColumn==null?"正在核验访问权限…":"预览中，核验完成后按"+sortColumn.Header+"排序…"));
                }
                if(done){
                    countTime=sw.Elapsed.TotalMilliseconds;
                    // 百万项也先取已核验的首屏。时间和大小排序能复用序号表，无需固定等待输入停下。
                    object[] preview=null;
                    if(!live && sortColumn!=null && result[0]>=100000 && rows==null){
                        ShowSort(true);
                        if(sortColumn==DateColumn || sortColumn.SortMemberPath=="Bytes"){
#if !PORTABLE || ISOLATED_TEST
                            double beforePreview=sw.Elapsed.TotalMilliseconds;
#endif
                            preview=await ReadFirst(id,result[0],false,false);
#if !PORTABLE || ISOLATED_TEST
                            if(id==version)previewReadTime=sw.Elapsed.TotalMilliseconds-beforePreview;
#endif
                        }
                        else await ShowBatch(id,result[0]);
                        if(id!=version)return;
                    }
                    previewed=!live && (rows!=null || preview!=null) && sortColumn!=null;
                    if(previewed){
                        int remaining=80-(int)Math.Min(80,inputTimer.ElapsedMilliseconds);
                        if(!immediate && !force && result[0]>=100000 && remaining>0 &&
                            sortColumn!=DateColumn && sortColumn.SortMemberPath!="Bytes"){
                            Text("Status","预览中，稍后按"+sortColumn.Header+"排序…");
                            waitingSort=new TaskCompletionSource<bool>(TaskCreationOptions.RunContinuationsAsynchronously);
                            try{await Task.WhenAny(waitingSort.Task,Task.Delay(remaining));}
                            finally{waitingSort=null;}
                            if(id!=version)return;
                        }
                        // 预览切换到全量排序时，丢弃旧行号的在途请求，原位替换当前屏。
                        viewEpoch++;
                    }
                    var finish=FinishResults(id,result[0],live,retryFirst,preview);
                    if(previewed)await HoldRows(finish);
                    bool retry=await finish;
                    if(id!=version)return;
                    if(retry){
                        retryFirst=false;
                        result=await Request<int[]>(5,Args(id,SearchRequest(q)),()=>id!=version);
                        continue;
                    }
                    ShowSort();
                    ShowTotal(live);
                    if(!live && matchedCount>=100000)RecheckAccess();
                    statusTime=inputTimer.Elapsed.TotalMilliseconds;
                    if(statusTime>=1500)LocalDiagnostics.Error(DiagnosticEvent.SlowSearch,null,live?1:0,
                        (long)statusTime,(long)gateTime,(long)countTime,(long)orderTime);
                    Text("Message",rebuilding.Length==0?"没有匹配项，可在「选项 → 索引状态与修复」检查文件":"当前结果尚不完整，正在等待 "+rebuilding);
                    grid.CanUserSortColumns=true;
                    Get<TextBlock>("Status").ToolTip=String.Format("首批 {0:0.0} ms，本次核验 {1:N0} 项",firstBatch,checkedFiles);
                    break;
                }
                // 首屏未就绪时逐批返回。实时重查保留旧视口，完成后一次替换。
                double deadline=live?Double.PositiveInfinity:rows==null?0:updated+PreviewInterval;
                result=await ContinueCount(id,sw,deadline);
            }
        }catch(Exception ex){
            if(id!=version)return;
            if(rows==null){grid.ItemsSource=null;grid.IsHitTestVisible=true;}
            grid.CanUserSortColumns=true;
            if(ex.Message.StartsWith("正则表达式",StringComparison.Ordinal) || ex.Message.StartsWith("查询分组",StringComparison.Ordinal) || ex.Message.StartsWith("查询条件",StringComparison.Ordinal)){
                Show("Empty",true);Text("Message",ex.Message);
                Text("Status","请修改查询条件");
                return;
            }
            LocalDiagnostics.Error(DiagnosticEvent.Query,ex);
            connected=false;Text("IndexStatus","按 F5 重试");
            Show("Empty",grid.Items.Count==0);
            Text("Message",ex.Message);
            Text("Status",live?"自动更新中断，当前为上次结果":grid.Items.Count==0?"查询失败":"加载中断，已显示 "+grid.Items.Count+" 项");
            Get<TextBlock>("Status").ToolTip=ex.Message;
        }finally{
            gate.Release();
            if(!live && id==version)resultIdle.Restart();
        }
    }
    [STAThread] public static int Main(string[] args){
        // 搜索窗口以静态文本为主，使用软件渲染省去常驻的图形设备资源。
        bool software=!args.Contains("--default-rendering");
#if !PORTABLE || ISOLATED_TEST
        bool cold=args.Contains("--cold");
        bool firstOnly=cold||args.Contains("--first");
        bool benchmark=firstOnly||args.Contains("--bench");
#endif
#if !PORTABLE
        if(!args.Contains("--test") && !benchmark){
            try{return SearchInstance.Run(delegate{
                if(software)RenderOptions.ProcessRenderMode=RenderMode.SoftwareOnly;
                return OpenWindow();
            },kind:DiagnosticEvent.Window);}
            catch(Exception e){
                LocalDiagnostics.StartupFailure(DiagnosticEvent.Window,e);
                Dialogs.Info(e.Message,"ZZ Search");
                return 1;
            }
        }
#endif
        if(software)RenderOptions.ProcessRenderMode=RenderMode.SoftwareOnly;
#if PORTABLE
        if((args.Contains("--space") || args.Contains("--space-local")) && !args.Contains("--self-test"))return OpenSpaceWindow();
        if(!Service.UsingService && !args.Contains("--space-check"))
            startupVolumes=Request<object[][]>(0,"progress");
        if(!args.Contains("--self-test"))return OpenWindow();
#endif
        var app=new Application();
        var ui=new Search();
#if ISOLATED_TEST
        if(args.Contains("--with-diagnostics"))LocalDiagnostics.WindowReady(ui.Activity);
#endif
#if !PORTABLE || ISOLATED_TEST
        if(args.Contains("--preview-check"))return ui.CheckPreview(app);
        if(args.Contains("--space-check"))return new SpaceWindow(ui).Check(app);
#endif
#if PORTABLE && !ISOLATED_TEST
        return ui.TestPortable(app);
#else
#if ISOLATED_TEST
        if(!args.Contains("--window-check"))return ui.TestPortable(app);
#endif
        var initialPriority=Thread.CurrentThread.Priority;
        // 后台自检只在内存中布局控件树，不显示窗口或抢占输入焦点。
        app.ShutdownMode=ShutdownMode.OnExplicitShutdown;
        var root=(FrameworkElement)ui.win.Content;
        ui.win.Content=null;
        root.Resources.MergedDictionaries.Add(ui.win.Resources);
        Action layout=delegate{
            root.Measure(new Size(1064,610));
            root.Arrange(new Rect(0,0,1064,610));
            root.UpdateLayout();
        };
        Func<Task> syncChanges=async delegate{
#if ISOLATED_TEST
            // 普通扫描的强制刷新会重新扫描整卷。增删单个样本时只收取已排队的目录通知。
            if(Service.Scanning){
                await Request<object[][]>(0,"progress");
                await Task.Delay(20);
                await Request<object[][]>(0,"progress");
                return;
            }
#endif
            await Request<object[][]>(1,"");
        };
        Func<Task> checkLast=async delegate{
            // 脱离窗口的控件没有系统绘制循环，必须显式驱动滚动和布局。
            layout();
            int last=ui.grid.Items.Count-1;
            if(last<0)throw new Exception("无可校验的末行");
            ui.grid.ScrollIntoView(ui.grid.Items[last]);
            await Task.Delay(80);layout();
            var viewer=ui.grid.Template.FindName("DG_ScrollViewer",ui.grid) as ScrollViewer;
            if(viewer!=null){
                viewer.ScrollToEnd();layout();await Task.Delay(80);layout();
            }
            var actual=ui.grid.ItemContainerGenerator.ContainerFromIndex(last) as DataGridRow;
            if(actual==null || actual.Item!=ui.grid.Items[last])
                throw new Exception("末行校验失败 "+last+" "+ui.grid.ItemContainerGenerator.Status);
        };
        Func<Task> waitRows=async delegate{
            for(int i=0;i<60;i++){
                layout();await Task.Delay(20);layout();
                var shown=ui.Visible();
                if(i>=2 && shown.Count>0 && !ui.rows.WheelTarget.HasValue && shown.All(h=>h.Ready && h.Full!=null))return;
            }
            var visible=ui.Visible();
            throw new Exception("视口读取失败 count="+ui.grid.Items.Count+" offset="+ui.Viewer.VerticalOffset+" visible="+visible.Count+
                " unready="+visible.Count(h=>!h.Ready)+" unavailable="+visible.Count(h=>h.Ready && h.Full==null)+" requests="+ui.requested+" "+
                ui.Get<TextBlock>("IndexStatus").Text+" "+ui.Get<TextBlock>("IndexStatus").ToolTip);
        };
        Func<string,Task> search=async word=>{
            bool changed=ui.input.Text!=word;
            ui.input.Text=word;
            var query=changed?ui.typed:ui.Update(false,true);
            // 计数进行时也驱动布局，验证首屏能在长查询结束前收到详情。
            while(!query.IsCompleted){
                layout();await Task.WhenAny(query,Task.Delay(10));
            }
            await query;
            if(!ui.connected)throw new Exception(ui.Get<TextBlock>("Message").Text);
            if(ui.grid.Items.Count>0){
                await waitRows();
                if(ui.Visible()[0].Index!=0)throw new Exception("换词后没有返回首行 "+word+" index="+ui.Visible()[0].Index);
            }
        };
        app.Startup+=async delegate{
            try{
                layout();await Task.Delay(100);
                var connection=Stopwatch.StartNew();
                await ui.Update(false,true);connection.Stop();
                if(!ui.connected)throw new Exception("初始连接："+ui.Get<TextBlock>("Message").Text);
                // 目录补扫会增加历史文件及硬链接，等它完成再比较两次查询的总数。
#if ISOLATED_TEST
                bool waitForCatalog=!benchmark;
#else
                bool waitForCatalog=args.Contains("--input-check") || args.Contains("--repeat-check");
#endif
                var catalog=Stopwatch.StartNew();
                while(waitForCatalog && (ui.rebuilding.Length!=0 || ui.volumeRows.Any(v=>!v[3].ToString().EndsWith("待核查 0")))){
                    if(catalog.Elapsed.TotalMinutes>5)throw new TimeoutException("等待测试卷完成目录核查超时");
                    await Task.Delay(250);
                    ui.ShowVolumes(await Request<object[][]>(0,"progress"));
                }
                if(args.Contains("--repeat-check")){
                    using(var report=new StreamWriter("RepeatCheck.log",false,Encoding.UTF8)){
                        report.AutoFlush=true;
                        await CheckRepeatedCounts(report);
                    }
                    app.Shutdown(0);return;
                }
                if(args.Contains("--input-check")){
                    // 仅创建隐藏的原生窗口，覆盖真实布局和辅助功能通知，不显示或抢焦点。
                    // 侧栏切换会尝试聚焦搜索框。禁止测试窗口激活或接收真实键盘输入。
                    ui.input.Focusable=false;
                    var options=new HwndSourceParameters("ZZSearchInputTest",1064,610){
                        WindowStyle=unchecked((int)0x80000000),ExtendedWindowStyle=0x08000000
                    };
                    using(var source=args.Contains("--native-input")?new HwndSource(options):null)
                    using(var report=new StreamWriter("InputCheck.log",false,Encoding.UTF8)){
                        if(source!=null){source.RootVisual=root;layout();}
                        report.AutoFlush=true;
                        await ui.CheckInput(report,layout);
                    }
                    app.Shutdown(0);return;
                }
#if ISOLATED_TEST
                if(args.Contains("--location-stress")){
                    if(Service.UsingService)throw new Exception("位置压测仅支持隔离的本地索引");
                    using(var report=new StreamWriter("LocationStress.log",false,Encoding.UTF8)){
                        report.AutoFlush=true;
                        report.WriteLine("index="+(Service.Scanning?"scan":"fast"));
                        await ui.LocationStress(report,layout,waitRows,checkLast);
                    }
                    app.Shutdown(0);return;
                }
#endif
                using(var log=new StreamWriter(cold?"Cold.txt":firstOnly?"First.txt":benchmark?"Timings.txt":"Checks.txt",false,Encoding.UTF8)){
                    log.AutoFlush=true;
                    Action<string> record=word=>log.WriteLine(word+" "+ui.summary+" status_ms="+ui.statusTime.ToString("0.0")+" first_ms="+ui.firstBatch.ToString("0.0")+" first_details_ms="+ui.firstDetails.ToString("0.0")+" checked="+ui.checkedFiles+" details="+ui.requested+" cache="+ui.cacheHits+" visible="+ui.Visible().Count+" tail_checks="+ui.tailChecks);
                    if(args.Contains("--sidebar-check")){
                        await ui.CheckSidebar(root,layout,search,waitRows);
                        log.WriteLine("sidebar passed legacy="+ui.legacyLocations);
                        app.Shutdown(0);return;
                    }
                    if(benchmark){
                        var prep=Stopwatch.StartNew();
                        // 冷启动模拟窗口连通后立即输入，正常基准等待权限准备就绪。
                        if(cold)ui.StartPrepare();else await ui.Prepare();
                        log.WriteLine("connect_ms="+connection.Elapsed.TotalMilliseconds.ToString("0.0")+" "+
                            (cold?"prepare_wait=0":"prepare_ms="+prep.Elapsed.TotalMilliseconds.ToString("0.0"))+" "+ui.volumeStatus);
                        foreach(string word in firstOnly?new[]{"5"}:new[]{"5","52","53","2026"}){
                            for(int n=0;n<(firstOnly?1:6);n++){
                                await search(word);record(word);
                                // 有预览时会显示两屏不同的文件，每次只能读取一屏。
                                int screens=ui.previewed?2:1;
                                if(ui.requested!=screens*ui.Visible().Count || ui.requested==0)throw new Exception("视口读取超量");
                                if(word=="5" && n==0 && ui.checkedFiles>20000 && ui.firstDetails>=ui.countTime)throw new Exception("首屏详情未返回");
                            }
                            if(!firstOnly){await checkLast();await waitRows();record(word+"-last");}
                        }
                    }else{
                        var synthetic=new Hit(0);synthetic.Load(@"C:\"+new string('t',245)+@"\2026\52-long-name.pdf",-1,Int64.MaxValue);
                        if(synthetic.Name!="52-long-name.pdf" || synthetic.Modified!="—" || synthetic.Size!="—")throw new Exception("异常属性降级失败");
                        ui.input.Text="5";var interrupted=ui.Update(false,true);await Task.Delay(130);
                        ui.input.Text="ZZSearch.exe";await interrupted;
                        await search("ZZSearch.exe");record("ZZSearch.exe");
                        if(ui.DateColumn.SortDirection!=ListSortDirection.Descending)throw new Exception("默认排序不是修改时间降序");
                        var exact=ui.Current;
                        if(exact==null || !exact.Name.Equals("ZZSearch.exe",StringComparison.OrdinalIgnoreCase) || exact.Bytes<=0)
                            throw new Exception("完整匹配失败，选中行="+ui.grid.SelectedIndex+" 大小="+(exact==null?-1:exact.Bytes));
                        // Shell 读取图标独立于文件属性，等待同一条结果的通知，不把属性就绪当成图标已返回。
                        if(exact.Icon==null){
                            var wait=Stopwatch.StartNew();
                            await exact.WaitForIcon();
                            log.WriteLine("icon_wait_ms="+wait.ElapsedMilliseconds);
                            if(ui.Current!=exact || exact.Icon==null)throw new Exception("完整匹配图标未就绪或选中项改变");
                        }
                        if(FileActions.Inspect(ui.Current.Full).Name!=ui.Current.Name)throw new Exception("文件属性读取失败");
                        var nameView=ui.Current.NameView;
                        nameView.Resources.MergedDictionaries.Add(ui.win.Resources);
                        if(!nameView.Inlines.OfType<System.Windows.Documents.Run>().Any(r=>r.Background!=null))throw new Exception("名称高亮失败");
                        Action<string,IList,string> checkName=(name,spans,expected)=>{
                            nameView.Parts=Tuple.Create(name,spans);
                            var runs=nameView.Inlines.OfType<System.Windows.Documents.Run>().ToArray();
                            if(String.Concat(runs.Select(r=>r.Text))!=name ||
                                String.Concat(runs.Where(r=>r.Background!=null).Select(r=>r.Text))!=expected)
                                throw new Exception("复用名称控件后文本或高亮异常");
                        };
                        checkName("同名.txt",null,"");
                        checkName("同名.txt",new[]{new[]{0,2},new[]{3,6}},"同名txt");
                        checkName("同名.txt",new[]{new[]{0,6}},"同名.txt");
                        checkName("同名.txt",null,"");
                        checkName("甲🚲乙",new[]{new[]{1,3}},"🚲");
                        checkName("甲🚲乙",new[]{new[]{2,5}},"");
                        checkName("",null,"");
                        log.WriteLine(Service.CheckTaskbarIcon(ui.win));
                        ui.Hotkey(true,false);
                        log.WriteLine(ui.hotkeySource==null?"hotkey unavailable":"hotkey registered");
                        ui.Hotkey(false,false);
                        if(ui.hotkeySource!=null)throw new Exception("快捷键没有释放");
                        // 隔离设置自检，避免读取或覆盖真实收藏和历史记录。
                        string sandbox=@"Software\ZZSearch\SearchTest-"+Guid.NewGuid().ToString("N");
                        ui.settingsKey=sandbox;
                        try{
#if ISOLATED_TEST
                            if(!Service.UsingService)await ExpireView(ui);
#endif
                            await ui.ToggleSort(ui.grid.Columns[3]);
                            await ui.ToggleSort(ui.grid.Columns[3]);
                            var restored=new Search{settingsKey=sandbox};
                            restored.ReadSettings();
                            if(restored.grid.RowHeight!=34)throw new Exception("赛璐璐行高异常");
                            if(restored.sortColumn!=restored.grid.Columns[3] || !restored.sortDescending)throw new Exception("未记住大小降序");
                            await ui.ToggleRelevance();await waitRows();
                            restored.ReadSettings();
                            if(restored.sortColumn!=null || ui.grid.Columns.Any(c=>c.SortDirection!=null))throw new Exception("未恢复相关性排序");
                            using(var key=Microsoft.Win32.Registry.CurrentUser.OpenSubKey(sandbox,true)){
                                key.SetValue("SortOrder","Unknown:asc");
                            }
                            restored.ReadSettings();
                            if(restored.sortColumn!=restored.DateColumn || !restored.sortDescending)throw new Exception("无效排序配置未回退");
                            restored.win.Close();
                            log.WriteLine("sort_settings=ok size_desc=ok relevance=ok fallback=ok");
                            ui.Remember();
                            if(ui.history.Count!=0)throw new Exception("默认不应记录历史");
                            ui.remember=true;ui.Remember();ui.Remember();ui.Favorite();
                            ui.autoPinyin=true;ui.preferRecent=true;ui.excluded.Add(@"D:\Test Data");
                            ui.mode="600";ui.watch=false;ui.SaveSettings();
                            ui.autoPinyin=ui.preferRecent=false;ui.excluded.Clear();
                            ui.history.Clear();ui.favorites.Clear();ui.remember=false;ui.mode="120";ui.watch=true;
                            ui.ReadSettings();
                            ui.ReadSettings();
                            if(!ui.autoPinyin || !ui.preferRecent || ui.excluded.Single()!=@"D:\Test Data" ||
                               !ui.SearchRequest("cq ext:txt").Contains("auto: cq ext:txt"))throw new Exception("智能搜索设置错误");
                            ui.autoPinyin=ui.preferRecent=false;ui.excluded.Clear();
                            if(!ui.remember || ui.watch || ui.mode!="600" || ui.history.Single()!=ui.input.Text || ui.favorites.Single()!=ui.input.Text)throw new Exception("设置保存失败");
                            ui.Favorite();if(ui.favorites.Count!=0)throw new Exception("取消收藏失败");
                            ui.history.Add("查询草稿一");
                            ui.input.Text="未提交的草稿";
                            ui.BrowseHistory(1);
                            if(ui.input.Text!="ZZSearch.exe")throw new Exception("最近历史错误");
                            ui.BrowseHistory(1);ui.BrowseHistory(1);
                            if(ui.input.Text!="查询草稿一")throw new Exception("历史边界错误");
                            ui.BrowseHistory(-1);ui.BrowseHistory(-1);
                            if(ui.input.Text!="未提交的草稿" || ui.history.Count!=2)throw new Exception("恢复草稿失败");
                        }finally{
                            ui.remember=false;ui.watch=true;
                            ui.settingsKey=null;
                            Microsoft.Win32.Registry.CurrentUser.DeleteSubKey(sandbox,false);
                        }
                        foreach(string word in new[]{"53","2026","52"})
                        foreach(bool properties in new[]{true,false}){
                            // 属性条件必须重读文件身份、大小和时间；普通查询另验翻页和重查时的属性缓存。
                            string sample=properties?word+" dm:..yesterday":"file:"+word+" !ext:log";
                            await search(sample);record(sample);
                            int total=ui.grid.Items.Count;
                            if(total<=50 || ui.Visible().Any(x=>!x.Name.Contains(word)) || ui.requested>32 ||
                                !ui.summary.StartsWith("共 "+total.ToString("N0")+" "))throw new Exception("计数或首屏失败");
                            await checkLast();await waitRows();record(sample+"-last");
                            if(ui.requested>64 || ui.Visible().Any(x=>!x.Name.Contains(word)) ||
                                !((Hit)ui.grid.Items[total-1]).Ready)throw new Exception("末行加载失败 shown="+String.Join(",",ui.Visible().Select(h=>h.Index))+" realized="+String.Join(",",ui.realized.Select(r=>r.GetIndex())));
                            int previousHits=ui.cacheHits;
                            var viewer=(ScrollViewer)ui.grid.Template.FindName("DG_ScrollViewer",ui.grid);
                            viewer.ScrollToTop();layout();await waitRows();record(sample+"-back");
                            if(ui.Visible()[0].Index!=0)throw new Exception("未返回首屏");
                            if(properties?ui.cacheHits!=0:ui.cacheHits<=previousHits)throw new Exception("返回首屏属性核验或缓存异常 "+sample);
                            await search(sample);record(sample+"-repeat");
                            if(ui.grid.Items.Count!=total || (properties?ui.cacheHits!=0:ui.cacheHits==0))throw new Exception("重复查询计数或缓存异常 "+sample);
                        }
                        // 首屏的列宽、文本与标准单元格保持一致，恢复后不能丢失选择或改变滚动范围。
                        var firstRow=(DataGridRow)ui.grid.ItemContainerGenerator.ContainerFromIndex(0);
                        var selected=ui.Current;
                        double pageHeight=ui.Viewer.ViewportHeight;
                        if(ui.grid.Tag as string=="first"){
                            var line=(Border)firstRow.Template.FindName("Line",firstRow);
                            var cells=((StackPanel)line.Child).Children.Cast<FrameworkElement>().ToArray();
                            var columns=ui.grid.Columns;
                            var expected=new[]{selected.Folder,selected.Kind,selected.Size,selected.Modified};
                            if(cells.Length!=columns.Count || cells.Where((c,i)=>Math.Abs(c.ActualWidth-columns[i].ActualWidth)>1).Any() ||
                                ((ContentPresenter)cells[0]).Content!=selected ||
                                !cells.Skip(1).Select(c=>((ResultValue)((Border)c).Child).Text).SequenceEqual(expected) ||
                                !cells.Skip(1).Select(c=>UIElementAutomationPeer.CreatePeerForElement(((Border)c).Child).GetName()).SequenceEqual(expected) ||
                                System.Windows.Automation.AutomationProperties.GetName(firstRow)!=selected.RowDescription)
                                throw new Exception("快速显示时列宽、可访问名称或数据不一致");
                            ui.grid.RestoreCells();layout();
                            if(ui.grid.drawings.Count!=0 || ui.Current!=selected || ui.SelectionCount!=1 || ui.Viewer.ViewportHeight!=pageHeight ||
                                columns.Any(c=>c.GetCellContent(firstRow)==null))throw new Exception("未能恢复标准表格交互");
                            log.WriteLine("first_page=columns,description,selection,restore:ok");
                        }
                        // 通过 WPF 滚轮事件连续上下滚动，在每次布局后立即检查，捕捉一闪而过的占位行。
                        var scroll=ui.Viewer;
                        Action<int> wheel=delta=>{
                            var e=new MouseWheelEventArgs(Mouse.PrimaryDevice,Environment.TickCount,delta){RoutedEvent=Mouse.PreviewMouseWheelEvent};
                            scroll.RaiseEvent(e);
                            if(!e.Handled){
                                e.RoutedEvent=Mouse.MouseWheelEvent;
                                scroll.RaiseEvent(e);
                            }
                        };
                        int blanks=0,peak=0,frames=0;
                        Action frame=()=>{
                            layout();
                            var visible=ui.Visible();
                            frames++;
                            if(visible.Count==0 || visible.Any(h=>!h.Ready || h.Full==null))blanks++;
                            if(visible.Count>0)peak=Math.Max(peak,visible[0].Index);
                        };
                        if(SystemParameters.WheelScrollLines!=0){
                            foreach(int delta in new[]{-120,120}){
                                for(int i=0;i<24;i++){
                                    wheel(delta);frame();
                                    await Task.Delay(8);frame();
                                }
                                await waitRows();frame();
                            }
                            int lines=SystemParameters.WheelScrollLines;
                            if(lines<0)lines=(int)scroll.ViewportHeight;
                            log.WriteLine("wheel_frames="+frames+" unready="+blanks+" peak="+peak+" end="+scroll.VerticalOffset+" page="+scroll.ViewportHeight);
                            if(blanks!=0 || peak!=Math.Min(24L*lines,scroll.ScrollableHeight) || scroll.VerticalOffset!=0)
                                throw new Exception("快速滚轮出现未就绪行或滚动距离不符");
                            // 同一轮消息内的大幅滚动只读取目标屏，不逐屏补齐跳过的结果。
                            int before=ui.requested;
                            for(int i=0;i<180;i++)wheel(-120);
                            await waitRows();frame();
                            if(scroll.VerticalOffset!=Math.Min(180L*lines,scroll.ScrollableHeight))throw new Exception("合并滚轮丢失位移");
                            for(int i=0;i<180;i++)wheel(120);
                            await waitRows();frame();
                            log.WriteLine("wheel_burst_details="+(ui.requested-before)+" end="+scroll.VerticalOffset);
                            if(blanks!=0 || scroll.VerticalOffset!=0 || ui.requested-before>2*(scroll.ViewportHeight+1))
                                throw new Exception("合并滚轮出现未就绪行、回滚错误或额外读取");
                        }
                        // 复用复制前的路径读取逻辑，不覆盖用户剪贴板。
                        ui.grid.SelectedItems.Add(ui.rows[2]);
                        ui.grid.SelectedItems.Add(ui.rows[1]);
                        ui.grid.SelectedItems.Add(ui.rows[100]);
                        string[] paths=(await ui.SelectedPaths()).Split(new[]{Environment.NewLine},StringSplitOptions.None);
                        if(paths.Length!=4 || !paths.Take(3).SequenceEqual(ui.Visible().Take(3).Select(h=>h.Full)) || !Path.GetFileName(paths[3]).Contains("52"))throw new Exception("跨视口批量路径顺序错误");
                        ui.SelectEveryRow(true);
                        if(ui.SelectionCount!=ui.rows.Count || ui.grid.SelectedItems.Count!=4)throw new Exception("全选错误");
                        var cancelled=ui.SelectedPaths();
                        ui.SelectEveryRow(false);
                        try{await cancelled;throw new Exception("选择变更后仍复制了旧路径");}
                        catch(OperationCanceledException){}
                        ui.grid.UnselectAll();
                        for(int i=0;i<70;i++)ui.grid.SelectedItems.Add(ui.rows[i]);
                        paths=(await ui.SelectedPaths()).Split(new[]{Environment.NewLine},StringSplitOptions.None);
                        if(paths.Length!=70 || paths.Distinct().Count()!=70 || paths.Any(p=>!Path.GetFileName(p).Contains("52")))throw new Exception("跨批次复制错误");
                        ui.grid.UnselectAll();ui.grid.SelectedIndex=0;
                        await ui.Sort(ui.grid.Columns[3],false);await waitRows();
                        var sizes=ui.Visible().Select(x=>x.Bytes).ToArray();
                        if(ui.Get<TextBlock>("Status").Text!=ui.summary || !sizes.SequenceEqual(sizes.OrderBy(x=>x)))throw new Exception("大小排序失败");
                        await ui.Update(true,true);await waitRows();
                        sizes=ui.Visible().Select(x=>x.Bytes).ToArray();
                        if(ui.grid.Columns[3].SortDirection!=ListSortDirection.Ascending || !sizes.SequenceEqual(sizes.OrderBy(x=>x)))
                            throw new Exception("手动刷新未保留大小升序");
                        await ui.ToggleRelevance();await waitRows();
                        await ui.Update(true,true);await waitRows();record("52-refresh");
                        if(ui.cacheHits!=0 || ui.checkedFiles==0)throw new Exception("手动刷新未清空缓存");
                        await ui.ToggleRelevance();await waitRows();
                        // 从真实轨道按钮发出翻页命令，覆盖计数还在增加时按住轨道、重查期间连续点击。
                        ui.input.Text="3";
                        var counting=ui.typed;
                        if(ui.grid.Items.Count>0 && ui.rows==null){
                            ui.grid.SelectedIndex=0;
                            if(ui.Current!=null || ui.SelectionCount!=0 || ui.grid.IsHitTestVisible)
                                throw new Exception("切换查询时旧行仍可选中");
                        }
                        while(!counting.IsCompleted){
                            // 换词后滚动条可能仍是上一帧的范围。新结果确实可翻六页时再按住轨道。
                            layout();
                            if(ui.rows!=null && scroll.ViewportHeight>0 && ui.rows.Count>=7*scroll.ViewportHeight &&
                                scroll.ScrollableHeight>=6*scroll.ViewportHeight)break;
                            await Task.WhenAny(counting,Task.Delay(10));
                        }
                        await waitRows();
                        int initial=ui.grid.Items.Count;
                        var bar=(ScrollBar)scroll.Template.FindName("PART_VerticalScrollBar",scroll);
                        var track=bar.Track;
                        frames=blanks=peak=0;
                        foreach(var button in new[]{track.IncreaseRepeatButton,track.DecreaseRepeatButton}){
                            var cmd=(RoutedCommand)button.Command;
                            bool down=button==track.IncreaseRepeatButton;
                            var update=down?counting:ui.RefreshResults();
                            for(int i=0;i<5;i++){
                                if(!down || i==0)button.RaiseEvent(new MouseButtonEventArgs(Mouse.PrimaryDevice,Environment.TickCount,MouseButton.Left){RoutedEvent=Mouse.PreviewMouseDownEvent});
                                cmd.Execute(button.CommandParameter,button.CommandTarget??button);
                                frame();
                                if(down){await Task.Delay(15);frame();}
                            }
                            while(!update.IsCompleted){
                                frame();
                                if(down && scroll.VerticalOffset<peak)throw new Exception("追加结果时翻页位置回跳");
                                await Task.WhenAny(update,Task.Delay(10));
                            }
                            await update;await waitRows();frame();
                            if(!ui.connected || scroll.VerticalOffset!=(down?5*scroll.ViewportHeight:0))
                                throw new Exception("滚动条翻页距离不符 "+scroll.VerticalOffset);
                        }
                        log.WriteLine("track_frames="+frames+" unready="+blanks+" peak="+peak+" end="+scroll.VerticalOffset+" page="+scroll.ViewportHeight+" count="+initial+"->"+ui.grid.Items.Count);
                        if(blanks!=0)throw new Exception("滚动条翻页出现未就绪行");
                        if(ui.DateColumn.SortDirection!=ListSortDirection.Descending)throw new Exception("换词或重查后未恢复修改时间降序");
                        await checkLast();await waitRows();record("3-date-last");
                        await search("folder:Windows");record("folder:Windows");
                        if(ui.Current!=null)await ui.Current.WaitForIcon();
                        if(ui.Current==null || !ui.Current.IsFolder || ui.Current.Kind!="文件夹" || ui.Current.Size!="—" || ui.Current.Icon==null)throw new Exception(String.Format("目录类型错误 current={0} selected={1} folder={2} kind={3} size={4} icon={5}",
                            ui.Current!=null,ui.grid.SelectedIndex,ui.Current!=null && ui.Current.IsFolder,
                            ui.Current!=null && ui.Current.Kind=="文件夹",ui.Current!=null && ui.Current.Size=="—",ui.Current!=null && ui.Current.Icon!=null));
                        await ui.Sort(ui.grid.Columns[4],true);await waitRows();
                        await search(@"C:\Windows\ file:note*pad.??? ext:exe");
                        if(ui.Current==null || ui.Visible().Any(x=>x.IsFolder || !x.Full.StartsWith(@"C:\Windows\",StringComparison.OrdinalIgnoreCase) || !x.Name.EndsWith(".exe",StringComparison.OrdinalIgnoreCase)))throw new Exception("组合筛选失败");
#if ISOLATED_TEST
                        // 先等前面两次真实 F5 结束，再单独模拟部分可用，避免两种状态互相覆盖。
                        while(Service.Scanning && ui.rebuilding.Length!=0){
                            if(catalog.Elapsed.TotalMinutes>5)throw new TimeoutException("等待刷新后重新扫描完成超时");
                            await Task.Delay(250);
                            ui.ShowVolumes(await Request<object[][]>(0,"progress"));
                        }
#endif
                        // 模拟连接时仍有卷在恢复，随后从真实服务取得已就绪状态。
                        ui.ShowVolumes(new[]{new object[]{"C:",0,0,"正在重建"}});
                        ui.watch=false;
                        await ui.Update(false,true);
                        if(!ui.summary.StartsWith("已就绪卷") || !ui.volumeStatus.Contains("正在重建"))throw new Exception("部分索引提示失败");
                        await waitRows();await ui.CheckChanges();await waitRows();
                        if(ui.rebuilding.Length!=0 || !ui.summary.StartsWith("共"))throw new Exception("补全卷结果失败");
                        ui.watch=true;
                        record("volumes-ready");
                        await search("regex:(");
                        if(ui.grid.Items.Count!=0 || !ui.Get<TextBlock>("Message").Text.Contains("正则表达式"))throw new Exception("正则错误提示失败");
                        for(int i=0;i<8;i++)ui.excluded.Add(@"D:\"+i+new string('字',200));
                        await search("long-options");
                        if(ui.grid.Items.Count!=0 || ui.Get<TextBlock>("Status").Text!="请修改查询条件")throw new Exception("排除目录过长提示失败");
                        ui.excluded.Clear();
                        await search(new string('查',1400));
                        if(ui.grid.Items.Count!=0 || !ui.Get<TextBlock>("Message").Text.Contains("过长"))throw new Exception("多字节查询长度校验失败");
                        string probe="重庆文件报告ZZLive"+Guid.NewGuid().ToString("N");
                        string temp=Path.Combine(Path.GetTempPath(),probe+".txt");
                        await search(probe+" ext:txt dm:today size:4");
                        if(ui.grid.Items.Count!=0)throw new Exception("测试路径冲突");
#if ISOLATED_TEST
                        // 在独立引擎中挤出当前视图。旧页必须失效，随后轮询应能自动重建原查询。
                        if(!Service.UsingService){
                            await ExpireView(ui);
                            log.WriteLine("expired_page=rejected");
                        }
#endif
                        using(var f=new FileStream(temp,FileMode.CreateNew,FileAccess.Write)){f.Write(Encoding.ASCII.GetBytes("test"),0,4);}
                        var live=Stopwatch.StartNew();
                        try{
                            ui.previewActive=true;
                            ui.timer.Start();
                            for(int i=0;i<140 && (ui.polling || ui.grid.Items.Count==0);i++){await Task.Delay(20);layout();}
                            ui.timer.Stop();
                            layout();await waitRows();
                            if(ui.grid.Items.Count!=1 || ui.Current==null || !String.Equals(ui.Current.Full,temp,StringComparison.OrdinalIgnoreCase))throw new Exception("自动更新未显示新增文件");
                            log.WriteLine("live_added_ms="+live.ElapsedMilliseconds);
                            record("live-added");
                            for(int i=0;i<100 && ui.previewRequest!=null;i++)await Task.Delay(20);
                            if(ui.Get<TextBlock>("PreviewText").Text!="test")throw new Exception("新增文件预览错误");
                            ui.previewActive=false;
                            ui.ClearPreview();
                            log.WriteLine("live_preview=ok");
                            string older=Path.ChangeExtension(temp,"old.txt");
                            using(var f=new FileStream(older,FileMode.CreateNew,FileAccess.Write))f.WriteByte(1);
                            try{
                                File.SetLastWriteTimeUtc(older,new DateTime(1970,8,1,0,0,1,DateTimeKind.Utc));
                                // 紧接写入的查询可能复用 100 ms 内的索引，先同步日志再校验排序。
                                await syncChanges();
                                await search(probe+" ext:txt");
                                if(ui.grid.Items.Count!=2)throw new Exception("修改时间测试样本未全部入库");
                                var dateColumn=ui.grid.Columns[4];
                                if(dateColumn.SortDirection!=ListSortDirection.Descending ||
                                    !ui.Visible().Select(h=>h.Full).SequenceEqual(new[]{temp,older},StringComparer.OrdinalIgnoreCase))
                                    throw new Exception("换词后未按修改时间降序展示");
                                await ui.ToggleRelevance();await waitRows();
                                var dateRows=ui.rows;
                                foreach(var expected in new[]{new[]{temp,older},new[]{older,temp}}){
                                    await ui.ToggleSort(dateColumn);await waitRows();
                                    if(ui.rows!=dateRows || ui.grid.SelectedIndex!=0 ||
                                        !String.Equals(await ui.SelectedPaths(),expected[0],StringComparison.OrdinalIgnoreCase))
                                        throw new Exception("首屏换列后列表未复用或选择路径错误");
                                    var visible=ui.Visible();
                                    var direction=expected[0]==temp?ListSortDirection.Descending:ListSortDirection.Ascending;
                                    if(dateColumn.SortDirection!=direction || visible.Count!=2 || !visible.Select(h=>h.Full).SequenceEqual(expected,StringComparer.OrdinalIgnoreCase)
                                        || visible.Any(h=>h.Date!=File.GetLastWriteTime(h.Full)))
                                        throw new Exception("修改时间排序或磁盘时间核对失败 "+dateColumn.SortDirection+" "+
                                            String.Join(", ",visible.Select(h=>h.Modified+" / "+File.GetLastWriteTime(h.Full).ToString("O"))));
                                }
                                record("date-both-directions");
                                // 保持同样的条数，改变两行的先后顺序，选中项和复制路径都要跟随原文件。
                                var source=ui.grid.ItemsSource;
                                File.SetLastWriteTimeUtc(older,File.GetLastWriteTimeUtc(temp).AddSeconds(5));
                                await syncChanges();
                                await ui.CheckChanges();await waitRows();
                                if(ui.grid.ItemsSource!=source || dateColumn.SortDirection!=ListSortDirection.Ascending ||
                                    !ui.Visible().Select(h=>h.Full).SequenceEqual(new[]{temp,older},StringComparer.OrdinalIgnoreCase) ||
                                    ui.grid.SelectedIndex!=1 || !String.Equals(await ui.SelectedPaths(),older,StringComparison.OrdinalIgnoreCase))
                                    throw new Exception("实时更新后排序、选中项或复制路径错误");
                                record("live-sorted");
                                // 模拟刚处理过另一条失效记录。即使还在限频期，删除后原位置的新文件也不能继承选择。
                                ui.rowRetry.Restart();
                                File.Delete(older);
                                ui.Current.Leave();
                                ui.Schedule();
                                for(int i=0;i<120 && (ui.grid.Items.Count!=1 || ui.loading || ui.liveUpdate!=null);i++){
                                    layout();await Task.Delay(25);
                                }
                                await waitRows();
                                if(ui.grid.Items.Count!=1 || ui.Visible()[0].Full!=temp || ui.Current!=null ||
                                    (await ui.SelectedPaths()).Length!=0)throw new Exception("删除选中项后未修复视口或错误保留选择");
                                log.WriteLine("deleted_selection=ok");
#if ISOLATED_TEST
                                // 在计数与换列之间删除一项。关闭轮询，确保排序本身就能收起失效末行。
                                ui.watch=false;
                                foreach(var column in ui.grid.Columns){
                                    foreach(bool desc in new[]{false,true}){
                                        using(var f=new FileStream(older,FileMode.CreateNew,FileAccess.Write))f.WriteByte(1);
                                        await syncChanges();
                                        await search(probe+" ext:txt");
                                        if(ui.grid.Items.Count!=2)throw new Exception("换列前应有两项");
                                        File.Delete(older);
                                        await syncChanges();
                                        await ui.Sort(column,desc);layout();
                                        if(ui.matchedCount!=2 || ui.grid.Items.Count!=1 || ui.Current==null ||
                                            !String.Equals(ui.Current.Full,temp,StringComparison.OrdinalIgnoreCase))
                                            throw new Exception("排序后残留失效行 "+column.SortMemberPath+" desc="+desc+" count="+ui.grid.Items.Count);
                                    }
                                }
                                ui.watch=true;
                                log.WriteLine("stale_tail_all_columns=ok");
#endif
                            }finally{File.Delete(older);}
                            await syncChanges();
                            ui.excluded.Add(Path.GetDirectoryName(temp));
                            await search(probe+" | "+probe+" ext:txt");
                            if(ui.grid.Items.Count!=0)throw new Exception("排除目录未覆盖全部条件组");
                            ui.excluded.Clear();
                            ui.recent.Add(temp);ui.frequency[temp]=1;
                            await search(probe+" smart:cqwj");
                            if(ui.grid.Items.Count!=1 || ui.Current==null || !String.Equals(ui.Current.Full,temp,StringComparison.OrdinalIgnoreCase))throw new Exception("拼音补充失败");
                            ui.recent.Clear();ui.frequency.Clear();
                            ui.autoPinyin=true;
                            await search(probe+" cqwj ext:txt");
                            if(ui.grid.Items.Count!=1)throw new Exception("组合拼音失败");
                            ui.autoPinyin=false;
                            ui.Get<ComboBox>("Category").SelectedIndex=2;
                            await ui.Update(false,true);
                            if(ui.grid.Items.Count!=0)throw new Exception("图片筛选失败");
                            ui.Get<ComboBox>("Category").SelectedIndex=0;
                            foreach(var term in new[]{"py:wenjianbaogao","jp:wjbg","py:重qingwj","jp:cqwj","fuzzy:重文报",@"regex:^重庆文件报告ZZLive[a-f0-9]{32}\.txt$"}){
                                await search(probe+" "+term);
                                if(ui.grid.Items.Count!=1 || ui.Current==null || !String.Equals(ui.Current.Full,temp,StringComparison.OrdinalIgnoreCase))throw new Exception("扩展查询失败 "+term);
                            }
                        }finally{ui.timer.Stop();File.Delete(temp);}
                        live.Restart();
                        ui.timer.Start();
                        for(int i=0;i<140 && (ui.polling || ui.grid.Items.Count>0);i++){await Task.Delay(20);layout();}
                        ui.timer.Stop();
                        log.WriteLine("live_removed_ms="+live.ElapsedMilliseconds);
                        if(!ui.connected || ui.polling || ui.grid.Items.Count!=0)throw new Exception("自动更新未移除已删除文件");
                        await search("ZZ_NO_MATCH_45e19c0b");
                        if(ui.grid.Items.Count!=0||ui.requested!=0)throw new Exception("空结果校验失败");
                        ui.input.Clear();await ui.Update(false,true);
                        if(ui.Get<StackPanel>("Examples").Visibility!=Visibility.Visible)throw new Exception("清空校验失败");
                        var shortcut=(Button)ui.Get<StackPanel>("Examples").Children[0];
                        shortcut.RaiseEvent(new RoutedEventArgs(Button.ClickEvent));
                        await ui.typed;await waitRows();
                        if(ui.input.Text!="folder:Windows" || !ui.Current.IsFolder || ui.win.Icon==null)
                            throw new Exception("搜索图标或快捷搜索校验失败");
                        // 真实输入和清空都触发短时调度，最后一次交互结束后必须还原原始优先级。
                        for(int i=0;i<50 && ui.inputPriority.IsEnabled;i++)await Task.Delay(20);
                        if(ui.inputPriority.IsEnabled || Thread.CurrentThread.Priority!=initialPriority)
                            throw new Exception("窗口线程优先级未恢复");
                        log.WriteLine("input_priority=restored");
                    }
                }
                app.Shutdown(0);
            }catch(Exception ex){File.WriteAllText("TestError.log",ex.ToString());app.Shutdown(1);}
        };
        return app.Run();
#endif
    }
    static int OpenWindow(){
#if !PORTABLE
        LocalDiagnostics.Record(DiagnosticEvent.Service);
#endif
        LocalDiagnostics.Record(DiagnosticEvent.OpeningWindow);
        var app=new Application();
        var ui=new Search();
        ui.settingsKey=Service.Preferences;
        ui.ReadSettings();
        ui.previewActive=true;
        return ui.RunWithTray(app);
    }
}
