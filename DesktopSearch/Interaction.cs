using System;
using System.Collections;
using System.ComponentModel;
using System.IO;
using System.Linq;
using System.Runtime.InteropServices;
using System.Security.Principal;
using System.Text;
using System.Threading;
using System.Threading.Tasks;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Input;
using System.Windows.Interop;
using Forms=System.Windows.Forms;

// 本地会话内由互斥量选出唯一窗口进程，消息窗口在启动索引之前就开始接收唤醒。
static class SearchInstance {
    static readonly IntPtr MessageOnly=new IntPtr(-3);
    const int Wake=0x8000+0x5A3;
    internal static Action Activate;
    [DllImport("user32.dll",CharSet=CharSet.Unicode)]
    static extern IntPtr FindWindowEx(IntPtr parent,IntPtr after,string type,string title);
    [DllImport("user32.dll")]
    static extern uint GetWindowThreadProcessId(IntPtr window,out uint pid);
    [DllImport("user32.dll")]
    static extern bool AllowSetForegroundWindow(uint pid);
    [DllImport("user32.dll",CharSet=CharSet.Unicode,SetLastError=true)]
    static extern bool PostMessage(IntPtr window,int message,IntPtr wParam,IntPtr lParam);

    static IntPtr Receive(IntPtr handle,int message,IntPtr w,IntPtr l,ref bool handled){
        if(message==Wake){
            handled=true;
            var activate=Activate;
            if(activate!=null)activate();
        }
        return IntPtr.Zero;
    }
    internal static int Run(Func<int> start,string suffix="",DiagnosticEvent? kind=null){
        string name;
        using(var user=WindowsIdentity.GetCurrent())name="ZZSearch."+user.User.Value;
        name+=suffix;
#if ISOLATED_TEST
        name+=".Check";
#endif
        using(var mutex=new Mutex(false,@"Local\"+name)){
            // 并发启动时首个进程可能尚未创建消息窗口，正常退出时它也可能正在保存索引。
            var waiting=System.Diagnostics.Stopwatch.StartNew();
            while(true){
                try{if(mutex.WaitOne(0))break;}
                catch(AbandonedMutexException){break;}
                var handle=FindWindowEx(MessageOnly,IntPtr.Zero,null,name);
                uint pid;
                if(handle!=IntPtr.Zero && GetWindowThreadProcessId(handle,out pid)!=0){
                    AllowSetForegroundWindow(pid);
                    if(PostMessage(handle,Wake,IntPtr.Zero,IntPtr.Zero))return 0;
                    if(Marshal.GetLastWin32Error()==5)throw new Win32Exception(5,"无法唤起已有窗口，请使用相同权限启动 ZZ Search。");
                }
                if(waiting.Elapsed.TotalSeconds>=20)throw new TimeoutException("已有的 ZZ Search 正在启动或退出，请稍后重试。");
                Thread.Sleep(40);
            }
            try{
                Func<int> open=delegate{
                    var settings=new HwndSourceParameters(name){
                        ParentWindow=MessageOnly,WindowStyle=0,HwndSourceHook=Receive
                    };
                    using(var receiver=new HwndSource(settings))return start();
                };
                return kind.HasValue?LocalDiagnostics.Run(kind.Value,open):open();
            }finally{
                Activate=null;
                mutex.ReleaseMutex();
            }
        }
    }
}

static partial class Service {
    const int WM_DESTROY=2;
    static readonly string exePath=typeof(Service).Assembly.Location;
    // 两种构建都使用 csc /win32icon 的资源编号，任务栏按编号直接提取。
    const int IconGroup=32512;
    static readonly string[] taskbarValues={"\""+exePath+"\"",exePath+",-"+IconGroup,"ZZ Search","ZZSearch.Desktop"};

