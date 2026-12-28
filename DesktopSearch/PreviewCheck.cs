#if !PORTABLE || ISOLATED_TEST
using System;
using System.IO;
using System.Linq;
using System.IO.Compression;
using System.Text;
using System.Threading;
using System.Threading.Tasks;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Controls.Primitives;
using System.Windows.Input;
using System.Windows.Media;
using System.Windows.Media.Imaging;

partial class Search {
    int CheckPreview(Application app){
        app.ShutdownMode=ShutdownMode.OnExplicitShutdown;
        app.Startup+=async delegate{
            try{
                string folder=Directory.CreateDirectory("preview-"+Guid.NewGuid().ToString("N")).FullName;
                try{
                    using(var log=new StreamWriter("PreviewCheck.log"){AutoFlush=true})await PreviewCases(folder,log);
                }finally{
                    ClearPreview();
                    Directory.Delete(folder,true);
                }
                app.Shutdown(0);
            }catch(Exception error){
                File.WriteAllText("TestError.log",error.ToString());
                app.Shutdown(1);
            }
        };
        return app.Run();
    }
    static void SaveLayout(FrameworkElement view,string name){
        if(!Environment.GetCommandLineArgs().Contains("--preview-layout"))return;
        var shot=new RenderTargetBitmap((int)Math.Ceiling(view.ActualWidth),(int)Math.Ceiling(view.ActualHeight),96,96,PixelFormats.Pbgra32);
        shot.Render(view);
        var png=new PngBitmapEncoder();
        png.Frames.Add(BitmapFrame.Create(shot));
        using(var output=File.Create(name+".png"))png.Save(output);
    }
    // 同一行跨屏后，在相同的列宽下首帧应当与重排后的结果一致。
    void CheckFirstPageDpi(FrameworkElement root,Action<int,int> layout,Action<bool,string> check){
        var dpi=VisualTreeHelper.GetDpi(root);
        var previous=grid.Tag;
        var rounding=root.UseLayoutRounding;
        try{
            root.UseLayoutRounding=true;
            grid.Tag="first";
            layout(1064,610);
            var row=(DataGridRow)grid.ItemContainerGenerator.ContainerFromIndex(0);
            var line=(Border)row.Template.FindName("Line",row);
            foreach(double scale in new[]{1.25,1.5,2,2.5,3,1}){
                VisualTreeHelper.SetRootDpi(root,new DpiScale(scale,scale));
                layout(1064,610);
                Func<byte[]> render=delegate{
                    var image=new RenderTargetBitmap((int)Math.Ceiling(line.ActualWidth*scale),
                        (int)Math.Ceiling(line.ActualHeight*scale),scale*96,scale*96,PixelFormats.Pbgra32);
                    image.Render(line);
                    byte[] pixels=new byte[image.PixelWidth*image.PixelHeight*4];
                    image.CopyPixels(pixels,image.PixelWidth*4,0);
                    return pixels;
                };
                var first=render();
                layout(955,610);
                layout(1064,610);
                check(row.Template.FindName("Line",row)==line && first.SequenceEqual(render()),"first_page_dpi_"+(int)(scale*100));
            }
        }finally{
            grid.Tag=previous;
            root.UseLayoutRounding=rounding;
            VisualTreeHelper.SetRootDpi(root,dpi);
            layout(1064,610);
        }
    }
    void CheckMenus(Action<bool,string> check){
        // 直接布局弹出层，不显示托盘图标，也不执行文件或更新命令。
        Action<ContextMenu,string> layout=(menu,name)=>{
            menu.Measure(new Size(800,700));
            menu.Arrange(new Rect(menu.DesiredSize));
            menu.UpdateLayout();
            SaveLayout(menu,"Menu-"+name);
        };
        var files=grid.ContextMenu;
        layout(files,"Files");
        var open=files.Items.OfType<MenuItem>().Single(x=>Equals(x.Tag,"Open"));
        var copy=files.Items.OfType<MenuItem>().Single(x=>Equals(x.Tag,CopyShortcut(Key.C,ModifierKeys.Control)));
        var paths=files.Items.OfType<MenuItem>().Single(x=>Equals(x.Tag,CopyShortcut(Key.C,ModifierKeys.Control|ModifierKeys.Shift)));
        check(Equals(copy.Tag,"CopyFiles") && Equals(paths.Tag,"Copy") && paths.InputGestureText=="Ctrl+Shift+C" &&
            !Equals(copy.Icon,paths.Icon) && CopyShortcut(Key.C,ModifierKeys.Control|ModifierKeys.Alt)==null,"copy_shortcuts");
        var properties=files.Items.OfType<MenuItem>().Single(x=>Equals(x.Tag,"Properties"));
        check(properties.IsEnabled && properties.InputGestureText=="Alt+Enter","menu_properties");
        var shortcut=copy.Template.FindName("Shortcut",copy) as TextBlock;
        check(open.IsEnabled && copy.IsEnabled && shortcut!=null && shortcut.Text=="Ctrl+C" && shortcut.ActualWidth>0 &&
            shortcut.TranslatePoint(new Point(shortcut.ActualWidth,0),files).X<=files.ActualWidth,"menu_files");
        using(var tray=new System.Windows.Forms.NotifyIcon()){
            var menu=TrayMenu(tray);
            layout(menu,"Tray");
            var actions=menu.Items.OfType<MenuItem>().ToArray();
            check(!tray.Visible && menu.Template==files.Template && actions.Length>=2 && actions.All(item=>
                item.Template==open.Template && item.ActualHeight>0 && item.IsEnabled),"menu_tray");
        }
        layout(input.ContextMenu,"Search");
        var editing=input.ContextMenu.Items.OfType<MenuItem>().ToArray();
        check(editing.All(x=>x.CommandTarget==input) && editing.Any(x=>x.Command==System.Windows.Input.ApplicationCommands.Paste) &&
            editing.Any(x=>x.Command==System.Windows.Documents.EditingCommands.Delete),"menu_edit");
        var prompt=Dialogs.Create("文件属性","示例文档.txt",win);
        try{
            var body=(TextBox)prompt.FindName("Message");
            var actions=body.ContextMenu.Items.OfType<MenuItem>().ToArray();
            check(body.IsReadOnly && actions.Length==2 && actions.All(x=>x.CommandTarget==body) &&
                actions[0].Command==System.Windows.Input.ApplicationCommands.Copy &&
                actions[1].Command==System.Windows.Input.ApplicationCommands.SelectAll,"menu_readonly");
        }finally{prompt.Close();}
        var choices=CommandMenu(Get<Button>("Options"));
        var toggle=Entry("自动更新搜索结果",delegate{},true);
        choices.Items.Add(toggle);
        choices.Items.Add(IndexMenu());
        for(int i=0;i<30;i++)choices.Items.Add(Entry("目录_"+i,delegate{}));
        layout(choices,"Options");
        var mark=toggle.Template.FindName("Icon",toggle) as TextBlock;
        var parent=(MenuItem)choices.Items[1];
        var arrow=parent.Template.FindName("Arrow",parent) as FrameworkElement;
        DependencyObject scroll=toggle;
        while(scroll!=null && !(scroll is ScrollViewer))scroll=VisualTreeHelper.GetParent(scroll);
        check(mark!=null && mark.Text.Length>0 && arrow!=null && arrow.Visibility==Visibility.Visible &&
            scroll!=null && ((ScrollViewer)scroll).ScrollableHeight>0,"menu_options");
    }
    static void CheckFileActions(string folder,Action<bool,string> check){
        // 仅操作自检的临时样本，文件剪贴板在内存中组装，避免改动用户剪贴板。
        string source=Path.Combine(folder,"待改名.txt");
        string occupied=Path.Combine(folder,"同名.txt");
        File.WriteAllText(source,"a");
        File.WriteAllText(occupied,"b");
        foreach(var name in new[]{"..","A\\B","CON.txt","a:stream","末尾.","同名.txt"}){
            try{FileActions.Rename(source,name);throw new Exception("错误接受文件名 "+name);}
            catch(IOException){}
            catch(System.ComponentModel.Win32Exception e){if(e.NativeErrorCode!=183 && e.NativeErrorCode!=80)throw;}
        }
        check(File.ReadAllText(source)=="a" && File.ReadAllText(occupied)=="b","rename_guard");
        string renamed=FileActions.Rename(source,"中文_新名称.txt");
        check(!File.Exists(source) && File.ReadAllText(renamed)=="a" &&
            FileActions.Inspect(renamed).Name=="中文_新名称.txt" && FileActions.Inspect(folder) is DirectoryInfo,"rename_properties");
        var paths=new[]{renamed,occupied};
        foreach(bool move in new[]{false,true}){
            var data=FileActions.FileList(paths,move);
            var list=(string[])data.GetData(DataFormats.FileDrop,false);
            check(list.SequenceEqual(paths) && FileActions.IsCut(data)==move,move?"file_cut":"file_copy");
        }
        string target=Directory.CreateDirectory(Path.Combine(folder,"目标")).FullName;
        FileActions.CheckPaste(paths,target);
        Action<string[],string> reject=(files,dest)=>{
            try{FileActions.CheckPaste(files,dest);throw new Exception("不应允许粘贴 "+dest);}
            catch(IOException){}
        };
        reject(paths,folder);
        reject(new[]{folder},target);
        string child=Directory.CreateDirectory(Path.Combine(target,"子目录")).FullName;
        string other=Directory.CreateDirectory(Path.Combine(folder,"另一目标")).FullName;
        reject(new[]{target,child},other);
        check(File.ReadAllText(occupied)=="b","paste_guard");
    }
    async Task PreviewCases(string folder,TextWriter log){
        Action<bool,string> check=(ok,name)=>{
            if(!ok)throw new Exception("预览校验失败 "+name+" "+Get<TextBlock>("PreviewHint").Text);
            log.WriteLine(name+"=ok");
        };
        Func<string,Task<FilePreview>> read=path=>Task.Run(()=>FilePreview.Read(path,CancellationToken.None));
        string file=Path.Combine(folder,"测试 😀.txt");
        File.WriteAllText(file,"中文\n预览",Encoding.Unicode);
        check((await read(file)).Content=="中文\n预览","utf16");
        File.WriteAllText(file,"中文",Encoding.GetEncoding("GB18030"));
        check((await read(file)).Content=="中文","gb18030");
        File.WriteAllText(file,new string('字',6000));
        string first=(await read(file)).Content;
        check(first.StartsWith("字字") && first.Length<6000 && first.EndsWith("（仅显示开头）"),"utf8_cut");
        File.WriteAllBytes(file,new byte[]{0,1,2});
        check((await read(file)).Content==null,"binary");
        File.WriteAllBytes(file,new byte[0]);
        check((await read(file)).Message=="空文件","empty");
        check((await read(@"\\server\share\a.png")).Message!=null,"unc");
        check((await read(Path.Combine(folder,"file.exe"))).Message=="暂不支持此格式","unsupported");
        string doc=Path.Combine(folder,"测试.docx");
        using(var zip=new ZipArchive(File.Create(doc),ZipArchiveMode.Create))
        using(var writer=new StreamWriter(zip.CreateEntry("word/document.xml").Open()))
            writer.Write("<document><p><r><t>第一段</t></r></p><p><t>第二段</t></p></document>");
        check((await read(doc)).Content.Contains("第二段"),"docx");

        string book=Path.Combine(folder,"首表.xlsx");
        Action<string,string> workbook=(sheet,strings)=>{
            using(var zip=new ZipArchive(File.Create(book),ZipArchiveMode.Create)){
                using(var writer=new StreamWriter(zip.CreateEntry("xl/worksheets/sheet1.xml").Open()))
                    writer.Write(sheet);
                if(strings!=null)
                    using(var writer=new StreamWriter(zip.CreateEntry("xl/sharedStrings.xml").Open()))
                        writer.Write(strings);
            }
        };
        string head="<worksheet xmlns='urn:sheet'><sheetData>",tail="</sheetData></worksheet>";
        string row="<row><c t='s'><v>2</v></c><c t='inlineStr'><is><t>内联</t></is></c>"+
            "<c t='s'><v>0</v></c><c t='s'><v>2</v></c><c t='s'><v>3</v></c><c><v>9</v></c></row>";
        string shared="<sst xmlns='urn:test'><si><t>零</t></si><si/><si><r><t>甲</t></r><r><t>乙</t></r></si></sst>";
        workbook(head+row+tail,shared);
        check((await read(book)).Content=="甲乙  内联  零  甲乙  3  9  "+Environment.NewLine,"xlsx_shared");
        string columns=String.Concat(Enumerable.Repeat("<c><v>1</v></c>",24));
        string rows=String.Concat(Enumerable.Repeat("<row>"+columns+"<c><v>25</v></c></row>",80));
        workbook(head+rows+"<row><c><v>81</v></c></row>"+tail,null);
        check((await read(book)).Content==String.Concat(Enumerable.Repeat(
            String.Concat(Enumerable.Repeat("1  ",24))+Environment.NewLine,80)),"xlsx_bounds");
        workbook(head+rows+"<row>"+tail,null);
        try{await read(book);throw new Exception("未检查首表尾部");}
        catch(System.Xml.XmlException){log.WriteLine("xlsx_tail=ok");}
        workbook(head+row+tail,shared.Replace("</sst>","<si></sst>"));
        try{await read(book);throw new Exception("未检查共享字符串尾部");}
        catch(System.Xml.XmlException){log.WriteLine("xlsx_shared_tail=ok");}

        string slide=Path.Combine(folder,"测试.pptx");
        using(var zip=new ZipArchive(File.Create(slide),ZipArchiveMode.Create))
        using(var writer=new StreamWriter(zip.CreateEntry("ppt/slides/slide1.xml").Open()))
            writer.Write("<sld><p><t>首页</t></p></sld>");
        check((await read(slide)).Content.Trim()=="首页","pptx");
        using(var zip=new ZipArchive(File.Create(doc),ZipArchiveMode.Create))
        using(var writer=new StreamWriter(zip.CreateEntry("word/document.xml").Open()))
            writer.Write("<!DOCTYPE doc><doc/>");
        try{await read(doc);throw new Exception("未拒绝 DTD");}
        catch(System.Xml.XmlException){log.WriteLine("dtd_blocked=ok");}

        CheckFileActions(folder,check);
        check(win.Width==1400 && win.Height==800,"window_default");
        var root=(FrameworkElement)win.Content;
        win.Content=null;
        root.Resources.MergedDictionaries.Add(win.Resources);

        var sidebar=Get<DockPanel>("Sidebar");
        var body=Get<Grid>("PreviewBody");
        var enable=Get<CheckBox>("PreviewEnabled");
        var image=Get<Image>("PreviewPicture");
        var text=Get<TextBlock>("PreviewText");
        var expand=Get<Button>("ExpandPreview");
        var hint=Get<TextBlock>("PreviewHint");
        Action<int,int> layout=(w,h)=>{
            root.Measure(new Size(w,h));
            root.Arrange(new Rect(0,0,w,h));
            root.UpdateLayout();
        };
        drivesShown=new[]{"C:\\","D:\\"};
        DrawSidebar();
        var originalDpi=VisualTreeHelper.GetDpi(root);
        try{
            foreach(double scale in new[]{1.0,1.25,1.5,1.75,2.0}){
                VisualTreeHelper.SetRootDpi(root,new DpiScale(scale,scale));
                layout(1064,610);
                var box=(Border)enable.Template.FindName("Box",enable);
                var tick=(System.Windows.Shapes.Path)enable.Template.FindName("Mark",enable);
                var bounds=tick.RenderedGeometry.Bounds;
                var center=tick.TranslatePoint(new Point(bounds.X+bounds.Width/2,bounds.Y+bounds.Height/2),box);
                check(tick.Visibility==Visibility.Visible && Math.Abs(center.X-box.ActualWidth/2)*scale<.5 &&
                    Math.Abs(center.Y-box.ActualHeight/2)*scale<.5,"preview_check_center_"+(int)(scale*100));
            }
        }finally{VisualTreeHelper.SetRootDpi(root,originalDpi);}
        layout(1064,610);
        var empty=Get<Grid>("Empty");
        check(empty.ActualWidth>600 && empty.TranslatePoint(new Point(empty.ActualWidth,0),root).X<=sidebar.TranslatePoint(new Point(),root).X,"empty_left");
        check(Get<ScrollViewer>("LocationScroll").ScrollableHeight==0,"default_locations");
        Show("Empty",false);
        previewActive=true;
        string photo=Path.Combine(folder,"示例.png");
        var data=new Hit[]{new Hit(0),new Hit(1),new Hit(2),new Hit(3)};
        data[0].Load(photo,100,0,highlights:new[]{new[]{0,2}});
        data[1].Load(file,16,0);
        data[2].Load(folder,0,0,true);
        grid.ItemsSource=data;
        CheckFirstPageDpi(root,layout,check);
        Func<Task> settle=async delegate{
            for(int i=0;i<250 && previewRequest!=null;i++)await Task.Delay(20);
            if(previewRequest!=null)throw new TimeoutException("等待预览超时");
        };
        var drawing=new DrawingVisual();
        using(var dc=drawing.RenderOpen()){
            dc.DrawRectangle(Brushes.SkyBlue,null,new Rect(0,0,1600,900));
            dc.DrawEllipse(Brushes.Gold,null,new Point(800,450),300,300);
        }
        var bitmap=new RenderTargetBitmap(1600,900,96,96,PixelFormats.Pbgra32);
        bitmap.Render(drawing);
        foreach(var encoder in new BitmapEncoder[]{new JpegBitmapEncoder(),new BmpBitmapEncoder(),new GifBitmapEncoder(),new PngBitmapEncoder()}){
            string ext=encoder is JpegBitmapEncoder?"jpg":encoder is BmpBitmapEncoder?"bmp":encoder is GifBitmapEncoder?"gif":"png";
            string path=Path.ChangeExtension(photo,ext);
            encoder.Frames.Add(BitmapFrame.Create(bitmap));
            using(var output=File.Create(path))encoder.Save(output);
            var result=(await read(path)).Picture;
            check(result!=null && result.IsFrozen && result.PixelWidth==1280 && result.PixelHeight==720,ext);
            // 原文件被独占打开时，窗口线程仍能从独立位图读出中心的金色区域。
            var centerPixel=new byte[4];
            using(File.Open(path,FileMode.Open,FileAccess.ReadWrite,FileShare.None))
                result.CopyPixels(new Int32Rect(640,360,1,1),centerPixel,4,0);
            check(result.Format==PixelFormats.Pbgra32 && result.DpiX==96 && result.DpiY==96 &&
                centerPixel[3]==255 && centerPixel[2]>centerPixel[0],ext+"_detached");
        }
        var rgba=new byte[]{255,16,128,0,0,128,0,128,255,127,0,255};
        var transparent=BitmapSource.Create(3,1,144,144,PixelFormats.Bgra32,null,rgba,12);
        var png=new PngBitmapEncoder();
        png.Frames.Add(BitmapFrame.Create(transparent));
        string tiny=Path.Combine(folder,"透明.png");
        using(var output=File.Create(tiny))png.Save(output);
        var thumb=(await read(tiny)).Picture;
        File.Delete(tiny);
        var pixels=new byte[12];
        thumb.CopyPixels(pixels,12,0);
        check(thumb.IsFrozen && thumb.DpiX==96 && thumb.DpiY==96 && thumb.Format==PixelFormats.Pbgra32 &&
            pixels.SequenceEqual(new byte[]{0,0,0,0,0,64,0,128,255,127,0,255}),"png_alpha");
        grid.SelectedIndex=0;
        await settle();
        check(image.Source!=null && expand.IsEnabled,"picture_selected");
        CheckMenus(check);
        // 复用已布局的菜单、结果行和预览，确认切换不会重建选区或丢失样本。
        var theme=Get<Button>("Theme");
        var light=grid.Background;
        var picture=image.Source;
        theme.RaiseEvent(new RoutedEventArgs(Button.ClickEvent));
        layout(1064,610);
        check(DarkMode && grid.Background!=light && input.Foreground==win.Foreground &&
            grid.ContextMenu.Foreground==win.Foreground && enable.Foreground==win.FindResource("BandInk") &&
            grid.SelectedItem==data[0] && image.Source==picture,"dark_theme");
        SaveLayout(root,"Preview-dark");
        SaveLayout(grid.ContextMenu,"Menu-dark");
        var options=BuildMenu(false);
        var dark=options.Items.OfType<MenuItem>().Single(x=>x.Header is TextBlock && ((TextBlock)x.Header).Text=="深色模式");
        check(dark.IsChecked && dark.IsEnabled,"theme_option");
        dark.RaiseEvent(new RoutedEventArgs(MenuItem.ClickEvent));
        layout(1064,610);
        check(!DarkMode && grid.Background==light && grid.SelectedItem==data[0] && image.Source==picture,"light_theme");
        foreach(var size in new[]{new Size(804,350),new Size(1064,610),new Size(1050,837),new Size(1920,1080)}){
            int w=(int)size.Width,h=(int)size.Height;
            layout(w,h);
            await Task.Delay(50);layout(w,h);
            check(grid.TranslatePoint(new Point(grid.ActualWidth,0),root).X<=sidebar.TranslatePoint(new Point(),root).X &&
                body.ActualHeight>=40 && body.ActualWidth>=130 && Get<ScrollViewer>("LocationScroll").ActualHeight>=50,"layout_"+w);
            SaveLayout(root,"Preview-"+w);
        }
        layout(1384,760);
        var splitter=Get<GridSplitter>("SidebarSplitter");
        var column=Get<Grid>("ResultsLayout").ColumnDefinitions[1];
        double standard=column.ActualWidth;
        // 离屏控件树没有输入源，直接在结果框右边线上做视觉命中测试。
        var edge=grid.TranslatePoint(new Point(grid.ActualWidth+2,10),root);
        check(splitter.IsAncestorOf(VisualTreeHelper.HitTest(root,edge).VisualHit),"splitter_hit");
        Action<double> drag=delta=>{
            splitter.RaiseEvent(new DragStartedEventArgs(0,0){RoutedEvent=Thumb.DragStartedEvent});
            splitter.RaiseEvent(new DragDeltaEventArgs(delta,0){RoutedEvent=Thumb.DragDeltaEvent});
            splitter.RaiseEvent(new DragCompletedEventArgs(delta,0,false){RoutedEvent=Thumb.DragCompletedEvent});
            layout(1384,760);
        };
        drag(-500);
        check(Math.Abs(column.ActualWidth-standard-256)<1 && sidebarOffset==256,"splitter_left");
        // 等待 DataGrid 按拖动后的可用宽度重新分配各列。
        await Task.Delay(50);layout(1384,760);
        check(grid.Columns.Sum(c=>c.ActualWidth)<=grid.ActualWidth+1,"splitter_columns");
        SaveLayout(root,"Preview-wide-sidebar");
        drag(500);
        check(column.ActualWidth==166 && sidebarOffset==166-standard && body.ActualWidth>=130,"splitter_right");
        splitter.RaiseEvent(new MouseButtonEventArgs(Mouse.PrimaryDevice,Environment.TickCount,MouseButton.Left){RoutedEvent=Control.MouseDoubleClickEvent});
        layout(1384,760);
        check(column.ActualWidth==standard && sidebarOffset==0,"splitter_reset");
        drag(-200);
        layout(940,550);
        check(splitter.IsEnabled && grid.ActualWidth>=590 && column.ActualWidth==column.MaxWidth && sidebarOffset==200,"splitter_limited");
        layout(804,350);
        check(!splitter.IsEnabled && grid.ActualWidth>=590 && body.ActualWidth>=130,"splitter_compact");
        layout(1384,760);
        check(Math.Abs(column.ActualWidth-standard-200)<1 && grid.SelectedIndex==0 && image.Source!=null,"splitter_restore");
        File.Delete(photo);
        check(image.Source!=null,"released");
        File.WriteAllText(file,"最后一项");
        for(int i=0;i<40;i++)grid.SelectedIndex=i%2;
        await settle();
        check(text.Text=="最后一项" && image.Source==null && expand.IsEnabled,"rapid_selection");
        grid.SelectedItems.Add(data[0]);
        check(text.Text=="" && !expand.IsEnabled && hint.Text.Contains("多选"),"multiple");
        var commands=grid.ContextMenu.Items.OfType<MenuItem>().Where(x=>x.Tag!=null).ToDictionary(x=>(string)x.Tag);
        check(!commands["Open"].IsEnabled && !commands["Folder"].IsEnabled && commands["Copy"].IsEnabled &&
            !commands["Properties"].IsEnabled && !commands["Rename"].IsEnabled && !commands["Recycle"].IsEnabled && commands["CopyFiles"].IsEnabled,"menu_multiple");
        grid.SelectedIndex=2;
        check(hint.Text.Contains("文件夹"),"folder");
        check(commands["Properties"].IsEnabled && commands["Paste"].Visibility==Visibility.Visible && commands["OpenWith"].Visibility==Visibility.Collapsed,"menu_folder");
        grid.SelectedIndex=3;
        check(!expand.IsEnabled && text.Text=="","placeholder");
        data[3].Load(photo,0,0);
        Selection();
        await settle();
        check(hint.Text.Contains("删除"),"missing");
        using(var big=File.Create(photo))big.SetLength(25*1024*1024);
        check((await read(photo)).Message.Contains("过大"),"large_image");
        File.WriteAllText(photo,"broken");
        grid.SelectedIndex=0;
        await settle();
        check(!expand.IsEnabled && hint.Text.Contains("无法预览"),"broken");
        using(var locked=new FileStream(file,FileMode.Open,FileAccess.ReadWrite,FileShare.None)){
            grid.SelectedIndex=1;
            await settle();
            check(hint.Text.Contains("占用"),"locked");
        }
        enable.IsChecked=false;
        enable.IsChecked=true;
        await settle();
        check(text.Text=="最后一项","retry");
        string sandbox=@"Software\ZZSearch\PreviewTest-"+Guid.NewGuid().ToString("N");
        settingsKey=sandbox;
        try{
            enable.IsChecked=false;
            ToggleTheme();
            sidebarOffset=0;
            enable.IsChecked=true;
            ReadSettings();
            check(enable.IsChecked==false && sidebarOffset==200,"settings");
            FitWindow(new Size(1920,1040));
            RememberWindowSize(new Size(1280,720));
            var restored=new Search{settingsKey=sandbox};
            restored.ReadSettings();
            check(restored.win.Width==1280 && restored.win.Height==720,"window_restore");
            check(restored.DarkMode && restored.grid.Background.ToString()==grid.Background.ToString(),"theme_restore");
            restored.FitWindow(new Size(1152,640));
            check(restored.win.Width==1152 && restored.win.Height==640,"window_fit");
            restored.RememberWindowSize(new Size(1152,640));
            restored.ReadSettings();
            check(restored.win.Width==1280 && restored.win.Height==720,"window_preference");
            restored.win.Close();
            using(var key=Microsoft.Win32.Registry.CurrentUser.OpenSubKey(sandbox,true)){
                key.SetValue("DarkMode","bad");
                key.SetValue("WindowWidth","bad");
                key.SetValue("WindowHeight",-1);
            }
            var invalid=new Search{settingsKey=sandbox};
            invalid.ReadSettings();
            check(!invalid.DarkMode,"theme_fallback");
            check(invalid.win.Width==1400 && invalid.win.Height==800,"window_fallback");
            invalid.win.Close();
        }finally{
            settingsKey=null;
            Microsoft.Win32.Registry.CurrentUser.DeleteSubKeyTree(sandbox,false);
        }
        enable.IsChecked=false;
        check(text.Text=="" && !expand.IsEnabled,"disabled");
        enable.IsChecked=true;
        grid.ItemsSource=null;
        await Task.Delay(250);
        check(image.Source==null && text.Text=="" && !expand.IsEnabled,"cleared");
    }
}
#endif
