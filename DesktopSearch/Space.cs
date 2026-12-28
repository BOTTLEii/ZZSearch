using System;
using System.Collections;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Linq;
using System.Runtime.Serialization.Json;
using System.Text;
using System.Threading;
using System.Threading.Tasks;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Input;
using System.Windows.Markup;
using System.Windows.Threading;

partial class Search {
    SpaceWindow spaceWindow;
#if PORTABLE
    static int OpenSpaceWindow(){
        LocalDiagnostics.Record(DiagnosticEvent.OpeningWindow);
        var app=new Application{ShutdownMode=ShutdownMode.OnMainWindowClose};
        var owner=new Search();
        owner.settingsKey=Service.Preferences;
        owner.ReadSettings();
        var space=new SpaceWindow(owner);
        app.MainWindow=space.Window;
        space.Window.WindowStartupLocation=WindowStartupLocation.CenterScreen;
        space.Window.Loaded+=delegate{LocalDiagnostics.WindowReady(()=>128);space.Start(null,"");};
        SearchInstance.Activate=delegate{
            if(space.Window.WindowState==WindowState.Minimized)SystemCommands.RestoreWindow(space.Window);
            space.Window.Activate();
        };
        try{return app.Run(space.Window);}
        finally{SearchInstance.Activate=null;}
    }
#endif
    void SetupSpace(){
        Get<Button>("Space").Click+=delegate{
            try{
                var roots=Roots();
                if(roots.Length<=1){OpenSpace(roots.FirstOrDefault());return;}
                var choices=CommandMenu(Get<Button>("Space"));
                foreach(string item in roots){
                    string path=item;
                    choices.Items.Add(Entry(path,delegate{OpenSpace(path);}));
                }
                choices.IsOpen=true;
            }catch(Exception e){
                if(!(e is IOException && e.Message.StartsWith("查询条件",StringComparison.Ordinal)))
                    LocalDiagnostics.Error(DiagnosticEvent.SpaceLaunch,e,1);
                Dialogs.Info(e.Message,"请选择一个目录",win);
            }
        };
        var entry=Entry("分析目录空间",delegate{
            var hit=Current;
            if(hit!=null && hit.Full!=null)OpenSpace(hit.IsFolder?hit.Full:hit.Folder,false);
        },icon:"\uE7B8");
        grid.ContextMenu.Items.Add(entry);
        grid.ContextMenu.Opened+=delegate{entry.IsEnabled=SelectionCount==1 && Current!=null && Current.Full!=null;};
        win.IsVisibleChanged+=delegate{if(!win.IsVisible && spaceWindow!=null)spaceWindow.Window.Close();};
    }
    void OpenSpace(string folder,bool inheritFilter=true){
        string filter=input.Text.Trim();
        var category=Get<ComboBox>("Category");
        if(category.SelectedIndex>0){
            string type=(string)((ComboBoxItem)category.SelectedItem).Content;
            filter=filter.Length==0?"kind:"+type:"filter:"+type+" "+filter;
        }
        if(!inheritFilter)filter="";
        else if(autoPinyin && filter.Length>0)filter="auto: "+filter;
        if(spaceWindow==null){
            spaceWindow=new SpaceWindow(this);
            spaceWindow.Window.Owner=win;
            spaceWindow.Window.Closed+=delegate{spaceWindow=null;};
        }
        spaceWindow.Window.Show();
        spaceWindow.Window.Activate();
        spaceWindow.Start(folder,filter);
    }