    [StructLayout(LayoutKind.Sequential)]
    struct PropertyKey {public Guid format;public uint id;}
    [StructLayout(LayoutKind.Explicit,Size=24)]
    struct PropVariant {
        [FieldOffset(0)] public ushort type;
        [FieldOffset(8)] public IntPtr value;
    }
    [ComImport,Guid("886D8EEB-8CF2-4446-8D02-CDBA1DBDCF99"),InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IPropertyStore {
        void GetCount(out uint count);
        void GetAt(uint index,out PropertyKey key);
        void GetValue(ref PropertyKey key,out PropVariant value);
        void SetValue(ref PropertyKey key,ref PropVariant value);
        void Commit();
    }
    [DllImport("shell32.dll",PreserveSig=false)]
    static extern void SHGetPropertyStoreForWindow(IntPtr hwnd,ref Guid iid,out IPropertyStore store);
    [DllImport("ole32.dll")] static extern int PropVariantClear(ref PropVariant value);
    [DllImport("shell32.dll",CharSet=CharSet.Unicode)]
    static extern uint ExtractIconEx(string path,int index,out IntPtr large,out IntPtr small,uint count);
    [DllImport("user32.dll")] static extern bool DestroyIcon(IntPtr icon);
    enum GroupAction { Set,Check,Clear }
    static void TaskbarGroup(IntPtr hwnd,GroupAction action){
        // 依次设置重启命令、程序图标、显示名和分组 ID。
        var key=new PropertyKey{format=new Guid("9F4C2855-9F79-4B39-A8D0-E1D42DE1D5F3")};
        var iid=typeof(IPropertyStore).GUID;
        IPropertyStore store;
        SHGetPropertyStoreForWindow(hwnd,ref iid,out store);
        try{
            for(int i=0;i<taskbarValues.Length;i++){
                key.id=(uint)(i+2);
                var value=new PropVariant();
                try{
                    if(action==GroupAction.Check){
                        store.GetValue(ref key,out value);
                        if(value.type!=(ushort)VarEnum.VT_LPWSTR || Marshal.PtrToStringUni(value.value)!=taskbarValues[i])
                            throw new InvalidDataException("任务栏分组属性不符 "+key.id);
                    }else{
                        if(action==GroupAction.Set){
                            value.type=(ushort)VarEnum.VT_LPWSTR;
                            value.value=Marshal.StringToCoTaskMemUni(taskbarValues[i]);
                        }
                        store.SetValue(ref key,ref value);
                    }
                }finally{PropVariantClear(ref value);}
            }
            if(action!=GroupAction.Check)store.Commit();
        }finally{Marshal.ReleaseComObject(store);}
    }
    [DllImport("dwmapi.dll")]
    static extern int DwmSetWindowAttribute(IntPtr hwnd,int attribute,ref int value,int size);
    static readonly DependencyProperty DarkTitleBar=DependencyProperty.RegisterAttached(
        "DarkTitleBar",typeof(bool),typeof(Service),new PropertyMetadata(false,(o,e)=>UpdateTitleBar((Window)o)));
    internal static void TrackTitleBar(Window window){
        window.SetResourceReference(DarkTitleBar,"IsDark");
        window.SourceInitialized+=delegate{UpdateTitleBar(window);};
    }
    static void UpdateTitleBar(Window window){
        var hwnd=new WindowInteropHelper(window).Handle;
        if(hwnd==IntPtr.Zero)return;
        const int UseImmersiveDarkMode=20;
        int value=(bool)window.GetValue(DarkTitleBar)?1:0;
        // 旧系统不支持深色标题栏时保留系统外观，客户区照常切换。
        int hr=DwmSetWindowAttribute(hwnd,UseImmersiveDarkMode,ref value,sizeof(int));
        if(hr<0 && value!=0)LocalDiagnostics.Error(DiagnosticEvent.TitleBar,null,0,hr);
    }
    static void SetTaskbarGroup(Window window){
        var hwnd=new WindowInteropHelper(window).Handle;
        if(!window.ShowInTaskbar)return;
        // 收到托盘只隐藏窗口。真正销毁前才能清空外壳属性。
        HwndSource.FromHwnd(hwnd).AddHook(delegate(IntPtr h,int msg,IntPtr w,IntPtr l,ref bool handled){
            if(msg==WM_DESTROY)UpdateTaskbarGroup(h,GroupAction.Clear);
            return IntPtr.Zero;
        });
        UpdateTaskbarGroup(hwnd,GroupAction.Set);
    }
    static void UpdateTaskbarGroup(IntPtr hwnd,GroupAction action){
        try{TaskbarGroup(hwnd,action);}
        catch(COMException e){LocalDiagnostics.Error(DiagnosticEvent.Taskbar,e);}
    }
    internal static string CheckTaskbarIcon(Window window){
        var hwnd=new WindowInteropHelper(window).EnsureHandle();
        if(!window.ShowInTaskbar)throw new InvalidDataException("窗口未启用任务栏");
        TaskbarGroup(hwnd,GroupAction.Check);
        if(window.Icon!=appIcon.Value)throw new InvalidDataException("窗口未使用 ZZSearch 图标");
        IntPtr large,small;
        ExtractIconEx(exePath,-IconGroup,out large,out small,1);
        try{
            if(large==IntPtr.Zero || small==IntPtr.Zero)throw new InvalidDataException("任务栏无法提取程序图标");
        }finally{
            if(large!=IntPtr.Zero)DestroyIcon(large);
            if(small!=IntPtr.Zero)DestroyIcon(small);
        }
        return "taskbar_icon=ok group=ok";
    }
}

partial class Search {
    bool exiting,inTray;
    Size lastNormalSize;
    static void ReadWindowSize(Microsoft.Win32.RegistryKey key,Window window,string prefix){
        int width=key.GetValue(prefix+"Width") as int? ?? 0;
        int height=key.GetValue(prefix+"Height") as int? ?? 0;
        if(width>=window.MinWidth && height>=window.MinHeight && width<=32768 && height<=32768){
            window.Width=width;
            window.Height=height;
        }
    }
    void FitWindow(Size available){
        win.Width=Math.Max(win.MinWidth,Math.Min(win.Width,Math.Floor(available.Width)));
        win.Height=Math.Max(win.MinHeight,Math.Min(win.Height,Math.Floor(available.Height)));
        lastNormalSize=new Size(win.Width,win.Height);
    }
    void RememberWindowSize(Size normal){
        RememberWindowSize(win,"Window",normal,ref lastNormalSize);
    }
    void RememberWindowSize(Window window,string prefix,Size normal,ref Size previous){
        // 只保存用户调整后的普通尺寸，避免临时接入小屏幕时覆盖原有偏好。
        if(settingsKey==null || normal.IsEmpty || normal.Width<window.MinWidth || normal.Height<window.MinHeight ||
            (Math.Abs(normal.Width-previous.Width)<1 && Math.Abs(normal.Height-previous.Height)<1))return;
        try{
            using(var key=Microsoft.Win32.Registry.CurrentUser.CreateSubKey(settingsKey)){
                key.SetValue(prefix+"Width",(int)Math.Round(normal.Width));
                key.SetValue(prefix+"Height",(int)Math.Round(normal.Height));
            }
            previous=normal;
        }catch(Exception e){LocalDiagnostics.Error(DiagnosticEvent.Settings,e,4);}
    }
    [DllImport("user32.dll")] static extern bool SetForegroundWindow(IntPtr hwnd);
    ContextMenu TrayMenu(Forms.NotifyIcon tray){
        var menu=CommandMenu(null,System.Windows.Controls.Primitives.PlacementMode.MousePoint);
        var open=Entry("打开文件搜索",ActivateSearch,icon:"\uE721");
        open.FontWeight=FontWeights.Bold;
        menu.Items.Add(open);
#if PORTABLE && !ISOLATED_TEST
        SetupUpdates(menu,tray);
#endif
        menu.Items.Add(new Separator());
        menu.Items.Add(Entry("退出 ZZ Search",ExitSearch,icon:"\uE7E8"));
        menu.Opened+=delegate{
            // 主窗口可能已隐藏。让弹出层自己接收键盘和失焦事件，不唤醒主窗口。
            var source=PresentationSource.FromVisual(menu) as HwndSource;
            if(source!=null && SetForegroundWindow(source.Handle))menu.Focus();
        };
        return menu;
    }
    int RunWithTray(Application app){
        var area=Forms.Screen.FromPoint(Forms.Cursor.Position).WorkingArea;
        var dpi=System.Windows.Media.VisualTreeHelper.GetDpi(win);
        FitWindow(new Size(area.Width/dpi.DpiScaleX,area.Height/dpi.DpiScaleY));
        using(var stream=typeof(Search).Assembly.GetManifestResourceStream("ZZSearch.ico"))
        using(var icon=new System.Drawing.Icon(stream,Forms.SystemInformation.SmallIconSize))
        using(var tray=new Forms.NotifyIcon()){
            var menu=TrayMenu(tray);
            tray.Text=win.Title;
            tray.Icon=icon;
            tray.MouseClick+=(s,e)=>{
                if(e.Button==Forms.MouseButtons.Left)ActivateSearch();
                else if(e.Button==Forms.MouseButtons.Right && !exiting)menu.IsOpen=true;
            };
            tray.Visible=true;
            app.SessionEnding+=delegate{exiting=true;};
            win.Closing+=async (s,e)=>{
                if(!inTray && win.IsLoaded)RememberWindowSize(win.RestoreBounds.Size);
                if(exiting){
                    LocalDiagnostics.Record(DiagnosticEvent.Closing);
                    if(hotkeySource!=null)Hotkey(false,false);
                    return;
                }
                e.Cancel=true;
                if(!inTray)await HideSearch();
            };
            win.Loaded+=FirstOpen;
            SearchInstance.Activate=ActivateSearch;
            try{return app.Run(win);}
            finally{SearchInstance.Activate=null;menu.IsOpen=false;}
        }
    }
    void ExitSearch(){
        exiting=true;
        win.Close();
    }
    // 仅在卡顿和严重故障时采样，由后台线程读取，不接触 WPF 控件。
    int Activity(){
        int flags=(inTray?1:0) | (preparing?2:0) | (gate.CurrentCount==0?4:0) | (sorting?8:0) |
            (loading?16:0) | (polling?32:0) | (fileActionActive || copying?64:0) | (spaceWindow!=null?128:0);
#if PORTABLE
        if(converter!=null)flags|=256;
#endif
        return flags;
    }
    void FirstOpen(object sender,RoutedEventArgs e){
        win.Loaded-=FirstOpen;
        LocalDiagnostics.WindowReady(Activity);
        ResumeSearch();
    }
    void ActivateSearch(){
        if(closed || exiting)return;
        bool resume=inTray;
        inTray=false;
        if(resume)win.Show();
        if(win.WindowState==WindowState.Minimized)SystemCommands.RestoreWindow(win);
        win.Activate();input.Focus();input.SelectAll();
        if(resume){LocalDiagnostics.Changed(DiagnosticEvent.Resumed);ResumeSearch();}
    }
    async void ResumeSearch(){
        if(detection==null || detection.IsCompleted)detection=DetectLocations();
        openingEmpty=EmptySearch;
        idleInput.Restart();
        input.Focus();
        await Update(false,true);
        if(closed || inTray)return;
#if PORTABLE
        if(Service.UsingService)
#endif
            ApplyMode(mode,false);
        timer.Start();
        StartPrepare();
    }
    async Task HideSearch(){
        inTray=true;
        LocalDiagnostics.Changed(DiagnosticEvent.Tray);
        ClearPreview();
        timer.Stop();
        win.Hide();
        int id=++version;
        viewEpoch++;
        SelectEveryRow(false);
        onScreen.Clear();rows=null;grid.ItemsSource=null;
        Hit.ReleaseTypes();
        connected=false;
        await ReleaseQuery(id);
        if(inTray && !closed)TrimWindow();
    }
    async Task ReleaseQuery(int id){
        // 用空的临时分页替换窗口会话，释放结果并允许旧版服务按空闲策略回收索引。
        await gate.WaitAsync();
        try{
            if(closed || version!=id)return;
            hasQuery=false;
            await Request<int[]>(5,Args(id,"page-progress\n"));
        }catch(Exception e){
            if(version==id){
                LocalDiagnostics.Error(DiagnosticEvent.Release,e);
                Text("IndexStatus","释放搜索会话失败，"+e.Message);
            }
        }finally{gate.Release();}
    }

