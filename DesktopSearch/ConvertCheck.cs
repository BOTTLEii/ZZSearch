#if ISOLATED_TEST
using System;
using System.Drawing;
using System.Drawing.Imaging;
using System.IO;
using System.Linq;
using System.Threading.Tasks;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Media.Imaging;

static partial class Service {
    internal static string LastConversionDirectory;
    static void CheckConverterImage(string folder){
        using(var copy=new FileStream(Path.Combine(folder,"converter.bin"),FileMode.CreateNew,
            FileAccess.ReadWrite,FileShare.None,64*1024,FileOptions.DeleteOnClose)){
            WriteConverter(copy);
            copy.Position=0;
            VerifyConverter(copy);
            // 在分段交界处改一字节，检查不会接受损坏的合并结果。
            copy.Position=ConverterLength/ConverterParts;
            int value=copy.ReadByte();
            copy.Position--;
            copy.WriteByte((byte)(value^1));
            copy.Position=0;
            try{VerifyConverter(copy);}
            catch(InvalidDataException){return;}
            throw new InvalidDataException("未阻止损坏的转换程序");
        }
    }
}

partial class Search {
    static void RequireConversion(bool ok,string reason){
        if(!ok)throw new InvalidDataException("转换自检失败，"+reason);
    }
    async Task CheckConversion(Action layout,StreamWriter log){
        string key="zzpic"+Guid.NewGuid().ToString("N");
        string folder=Path.Combine(Environment.CurrentDirectory,"图片 & "+key);
        string original=input.Text;
        Directory.CreateDirectory(folder);
        try{
            var sources=Enumerable.Range(0,70).Select(i=>Path.Combine(folder,"中文 ["+i+"] "+key+".png")).ToArray();
            using(var bitmap=new Bitmap(240,160)){
                bitmap.SetPixel(16,12,Color.Red);
                bitmap.Save(sources[0],ImageFormat.Png);
            }
            var bytes=File.ReadAllBytes(sources[0]);
            // 先让一项进入结果，再把它挤出首屏，稳定覆盖重建后分批收到新增文件的情况。
            File.SetLastWriteTimeUtc(sources[0],DateTime.UtcNow.AddDays(-1));
            // 宽查询用例会留下大小升序。先确定本轮按修改时间降序，再检验被挤到末页的旧图。
            sortColumn=DateColumn;
            sortDescending=true;
            input.Text="ext:png "+key;
            await typed;
            for(int i=0;i<150 && (grid.Items.Count!=1 || Current==null || !Current.Ready);i++){
                await Task.Delay(100);layout();await CheckChanges();layout();
            }
            RequireConversion(grid.Items.Count==1 && Current!=null && Current.Full==sources[0],"首个图片未选中");
            RequireConversion(DateColumn.SortDirection==System.ComponentModel.ListSortDirection.Descending,"图片未按修改时间降序");
            foreach(var path in sources.Skip(1))File.WriteAllBytes(path,bytes);
            for(int i=0;i<150 && (grid.Items.Count!=70 || Current==null || Current.Full!=sources[0]);i++){
                await Task.Delay(100);layout();await CheckChanges();layout();
            }
            log.WriteLine("conversion_growth={0} selected={1}",grid.Items.Count,grid.SelectedIndex);
            RequireConversion(grid.Items.Count==70 && Current!=null && Current.Full==sources[0] && grid.SelectedIndex==69,
                "新增后未保留被挤出首屏的原选中项");
            RequireConversion(await SelectedPaths()==sources[0],"屏外选择复核错误");
            layout();
            Viewer.ScrollToEnd();
            for(int i=0;i<100;i++){
                layout();await Task.Delay(20);
                if(Current!=null && Current.Ready && Visible().Contains(Current))break;
            }
            log.WriteLine("conversion_scroll={0}/{1} ready={2} visible={3} selected={4}",
                Viewer.VerticalOffset,Viewer.ScrollableHeight,Current!=null && Current.Ready,Visible().Count,grid.SelectedIndex);
            RequireConversion(Current!=null && Current.Ready && Current.Full==sources[0] && Visible().Contains(Current),
                "重新进入视口未核验原路径");
            // 搜索窗口还会追加空间分析等命令，按入口名称核对实际点击的菜单项。
            var menu=grid.ContextMenu.Items.OfType<MenuItem>()
                .Single(item=>item.Header is TextBlock && ((TextBlock)item.Header).Text=="转换格式…");
            var toolbar=Get<Button>("ConvertFiles");
            Func<bool,Task> choose=async fromToolbar=>{
                if(fromToolbar)toolbar.RaiseEvent(new RoutedEventArgs(Button.ClickEvent));
                else menu.RaiseEvent(new RoutedEventArgs(MenuItem.ClickEvent));
                for(int i=0;copying && i<500;i++)await Task.Delay(10);
                RequireConversion(!copying && converter!=null,Get<TextBlock>("Selected").Text);
            };
            await choose(true);
            var panel=converter;
            RequireConversion(panel.Files.Count==1 && panel.Files[0].Source==Current.Full,"单选");
            grid.SelectedItems.Add(rows[4]);grid.SelectedItems.Add(rows[67]);
            await choose(false);
            RequireConversion(panel.Files.Count==3,"跨视口多选或去重");
            SelectEveryRow(true);
            ConvertSelection();
            SelectEveryRow(false);
            for(int i=0;copying && i<500;i++)await Task.Delay(10);
            RequireConversion(!copying && panel.Files.Count==3,"未取消过期选择");
            SelectEveryRow(true);
            await choose(false);
            RequireConversion(panel.Files.Count==70 && sources.All(path=>panel.Files.Any(x=>x.Source==path)),"全选");
            log.WriteLine("conversion_selection=single,multi,stale,70");
            var root=(FrameworkElement)panel.Window.Content;
            root.Measure(new System.Windows.Size(580,430));
            root.Arrange(new Rect(0,0,580,430));root.UpdateLayout();
            var preview=new RenderTargetBitmap(580,430,96,96,System.Windows.Media.PixelFormats.Pbgra32);
            preview.Render(root);
            var png=new PngBitmapEncoder();png.Frames.Add(BitmapFrame.Create(preview));
            using(var file=File.Create("Convert.png"))png.Save(file);

            string dest=Path.Combine(folder,"输出 目录");
            Directory.CreateDirectory(dest);
            panel.SetFolder(dest);
            string first=Path.Combine(dest,Path.GetFileNameWithoutExtension(panel.Files[0].Source)+".jpg");
            File.WriteAllText(first,"保留");
            var progress=panel.Get<ProgressBar>("Progress");
            Action checkWorker=delegate{
                string status=panel.Get<TextBlock>("Message").Text;
                RequireConversion(!status.StartsWith("转换中断"),status);
                // 只核对本轮启动的进程，其他窗口和并行测试也可能在临时目录中转换。
                string dir=Service.LastConversionDirectory;
                Service.LastConversionDirectory=null;
                RequireConversion(dir!=null && !Directory.Exists(dir),"子进程未启动或目录残留");
            };
            RoutedPropertyChangedEventHandler<double> stop=(s,e)=>{if(e.NewValue==2)panel.Cancel();};
            progress.ValueChanged+=stop;
            await panel.Run();
            checkWorker();
            progress.ValueChanged-=stop;
            RequireConversion(panel.Files.Count(x=>x.Output!=null)==2 && File.ReadAllText(first)=="保留","取消或重名保护");
            RequireConversion(Directory.GetFiles(dest).Length==3,"取消后提前保存或遗留临时文件");
            var batch=panel.Run();
            input.Text=original;await typed;layout();
            RequireConversion(grid.Items.Count==1,"转换期间无法搜索");
            log.WriteLine("query_during_batch="+!batch.IsCompleted);
            await batch;
            checkWorker();
            RequireConversion(panel.Files.All(x=>File.Exists(x.Output)) && Directory.GetFiles(dest).Length==71,
                "续转重复输出或失败 "+panel.Get<TextBlock>("Message").Text);
            using(var check=System.Drawing.Image.FromFile(panel.Files[0].Output))
                RequireConversion(check.Width==240 && check.Height==160 && check.RawFormat.Guid==ImageFormat.Jpeg.Guid,"JPG 输出");
            RequireConversion(sources.All(path=>File.ReadAllBytes(path).SequenceEqual(bytes)),"原图被修改");
            log.WriteLine("conversion_batch=cancel:2,resume:68,originals:70,collision:ok");

            panel.Get<ListBox>("Files").SelectAll();
            panel.Get<Button>("Remove").RaiseEvent(new RoutedEventArgs(Button.ClickEvent));
            RequireConversion(panel.Files.Count==0 && progress.Value==0 && !panel.Get<Button>("Locate").IsEnabled,"全选移除");
            var bad=Path.Combine(folder,"损坏.png");
            File.WriteAllText(bad,"bad");
            var drop=new DataObject(DataFormats.FileDrop,new[]{sources[0],bad,folder,sources[0]});
            RequireConversion(win.AllowDrop && panel.Window.AllowDrop,"未启用文件拖放");
            ConvertPanel.ReadDrop(drop,OpenConversion);
            RequireConversion(panel.Files.Count==2,"拖入筛选");
            panel.Get<ComboBox>("Format").SelectedItem="BMP";
            panel.SetFolder(null);
            await panel.Run();
            checkWorker();
            RequireConversion(panel.Files[0].Output!=null && panel.Files[1].Error!=null,"混合错误");
            {
                // 用尚未创建的源路径覆盖大批量列表刷新，保留两条真实的成功和失败记录供下次重试。
                var retained=panel.Files.ToArray();
                var list=panel.Get<ListBox>("Files");
                var remove=panel.Get<Button>("Remove");
                var extra=Enumerable.Range(0,2048).Select(i=>Path.Combine(folder,"追加 "+i+".png")).ToArray();
                string sub=Directory.CreateDirectory(Path.Combine(folder,"目录.png")).FullName;
                list.SelectAll();
                panel.Add(extra.Concat(new[]{extra[1].ToUpperInvariant(),bad,sub,sub+".unknown",null,"","bad\0.png","bad|.tar.gz"}).ToArray());
                RequireConversion(panel.Files.Skip(2).Select(x=>x.Source).SequenceEqual(extra) &&
                    list.SelectedItems.Cast<ConvertPanel.Item>().SequenceEqual(retained),"批量追加顺序、去重或选区");
                list.SelectAll();
                foreach(var row in retained)list.SelectedItems.Remove(row);
                remove.RaiseEvent(new RoutedEventArgs(Button.ClickEvent));
                RequireConversion(panel.Files.SequenceEqual(retained) && progress.Value==2 && progress.Maximum==2 &&
                    (string)panel.Get<ComboBox>("Format").SelectedItem=="BMP" && !remove.IsEnabled,"批量移除丢失转换状态");
                panel.Add(new[]{extra[1],extra[0]});
                RequireConversion(panel.Files.Count==4 && panel.Files[2].Source==extra[1],"批量移除后重新添加");
                list.SelectedItems.Add(panel.Files[2]);
                list.SelectedItems.Add(panel.Files[3]);
                remove.RaiseEvent(new RoutedEventArgs(Button.ClickEvent));
                RequireConversion(panel.Files.SequenceEqual(retained),"重新添加后移除");
                log.WriteLine("conversion_list=2048,selection,order,readd,state:ok");
            }
            panel.Get<ListBox>("Files").SelectAll();
            File.WriteAllBytes(bad,bytes);
            await panel.Run();
            checkWorker();
            RequireConversion(panel.Files.All(x=>File.Exists(x.Output)) && Directory.GetFiles(folder,"*.bmp").Length==2,
                "重试不应重复处理成功项");
            RequireConversion(panel.Files[1].Error==null && panel.Get<ListBox>("Files").SelectedItems.Count==2,
                "重试未清除错误或丢失选区");
            log.WriteLine("conversion_drop=mixed,retry:ok,cleanup:ok");
            panel.Get<ComboBox>("Format").SelectedItem="PNG";
            progress.ValueChanged+=(s,e)=>{if(e.NewValue==1)panel.Window.Close();};
            await panel.Run();
            checkWorker();
            RequireConversion(converter==null && panel.Files.Count(x=>x.Output!=null)==1,"关闭面板未安全停止批次");
            log.WriteLine("conversion_close=ok");

            string csv=Path.Combine(folder,"记录 "+key+".csv"),audio=Path.Combine(folder,"提示.wav");
            File.WriteAllText(csv,"名称,编号\r\n\"甲,乙\",001\r\n");
            File.WriteAllBytes(audio,new byte[]{1});
            input.Text="ext:csv "+key;
            await typed;
            // 换词时旧视口可能暂时仍有一条已加载的结果，必须等到目标路径就绪。
            Func<bool> csvReady=()=>grid.Items.Count==1 && Current!=null && Current.Ready && Current.Full==csv;
            for(int i=0;i<150 && !csvReady();i++){
                await Task.Delay(100);layout();await CheckChanges();layout();
            }
            RequireConversion(csvReady(),"搜索 CSV，结果数 "+grid.Items.Count+"，选区 "+SelectionCount+
                "，就绪 "+(Current!=null && Current.Ready)+"，监听 "+watch+"，正在加载 "+loading);
            await choose(false);
            panel=converter;
            var format=panel.Get<ComboBox>("Format");
            RequireConversion(format.Items.Contains("JSON") && !format.Items.Contains("MP3"),"数据格式筛选");
            panel.Add(new[]{audio});
            RequireConversion(format.Items.Contains("GZ") && !format.Items.Contains("JSON"),"CSV 和 WAV 仅共享压缩目标");
            panel.Add(new[]{sources[0]});
            RequireConversion(format.Items.Count==0 && !panel.Get<Button>("Start").IsEnabled,"阻止无共同目标的混选");
            for(int index=2;index>=1;index--){
                panel.Get<ListBox>("Files").SelectedIndex=index;
                panel.Get<Button>("Remove").RaiseEvent(new RoutedEventArgs(Button.ClickEvent));
            }
            format.SelectedItem="JSON";
            await panel.Run();
            checkWorker();
            RequireConversion(panel.Files.Count==1 && panel.Files[0].Output!=null &&
                File.ReadAllText(panel.Files[0].Output).Contains("\"001\""),"CSV 转 JSON");
            log.WriteLine("conversion_data=menu,filter,remove,json:ok");
            RequireConversion(panel.Get<CheckBox>("Builtin").IsChecked==true && format.Items.Contains("PDF") && !format.Items.Contains("PPTX"),"仅内置过滤");
            {
                format.SelectedItem="XLSX";
                await panel.Run();
                checkWorker();
                RequireConversion(panel.Files[0].Output!=null && panel.Files[0].Output.EndsWith(".xlsx"),"内置表格输出");
                var sheet=FilePreview.Read(panel.Files[0].Output,System.Threading.CancellationToken.None);
                RequireConversion(sheet.Content!=null && sheet.Content.Contains("001"),"预览生成的 XLSX");
                log.WriteLine("conversion_sheet=xlsx:ok");
                panel.Get<Button>("Clear").RaiseEvent(new RoutedEventArgs(Button.ClickEvent));
                string text=Path.Combine(folder,"分页.txt");
                File.WriteAllLines(text,Enumerable.Range(1,120).Select(n=>"分行测试 "+n));
                panel.Add(new[]{text});
                format.SelectedItem="PDF";
                await panel.Run();
                checkWorker();
                string pdf=panel.Files[0].Output;
                RequireConversion(pdf!=null,"生成分页文档 "+panel.Files[0].Error);
                var firstPage=await Task.Run(()=>FilePreview.Read(pdf,System.Threading.CancellationToken.None));
                RequireConversion(firstPage.Picture!=null && firstPage.Picture.IsFrozen,"PDF 首页预览");
                panel.Get<Button>("Clear").RaiseEvent(new RoutedEventArgs(Button.ClickEvent));
                panel.Add(new[]{pdf});
                format.SelectedItem="PNG";
                await panel.Run();
                checkWorker();
                var pages=panel.Files[0].Outputs;
                RequireConversion(pages!=null && pages.Length>1 && pages.All(File.Exists) &&
                    panel.Files[0].Detail.Contains(pages.Last()),"显示多页结果 "+panel.Files[0].Error);
                log.WriteLine("conversion_pages="+pages.Length);
                format.SelectedItem="EXTRACT";
                panel.Get<TextBox>("PageRange").Text="2,1";
                await panel.Run();
                checkWorker();
                string subset=panel.Files[0].Output;
                RequireConversion(subset!=null && subset.EndsWith(".pdf"),"PDF 选页 "+panel.Files[0].Error);
                panel.Add(new[]{subset});
                format.SelectedItem="MERGE";
                await panel.Run();
                checkWorker();
                RequireConversion(panel.Files.Count==2 && panel.Files[0].Output!=null && panel.Files[0].Output==panel.Files[1].Output,"PDF 合并");
                log.WriteLine("conversion_pdf=extract,merge:ok");
            }
            panel.Get<Button>("Clear").RaiseEvent(new RoutedEventArgs(Button.ClickEvent));
            foreach(string ext in new[]{"gif","tiff","psd","avi"}){
                string target=ext=="gif"?"FRAMES":ext=="tiff"?"PAGES":ext=="psd"?"LAYERS":"WEBM";
                panel.Add(new[]{Path.Combine(folder,"分解."+ext)});
                RequireConversion(format.Items.Contains(target),"内置目标 "+target);
                panel.Get<Button>("Clear").RaiseEvent(new RoutedEventArgs(Button.ClickEvent));
            }
            foreach(string pair in new[]{"gif:APNG","webp:FRAMES","apng:GIF","gif:MP4","mp4:GIF","pptx:PDF","pptx:DOCX","ofd:TXT","xlsx:PDF","pdf:XLSX","pdf:PPTX","pdf:SHRINK","aiff:WAV","ape:OPUS","opus:WAV"}){
                string[] parts=pair.Split(':');
                panel.Add(new[]{Path.Combine(folder,"测试."+parts[0])});
                RequireConversion(format.Items.Contains(parts[1]),"内置目标 "+pair);
                panel.Get<Button>("Clear").RaiseEvent(new RoutedEventArgs(Button.ClickEvent));
            }
            log.WriteLine("conversion_targets=frames,pages,layers,webm,animation,pptx,ofd,pdf,xlsx,aiff,opus,ape:ok");
            panel.Add(new[]{audio,Path.Combine(folder,"影片.mp4")});
            RequireConversion(format.Items.Contains("MP3") && !format.Items.Contains("MKV"),"音视频共有目标");
            {
                panel.Get<ListBox>("Files").SelectedIndex=1;
                panel.Get<Button>("Remove").RaiseEvent(new RoutedEventArgs(Button.ClickEvent));
                // 8 kHz 单声道，十分之一秒静音。
                using(var wav=new BinaryWriter(File.Create(audio))){
                    wav.Write(System.Text.Encoding.ASCII.GetBytes("RIFF"));
                    wav.Write(1636);
                    wav.Write(System.Text.Encoding.ASCII.GetBytes("WAVEfmt "));
                    wav.Write(16);wav.Write((short)1);wav.Write((short)1);
                    wav.Write(8000);wav.Write(16000);wav.Write((short)2);wav.Write((short)16);
                    wav.Write(System.Text.Encoding.ASCII.GetBytes("data"));wav.Write(1600);wav.Write(new byte[1600]);
                }
                format.SelectedItem="MP3";
                await panel.Run();
                checkWorker();
                RequireConversion(panel.Files[0].Output!=null && panel.Files[0].Output.EndsWith(".mp3"),"音频转换 "+panel.Files[0].Error);
                format.SelectedItem="OPUS";
                await panel.Run();
                checkWorker();
                string encoded=panel.Files[0].Output;
                RequireConversion(encoded!=null && encoded.EndsWith(".opus") && new FileInfo(encoded).Length>50,"Opus 转换 "+panel.Files[0].Error);
                log.WriteLine("conversion_media=mp3,opus:ok");
            }
            panel.Get<Button>("Clear").RaiseEvent(new RoutedEventArgs(Button.ClickEvent));
            panel.Add(new[]{sources[0],Path.Combine(folder,"文档.docx")});
            RequireConversion(format.Items.Contains("PDF") && !format.Items.Contains("WEBP"),"图片与文档共有目标");
            log.WriteLine("conversion_common=audio,video,image,docx:ok");

            panel.Window.Close();
            grid.UnselectAll();
            await choose(true);
            RequireConversion(converter.Files.Count==0,"未选中文件时应打开空面板");
            converter.Window.Close();
            string mixed="mixed"+key;
            string txt=Path.Combine(folder,mixed+".txt"),jpg=Path.Combine(folder,mixed+".jpg");
            File.WriteAllText(txt,"测试文档");
            using(var bitmap=new Bitmap(120,80))bitmap.Save(jpg,ImageFormat.Jpeg);
            input.Text="ext:txt;jpg "+mixed;
            await typed;
            for(int i=0;i<150 && grid.Items.Count!=2;i++){
                await Task.Delay(100);layout();await CheckChanges();layout();
            }
            RequireConversion(grid.Items.Count==2,"未找到混选样本");
            grid.SelectedIndex=0;
            grid.SelectedItems.Add(rows[1]);
            await choose(true);
            panel=converter;
            format=panel.Get<ComboBox>("Format");
            RequireConversion(panel.Files.Count==2 && panel.Files.Any(x=>x.Source==txt) && panel.Files.Any(x=>x.Source==jpg) &&
                panel.Files.All(x=>x.Output==null) && format.Items.Count==1 && (string)format.SelectedItem=="PDF","工具栏混选 TXT 和 JPG");
            await panel.Run();
            checkWorker();
            RequireConversion(panel.Files.All(x=>x.Output!=null && x.Output.EndsWith(".pdf") && File.Exists(x.Output)) &&
                panel.Files[0].Output!=panel.Files[1].Output,"混选文件应分别输出 PDF");
            log.WriteLine("conversion_toolbar=empty,single,txt+jpg:2pdf");
        }finally{
            if(converter!=null)converter.Window.Close();
            Directory.Delete(folder,true);
        }
    }
}
#endif