    sealed partial class SpaceWindow {
        internal readonly Window Window;
        readonly Search owner;
        Size initialSize;
        readonly SpaceMap map=new SpaceMap{Focusable=true};
        readonly TextBox address,filter;
        readonly ComboBox drives,mode;
        readonly ListBox list;
        readonly ProgressBar progress;
        readonly string token=Guid.NewGuid().ToString("N");
        readonly string detailToken=Guid.NewGuid().ToString("N");
        readonly SemaphoreSlim queue=new SemaphoreSlim(1);
        readonly DispatcherTimer timer=new DispatcherTimer{Interval=TimeSpan.FromSeconds(4)};
        int version;
        string path,applied="";
        string[] excluded=new string[0];
        bool loading,polling,updating,expanding;
        SpaceItem selected,root,described;
        readonly List<string> history=new List<string>();
        int position=-1;
        readonly Stopwatch wheel=new Stopwatch();
        int direction;
        // 只复用本窗口最近完成的图，后台仍按当前权限重新查询。
        sealed class Snapshot {
            public string Key;
            public SpaceItem Tree;
            public readonly Stopwatch Age=Stopwatch.StartNew();
        }
        readonly List<Snapshot> snapshots=new List<Snapshot>();
        T Find<T>(string name) where T:class{return (T)Window.FindName(name);}
        void Text(string name,string value){
            var field=Find<TextBlock>(name);field.Text=value;field.ToolTip=value;
        }
        internal SpaceWindow(Search owner){
            this.owner=owner;
            using(var stream=typeof(Search).Assembly.GetManifestResourceStream("Space.xaml"))
                Window=(Window)XamlReader.Load(stream);
            KeyboardFocusBorder.Track(Window);
            Window.Resources.MergedDictionaries.Add(owner.win.Resources);
            Service.TrackTitleBar(Window);
            Window.Icon=owner.win.Icon;
            address=Find<TextBox>("Address");filter=Find<TextBox>("Filter");
            Service.EditMenu(Window,address);
            Service.EditMenu(Window,filter);
            drives=Find<ComboBox>("Drive");mode=Find<ComboBox>("Mode");
            list=Find<ListBox>("Largest");progress=Find<ProgressBar>("Progress");
            Find<Grid>("Canvas").Children.Add(map);
            if(owner.settingsKey!=null){
                try{
                    using(var key=Microsoft.Win32.Registry.CurrentUser.OpenSubKey(owner.settingsKey))
                        if(key!=null)ReadWindowSize(key,Window,"SpaceWindow");
                }catch(Exception e){LocalDiagnostics.Error(DiagnosticEvent.Settings,e,5);}
            }
            Window.SourceInitialized+=delegate{
                var target=Window.Owner??Window;
                var work=System.Windows.Forms.Screen.FromHandle(new System.Windows.Interop.WindowInteropHelper(target).Handle).WorkingArea;
                var dpi=System.Windows.Media.VisualTreeHelper.GetDpi(target);
                FitWindow(new Size(work.Width/dpi.DpiScaleX,work.Height/dpi.DpiScaleY));
            };
            Window.Closing+=delegate{
                if(Window.IsLoaded)owner.RememberWindowSize(Window,"SpaceWindow",Window.RestoreBounds.Size,ref initialSize);
            };
            bool compact=false;
            ((FrameworkElement)Window.Content).SizeChanged+=(s,e)=>{
                if(!e.HeightChanged || compact==(e.NewSize.Height<400))return;
                compact=e.NewSize.Height<400;
                Find<TextBlock>("Scope").Visibility=compact?Visibility.Collapsed:Visibility.Visible;
                Find<TextBlock>("Total").FontSize=compact?16:24;
                DockPanel.SetDock(Find<TextBlock>("Total"),compact?Dock.Left:Dock.Top);
                Find<TextBlock>("Count").Margin=compact?new Thickness(10,0,0,0):new Thickness(0);
                Find<TextBlock>("Info").Margin=compact?new Thickness(8,2,8,6):new Thickness(24);
            };
            Find<Button>("Apply").Click+=delegate{Go(address.Text,false);};
            Find<Button>("Enter").Click+=delegate{Go(address.Text,false);};
            Find<Button>("Refresh").Click+=delegate{Go(address.Text,true);};
            Find<Button>("Up").Click+=delegate{Up();};
            Find<Button>("Back").Click+=delegate{Travel(-1);};
            Find<Button>("Forward").Click+=delegate{Travel(1);};
            Find<Button>("Stop").Click+=delegate{StopAnalysis();};
            Window.PreviewMouseDown+=(s,e)=>{
                if(e.ChangedButton==MouseButton.XButton1)Travel(-1);
                else if(e.ChangedButton==MouseButton.XButton2)Travel(1);
                else return;
                e.Handled=true;
            };
            Find<Button>("Clear").Click+=delegate{filter.Clear();Go(path,false);};
            Find<Button>("Copy").Click+=delegate{Act("Copy");};
            Find<Button>("Locate").Click+=delegate{Act("Folder");};
            filter.TextChanged+=delegate{Find<TextBlock>("Hint").Visibility=filter.Text.Length==0?Visibility.Visible:Visibility.Collapsed;};
            drives.SelectionChanged+=delegate{if(!updating && drives.SelectedItem!=null)Go(drives.SelectedItem+"\\",false);};
            mode.SelectionChanged+=delegate{if(!updating && path!=null)Go(path,false);};
            map.MouseMove+=(s,e)=>{
                var item=map.At(e.GetPosition(map));
                map.Hover(item);
                map.Cursor=item!=null && item.Full!=null?Cursors.Hand:Cursors.Arrow;
                Describe(item??selected);
            };
            map.MouseLeave+=delegate{map.Hover(null);Describe(selected);};
            map.MouseLeftButtonDown+=async (s,e)=>{
                map.Focus();
                await ClickTile(map.At(e.GetPosition(map)),e.ClickCount);
            };
            map.MouseWheel+=(s,e)=>{
                e.Handled=true;
                // 触控板惯性滚动只进入一层，反向操作可立即返回。
                if(!WheelStep(e.Delta))return;
                if(e.Delta<0)Up();
                else if(e.Delta>0)Open(map.At(e.GetPosition(map),true));
            };
            // 列表溢出时固定滚动条宽度，避免每次缩放都先按无滚动条宽度重排所有可见行。
            // 内容重新放得下时交还自动布局，短列表保留完整宽度。
            list.AddHandler(ScrollViewer.ScrollChangedEvent,new ScrollChangedEventHandler((s,e)=>{
                var visibility=e.ExtentHeight>e.ViewportHeight?ScrollBarVisibility.Visible:ScrollBarVisibility.Auto;
                if(ScrollViewer.GetVerticalScrollBarVisibility(list)!=visibility)
                    ScrollViewer.SetVerticalScrollBarVisibility(list,visibility);
            }));
            list.SelectionChanged+=delegate{if(!updating)Select(list.SelectedItem as SpaceItem);};
            list.MouseDoubleClick+=(s,e)=>{if(Row(e)!=null)Open(Row(e));};
            list.PreviewMouseRightButtonDown+=(s,e)=>Menu(Row(e));
            map.MouseRightButtonDown+=(s,e)=>Menu(map.At(e.GetPosition(map)));
            Window.PreviewKeyDown+=(s,e)=>{
                if(drives.IsDropDownOpen || mode.IsDropDownOpen)return;
                bool ctrl=(Keyboard.Modifiers & ModifierKeys.Control)!=0;
                var copy=CopyShortcut(e.Key,Keyboard.Modifiers);
                if(e.Key==Key.Escape){if(loading)StopAnalysis();else Window.Close();}
                else if(e.SystemKey==Key.Left)Travel(-1);
                else if(e.SystemKey==Key.Right)Travel(1);
                else if(e.Key==Key.F5)Go(address.Text,true);
                else if(ctrl && e.Key==Key.L){address.Focus();address.SelectAll();}
                else if(ctrl && e.Key==Key.F){filter.Focus();filter.SelectAll();}
                else if(e.SystemKey==Key.Up)Up();
                else if(e.Key==Key.Enter && (address.IsKeyboardFocused || filter.IsKeyboardFocused))Go(address.Text,false);
                else if(e.Key==Key.Enter && list.IsKeyboardFocusWithin)Open(selected);
                else if(copy!=null && !address.IsKeyboardFocused && !filter.IsKeyboardFocused)Act(copy);
                else return;
                e.Handled=true;
            };
            timer.Tick+=async delegate{await Poll();};
            Window.Closed+=delegate{timer.Stop();version++;Release();};
#if PORTABLE
            Find<Button>("Local").Click+=delegate{
                try{
                    Process.Start(typeof(Search).Assembly.Location,"--space-local");
                    Window.Close();
                }catch(Exception e){LocalDiagnostics.Error(DiagnosticEvent.SpaceLaunch,e);Text("Status",e.Message);}
            };
#endif
            Select(null);
        }
        void FitWindow(Size work){
            // 工作区已扣除任务栏并换算为逻辑像素，两个方向共用较小的缩放系数。
            double scale=Math.Min(1,Math.Min(work.Width/Window.Width,work.Height/Window.Height));
            initialSize=new Size(Window.Width*scale,Window.Height*scale);
            Window.MinWidth=Math.Min(Window.MinWidth,initialSize.Width);
            Window.MinHeight=Math.Min(Window.MinHeight,initialSize.Height);
            Window.Width=initialSize.Width;
            Window.Height=initialSize.Height;
        }
        SpaceItem Row(MouseEventArgs e){
            var row=ItemsControl.ContainerFromElement(list,e.OriginalSource as DependencyObject) as ListBoxItem;
            return row==null?null:row.DataContext as SpaceItem;
        }
        bool WheelStep(int delta){
            int sign=Math.Sign(delta);
            bool step=sign!=direction || !wheel.IsRunning || wheel.ElapsedMilliseconds>=180;
            wheel.Restart();direction=sign;
            return step;
        }
        void Describe(SpaceItem item){
            if(described==item && item!=null)return;
            described=item;
            Text("Detail",item==null?"单击目录原地展开，滚轮进入或返回上级，右键查看更多操作":item.Detail);
        }
        void Select(SpaceItem item){
            selected=item;map.Select(item);
            updating=true;
            list.SelectedItem=item!=null && root!=null && root.Children.Contains(item)?item:null;
            if(list.SelectedItem!=null)list.ScrollIntoView(item);
            updating=false;
            Describe(item);
            Find<Button>("Copy").IsEnabled=Find<Button>("Locate").IsEnabled=item!=null && item.Full!=null;
        }
        void Menu(SpaceItem item){
            Select(item);
            if(item==null || item.Full==null)return;
            var menu=owner.CommandMenu(map,System.Windows.Controls.Primitives.PlacementMode.MousePoint);
            if(item.Folder)menu.Items.Add(Entry("进入目录",delegate{Open(item);},icon:"\uE8E5"));
            menu.Items.Add(Entry("打开所在目录",delegate{Act("Folder");},icon:"\uE8B7"));
            var copy=Entry("复制项目",delegate{Act("CopyFiles");},icon:"\uE8C8");
            copy.InputGestureText="Ctrl+C";
            menu.Items.Add(copy);
            var path=Entry("复制完整路径",delegate{Act("Copy");},icon:"\uE71B");
            path.InputGestureText="Ctrl+Shift+C";
            menu.Items.Add(path);
            menu.IsOpen=true;
        }
        async Task ClickTile(SpaceItem item,int clicks){
            // 首击后图块可能已展开，第二击不能误打开刚出现在鼠标下的文件。
            if(clicks!=1){
                if(clicks==2 && item!=null && item==selected && !item.Folder)Open(item);
                return;
            }
            Select(item);
            if(item==null || !item.Folder || item.Full==null)return;
            if(!map.HasRoom(item)){
                Text("Detail","图块太小，可向上滚动滚轮进入目录，或放大窗口后再展开。");
                return;
            }
            if(map.CanExpand(item))await Expand(item.Full,version);
        }
        void Open(SpaceItem item){
            if(item==null || item.Full==null)return;
            if(item.Folder)Go(item.Full,false);
            else{Select(item);Act("Folder");}
        }
        void Act(string action){
            if(selected==null || selected.Full==null)return;
            try{
                if(action=="Copy"){Clipboard.SetText(selected.Full);Text("Status","已复制完整路径");return;}
                if(GetFileAttributesW(@"\\?\"+selected.Full)==UInt32.MaxValue)throw new IOException("项目已移动或无法访问，请刷新。");
                if(action=="CopyFiles"){
                    Clipboard.SetDataObject(FileActions.FileList(new[]{selected.Full},false),true);
                    Text("Status","已复制 1 个项目");
                    return;
                }
                Process.Start(Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.Windows),"explorer.exe"),"/select,\""+selected.Full+"\"");
            }catch(Exception e){FileActions.Report(action,e);Dialogs.Info(e.Message,"文件操作失败",Window);}
        }
        void Travel(int step){
            int next=position+step;
            if(next<0 || next>=history.Count)return;
            position=next;
            Go(history[position],false);
        }
        void Track(string location){
            if(position<0 || history[position]!=location){
                history.RemoveRange(position+1,history.Count-position-1);
                history.Add(location);
                if(history.Count>48)history.RemoveAt(0);
                position=history.Count-1;
            }
            Find<Button>("Back").IsEnabled=position>0;
            Find<Button>("Forward").IsEnabled=position+1<history.Count;
        }
        void SetBusy(bool busy){
            loading=busy;
            progress.Visibility=Find<Button>("Stop").Visibility=busy?Visibility.Visible:Visibility.Collapsed;
            Find<Button>("Refresh").Visibility=busy?Visibility.Collapsed:Visibility.Visible;
        }
        void StopAnalysis(){
            if(!loading)return;
            if(expanding){expanding=false;return;}
            version++;timer.Stop();SetBusy(false);
            if(root==null)Text("Info","已停止，按 F5 重新统计");
            Text("Status",root==null?"已停止":"已停止  ·  当前为预览，按 F5 重新统计");
            Release();
        }
        void Up(){
            if(path==null || path.Length<=3)return;
            Go(path.Substring(0,Math.Max(3,path.LastIndexOf('\\'))),false);
        }
        internal async void Start(string folder,string query){
            int id=++version;
            timer.Stop();expanding=false;
            SetBusy(false);
            root=null;list.ItemsSource=null;map.Show(null);Select(null);
            filter.Text=query;
            Text("Info","正在连接索引…");
            try{
                var volumes=await Request<object[][]>(0,"progress");
                if(id!=version)return;
                if(Window.Owner==null)LocalDiagnostics.Volumes(volumes);
                var letters=volumes.Select(x=>Convert.ToString(x[0])).ToArray();
                updating=true;drives.ItemsSource=letters;updating=false;
                if(letters.Length==0)throw new IOException("没有可用的索引卷");
                string drive=letters.FirstOrDefault(x=>query.StartsWith(x,StringComparison.OrdinalIgnoreCase));
                if(drive==null && owner.Current!=null && owner.Current.Full!=null)
                    drive=letters.FirstOrDefault(x=>owner.Current.Full.StartsWith(x,StringComparison.OrdinalIgnoreCase));
                Go(folder??(drive??letters[0])+"\\",false);
            }catch(Exception e){if(id==version){LocalDiagnostics.Error(DiagnosticEvent.SpaceConnect,e);Text("Info",e.Message);}}
        }
        string Args(int id,string value,string session=null){return (session??token)+"\n"+id+"\n"+value;}
        async Task ReleaseSession(int id,string session){
            try{await Request<int[]>(5,Args(id,"page-progress\n",session));}
            catch(Exception e){LocalDiagnostics.Error(DiagnosticEvent.SpaceRelease,e);}
        }
        async void Release(){
            int id=version;
            await queue.WaitAsync();
            try{if(id==version)await ReleaseSession(id,token);}
            finally{queue.Release();}
        }
        async Task Poll(){
            if(!owner.watch || loading || polling || !Window.IsActive || address.Text!=path || filter.Text.Trim()!=applied)return;
            int id=version;
            polling=true;
            try{
                bool changed=await Request<bool>(11,Args(id,""));
                if(changed && !loading && id==version && address.Text==path && filter.Text.Trim()==applied)Go(path,false,true);
            }catch(Exception e){
                if(id==version){
                    LocalDiagnostics.Error(DiagnosticEvent.SpacePoll,e);
                    timer.Stop();Text("Status","自动更新暂停，按 F5 刷新。"+e.Message);
                }
            }finally{polling=false;}
        }
        static string Payload(string location,string query,string[] excluded,bool allocated,bool refresh){
            using(var stream=new MemoryStream()){
                var json=new DataContractJsonSerializer(typeof(object[]),new[]{typeof(string[])});
                json.WriteObject(stream,new object[]{location,query,excluded,allocated,refresh});
                return Encoding.UTF8.GetString(stream.ToArray());
            }
        }
        void Go(string location,bool refresh,bool automatic=false){
            if(String.IsNullOrWhiteSpace(location)){Text("Status","请输入本机目录");return;}
            // 兼容资源管理器的“复制为路径”，不裁剪索引中目录名自身的空格。
            string quoted=location.Trim();
            if(quoted.Length>=2 && quoted[0]=='"' && quoted[quoted.Length-1]=='"')
                location=quoted.Substring(1,quoted.Length-2);
            location=location.Replace('/','\\').TrimEnd('\\');
            if(location.Length<2 || location[1]!=':' || (location.Length>2 && location[2]!='\\') ||
                Char.ToUpperInvariant(location[0])<'A' || Char.ToUpperInvariant(location[0])>'Z' ||
                location.Substring(2).IndexOfAny("*?:\"<>|".ToCharArray())>=0 ||
                location.Any(Char.IsControl) || location.Contains(@"\\") || location.Split('\\').Any(x=>x=="." || x=="..")){
                Text("Status","请输入本机绝对路径，例如 D:\\资料");return;
            }
            location=Char.ToUpperInvariant(location[0])+location.Substring(1);
            if(location.Length==2)location+="\\";
            Track(location);
            Load(location,refresh,automatic);
        }
        async void Capacity(int id,string drive){
            // 使用系统报告的整盘容量，图中未计入的文件和系统空间不能当作剩余容量。
            try{
                var summary=await Task.Run(()=>{
                    var disk=new DriveInfo(drive);
                    return drive+"  可用 "+SpaceItem.Format((ulong)disk.AvailableFreeSpace)+" / "+SpaceItem.Format((ulong)disk.TotalSize);
                });
                if(version==id)Text("Capacity",summary);
            }catch(Exception e){
                if(version==id){
                    LocalDiagnostics.Error(DiagnosticEvent.SpaceCapacity,e);
                    Text("Capacity","无法读取磁盘容量");
                    Find<TextBlock>("Capacity").ToolTip=e.Message;
                }
            }
        }
        // 管道仍逐批让出，只有预览、完成和定时进度需要回到界面线程。
        async Task<object[]> NextBatch(int id,string arg,string session=null){
            var clock=Stopwatch.StartNew();
            while(true){
                var data=await Request<object[]>(32,Args(id,arg,session)).ConfigureAwait(false);
                string phase=(string)data[0];
                if(Volatile.Read(ref version)!=id || phase=="done" || phase=="index" ||
                   ((IList)data[5]).Count!=0 || clock.ElapsedMilliseconds>=80)return data;
                arg="";
            }
        }
        // 子目录复用统计协议，但使用独立会话，保留根目录的轮询、历史和右侧列表。
        async Task<SpaceItem> ReadDetail(string folder,int id,ulong total,bool automatic){
            string arg=Payload(folder,applied,excluded,mode.SelectedIndex==1,false);
            while(id==version && (automatic || expanding)){
                var data=await NextBatch(id,arg,detailToken);
                if(id!=version || (!automatic && !expanding))break;
                arg="";
                if((string)data[0]=="done"){
                    int skipped=Convert.ToInt32(data[3]);
                    if(skipped>0)LocalDiagnostics.Error(DiagnosticEvent.SpaceSkipped,null,1,skipped);
                    return SpaceItem.Read(folder,(IList)data[5],total);
                }
                if((string)data[0]=="index")await Task.Delay(75);
            }
            return null;
        }
        async Task Expand(string folder,int id){
            await queue.WaitAsync();
            try{
                if(id!=version)return;
                var item=map.Find(folder);
                if(!map.CanExpand(item))return;
                string status=Find<TextBlock>("Status").Text;
                expanding=true;SetBusy(true);progress.IsIndeterminate=true;
                Text("Status","正在展开 "+folder+"…");
                try{
                    var detail=await ReadDetail(folder,id,root.Bytes,false);
                    if(detail!=null){
                        if(detail.Bytes==0)status="此目录下没有可显示的匹配项。";
                        else{
                            map.Expand(detail);
                            if(item.Bytes!=detail.Bytes || item.Files!=detail.Files)
                                status="子项按目录单独统计，硬链接、筛选或文件变动可能造成合计差异。";
                        }
                    }
                }catch(Exception e){if(id==version && expanding)LocalDiagnostics.Error(DiagnosticEvent.SpaceExpand,e);status="展开目录失败，"+e.Message;}
                if(id==version){
                    Text("Status",expanding?status:"已停止展开");
                    expanding=false;SetBusy(false);
                }
                await ReleaseSession(id,detailToken);
            }finally{queue.Release();}
        }
        // 先按父子顺序核验已展开的目录，整批完成再换图，避免轮询让用户刚展开的分支消失。
        async Task<List<SpaceItem>> RefreshDetails(SpaceItem result,int id){
            var details=new List<SpaceItem>();
            try{
                foreach(string folder in map.ExpandedPaths){
                    var item=SpaceMap.Find(result,details,folder);
                    if(item==null || !item.Folder)continue;
                    var detail=await ReadDetail(folder,id,result.Bytes,true);
                    if(id!=version)break;
                    if(detail.Bytes>0)details.Add(detail);
                }
            }catch(Exception e){
                if(id==version)LocalDiagnostics.Error(DiagnosticEvent.SpaceExpand,e,1);
            }
            await ReleaseSession(id,detailToken);
            return details;
        }
        async void Load(string location,bool refresh,bool automatic){
            int id=++version;
            expanding=false;
            SetBusy(true);timer.Stop();
            var clock=Stopwatch.StartNew();
            Find<Button>("Local").Visibility=Visibility.Collapsed;
            path=location;address.Text=path;address.ToolTip=path;address.CaretIndex=path.Length;
            applied=filter.Text.Trim();
            updating=true;drives.SelectedItem=path.Substring(0,2);updating=false;
            Find<Button>("Up").IsEnabled=path.Length>3;
            if(!automatic)Text("Capacity","");
            if(drives.SelectedItem!=null)Capacity(id,drives.SelectedItem.ToString());
            excluded=owner.excluded.ToArray();
            bool allocated=mode.SelectedIndex==1;
            var key=Payload(path,applied,excluded,allocated,false);
            snapshots.RemoveAll(x=>x.Age.Elapsed.TotalSeconds>30 || refresh);
            var cached=snapshots.Find(x=>x.Key==key);
            if(!automatic && cached!=null)Present(cached.Tree,0,0);
            else if(!automatic){
                root=null;list.ItemsSource=null;map.Show(null);Select(null);
                Text("Total","—");Text("Count","");Text("Scope",path);
                Text("Info","正在统计可访问的文件…");
            }
            bool preview=root!=null;
            progress.IsIndeterminate=true;
            Text("Status",preview?"正在更新上次结果…":"正在同步索引…");
            await queue.WaitAsync();
            try{
                if(id!=version)return;
                string arg=refresh?Payload(path,applied,excluded,allocated,true):key;
                while(id==version){
                    var data=await NextBatch(id,arg);
                    if(id!=version)return;
                    arg="";
                    string phase=(string)data[0];
                    var tiles=(IList)data[5];
                    if(phase=="done" || (!preview && tiles.Count>0)){
                        var result=SpaceItem.Read(path,tiles);
                        List<SpaceItem> details=null;
                        if(automatic && map.ExpandedPaths.Any())details=await RefreshDetails(result,id);
                        if(id!=version)return;
                        int skipped=Convert.ToInt32(data[3]);
                        if(phase=="done" && skipped>0)LocalDiagnostics.Error(DiagnosticEvent.SpaceSkipped,null,0,skipped);
                        Present(result,skipped,Convert.ToInt32(data[4]),details);
                    }
                    if(phase=="done"){
                        snapshots.RemoveAll(x=>x.Key==key);
                        snapshots.Add(new Snapshot{Key=key,Tree=root});
                        if(snapshots.Count>6)snapshots.RemoveAt(0);
                        // 整盘分配大小查询耗时较长，降低自动刷新的占空比。
                        timer.Interval=TimeSpan.FromSeconds(Math.Min(60,Math.Max(4,clock.Elapsed.TotalSeconds*5)));
                        timer.Start();break;
                    }
                    int total=Convert.ToInt32(data[2]),done=Convert.ToInt32(data[1]);
                    progress.IsIndeterminate=total==0;progress.Maximum=Math.Max(1,total);progress.Value=done;
                    Text("Status",phase=="index"?"正在准备索引和文件属性…":String.Format((preview?"上次结果  ·  ":root!=null?"部分结果  ·  ":"")+"{0}    {1:N0} / {2:N0}",phase=="check"?"核验文件":"汇总大小",done,total));
                    if(phase=="index")await Task.Delay(75);
                }
            }catch(Exception e){
                if(id==version){
                    LocalDiagnostics.Error(DiagnosticEvent.Space,e);
                    snapshots.RemoveAll(x=>x.Key==key);
                    string message=e.Message;
                    if(message.Contains("卷记录无效"))message="请确认索引服务已升级到支持空间分析的版本，并检查目录路径。";
#if PORTABLE
                    if(Service.UsingService && e.Message.Contains("卷记录无效")){
                        message+="\n也可以使用内置索引，以当前用户权限扫描本机磁盘。";
                        Find<Button>("Local").Visibility=Visibility.Visible;
                    }
#endif
                    if(!automatic){root=null;map.Show(null);list.ItemsSource=null;Select(null);Text("Count","");Text("Total","—");Text("Info",message);}
                    Text("Status","统计失败，按 F5 重试。"+message);
                }
            }finally{
                queue.Release();
                if(id==version)SetBusy(false);
            }
        }
        void Present(SpaceItem result,int skipped,int duplicates,List<SpaceItem> details=null){
            // 轮询确认内容相同时保留列表滚动位置、选择和已排版的图块，仍更新状态。
            bool changed=root==null || !root.SameTree(result);
            if(changed || !map.SameDetails(details)){
                string keep=selected==null?null:selected.Full;
                if(changed){root=result;list.ItemsSource=root.Children;}
                map.Show(root,details);
                Select(map.Find(keep));
            }
            Text("Info",root.Files==0?"没有可统计的文件，请检查目录、筛选条件和访问权限。":root.Bytes==0?"匹配文件的统计大小均为零。":"");
            Text("Total",root.Size);Text("Count",root.Files.ToString("N0")+" 个文件");
            Text("Scope",path);
            Text("Status",(mode.SelectedIndex==0?"文件大小":"磁盘占用")+"  ·  仅统计索引内可访问的文件"+
                (duplicates>0?"  ·  已合并 "+duplicates.ToString("N0")+" 个硬链接":"")+
                (skipped>0?"  ·  未能取得 "+skipped.ToString("N0")+" 项大小":"")+
                (applied.Length>0?"  ·  筛选中，实时条件按 F5 更新":"")+(!owner.watch?"  ·  自动更新已关闭":""));
        }
    }
}
