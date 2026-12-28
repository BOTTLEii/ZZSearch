using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Text;
using System.Threading.Tasks;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Media;
using Forms=System.Windows.Forms;

partial class Search {
    string location="";
    string verifiedFolder;
    string[] drivesShown=new string[0];
    readonly List<string> places=new List<string>();
    readonly Dictionary<string,string> overrides=new Dictionary<string,string>();
    Locations detected=new Locations();
    Task detection;
    bool legacyLocations;
    bool EmptySearch {get{return location=="" && input.Text.Trim().Length==0 && Get<ComboBox>("Category").SelectedIndex==0;}}

    // 下载分组沿用旧注册表键，保留升级前手动指定的目录。
    static string LocationSetting(string app){
        return "Location-"+(app==Locations.Browser?"浏览器下载":app);
    }
    const int SidebarRange=256;
    int sidebarOffset;
    double sidebarDefault;
    void SetupSplitter(){
        var layout=Get<Grid>("ResultsLayout");
        var splitter=Get<GridSplitter>("SidebarSplitter");
        layout.SizeChanged+=(s,e)=>{if(e.WidthChanged)FitSidebar();};
        Action remember=delegate{
            var column=layout.ColumnDefinitions[1];
            int offset=(int)Math.Round(column.Width.Value-sidebarDefault);
            if(sidebarOffset==offset || !splitter.IsEnabled)return;
            sidebarOffset=offset;
            SaveSettings();
        };
        splitter.DragCompleted+=(s,e)=>{if(!e.Canceled)remember();};
        splitter.KeyUp+=(s,e)=>{
            if(e.Key==System.Windows.Input.Key.Left || e.Key==System.Windows.Input.Key.Right)remember();
        };
        splitter.MouseDoubleClick+=(s,e)=>{
            sidebarOffset=0;
            FitSidebar();
            SaveSettings();
            e.Handled=true;
        };
    }
    void FitSidebar(){
        var layout=Get<Grid>("ResultsLayout");
        var column=layout.ColumnDefinitions[1];
        // 记住相对默认宽度的偏移。窗口暂时变窄时给结果列留出空间，不覆盖原偏好。
        double width=Math.Floor(layout.ActualWidth);
        sidebarDefault=Math.Max(166,Math.Min(308,Math.Round(width/5)));
        column.MinWidth=Math.Max(166,sidebarDefault-SidebarRange);
        column.MaxWidth=Math.Max(166,Math.Min(width-610,sidebarDefault+SidebarRange));
        column.Width=new GridLength(Math.Max(column.MinWidth,Math.Min(column.MaxWidth,sidebarDefault+sidebarOffset)));
        Get<GridSplitter>("SidebarSplitter").IsEnabled=column.MaxWidth>column.MinWidth;
    }
    void ReadPlaces(Microsoft.Win32.RegistryKey key){
        int offset=key.GetValue("SidebarOffset") as int? ?? 0;
        sidebarOffset=offset>=-SidebarRange && offset<=SidebarRange?offset:0;
        FitSidebar();
        places.Clear();overrides.Clear();
        foreach(string path in key.GetValue("Places") as string[]??new string[0]){
            string full=Locations.Local(path);
            if(full!=null && full.Length>3 && !places.Contains(full,StringComparer.OrdinalIgnoreCase))places.Add(full);
        }
        foreach(string app in Locations.Apps){
            string full=Locations.Local(key.GetValue(LocationSetting(app)) as string);
            if(full!=null && full.Length>3)overrides[app]=full;
        }
    }
    void SavePlaces(Microsoft.Win32.RegistryKey key){
        key.SetValue("SidebarOffset",sidebarOffset);
        key.SetValue("Places",places.ToArray());
        foreach(string app in Locations.Apps){
            if(overrides.ContainsKey(app))key.SetValue(LocationSetting(app),overrides[app]);
            else key.DeleteValue(LocationSetting(app),false);
        }
    }
    async Task DetectLocations(){
        verifiedFolder=null;
        try{
            detected=await Task.Run(()=>Locations.Detect());
            if(detected.Incomplete.Count>0)LocalDiagnostics.Error(DiagnosticEvent.LocationsPartial,null,0,detected.Incomplete.Count);
        }
        catch(Exception ex){
            LocalDiagnostics.Error(DiagnosticEvent.Locations,ex);
            detected=new Locations();
            detected.Incomplete.UnionWith(Locations.Apps);
            Text("Selected","无法识别软件目录，"+ex.Message);
        }
        if(!closed)DrawSidebar();
    }
    string[] AppPaths(string app){
        string path;
        return overrides.TryGetValue(app,out path)?new[]{path}:detected.Paths[app].ToArray();
    }
    string[] Roots(){
        if(location=="")return new string[0];
        bool app=Locations.Apps.Contains(location);
        var roots=app?AppPaths(location):new[]{location};
        if(roots.Length==0)throw new IOException("查询条件中未找到 "+location+" 的接收目录，请点右侧「…」指定目录。");
        if(roots.Any(path=>!drivesShown.Contains(path.Substring(0,3),StringComparer.OrdinalIgnoreCase)))
            throw new IOException("查询条件中的磁盘未纳入索引，请检查连接和索引范围，按 F5 重试。");
        if(roots.Length>128)throw new IOException("查询条件超过 128 个目录，请点「…」缩小范围。");
        return roots;
    }
    readonly Dictionary<string,Action<bool>> driveSelection=new Dictionary<string,Action<bool>>(StringComparer.OrdinalIgnoreCase);
    void Choose(string value){
        string previous=location;
        location=value;
        verifiedFolder=null;
        // 盘符列表未变时只切换选中色，保留按钮、滚动位置和当前鼠标命中区域。
        if(driveSelection.ContainsKey(previous) && driveSelection.ContainsKey(value)){
            driveSelection[previous](false);
            driveSelection[value](true);
        }else DrawSidebar();
        input.Focus();
        typed=Update(false,false);
    }
    void Pick(string app){
        using(var dialog=new Forms.FolderBrowserDialog{
            Description=app==null?"选择要检索的本地目录":"选择 "+app+" 的接收目录，替代自动识别的位置",
            ShowNewFolderButton=false
        }){
            if(dialog.ShowDialog()!=Forms.DialogResult.OK)return;
            string path=Locations.Local(dialog.SelectedPath);
            if(path==null || !Directory.Exists(path) || !drivesShown.Contains(path.Substring(0,3),StringComparer.OrdinalIgnoreCase)){
                Dialogs.Info("请选择已索引磁盘中可访问的本地目录。","ZZ Search",win);return;
            }
            if(app!=null && path.Length==3){
                Dialogs.Info("请选择具体的接收文件夹，避免将整个磁盘归入软件文件。","ZZ Search",win);return;
            }
            if(app!=null)overrides[app]=path;
            else if(path.Length>3 && !places.Contains(path,StringComparer.OrdinalIgnoreCase))places.Insert(0,path);
            SaveSettings();Choose(app??path);
        }
    }
    void LocationMenu(Button anchor,string key){
        var menu=CommandMenu(anchor);
        if(Locations.Apps.Contains(key)){
            bool manual=overrides.ContainsKey(key);
            var paths=AppPaths(key);
            string title=manual?"手动指定":detected.Incomplete.Contains(key)?"部分位置未能识别":"自动识别";
            menu.Items.Add(Entry(title+" · "+paths.Length+" 个目录",null));
            foreach(string path in paths){
                var item=Entry(path,delegate{Choose(path);});
                item.ToolTip=path+Environment.NewLine+"仅在此目录中搜索";
                menu.Items.Add(item);
            }
            menu.Items.Add(new Separator());
            menu.Items.Add(Entry("指定接收目录…",()=>Pick(key)));
            if(manual)menu.Items.Add(Entry("恢复自动识别",delegate{overrides.Remove(key);SaveSettings();Choose(key);}));
            if(key==Locations.Browser)menu.Items.Add(Entry("按下载目录汇总，可能包含其他来源的文件",null));
        }else{
            menu.Items.Add(Entry(key,null));
            menu.Items.Add(Entry("从侧栏移除",delegate{
                places.Remove(key);SaveSettings();
                if(String.Equals(location,key,StringComparison.OrdinalIgnoreCase))Choose("");else DrawSidebar();
            }));
        }
        menu.IsOpen=true;
    }
    void DrawSidebar(){
        var panel=Get<StackPanel>("LocationsPanel");
        panel.Children.Clear();
        driveSelection.Clear();
        Action<string> heading=text=>{
            var title=new TextBlock{Text=text,Margin=new Thickness(10,12,0,6),FontSize=12};
            title.SetResourceReference(TextBlock.ForegroundProperty,"Muted");
            panel.Children.Add(title);
        };
        Action<string,string,string,string,bool> row=(key,label,icon,tip,more)=>{
            var line=new DockPanel{Margin=new Thickness(0,1,0,1)};
            var button=new Button{Padding=new Thickness(9,6,4,6),ToolTip=tip,HorizontalContentAlignment=HorizontalAlignment.Stretch,
                Background=Brushes.Transparent,BorderThickness=new Thickness(2,0,0,0),BorderBrush=Brushes.Transparent};
            var content=new DockPanel();
            var glyph=new TextBlock{Text=icon,Style=(Style)win.FindResource("Glyph")};
            Action<bool> select=selected=>{
                button.FontWeight=selected?FontWeights.SemiBold:FontWeights.Normal;
                glyph.SetResourceReference(TextBlock.ForegroundProperty,selected?"Signal":"Accent");
                if(selected){
                    button.SetResourceReference(Button.BorderThicknessProperty,"LocationEdge");
                    button.SetResourceReference(Button.BackgroundProperty,"Selection");
                    button.SetResourceReference(Button.BorderBrushProperty,"Signal");
                }else{
                    button.Background=button.BorderBrush=Brushes.Transparent;
                    button.BorderThickness=new Thickness(2,0,0,0);
                }
            };
            select(key!=null && String.Equals(key,location,StringComparison.OrdinalIgnoreCase));
            if(key=="" || drivesShown.Contains(key,StringComparer.OrdinalIgnoreCase))driveSelection[key]=select;
            content.Children.Add(glyph);
            content.Children.Add(new TextBlock{Text=label,TextTrimming=TextTrimming.CharacterEllipsis});
            button.Content=content;
            System.Windows.Automation.AutomationProperties.SetName(button,label);
            button.Click+=delegate{if(key==null)Pick(null);else Choose(key);};
            if(more){
                var details=new Button{Content="…",Width=26,Padding=new Thickness(0),BorderBrush=Brushes.Transparent,Background=Brushes.Transparent,ToolTip="查看或管理目录"};
                System.Windows.Automation.AutomationProperties.SetName(details,"管理 "+label);
                details.Click+=delegate{LocationMenu(details,key);};
                button.PreviewMouseRightButtonUp+=(s,e)=>{e.Handled=true;LocationMenu(button,key);};
                DockPanel.SetDock(details,Dock.Right);line.Children.Add(details);
            }
            line.Children.Add(button);panel.Children.Add(line);
        };
        row("","全部位置","\uE7F4","取消位置限制",false);
        heading("本地位置");
        foreach(string drive in drivesShown)row(drive,drive[0]+" 盘","\uEDA2",drive,false);
        if(location.Length==3 && location.EndsWith(@":\") && !drivesShown.Contains(location,StringComparer.OrdinalIgnoreCase))
            row(location,location[0]+" 盘（离线）","\uEDA2",location,false);
        row(null,"指定目录…","\uE838","选择目录并保留在侧栏",false);
        heading("软件文件");
        string[] icons={"\uE8F2","\uE8BD","\uE896"};
        for(int i=0;i<Locations.Apps.Length;i++){
            string app=Locations.Apps[i];
            string tip=String.Join(Environment.NewLine,AppPaths(app));
            if(tip=="")tip="未识别到目录，点「…」手动指定";
            row(app,app,icons[i],tip,true);
        }
        // 在软件菜单中只选一个接收目录时，保留可见的临时选中项。
        if(location.Length>3 && !Locations.Apps.Contains(location) && !places.Contains(location,StringComparer.OrdinalIgnoreCase))
            row(location,Path.GetFileName(location),"\uE838",location,false);
        if(places.Count>0)heading("常用目录");
        foreach(string path in places)row(path,Path.GetFileName(path),"\uE838",path,true);
    }

    // 软件文件在每个或分支都限定文件。旧服务还要把目录写入每个分支，保留引号内的竖线。
    static string LocationQuery(string word,string[] roots,bool files){
        string header="";
        if(word.StartsWith("auto: ",StringComparison.Ordinal)){
            header="auto: ";word=word.Substring(6).TrimStart();
        }
        int space=word.IndexOf(' ');
        if(space>0 && word.StartsWith("filter:",StringComparison.Ordinal) &&
            new[]{"文档","图片","视频","音频","程序"}.Contains(word.Substring(7,space-7))){
            header+=word.Substring(0,space+1);word=word.Substring(space+1).TrimStart();
        }
        if(word.StartsWith("找:",StringComparison.Ordinal)){
            // 中文条件解析后已经限定文件。
            if(roots==null)return header+word;
            throw new IOException("查询条件中的「找:」与位置组合需要升级索引服务。");
        }
        string prefix=files?"file:":"";
        if(roots!=null){
            string paths=String.Join(" | ",roots.Select(path=>"\""+path.TrimEnd('\\')+"\\\""));
            prefix=(files?"file: ":"")+(roots.Length>1?"< "+paths+" >":paths);
        }
        if(word.Length==0)return header+prefix;
        var result=new StringBuilder(header+prefix+" ");
        bool quote=false;
        bool empty=true;
        foreach(char ch in word){
            result.Append(ch);
            if(ch=='"')quote=!quote;
            if(!quote && ch=='|'){
                if(empty)throw new IOException("查询条件中的 | 两侧都需要填写关键词。");
                result.Append(" "+prefix+" ");
                empty=true;
            }else if(!Char.IsWhiteSpace(ch))empty=false;
        }
        if(empty)throw new IOException("查询条件中的 | 两侧都需要填写关键词。");
        return result.ToString();
    }
#if !PORTABLE || ISOLATED_TEST
    async Task CheckSidebar(FrameworkElement root,Action layout,Func<string,Task> search,Func<Task> waitRows){
        // 固定搜索仓库样本，避免读取真实聊天目录中的文件。
        string source=Path.Combine(Environment.CurrentDirectory,"DesktopSearch");
        string engine=Path.Combine(Environment.CurrentDirectory,"Engine");
        string drive=Path.GetPathRoot(source);
        if(!drivesShown.Contains(drive,StringComparer.OrdinalIgnoreCase))throw new Exception("测试盘未索引");
        foreach(var size in new[]{new Size(804,350),new Size(1064,610)}){
            root.Measure(size);root.Arrange(new Rect(new Point(),size));root.UpdateLayout();
            await Task.Delay(50);
            root.Measure(size);root.Arrange(new Rect(new Point(),size));root.UpdateLayout();
            if(grid.ActualWidth<590 || grid.Columns.Sum(c=>c.ActualWidth)>grid.ActualWidth+1 ||
                Get<StackPanel>("LocationsPanel").ActualWidth<110)throw new Exception("侧栏或列宽异常 "+grid.ActualWidth+" "+grid.Columns.Sum(c=>c.ActualWidth)+" "+Get<StackPanel>("LocationsPanel").ActualWidth);
        }
        await search("Search.xaml | Query.rs");
        Choose(source);await typed;
        if(grid.Items.Count!=1)throw new Exception("目录或分组越界 "+grid.Items.Count+" "+Get<TextBlock>("Message").Text);
        await waitRows();
        if(Current.Full!=Path.Combine(source,"Search.xaml"))throw new Exception("目录结果错误");
        input.Text="Search.xa";
        if(Current!=null || SelectionCount!=0)throw new Exception("换词时仍能操作旧选择");
        await typed;await waitRows();
        if(Current==null || Current.Full!=Path.Combine(source,"Search.xaml") ||
            !Current.NameView.Inlines.OfType<System.Windows.Documents.Run>().Any(r=>r.FontWeight==FontWeights.SemiBold && r.Text=="Search.xa"))
            throw new Exception("同路径换词后高亮未更新");
        await search("");
        if(grid.Items.Count==0 || Visible().Any(x=>!x.Full.StartsWith(source+"\\",StringComparison.OrdinalIgnoreCase)))throw new Exception("空关键词越界");
        if(!legacyLocations){
            await search("找:的xaml");
            // 空间分析和转换面板也使用 XAML，逐条核对目录中的窗口文件。
            var expected=new HashSet<string>(Directory.GetFiles(source,"*.xaml"),StringComparer.OrdinalIgnoreCase);
            if(!expected.Contains(Path.Combine(source,"Search.xaml")) || grid.Items.Count!=expected.Count)
                throw new Exception("目录内中文条件失败，预期 "+expected.Count+" 项，实际 "+grid.Items.Count+" 项");
            SelectEveryRow(true);
            try{
                string paths=await SelectedPaths();
                if(!expected.SetEquals(paths.Split(new[]{Environment.NewLine},StringSplitOptions.RemoveEmptyEntries)))
                    throw new Exception("目录内 XAML 路径不一致");
            }finally{SelectEveryRow(false);}
        }
        await search("Search.xaml | Query.rs");
        detected.Paths[Locations.WeChat].AddRange(new[]{source,engine});
        Choose(Locations.WeChat);await typed;
        if(grid.Items.Count!=2)throw new Exception("多目录合并失败 "+grid.Items.Count+" "+Get<TextBlock>("Message").Text);
        await search(@"regex:""^(Search\.xaml|Query\.rs)$""");
        if(grid.Items.Count!=2)throw new Exception("带引号的正则条件失败");
        await search("Search.xaml | Query.rs");
        excluded.Add(engine);
        await Update(false,true);
        if(grid.Items.Count!=1)throw new Exception("排除失效");
        excluded.Clear();
        Choose(Locations.QQ);await typed;
        if(grid.Items.Count!=0 || !Get<TextBlock>("Message").Text.Contains("未找到"))throw new Exception("空范围退回了全盘");
        Choose(Path.Combine(source,"Missing-"+Guid.NewGuid().ToString("N")));await typed;
        if(grid.Items.Count!=0 || !Get<TextBlock>("Message").Text.Contains("不可访问"))throw new Exception("失效目录未提示");
        overrides[Locations.QQ]=source;
        Choose(Locations.QQ);await typed;
        if(grid.Items.Count!=1)throw new Exception("手动指定失败");
        string sandbox=@"Software\ZZSearch\SidebarTest-"+Guid.NewGuid().ToString("N");
        try{
            using(var key=Microsoft.Win32.Registry.CurrentUser.CreateSubKey(sandbox)){
                overrides[Locations.Browser]=engine;
                places.Add(engine);SavePlaces(key);
                if(!Equals(key.GetValue("Location-浏览器下载"),engine))throw new Exception("下载目录配置键不兼容");
                places.Clear();overrides.Clear();ReadPlaces(key);ReadPlaces(key);
                if(places.Single()!=engine || overrides[Locations.QQ]!=source || overrides[Locations.Browser]!=engine)throw new Exception("目录设置保存失败");
                overrides.Clear();SavePlaces(key);ReadPlaces(key);
                if(overrides.Count!=0)throw new Exception("恢复自动识别失败");
            }
        }finally{Microsoft.Win32.Registry.CurrentUser.DeleteSubKey(sandbox,false);}
        Choose(drive);await typed;await waitRows();
        if(grid.Items.Count<2 || Visible().Any(x=>!x.Full.StartsWith(drive,StringComparison.OrdinalIgnoreCase)))throw new Exception("盘符筛选失败");
        Choose("");await typed;
        await search("");
        layout();
        if(!EmptySearch || Get<StackPanel>("Examples").Visibility!=Visibility.Visible)throw new Exception("返回全部位置失败");
    }
#endif
}
