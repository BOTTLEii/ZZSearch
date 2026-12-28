#if !PORTABLE || ISOLATED_TEST
using System;
using System.Collections;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Threading.Tasks;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Media;
using System.Windows.Media.Imaging;

partial class Search {
    sealed partial class SpaceWindow {
        internal int Check(Application app){
            app.ShutdownMode=ShutdownMode.OnExplicitShutdown;
            app.Startup+=async delegate{
                try{
                    using(var log=new StreamWriter("SpaceCheck.log")){
                        log.AutoFlush=true;
                        // 模拟首次打开时，容量查询先在后台格式化大小，随后界面线程绑定色块。
                        await Task.Run(()=>SpaceItem.Format(1024));
                        CheckWindowSize(log);
                        CheckLayout(log);
                        bool stress=Environment.GetCommandLineArgs().Contains("--space-stress");
                        if(stress)StressLayout(log);
                        if(Environment.GetCommandLineArgs().Contains("--space-resize")){
                            StressResize(log,64,1920,1080,false);
                            StressResize(log,128,2560,1440,true);
                        }
#if ISOLATED_TEST
                        await CheckService(log);
                        if(stress)await StressSpace(log);
                        if(Environment.GetCommandLineArgs().Contains("--space-volume")){
                            string drive=Path.GetPathRoot(Environment.CurrentDirectory);
                            foreach(bool allocated in new[]{false,true})for(int i=0;i<2;i++){
                                var watch=System.Diagnostics.Stopwatch.StartNew();
                                var whole=await ReadSpace(drive,"",allocated,log,allocated && i==0);
                                if(whole.Files==0 || whole.Bytes==0 || whole.Children.Count>129)
                                    throw new Exception("整盘汇总异常");
                                foreach(var group in whole.Children.Where(x=>x.Folder)){
                                    if(group.Children.Sum(x=>x.Files)!=group.Files ||
                                        group.Children.Aggregate(0UL,(sum,x)=>sum+x.Bytes)!=group.Bytes)
                                        throw new Exception("目录与子项汇总不符");
                                }
                                log.WriteLine((allocated?"drive_allocated_ms=":"drive_ms=")+watch.ElapsedMilliseconds);
                            }
                        }
#endif
                        if(Environment.GetCommandLineArgs().Contains("--space-matrix"))CheckEnvironments(log);
                        log.WriteLine("OK");
                    }
                    app.Shutdown(0);
                }catch(Exception e){File.AppendAllText("SpaceCheck.log",e.ToString());app.Shutdown(1);}
            };
            return app.Run();
        }
        static void Stats(TextWriter log,string label,List<double> ms){
            ms.Sort();
            log.WriteLine("{0} n={1} median_ms={2:F2} p95_ms={3:F2} max_ms={4:F2}",label,ms.Count,(ms[(ms.Count-1)/2]+ms[ms.Count/2])/2,ms[(ms.Count*95-1)/100],ms.Last());
        }
        static List<object[]> SampleRows(int groups,bool unique){
            var rows=new List<object[]>();
            for(int i=0;i<groups;i++)rows.Add(new object[]{0,(unique?"素材目录 ":"目录")+i,true,78000,12});
            for(int i=1;i<=groups;i++){
                for(int j=1;j<=12;j++){
                    string name=unique?"测试素材-"+i+"-第"+j+"版-原始文件.jpg":"测试素材"+j+".jpg";
                    rows.Add(new object[]{i,name,false,j*1000,1});
                }
            }
            return rows;
        }
        // 往返拉伸窗口，分别覆盖重复标签和接近显示上限的长文件名。首帧单独计时。
        void StressResize(TextWriter log,int groups,int width,int height,bool unique){
            var rows=SampleRows(groups,unique);
            root=null;
            var clock=System.Diagnostics.Stopwatch.StartNew();
            Present(SpaceItem.Read(path,rows),0,0);
            var panel=(FrameworkElement)Window.Content;
            Action<int> fit=delta=>{
                var size=new Size(width-delta*6,height-delta*3);
                panel.Measure(size);panel.Arrange(new Rect(size));panel.UpdateLayout();
            };
            fit(0);
            double cold=clock.Elapsed.TotalMilliseconds;
            var first=map.At(new Point(16,10));
            if(first==null || !first.Folder)throw new Exception("缩放前未命中目录");
            int gc=GC.CollectionCount(0);
            var timings=new List<double>();
            for(int i=1;i<=120;i++){
                clock.Restart();
                fit(20-Math.Abs(20-i%40));
                timings.Add(clock.Elapsed.TotalMilliseconds);
                if(map.At(new Point(16,10))!=first || map.At(new Point(map.ActualWidth+1,5))!=null)
                    throw new Exception("缩放时命中区域未跟随窗口");
            }
            Stats(log,"resize_"+rows.Count,timings);
            log.WriteLine("cold_ms={0:F2} gen0={1} over_16ms={2}",cold,GC.CollectionCount(0)-gc,timings.Count(t=>t>16));
            // 在同一画布上绘制不同尺寸的完整窗口，单独记录含像素绘制的成本。
            var image=new RenderTargetBitmap(width,height,96,96,PixelFormats.Pbgra32);
            var frames=new List<double>();
            for(int i=0;i<16;i++){
                clock.Restart();fit(i);image.Render(panel);
                frames.Add(clock.Elapsed.TotalMilliseconds);
            }
            Stats(log,"resize_bitmap_"+rows.Count,frames);
            foreach(var item in new[]{root.Children.Last(),root.Children.First()}){
                Select(item);list.UpdateLayout();
                var container=list.ItemContainerGenerator.ContainerFromItem(item) as ListBoxItem;
                if(container==null || container.DataContext!=item || !container.IsSelected)
                    throw new Exception("列表滚动后复用的行与选择不符");
            }
        }
        void StressLayout(TextWriter log){
            // 固定分布，分别测 WPF 布局和绘制指令生成时间，不计显示器刷新。
            Present(SpaceItem.Read(path,SampleRows(64,false)),0,0);
            var panel=(FrameworkElement)Window.Content;
            var size=new Size(1920,1080);
            Action layout=delegate{
                panel.Measure(size);panel.Arrange(new Rect(size));panel.UpdateLayout();
            };
            layout();
            var clock=new System.Diagnostics.Stopwatch();
            var select=new List<double>();var resize=new List<double>();
            var hit=new List<double>();
            var hover=new List<double>();
            var move=new List<double>();
            for(int j=0;j<50;j++){
                clock.Restart();
                for(int i=0;i<200;i++)map.At(new Point((i*47+j)%1300,(i*29+j)%680));
                hit.Add(clock.Elapsed.TotalMilliseconds);
                clock.Restart();
                for(int i=0;i<200;i++)Describe(root.Children[j]);
                hover.Add(clock.Elapsed.TotalMilliseconds);
                clock.Restart();
                for(int i=0;i<200;i++){
                    var item=map.At(new Point((i*47+j)%1300,(i*29+j)%680));
                    map.Hover(item);Describe(item);
                }
                move.Add(clock.Elapsed.TotalMilliseconds);
            }
            Stats(log,"hit_200",hit);
            Stats(log,"hover_200",hover);
            Stats(log,"move_200",move);
            map.Hover(null);
            int gc=GC.CollectionCount(0);
            for(int i=0;i<80;i++){
                clock.Restart();
                Select(root.Children[i%12]);layout();
                select.Add(clock.Elapsed.TotalMilliseconds);
            }
            for(int i=1;i<=40;i++){
                clock.Restart();
                size=new Size(1920-i*5,1080-i*3);layout();
                resize.Add(clock.Elapsed.TotalMilliseconds);
            }
            if(map.At(new Point(16,10))==null)throw new Exception("调整尺寸后图块未命中");
            Stats(log,"select",select);Stats(log,"resize",resize);
            log.WriteLine("layout_gen0="+(GC.CollectionCount(0)-gc));
            // 另测一帧完整离屏位图的成本，包含像素绘制，不等于屏幕的局部更新耗时。
            size=new Size(1920,1080);layout();
            var image=new RenderTargetBitmap(1920,1080,96,96,PixelFormats.Pbgra32);
            var frame=new List<double>();
            for(int i=0;i<12;i++){
                clock.Restart();
                Select(root.Children[i]);layout();image.Render(panel);
                frame.Add(clock.Elapsed.TotalMilliseconds);
            }
            Stats(log,"bitmap",frame);
        }
#if ISOLATED_TEST
        async Task StressSpace(TextWriter log){
            string drive=Environment.SystemDirectory.Substring(0,3);
            string folder=Directory.GetParent(Environment.SystemDirectory).FullName;
            updating=true;
            if(!drives.Items.Contains(drive.Substring(0,2)))drives.Items.Add(drive.Substring(0,2));
            updating=false;
            var clock=new System.Diagnostics.Stopwatch();
            var first=new List<double>();var elapsed=new List<double>();
            Func<string,Task> visit=async location=>{
                clock.Restart();
                Go(location,false);
                double preview=-1;
                while(loading){
                    if(root!=null && root.Full==location && preview<0)preview=clock.Elapsed.TotalMilliseconds;
                    if(clock.Elapsed.TotalMinutes>4)throw new TimeoutException();
                    await Task.Delay(10);
                }
                timer.Stop();
                if(root==null || root.Full!=location || root.Files==0 || root.Bytes==0)
                    throw new Exception("空间压力测试结果错误 "+Find<TextBlock>("Status").Text);
                elapsed.Add(clock.Elapsed.TotalMilliseconds);
                first.Add(preview<0?elapsed.Last():preview);
            };
            filter.Clear();
            await visit(drive);
            log.WriteLine("initial_ms={0:F0} first_ms={1:F0} files={2}",elapsed[0],first[0],root.Files);
            first.Clear();elapsed.Clear();
            for(int i=0;i<6;i++){await visit(folder);await visit(drive);}
            Stats(log,"navigate_first",first);Stats(log,"navigate_done",elapsed);
            for(int i=0;i<40;i++)Go(i%2==0?folder:drive,false);
            first.Clear();elapsed.Clear();
            await visit(folder);
            log.WriteLine("burst_last_ms={0:F0}",elapsed[0]);
            // 完成前停止一次整盘核验，确认已经在管道中的回复不会再更新窗口。
            clock.Restart();
            Go(drive,true);
            if(root!=null)throw new Exception("刷新后仍显示上次结果");
            while(loading && root==null && clock.Elapsed.TotalSeconds<5)await Task.Delay(10);
            if(loading){
                var partial=root;
                clock.Restart();
                Find<Button>("Stop").RaiseEvent(new RoutedEventArgs(Button.ClickEvent));
                double stop=clock.Elapsed.TotalMilliseconds;
                if(!await queue.WaitAsync(30000))throw new TimeoutException("未释放空间分析会话");
                queue.Release();
                if(loading || timer.IsEnabled || root!=partial || Find<Button>("Refresh").Visibility!=Visibility.Visible)
                    throw new Exception("停止后窗口状态已过期");
                log.WriteLine("stop_ms={0:F2} release_ms={1:F2} preview={2}",stop,clock.Elapsed.TotalMilliseconds,partial!=null);
            }else log.WriteLine("stop=completed");
            clock.Restart();
            Go(drive,true);
            while(loading && clock.Elapsed.TotalMinutes<4)await Task.Delay(10);
            if(loading || root==null || root.Full!=drive || root.Files==0)throw new Exception("整盘刷新失败");
            log.WriteLine("refresh_ms="+clock.ElapsedMilliseconds);
            timer.Stop();
            int allFiles=root.Files;
            filter.Text="ext:dll size:>1kb";
            first.Clear();elapsed.Clear();
            await visit(drive);
            if(root.Files>=allFiles)throw new Exception("整盘筛选未生效");
            log.WriteLine("filtered_ms={0:F0} files={1}",elapsed[0],root.Files);
            filter.Clear();
            // 通过界面切换口径，单独记录分配大小整盘查询。
            updating=true;mode.SelectedIndex=1;updating=false;
            first.Clear();elapsed.Clear();
            await visit(drive);
            log.WriteLine("allocated_ms={0:F0} first_ms={1:F0} files={2}",elapsed[0],first[0],root.Files);
            using(var process=System.Diagnostics.Process.GetCurrentProcess())
                log.WriteLine("end_private_mib ui="+process.PrivateMemorySize64/1048576+" engine="+Service.EnginePrivateMiB());
        }
#endif
        void CheckRefresh(TextWriter log){
            var panel=(FrameworkElement)Window.Content;
            var rows=SampleRows(128,true);
            var size=new Size(1920,1080);
            Action refresh=delegate{
                Present(SpaceItem.Read(path,rows),1,0);
                panel.Measure(size);panel.Arrange(new Rect(size));panel.UpdateLayout();
            };
            Present(SpaceItem.Read(path,rows),0,0);
            panel.Measure(size);panel.Arrange(new Rect(size));panel.UpdateLayout();
            Select(root.Children.Last());panel.UpdateLayout();
            var first=root;
            var last=list.ItemContainerGenerator.ContainerFromItem(list.SelectedItem);
            var clock=new System.Diagnostics.Stopwatch();
            var timings=new List<double>();
            for(int i=0;i<30;i++){
                clock.Restart();refresh();
                timings.Add(clock.Elapsed.TotalMilliseconds);
            }
            Stats(log,"repeat_"+rows.Count,timings);
            if(first!=root || list.SelectedItem!=first.Children.Last() || last==null ||
                list.ItemContainerGenerator.ContainerFromItem(list.SelectedItem)!=last ||
                !Find<TextBlock>("Status").Text.Contains("未能取得"))
                throw new Exception("相同结果未保留选择或未更新统计状态");
            rows.Last()[1]="更新后的素材.jpg";
            refresh();
            if(first==root || !root.Children.Any(x=>x.Children.Any(y=>y.Name=="更新后的素材.jpg")))
                throw new Exception("目录总量相同时未更新子文件");
        }
        void CheckEnvironments(TextWriter log){
            int before=version;
            foreach(string invalid in new[]{"",@"..\资料",@"C:\a\..\b",@"\\server\share",@"D:\a*b","C:\\a\tb","C:\\a\"b"})
                Go(invalid,false);
            if(version!=before)throw new Exception("非法路径进入了查询队列");
            CheckRefresh(log);
            var panel=(FrameworkElement)Window.Content;
            Visual top=panel;
            while(VisualTreeHelper.GetParent(top)!=null)top=(Visual)VisualTreeHelper.GetParent(top);
            var thread=System.Threading.Thread.CurrentThread;
            var culture=thread.CurrentCulture;
            var dpi=VisualTreeHelper.GetDpi(top);
            try{
                FitWindow(new Size(683,352));
                if(Window.Width>683 || Window.Height>352 || Window.MinHeight>352)
                    throw new Exception("初始窗口超出工作区");
                var rows=new List<object[]>{
                    new object[]{0,"照片🌅-e\u0301-"+new string('长',180),true,1UL<<53,2},
                    new object[]{0,"文档.zip",false,1UL<<50,1},
                    new object[]{0,"",false,1,1},
                    new object[]{0,"空文件",false,0,1},
                    new object[]{1,"路径 日本語 ملف.txt",false,(1UL<<53)-1,1},
                    new object[]{1,"1 B.bin",false,1,1}
                };
                path=@"D:\资料";address.Text=path;filter.Text="ext:txt";
                foreach(string name in new[]{"zh-CN","en-US","de-DE"}){
                    thread.CurrentCulture=System.Globalization.CultureInfo.GetCultureInfo(name);
                    root=null;
                    Present(SpaceItem.Read(path,rows),1,2);
                    if(root.Bytes!=(1UL<<53)+(1UL<<50)+1 || root.Files!=5 || root.Children.Count!=4)
                        throw new Exception("大文件或零字节计数有误");
                    foreach(double scale in new[]{1.0,1.25,1.5,2.0}){
                        VisualTreeHelper.SetRootDpi(top,new DpiScale(scale,scale));
                        foreach(var size in new[]{new Size(1100,650),new Size(800,420),new Size(640,330)}){
                            SetBusy(size.Width<=800);
                            Text("Capacity","D:  可用 123.45 GB / 1.82 TB");
                            panel.Measure(size);panel.Arrange(new Rect(size));panel.UpdateLayout();
                            var image=new RenderTargetBitmap((int)(size.Width*scale),(int)(size.Height*scale),96*scale,96*scale,PixelFormats.Pbgra32);
                            image.Render(panel);
                            if(VisualTreeHelper.GetDpi(map).PixelsPerDip!=scale || map.At(new Point(16,10))!=root.Children[0] ||
                                map.At(new Point(20,50))!=root.Children[0].Children[0] || address.ActualWidth<80 || map.ActualHeight<80 ||
                                list.ActualHeight<50 || (Find<TextBlock>("Scope").Visibility==Visibility.Collapsed)!=(size.Height<400))
                                throw new Exception("缩放命中或控件尺寸不符 "+name+" "+scale+" "+size);
                            if(name=="zh-CN" && scale==2 && size.Width==640){
                                var png=new PngBitmapEncoder();
                                png.Frames.Add(BitmapFrame.Create(image));
                                using(var output=File.Create("target/Space-compact.png"))png.Save(output);
                            }
                        }
                    }
                    log.WriteLine("layout_matrix culture="+name+" cases=12");
                }
                Select(root.Children[2]);
                if(Find<Button>("Copy").IsEnabled || Find<Button>("Locate").IsEnabled)
                    throw new Exception("合并项不应允许路径操作");
                Present(SpaceItem.Read(path,new[]{new object[]{0,"空文件",false,0,1}}),0,0);
                panel.UpdateLayout();
                if(root.Files!=1 || map.At(new Point(16,10))!=null || Find<TextBlock>("Info").Text.Length==0)
                    throw new Exception("清空图表后仍保留旧数据");
            }finally{
                thread.CurrentCulture=culture;
                VisualTreeHelper.SetRootDpi(top,dpi);
                SetBusy(false);
            }
        }
        void CheckWindowSize(TextWriter log){
            if(Window.Width!=1980 || Window.Height!=1080)throw new Exception("空间分析默认尺寸错误");
            FitWindow(new Size(2560,1400));
            if(Window.Width!=1980 || Window.Height!=1080)throw new Exception("大屏不应放大窗口");
            FitWindow(new Size(1540,1000));
            if(Math.Abs(Window.Width-1540)>.01 || Math.Abs(Window.Height-840)>.01)
                throw new Exception("宽度不足时未等比缩小");
            string sandbox=@"Software\ZZSearch\SpaceTest-"+Guid.NewGuid().ToString("N");
            owner.settingsKey=sandbox;
            try{
                owner.RememberWindowSize(Window,"SpaceWindow",new Size(1500,800),ref initialSize);
                using(var key=Microsoft.Win32.Registry.CurrentUser.OpenSubKey(sandbox)){
                    ReadWindowSize(key,Window,"SpaceWindow");
                    if(Window.Width!=1500 || Window.Height!=800 || key.GetValue("WindowWidth")!=null)
                        throw new Exception("空间分析未独立保存尺寸");
                    FitWindow(new Size(1400,640));
                    if(Window.Width!=1200 || Window.Height!=640)throw new Exception("工作区高度不足时未等比缩小");
                    owner.RememberWindowSize(Window,"SpaceWindow",new Size(1200,640),ref initialSize);
                    ReadWindowSize(key,Window,"SpaceWindow");
                    if(Window.Width!=1500 || Window.Height!=800)throw new Exception("小屏覆盖了原有尺寸");
                }
            }finally{
                owner.settingsKey=null;
                Microsoft.Win32.Registry.CurrentUser.DeleteSubKeyTree(sandbox,false);
            }
            log.WriteLine("window_size=ok");
        }
        void CheckLayout(TextWriter log){
            path=@"D:\资料";
            address.Text=path;drives.Items.Add("D:");updating=true;drives.SelectedIndex=0;updating=false;
            object[][] data={
                new object[]{0,"视频素材",true,49000000000L,12},new object[]{0,"工程",true,27000000000L,2700},
                new object[]{0,"备份.7z",false,12000000000L,1},new object[]{0,"照片",true,8500000000L,605},
                new object[]{0,"数据.bin",false,3500000000L,1},new object[]{0,"",false,1700000000L,100},
                new object[]{1,"旅行记录.mp4",false,26000000000L,1},new object[]{1,"剪辑",true,15500000000L,10},
                new object[]{1,"音乐会.mkv",false,7500000000L,1},new object[]{2,"构建缓存",true,17000000000L,1500},
                new object[]{2,"第三方依赖",true,8000000000L,800},new object[]{2,"资源",true,2000000000L,400},
                new object[]{4,"封面.psd",false,5200000000L,1},new object[]{4,"底片",true,3300000000L,604}
            };
            Present(SpaceItem.Read(path,data),0,0);
            foreach(var size in new[]{new Size(1100,650),new Size(790,420),new Size(610,1100)}){
                var rect=new Rect(size);
                var boxes=new List<Rect>();
                SpaceMap.Layout(root,rect,(item,r)=>{
                    if(r.X<0 || r.Y<0 || r.Right>size.Width+.001 || r.Bottom>size.Height+.001 ||
                        Math.Abs(r.Width*r.Height/(size.Width*size.Height)-(double)item.Bytes/root.Bytes)>.000001 ||
                        boxes.Any(b=>{var part=Rect.Intersect(b,r);return part.Width>.001 && part.Height>.001;}))
                        throw new Exception("矩形面积、边界或重叠检查失败");
                    boxes.Add(r);
                });
                if(boxes.Count!=root.Children.Count)throw new Exception("遗漏项目");
                var panel=(FrameworkElement)Window.Content;
                panel.Measure(size);panel.Arrange(rect);panel.UpdateLayout();
                if((ScrollViewer.GetVerticalScrollBarVisibility(list)==ScrollBarVisibility.Visible)!=(size.Height==420))
                    throw new Exception("长列表应保留滚动条，短列表应恢复完整宽度 "+size);
                Directory.CreateDirectory("target");
                Func<string,RenderTargetBitmap> render=name=>{
                    var image=new RenderTargetBitmap((int)size.Width,(int)size.Height,96,96,PixelFormats.Pbgra32);
                    image.Render(panel);
                    var png=new PngBitmapEncoder();
                    png.Frames.Add(BitmapFrame.Create(image));
                    using(var output=File.Create("target/Space-"+name+".png"))png.Save(output);
                    return image;
                };
                var light=render(size.Width.ToString());
                if(map.At(new Point(15,10))!=root.Children[0] || map.At(new Point(20,50))!=root.Children[0].Children[0])
                    throw new Exception("图块命中失败");
                if(size.Width==1100){
                    // 在视频图块左侧的空白处取色，确认已绘制的底图跟随切换并保留选区。
                    Select(root.Children[1]);
                    owner.ToggleTheme();
                    panel.UpdateLayout();
                    var dark=render("dark");
                    var p=map.TranslatePoint(new Point(12,40),panel);
                    var point=new Int32Rect((int)p.X,(int)p.Y,1,1);
                    var before=new byte[4];var after=new byte[4];
                    light.CopyPixels(point,before,4,0);
                    dark.CopyPixels(point,after,4,0);
                    if(after[3]!=255 || after[0]>=before[0] || Window.Background!=owner.win.Background ||
                        list.SelectedItem!=root.Children[1] || map.At(new Point(20,50))!=root.Children[0].Children[0])
                        throw new Exception("深色图块或选区错误");
                    owner.ToggleTheme();
                    Select(null);
                    log.WriteLine("theme=ok");
                }
                log.WriteLine("layout "+size);
            }
            Select(root.Children[1]);
            if(list.SelectedItem!=selected)throw new Exception("图表选择未联动");
        }
#if ISOLATED_TEST
        async Task CheckExpansion(string folder,string child,TextWriter log){
            string admin=Path.Combine(child,"Administrator");
            string photos=Path.Combine(admin,"照片");
            string file=Path.Combine(photos,"原图.txt"),other=Path.Combine(photos,"跳过.jpg");
            string sibling=Path.Combine(folder,"同级文件.txt");
            var panel=(FrameworkElement)Window.Content;
            var size=new Size(1500,800);
            Action layout=delegate{panel.Measure(size);panel.Arrange(new Rect(size));panel.UpdateLayout();};
            Func<Task> settle=async delegate{
                for(int i=0;i<500 && loading;i++)await Task.Delay(20);
                if(loading || root==null)throw new Exception("未取得目录结果 "+Find<TextBlock>("Status").Text);
                timer.Stop();layout();
            };
            Directory.CreateDirectory(photos);
            try{
                File.WriteAllBytes(file,new byte[131072]);
                File.WriteAllBytes(other,new byte[262144]);
                File.WriteAllBytes(sibling,new byte[65536]);
                await Task.Delay(500);
                filter.Text="ext:txt";Go(folder,true);await settle();
                var original=root;
                var first=map.At(new Point(15,10));
                var second=map.At(new Point(20,50));
                var right=new Point(map.ActualWidth-15,30);
                var peer=map.At(right);
                if(first==null || first.Full!=child || second==null || second.Full!=admin || peer==null || peer.Full!=sibling)
                    throw new Exception("未找到测试子目录");
                int before=version,where=position;
                filter.Text="ext:jpg";
                await ClickTile(second,1);layout();
                var third=map.At(new Point(25,80));
                if(third==null || third.Full!=photos || third.Bytes!=131072 || map.At(new Point(15,10))!=first ||
                    map.At(new Point(20,50))!=second || map.At(right)!=peer || root!=original || list.ItemsSource!=root.Children ||
                    position!=where || version!=before || address.Text!=folder || selected!=second)
                    throw new Exception("未保留原分析范围或未按已应用条件展开 "+Find<TextBlock>("Status").Text);
                await ClickTile(third,2);
                if(selected!=second || version!=before)throw new Exception("双击误入刚展开的项目");
                await ClickTile(third,1);layout();
                var point=new Point(30,110);
                var fourth=map.At(point);
                if(fourth==null || fourth.Full!=file || map.At(point,true)!=third ||
                    !fourth.Detail.Contains(((double)fourth.Bytes/root.Bytes).ToString("P1")))
                    throw new Exception("多层展开后的文件、占比或滚轮目标错误");
                await Request<bool>(11,Args(version,""));
                filter.Text=applied;layout();
                var image=new RenderTargetBitmap(1500,800,96,96,PixelFormats.Pbgra32);
                image.Render(panel);
                var png=new PngBitmapEncoder();
                png.Frames.Add(BitmapFrame.Create(image));
                using(var output=File.Create("target/Space-expanded.png"))png.Save(output);
                File.AppendAllText(file,"abc");
                await Task.Delay(500);
                Go(folder,false,true);await settle();
                if(map.At(point)==null || map.At(point).Full!=file || map.At(point).Bytes!=131075 ||
                    selected==null || selected.Full!=photos)throw new Exception("自动更新丢失已展开的分支或选区");
                Go(folder,true);await settle();
                var pending=ClickTile(map.At(new Point(20,50)),1);
                Go(child,false);
                await pending;await settle();
                if(path!=child || root.Full!=child || map.ExpandedPaths.Any())
                    throw new Exception("切换目录后仍接收旧的展开结果");
                log.WriteLine("inline_expand=ok levels=4 refresh=ok navigation=ok");
            }finally{
                filter.Clear();
                File.Delete(file);File.Delete(other);File.Delete(sibling);Directory.Delete(photos);Directory.Delete(admin);
            }
        }
        async Task<SpaceItem> ReadSpace(string folder,string query,bool allocated,TextWriter log,bool refresh=false,Func<Task> afterBatch=null){
            string arg=Payload(folder,query,new string[0],allocated,refresh);
            int id=++version;
            int previews=0;
            for(int n=0;n<20000;n++){
                var data=await Request<object[]>(32,Args(id,arg));arg="";
                if((string)data[0]=="done"){
                    var result=SpaceItem.Read(folder,(IList)data[5]);
                    log.WriteLine("bytes="+result.Bytes+" files="+result.Files+" skipped="+data[3]+" links="+data[4]+" rounds="+(n+1)+" previews="+previews);
                    return result;
                }
                if(afterBatch!=null && (string)data[0]=="check" && Convert.ToInt32(data[1])>0){
                    await afterBatch();afterBatch=null;
                }
                if(((IList)data[5]).Count>0)previews++;
                if(n%100==0)log.WriteLine(data[0]+" "+data[1]+"/"+data[2]);
                if((string)data[0]=="index")await Task.Delay(100);
            }
            throw new TimeoutException();
        }
        [System.Runtime.InteropServices.DllImport("kernel32.dll",CharSet=System.Runtime.InteropServices.CharSet.Unicode,SetLastError=true)]
        static extern bool CreateHardLink(string link,string existing,IntPtr security);