    // 快捷键绑定到窗口句柄，收到托盘时保留，退出时解除。
    const int HotkeyId=0x5A53;
    [DllImport("user32.dll",SetLastError=true)] static extern bool RegisterHotKey(IntPtr handle,int id,uint modifiers,uint key);
    [DllImport("user32.dll",SetLastError=true)] static extern bool UnregisterHotKey(IntPtr handle,int id);
    HwndSource hotkeySource;
    bool useHotkey;
    IntPtr OnMessage(IntPtr handle,int msg,IntPtr w,IntPtr l,ref bool handled){
        if(msg==0x312 && w.ToInt32()==HotkeyId){
            handled=true;
            ActivateSearch();
        }
        return IntPtr.Zero;
    }
    void Hotkey(bool enable,bool persist){
        if(enable && hotkeySource==null){
            var source=HwndSource.FromHwnd(new WindowInteropHelper(win).Handle);
            if(source==null || !RegisterHotKey(source.Handle,HotkeyId,0x4003,0x20)){
                LocalDiagnostics.Error(DiagnosticEvent.Hotkey,source==null?null:new Win32Exception(),1);
                useHotkey=false;
                Text("Selected","无法注册 Ctrl+Alt+空格，请检查快捷键是否被占用。");
                return;
            }
            hotkeySource=source;
            source.AddHook(OnMessage);
        }else if(!enable && hotkeySource!=null){
            if(!UnregisterHotKey(hotkeySource.Handle,HotkeyId) && persist){
                var error=new Win32Exception();
                LocalDiagnostics.Error(DiagnosticEvent.Hotkey,error,2);
                Text("Selected","无法注销快捷键，"+error.Message);
                return;
            }
            hotkeySource.RemoveHook(OnMessage);
            hotkeySource=null;
        }
        useHotkey=enable;
        if(persist)SaveSettings();
    }