        async Task CheckBatches(string folder,string source,TextWriter log){
            string alias=Path.Combine(folder,"硬链接.txt");
            var files=new List<string>();
            try{
                if(!CreateHardLink(alias,source,IntPtr.Zero))throw new System.ComponentModel.Win32Exception();
                files.Add(alias);
                for(int i=0;i<300;i++){
                    string file=Path.Combine(folder,"item-"+i+".bin");
                    using(var f=new FileStream(file,FileMode.CreateNew,FileAccess.Write)){
                        files.Add(file);
                        f.SetLength(i+1);
                    }
                }
                await Task.Delay(450);
                var all=await ReadSpace(folder,"",false,log);
                if(all.Files!=301 || all.Bytes!=16387+45150 || all.Children.Count!=129)
                    throw new Exception("跨批累计、硬链接或小项合并异常");
                // 首轮同时核验权限与分配大小，再与权限已经就绪时的独立测量对照。
                var disk=await ReadSpace(folder,"ext:txt",true,log,true);
                var again=await ReadSpace(folder,"ext:txt",true,log);
                if(disk.Files!=1 || again.Files!=1 || again.Bytes!=disk.Bytes)
                    throw new Exception("分配大小或硬链接合并不一致");
                filter.Clear();
                Go(folder,false);Go(" \""+Path.GetDirectoryName(source)+"\" ",false);
                for(int i=0;i<500 && loading;i++)await Task.Delay(20);
                if(loading || root==null || root.Files!=1 || root.Bytes!=16387 || root.Full!=Path.GetDirectoryName(source))
                    throw new Exception("快速切换目录后图表已过期 "+Find<TextBlock>("Status").Text);
                timer.Stop();
                if(!WheelStep(120) || WheelStep(120) || !WheelStep(-120))throw new Exception("滚轮方向或连续事件处理错误");
                Travel(-1);
                if(path!=folder)throw new Exception("后退路径错误");
                StopAnalysis();
                if(loading || timer.IsEnabled)throw new Exception("停止后仍在分析");
                Travel(1);
                if(path!=Path.GetDirectoryName(source) || root==null || root.Full!=path)throw new Exception("前进未立即显示最近结果");
                filter.Text="ext:jpg";
                Go(path,false);
                if(root!=null)throw new Exception("筛选改变后复用了旧图");
                StopAnalysis();filter.Clear();
                Travel(-1);
                if(!Find<Button>("Forward").IsEnabled)throw new Exception("前进按钮未启用");
                Up();
                if(Find<Button>("Forward").IsEnabled)throw new Exception("转向新路径后仍能前进");
                StopAnalysis();
                log.WriteLine("navigation=ok");
            }finally{
                foreach(var file in files)File.Delete(file);
            }
        }
        async Task CheckActiveFolder(string folder,string child,TextWriter log){
            var files=new List<string>();
            try{
                for(int i=0;i<96;i++){
                    string file=Path.Combine(child,"变动🌏-"+i+".dat");
                    using(var f=new FileStream(file,FileMode.CreateNew,FileAccess.Write)){
                        files.Add(file);
                        f.SetLength(i+1);
                    }
                }
                string active=Path.Combine(child,"写入中.tmp");
                using(var writer=new FileStream(active,FileMode.CreateNew,FileAccess.Write,FileShare.ReadWrite|FileShare.Delete)){
                    files.Add(active);
                    await Task.Delay(500);
                    for(int round=0;round<3;round++){
                        // 首批核验后改变目录时间并触发日志同步，不改变匹配的文件集合。
                        bool changed=false;
                        var tree=await ReadSpace(folder,"ext:dat",false,log,true,async delegate{
                            writer.WriteByte(42);writer.Flush();
                            Directory.SetLastWriteTimeUtc(child,DateTime.UtcNow.AddMinutes(-2-round));
                            await Task.Delay(300);
                            await Request<object[][]>(0,"progress");
                            changed=true;
                        });
                        if(!changed || tree.Files!=96 || tree.Bytes!=4656 || tree.Children.Single().Full!=child)
                            throw new Exception("分批查询期间目录变化导致合计或名称错误");
                    }
                }
                File.Copy(files[95],Path.Combine(child,"副本.dat"));
                files.Add(Path.Combine(child,"副本.dat"));
                await Task.Delay(500);
                var duplicates=await ReadSpace(folder,"ext:dat dupe:",false,log,true);
                if(duplicates.Files!=2 || duplicates.Bytes!=192)throw new Exception("重复文件筛选错误");
                log.WriteLine("active_folder=ok rounds=3 dupe=ok");
            }finally{
                foreach(string file in files)File.Delete(file);
            }
        }
        async Task CheckService(TextWriter log){
            string folder=Path.Combine(Environment.CurrentDirectory,"space-"+Guid.NewGuid().ToString("N"));
            string child=Path.Combine(folder,"子目录");
            Directory.CreateDirectory(child);
            string a=Path.Combine(child,"资料.txt"),b=Path.Combine(folder,"照片.jpg");
            try{
                File.WriteAllBytes(a,new byte[16384]);File.WriteAllBytes(b,new byte[196608]);
                var all=await ReadSpace(folder,"",false,log);
                if(all.Files!=2 || all.Bytes!=212992 || all.Children[1].Children.Single().Full!=a)throw new Exception("目录统计不符");
                if(Environment.GetCommandLineArgs().Contains("--access-check")){
                    // 仅在自检新建的文件上撤权，在恢复权限前检查整个目录的合计和图块。
                    await Task.Run(()=>CheckDeniedFile(b,delegate{
                        var limited=ReadSpace(folder,"",false,log,true).GetAwaiter().GetResult();
                        if(limited.Bytes!=16384 || limited.Files!=1 || limited.Children.Single().Full!=child)
                            throw new Exception("不可访问的项目仍计入空间图");
                    }));
                    var restored=await ReadSpace(folder,"",false,log,true);
                    if(restored.Files!=2 || restored.Bytes!=all.Bytes)throw new Exception("恢复权限后空间图未更新");
                    log.WriteLine("space_access=ok");
                }
                var filtered=await ReadSpace(folder,"ext:txt | size:>1gb",false,log);
                if(filtered.Files!=1 || filtered.Bytes!=16384)throw new Exception("分组筛选不符");
                var disk=await ReadSpace(child,"",true,log);
                if(disk.Files!=1 || disk.Bytes==0 || disk.Children.Single().Full!=a)throw new Exception("分配大小异常");
                File.AppendAllText(a,"abc");
                bool changed=false;
                for(int i=0;i<30 && !changed;i++){
                    await Task.Delay(200);
                    changed=await Request<bool>(11,Args(version,""));
                }
                if(!changed || (await ReadSpace(child,"",false,log)).Bytes!=16387)throw new Exception("大小变动未更新");
                File.Delete(b);
                await Task.Delay(500);
                if((await ReadSpace(folder,"ext:jpg",false,log)).Files!=0)throw new Exception("删除后仍有结果");
                if(Environment.GetCommandLineArgs().Contains("--space-matrix"))await CheckActiveFolder(folder,child,log);
                await CheckBatches(folder,a,log);
                await CheckExpansion(folder,child,log);
            }finally{
                File.Delete(a);File.Delete(b);Directory.Delete(child);Directory.Delete(folder);
            }
        }
#endif
    }
}
#endif