    int historyIndex=-1;
    string draft;
    bool navigating;
    void BrowseHistory(int delta){
        if(history.Count==0){Text("Selected","没有最近搜索，可在选项中开启记录。");return;}
        int next=Math.Max(-1,Math.Min(history.Count-1,historyIndex+delta));
        if(next==historyIndex)return;
        if(historyIndex<0)draft=input.Text;
        historyIndex=next;
        navigating=true;
        try{
            input.Text=next<0?draft:history[next];
            input.SelectAll();
        }finally{navigating=false;}
    }

    bool copying,allRows;
    int selectionVersion;
    int SelectionCount {get{return allRows && rows!=null?rows.Count:grid.SelectedItems.Count;}}
    void SelectEveryRow(bool all){
        if(all==allRows)return;
        // 全选仅标记范围，避免为百万行分别创建占位符。
        allRows=all;
        grid.Tag=all?"all":null;
        selectionVersion++;
        Selection();
    }
    static string CopyShortcut(Key key,ModifierKeys modifiers){
        if(key!=Key.C)return null;
        if(modifiers==ModifierKeys.Control)return "CopyFiles";
        if(modifiers==(ModifierKeys.Control|ModifierKeys.Shift))return "Copy";
        return null;
    }
    void UpdateFileMenu(bool opening=false){
        var item=Current;
        bool single=SelectionCount==1 && item!=null && item.Full!=null;
        bool canCopy=SelectionCount>0 && !copying && !sorting && (SelectionCount>1 || single);
        foreach(var entry in grid.ContextMenu.Items.OfType<MenuItem>()){
            switch(entry.Tag as string){
                case null:continue;
                case "Copy":case "CopyName":case "CopyFiles":case "Cut":entry.IsEnabled=canCopy;break;
                case "Paste":
                    entry.Visibility=single && item.IsFolder?Visibility.Visible:Visibility.Collapsed;
                    try{entry.IsEnabled=single && item.IsFolder && opening && Clipboard.ContainsFileDropList();}
                    catch(ExternalException e){
                        entry.IsEnabled=false;
                        FileActions.Report("Paste",e);
                    }
                    break;
                case "OpenWith":
                    entry.Visibility=single && item.IsFolder?Visibility.Collapsed:Visibility.Visible;
                    entry.IsEnabled=single && !item.IsFolder;
                    break;
                case "Recycle":case "Rename":entry.IsEnabled=single && item.Full.Length>3 && !copying && !sorting;break;
                default:entry.IsEnabled=single;break;
            }
        }
    }
    void Selection(){
        int count=SelectionCount;
        var item=Current;
        string path=item==null?null:item.Full;
        bool single=count==1 && path!=null;
        Get<StackPanel>("Actions").IsEnabled=count>0;
        Get<Button>("Open").IsEnabled=Get<Button>("Folder").IsEnabled=single;
        Get<Button>("Copy").IsEnabled=count>0 && !copying;
        Get<Button>("Copy").Content=count>1?"复制 "+count.ToString("N0")+" 条路径":"复制路径";
        UpdateFileMenu();
        Text("Selected",count>1?"已选 "+count.ToString("N0")+" 项，Ctrl+C 复制项目，Ctrl+Shift+C 复制路径":path??"双击打开，右键查看更多操作");
        Get<TextBlock>("Selected").ToolTip=single?path:null;
        UpdatePreview();
    }
    // 按结果顺序合并连续区间，复用服务的权限检查，不依赖已经滚出视口的路径缓存。
    async Task<string> SelectedPaths(){
        int id=version,epoch=viewEpoch,stamp=selectionVersion;
        if(liveUpdate!=null){
            await liveUpdate;
            if(closed || id!=version || epoch!=viewEpoch || stamp!=selectionVersion)throw new OperationCanceledException();
        }
        if(!connected)throw new IOException("索引已断开，请按 F5 刷新。");
        int[] indices=allRows?null:grid.SelectedItems.Cast<Hit>().Select(h=>h.Index).OrderBy(i=>i).ToArray();
        int count=indices==null?SelectionCount:indices.Length;
        var text=new StringBuilder();
        for(int i=0;i<count;){
            int start=indices==null?i:indices[i],n=1;
            while(n<64 && i+n<count && (indices==null || indices[i+n]==start+n))n++;
            var page=await Request<object[]>(7,Args(id,start+"\n"+n));
            if(closed || id!=version || epoch!=viewEpoch || stamp!=selectionVersion)throw new OperationCanceledException();
            if(page.Length!=n)throw new InvalidDataException("返回的路径数量不一致，请刷新。");
            foreach(var entry in page){
                var row=entry as IList;
                string path=row==null?null:row[0] as string;
                if(String.IsNullOrEmpty(path))throw new IOException("部分项目已移动或不可访问，请刷新后重新选择。");
                if(text.Length!=0)text.AppendLine();
                text.Append(path);
            }
            i+=n;
            if(count>64)Text("Selected","正在读取路径  "+i.ToString("N0")+" / "+count.ToString("N0"));
        }
        return text.ToString();
    }
    async void CopySelection(string action){
        if(copying || sorting || SelectionCount==0)return;
        string message=null;
        copying=true;Selection();
        try{
            Remember();
            string text=await SelectedPaths();
            if(text.Length>0){
                string count=SelectionCount.ToString("N0");
                if(action=="Copy"){
                    Clipboard.SetText(text);
                    message="已复制 "+count+" 条路径";
                }else{
                    var paths=text.Split(new[]{Environment.NewLine},StringSplitOptions.RemoveEmptyEntries);
                    if(action=="CopyName"){
                        Clipboard.SetText(String.Join(Environment.NewLine,paths.Select(Path.GetFileName)));
                        message="已复制 "+count+" 个名称";
                    }else{
                        bool cut=action=="Cut";
                        Clipboard.SetDataObject(FileActions.FileList(paths,cut),true);
                        message=(cut?"已剪切 ":"已复制 ")+count+" 个项目";
                    }
                }
            }
        }catch(OperationCanceledException){message="选择已变更，已取消复制";}
        catch(Exception ex){FileActions.Report(action,ex);message="复制失败，"+ex.Message;}
        finally{
            copying=false;
            if(!closed){Selection();if(message!=null)Text("Selected",message);}
        }
    }
}
