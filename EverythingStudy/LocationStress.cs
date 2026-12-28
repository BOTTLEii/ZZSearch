using System;
using System.IO;
using System.Linq;
using System.Collections;
using System.Collections.Generic;
using System.Diagnostics;
using System.Threading.Tasks;
using System.Threading;
using System.Windows.Threading;

// 服务配套窗口共用输入测试，逐路径核对仅编入隔离测试程序。
partial class Search {
#if ISOLATED_TEST
    static HashSet<string> DiskFiles(IEnumerable<string> roots,bool folders){
        var expected=new HashSet<string>(StringComparer.OrdinalIgnoreCase);
        var pending=new Stack<string>(roots);
        while(pending.Count>0){
            string dir=pending.Pop();
            foreach(var entry in new DirectoryInfo(dir).EnumerateFileSystemInfos()){
                if((entry.Attributes & FileAttributes.Directory)==0)expected.Add(entry.FullName);
                else{
                    if(folders)expected.Add(entry.FullName);
                    if((entry.Attributes & FileAttributes.ReparsePoint)==0)pending.Push(entry.FullName);
                }
            }
        }
        return expected;
    }
#endif
    static double Percentile(IEnumerable<double> values,int p){
        var sorted=values.OrderBy(v=>v).ToArray();
        return sorted[(p*sorted.Length-1)/100];
    }
    // 测试进程内单独采样调度间隔。后台线程不依赖 UI 和线程池，用于辨别全进程停顿。
    sealed class InputMonitor : IDisposable {
        readonly Stopwatch clock=Stopwatch.StartNew();
        readonly Thread sampler;
        readonly List<Thread> workers=new List<Thread>();
        volatile bool stopped;
        long longest;
        public InputMonitor(bool load){
            sampler=new Thread(Sample){IsBackground=true};
            sampler.Start();
            // 仅显式压测时模拟计算负载。留出四分之一逻辑处理器，避免提高测试进程优先级。
            if(load)for(int i=0;i<Math.Min(16,Environment.ProcessorCount*3/4);i++){
                var worker=new Thread(Load){IsBackground=true,Priority=ThreadPriority.BelowNormal};
                workers.Add(worker);
                worker.Start();
            }
        }
        void Load(){
            while(!stopped && clock.Elapsed.TotalMinutes<4)Thread.SpinWait(10000);
        }
        void Sample(){
            while(!stopped){
                long t=clock.ElapsedTicks;
                Thread.Sleep(5);
                long delay=clock.ElapsedTicks-t;
                long previous=Interlocked.Read(ref longest);
                if(delay>previous)Interlocked.CompareExchange(ref longest,delay,previous);
            }
        }
        public double SampleGap(){return Interlocked.Exchange(ref longest,0)*1000.0/Stopwatch.Frequency;}
        public int Workers {get{return workers.Count;}}
        public void Dispose(){
            stopped=true;
            sampler.Join();
            foreach(var worker in workers)worker.Join();
        }
    }
    // 只在显式管道计时模式采集。时间点依次为投递、工作线程开工、连接、
    // 服务身份核验、收到回复头、反序列化完成。响应时间包含服务端排队和计算。
    sealed class PipeTiming {
        public byte Op;
        public readonly long[] Stamp=new long[6];
        public void Mark(int step){Stamp[step+1]=Stopwatch.GetTimestamp();}
    }
    static System.Collections.Concurrent.ConcurrentQueue<PipeTiming> pipeTimings;
    static Task<T> MeasureCall<T>(byte op,string q,System.Collections.Concurrent.ConcurrentQueue<PipeTiming> queue,Func<bool> stale){
        var call=new PipeTiming{Op=op};
        call.Stamp[0]=Stopwatch.GetTimestamp();
        return QueryWorker.Submit(stale!=null,delegate{
            call.Mark(0);
            try{return Service.Call<T>(op,q,call.Mark,stale);}
            finally{
                call.Mark(4);
                queue.Enqueue(call);
            }
        });
    }
    static void LogCalls(StreamWriter log,long origin,double duration){
        var queue=pipeTimings;
        if(queue==null)return;
        PipeTiming call;
        while(queue.TryDequeue(out call)){
            var s=call.Stamp;
            if(s[4]==0){
                if(s[1]!=0 && s[3]!=0)log.WriteLine("pipe_no_reply op="+call.Op+" after_verify=1");
                else if(s[2]==0)log.WriteLine("pipe_no_reply op="+call.Op+" before_connect=1");
                continue;
            }
            if(duration<60 || s[5]<origin)continue;
            double ms=1000.0/Stopwatch.Frequency;
            log.WriteLine("pipe={0} at={1:F2} worker={2:F2} connect={3:F2} verify={4:F2} reply={5:F2} decode={6:F2}",
                call.Op,(s[0]-origin)*ms,(s[1]-s[0])*ms,(s[2]-s[1])*ms,(s[3]-s[2])*ms,(s[4]-s[3])*ms,(s[5]-s[4])*ms);
        }
    }
    // 分开保留两次查询，数量不同时再逐页读取。只写汇总，避免记录用户的路径和文件名。
    static async Task CheckRepeatedCounts(StreamWriter log){
        var sessions=new[]{Guid.NewGuid().ToString("N"),Guid.NewGuid().ToString("N")};
        int differences=0;
        for(int n=0;n<90;n++){
            var headers=sessions.Select(s=>s+"\n"+(n+1)+"\n").ToArray();
            string word=new[]{"52","53","2026"}[n%3];
            var counts=new int[2];
            var checks=new int[2];
            for(int i=0;i<2;i++){
                if(i==1)await Task.Delay(180);
                var step=await Request<int[]>(5,headers[i]+"0\nfile:"+word+" !ext:log");
                checks[i]=step[2];
                while(step[1]==0){
                    step=await Request<int[]>(6,headers[i]);
                    checks[i]+=step[2];
                }
                counts[i]=step[0];
                if(counts[i]>0){
                    await Request<object[]>(7,headers[i]+"0\n"+Math.Min(12,counts[i]));
                    await Request<object[]>(7,headers[i]+(counts[i]-1)+"\n1");
                }
            }
            if(counts[0]==counts[1])continue;
            differences++;
            log.WriteLine("pair={0} sample={1} counts={2}/{3} checks={4}/{5}",n+1,word,counts[0],counts[1],checks[0],checks[1]);
            var paths=new[]{new HashSet<string>(StringComparer.Ordinal),new HashSet<string>(StringComparer.Ordinal)};
            for(int i=0;i<2;i++){
                for(int at=0;at<counts[i];at+=64){
                    int take=Math.Min(64,counts[i]-at);
                    var page=await Request<object[]>(7,headers[i]+at+"\n"+take);
                    if(page.Length!=take)throw new IOException("重查分页长度不符");
                    foreach(var item in page){
                        if(item==null)continue;
                        var row=(object[])item;
                        string path=(string)row[0];
                        if(!paths[i].Add(path))throw new IOException("重查分页发现重复路径");
                        if(!Path.GetFileName(path).Contains(word) || Path.GetExtension(path).Equals(".log",StringComparison.OrdinalIgnoreCase))
                            throw new IOException("重查分页发现不匹配路径");
                    }
                }
            }
            var added=paths[1].Except(paths[0]).ToArray();
            log.WriteLine("unavailable={0}/{1} added={2} on_disk={3} removed={4}",
                counts[0]-paths[0].Count,counts[1]-paths[1].Count,added.Length,added.Count(File.Exists),paths[0].Except(paths[1]).Count());
        }
        log.WriteLine("pairs=90 differences="+differences);
    }
    // 驱动实际输入事件和离屏布局。单次查询等到排序完成，连击只等待最后一次，均从最后一次操作前计时。
    async Task CheckInput(StreamWriter log,Action layout){
        using(var monitor=new InputMonitor(Environment.GetCommandLineArgs().Contains("--cpu-load"))){
            if(Environment.GetCommandLineArgs().Contains("--pipe-timing"))
                pipeTimings=new System.Collections.Concurrent.ConcurrentQueue<PipeTiming>();
            try{await MeasureInput(log,layout,monitor);}
            finally{Volatile.Write(ref pipeTimings,null);}
        }
    }
    async Task MeasureInput(StreamWriter log,Action arrange,InputMonitor monitor){
        if(drivesShown.Length<2)throw new Exception("切盘测试需要两个已索引卷");
#if ISOLATED_TEST
        string source=Service.UsingService?"service":Service.Scanning?"scan":"fast";
#else
        string source="service";
#endif
        log.WriteLine("index={0} paths={1}",source,volumeRows.Sum(v=>Convert.ToInt64(v[1])));
        log.WriteLine("workers={0} logical={1}",monitor.Workers,Environment.ProcessorCount);
        var clock=new Stopwatch();
        var sync=new List<double>();
        var first=new List<double>();
        var total=new List<double>();
        var delivered=new List<double>();
        var tasks=new List<Task>();
        bool typing=Environment.GetCommandLineArgs().Contains("--typing");
        bool expiry=Environment.GetCommandLineArgs().Contains("--expiry-check");
        bool sustained=expiry || Environment.GetCommandLineArgs().Contains("--sustained");
        bool paced=Environment.GetCommandLineArgs().Contains("--paced");
        double queue=0,lastDelay=0,maxLayout=0,operation=0;
        int gen0=0,gen2=0;
        var priority=DispatcherPriority.Inactive;
        Action layout=delegate{
            var watch=Stopwatch.StartNew();
            arrange();
            maxLayout=Math.Max(maxLayout,watch.Elapsed.TotalMilliseconds);
        };
        // 记录实际执行最久的分派，并区分同步布局和后台调度。只在独立测试窗口存活期间订阅。
        var active=new Stack<long>();
        var hooks=win.Dispatcher.Hooks;
        hooks.OperationStarted+=delegate{active.Push(Stopwatch.GetTimestamp());};
        hooks.OperationCompleted+=(s,e)=>{
            if(active.Count==0)return;
            double ms=(Stopwatch.GetTimestamp()-active.Pop())*1000.0/Stopwatch.Frequency;
            if(ms>operation){operation=ms;priority=e.Operation.Priority;}
        };
        // 在输入优先级采样，记录输入线程被布局、绑定等工作占住时的最长调度间隔。
        var timer=new System.Windows.Threading.DispatcherTimer(System.Windows.Threading.DispatcherPriority.Input);
        timer.Interval=TimeSpan.FromMilliseconds(8);
        var beat=new Stopwatch();
        double gap=0,interval=0,screen=0,handler=0,maxSync=0;
        Action tick=delegate{gap=Math.Max(gap,beat.Elapsed.TotalMilliseconds);beat.Restart();};
        timer.Tick+=delegate{tick();};
        input.TextChanged+=delegate{handler=clock.Elapsed.TotalMilliseconds;};
        long origin=0;
        string expectedWord="";
        Action<string,string> change=(drive,word)=>{
            expectedWord=word;
            if(tasks.Count==0){
                gap=interval=maxSync=maxLayout=operation=0;
                priority=DispatcherPriority.Inactive;
                monitor.SampleGap();
                gen0=GC.CollectionCount(0);gen2=GC.CollectionCount(2);
                beat.Restart();timer.Start();
            }
            else interval=Math.Max(interval,clock.Elapsed.TotalMilliseconds);
            screen=handler=0;
            origin=Stopwatch.GetTimestamp();
            clock.Restart();
            if(drive!=location)Choose(drive);
            else if(typing && input.Text!=word){
                string old=input.Text;
                int i=0;
                while(i<Math.Min(old.Length,word.Length) && old[i]==word[i])i++;
                input.Select(i,old.Length-i);
                input.SelectedText=word.Substring(i);
                if(input.Text!=word)throw new Exception("逐字输入内容不符");
            }
            else if(input.Text!=word)input.Text=word;
            else throw new Exception("缺少输入变化");
            sync.Add(clock.Elapsed.TotalMilliseconds);
            maxSync=Math.Max(maxSync,sync.Last());
            tasks.Add(typed);
            if(Current!=null || SelectionCount!=0)throw new Exception("查询未返回时仍能操作旧选择");
            layout();
        };
        // 固定节奏模式由后台按绝对时刻投递输入。即使上一帧还在布局也不等它，单独记录队列等待。
        Func<int,Action<int>,Task> burst=async (length,send)=>{
            queue=lastDelay=0;
            if(!paced){
                for(int i=0;i<length;i++){
                    send(i);
                    if(i+1<length)await Task.Delay(30);
                }
                return;
            }
            var dispatcher=win.Dispatcher;
            await Task.Run(async delegate{
                var posted=new List<Task>();
                var schedule=Stopwatch.StartNew();
                for(int i=0;i<length;i++){
                    int index=i;
                    int pause=i*30-(int)schedule.ElapsedMilliseconds;
                    if(pause>0)await Task.Delay(pause).ConfigureAwait(false);
                    double arrival=schedule.Elapsed.TotalMilliseconds;
                    posted.Add(dispatcher.InvokeAsync(delegate{
                        lastDelay=schedule.Elapsed.TotalMilliseconds-arrival;
                        queue=Math.Max(queue,lastDelay);
                        send(index);
                    },System.Windows.Threading.DispatcherPriority.Input).Task);
                }
                await Task.WhenAll(posted).ConfigureAwait(false);
            });
        };
        Func<Task> check=async delegate{
            var query=Task.WhenAll(tasks);
            // 连击的投递线程可能比查询更晚恢复。此时循环不会执行，仍须计入结果绑定后的离屏布局。
            bool completedAtEntry=query.IsCompleted;
            if(completedAtEntry)layout();
            while(!query.IsCompleted){
                if(clock.Elapsed.TotalMinutes>2)throw new TimeoutException("查询超时");
                await Task.WhenAny(query,Task.Delay(8));layout();
                if(screen==0 && rows!=null && Current!=null && Current.Ready && grid.IsEnabled)
                    screen=clock.Elapsed.TotalMilliseconds;
            }
            await query;tasks.Clear();
            timer.Stop();tick();
            var visible=Visible();
            var page=visible.Where(h=>h.Full!=null).ToArray();
            if(input.IsKeyboardFocused || input.Text!=expectedWord)
                throw new Exception("测试输入受到干扰，停止采样");
            if(!connected || !grid.IsEnabled || !grid.IsHitTestVisible || rows==null || rows.Count!=grid.Items.Count || page.Length<2 ||
                SelectionCount!=1 || Current!=rows[0] ||
                page.Any(h=>!h.Ready || !h.Full.StartsWith(location,StringComparison.OrdinalIgnoreCase) ||
                    h.Name.IndexOf(input.Text,StringComparison.OrdinalIgnoreCase)<0) ||
                grid.SelectedIndex!=0 || DateColumn.SortDirection!=System.ComponentModel.ListSortDirection.Descending)
                throw new Exception(String.Format("切换后首屏、选择或排序错误 {0} connected={1} enabled={2} interactive={3} rows={4}/{5} visible={6} selection={7}/{8} first={9} pending={10} scope={11} keyword={12} sorted={13} preview={14} completed_at_entry={15} realized={16} in_view={17} not_ready={18} first_path_present={19}",
                    Get<System.Windows.Controls.TextBlock>("Status").Text,connected,grid.IsEnabled,grid.IsHitTestVisible,
                    rows==null?-1:rows.Count,grid.Items.Count,page.Length,SelectionCount,grid.SelectedIndex,
                    rows!=null && rows.Count>0 && Current==rows[0],page.Count(h=>!h.Ready),
                    page.Count(h=>!h.Full.StartsWith(location,StringComparison.OrdinalIgnoreCase)),
                    page.Count(h=>h.Name.IndexOf(input.Text,StringComparison.OrdinalIgnoreCase)<0),
                    DateColumn.SortDirection,previewed,completedAtEntry,realized.Count,visible.Count,
                    visible.Count(h=>!h.Ready),Current!=null && Current.Full!=null));
            first.Add(firstDetails);
            total.Add(clock.Elapsed.TotalMilliseconds);
            delivered.Add(total.Last()+lastDelay);
            log.Write("drive={0} word={1} matches={2} checks={3} sync_ms={4:F2} details_ms={5:F2} count_ms={6:F2} total_ms={7:F2} screen_ms={8:F2} gap_ms={9:F2} interval_ms={10:F2} max_sync_ms={11:F2} handler_ms={12:F2} queue_ms={13:F2} delivered_ms={14:F2}",
                location,expectedWord,rows.Count,checkedFiles,sync.Last(),firstDetails,countTime,total.Last(),
                screen==0?total.Last():screen,gap,interval,maxSync,handler,queue,total.Last()+lastDelay);
            log.WriteLine(" last_queue_ms={0:F2} layout_ms={1:F2} dispatch_ms={2:F2} priority={3} sampler_ms={4:F2} gc0={5} gc2={6} gate_ms={7:F2} order_ms={8:F2} tail_ms={9:F2} status_ms={10:F2} preview_read_ms={11:F2} sort_request_ms={12:F2}",
                lastDelay,maxLayout,operation,priority,monitor.SampleGap(),GC.CollectionCount(0)-gen0,GC.CollectionCount(2)-gen2,
                gateTime,orderTime,tailTime,statusTime,previewReadTime,sortRequestTime);
            if(completedAtEntry)log.WriteLine("completed_at_entry=1");
            LogCalls(log,origin,delivered.Last());
            queue=lastDelay=0;
#if ISOLATED_TEST
            // 大批核验后单独查看权限监听的回退计数。只记录固定原因，不输出路径或系统错误。
            if(Service.Scanning && checkedFiles>=100000){
                foreach(var volume in await Request<object[][]>(0,"progress")){
                    string note=Convert.ToString(volume[3]);
                    int reasonEnd=note.IndexOf('）');
                    if(note.StartsWith("权限整卷复核 ",StringComparison.Ordinal) && reasonEnd>0)
                        log.WriteLine("scan_recheck={0} {1}",volume[0],note.Substring(0,reasonEnd+1));
                }
            }
#endif
        };
        Action<string> report=label=>{
            log.Write("{0} n={1} sync_p95={2:F2} details_p50={3:F2} total_p50={4:F2} total_p95={5:F2}",
                label,total.Count,Percentile(sync,95),Percentile(first,50),Percentile(total,50),Percentile(total,95));
#if ISOLATED_TEST
            if(!Service.UsingService)log.Write(" engine_mib={0}",Service.EnginePrivateMiB());
#endif
            log.WriteLine(" delivered_p95={0:F2} delivered_p99={1:F2} delivered_max={2:F2} over100={3}",
                Percentile(delivered,95),Percentile(delivered,99),delivered.Max(),delivered.Count(x=>x>100));
            using(var window=Process.GetCurrentProcess())log.WriteLine("window_mib={0} process_cpu_s={1:F2}",
                window.PrivateMemorySize64>>20,window.TotalProcessorTime.TotalSeconds);
            first.Clear();total.Clear();sync.Clear();delivered.Clear();
        };
        // 用同一窗口跨过 120 秒权限期限。后续轮次没有冷启动样本，所有重查均计入对应操作。
        var duration=Stopwatch.StartNew();
        int rounds=0;
        do{
            for(int i=rounds==0?0:2;i<(sustained?42:10);i++){
                change(drivesShown[i%2],"");await check();
                if(i==1)report("initial");
            }
            report("drive");
            for(int round=0;round<(sustained?20:3);round++){
                await burst(12,i=>change(drivesShown[i%2],""));
                await check();
            }
            report("drive_burst");
            Choose("");await typed;
            var words=new[]{"a","ap","app","appl","app","ap"};
            for(int i=0;i<(sustained?10:3);i++)foreach(string word in words){change("",word);await check();}
            report("edit");
            for(int i=0;i<(sustained?20:4);i++){
                await burst(words.Length+1,n=>change("",n<words.Length?words[n]:"a"));
                await check();
                input.Clear();await typed;
                if(rows!=null || grid.Items.Count!=0 || Current!=null)throw new Exception("清空后仍有旧结果");
            }
            report("edit_burst");
            log.WriteLine("recheck_calls={0} recheck_ms={1:F1} active={2}",Volatile.Read(ref completedChecks),
                Interlocked.Read(ref checkTicks)*1000.0/Stopwatch.Frequency,Volatile.Read(ref rechecking));
            rounds++;
            log.WriteLine("round={0} elapsed_s={1:F2}",rounds,duration.Elapsed.TotalSeconds);
        }while(expiry && duration.Elapsed.TotalSeconds<145);
        var end=Stopwatch.StartNew();
        System.Runtime.InteropServices.Marshal.CleanupUnusedObjectsInCurrentContext();
        log.WriteLine("cleanup_ms={0:F2}",end.Elapsed.TotalMilliseconds);
    }
#if ISOLATED_TEST
    async Task LocationStress(StreamWriter log,Action layout,Func<Task> waitRows,Func<Task> checkLast){
        var sw=Stopwatch.StartNew();
        await DetectLocations();
        legacyLocations=Environment.GetCommandLineArgs().Contains("--legacy-locations");
        log.WriteLine("detect_ms={0:F2} volumes={1} paths={2} engine_mib={3} legacy={4}",sw.Elapsed.TotalMilliseconds,
            volumeRows.Length,volumeRows.Sum(v=>Convert.ToInt64(v[1])),Service.EnginePrivateMiB(),legacyLocations);
        string custom=Path.Combine(Environment.CurrentDirectory,"DesktopSearch");
        var labels=new[]{"custom","wechat","qq","downloads"};
        var choices=new[]{custom,Locations.WeChat,Locations.QQ,Locations.Browser};
        var audit=new List<Tuple<string,string,HashSet<string>>>();
        var samples=new List<Tuple<string,string,HashSet<string>>>();
        bool cases=Environment.GetCommandLineArgs().Contains("--location-cases");
        var scenarios=new Dictionary<string,List<Tuple<string,string,HashSet<string>>>>();
        int failures=0;
        for(int i=0;i<choices.Length;i++){
            location=choices[i];
            string[] paths=Roots();
            if(detected.Incomplete.Contains(location))throw new Exception("软件目录配置不完整 "+labels[i]);
            HashSet<string> disk;
            try{disk=DiskFiles(paths,i==0);}
            catch(Exception e){throw new Exception("枚举失败 "+labels[i]+" "+e.GetType().Name);}
            log.WriteLine("{0} roots={1} entries={2}",labels[i],paths.Length,disk.Count);
            Action<string,string,HashSet<string>> add=(name,word,set)=>{
                var sample=Tuple.Create(labels[i]+name,SearchRequest(word),set);
                samples.Add(sample);audit.Add(sample);
            };
            add(".all","",disk);
            add(".or","1 | 2",new HashSet<string>(disk.Where(p=>Path.GetFileName(p).IndexOfAny(new[]{'1','2'})>=0),disk.Comparer));
            var extensions=new HashSet<string>(new[]{".txt",".pdf",".zip",".docx",".cs",".jpg",".mp4"},disk.Comparer);
            add(".ext","ext:txt;pdf;zip;docx;cs;jpg;mp4",new HashSet<string>(disk.Where(p=>extensions.Contains(Path.GetExtension(p)) && File.Exists(p)),disk.Comparer));
            if(i==0)continue;
            int n=0;
            foreach(string path in paths){
                location=path;
                string prefix=path.TrimEnd('\\')+"\\";
                audit.Add(Tuple.Create(labels[i]+".root"+(++n),SearchRequest("file:"),
                    new HashSet<string>(disk.Where(p=>p.StartsWith(prefix,StringComparison.OrdinalIgnoreCase)),disk.Comparer)));
            }
        }
        if(cases){
            // 不先用空词预热。每组换词后都检查结果，防止首次条件污染后续候选。
            location=custom;
            var empty=Tuple.Create("miss",SearchRequest("ZZ_no_hit_7aaac71d"),new HashSet<string>(StringComparer.OrdinalIgnoreCase));
            scenarios.Add("custom.miss",new[]{empty,samples[2],samples[0]}.ToList());
            scenarios.Add("wechat.word",new[]{samples[4],samples[5]}.ToList());
            location=Locations.QQ;
            var qq=samples[6].Item3;
            string skip=Roots().Select(r=>r.TrimEnd('\\')+"\\")
                .OrderByDescending(r=>qq.Count(p=>p.StartsWith(r,StringComparison.OrdinalIgnoreCase))).FirstOrDefault();
            if(skip!=null){
                excluded.Add(skip);
                var rest=new HashSet<string>(qq.Where(p=>!p.StartsWith(skip,StringComparison.OrdinalIgnoreCase)),qq.Comparer);
                scenarios.Add("qq.exclude",new[]{Tuple.Create("exclude",SearchRequest(""),rest),samples[7],samples[8]}.ToList());
                excluded.Clear();
            }
            scenarios.Add("downloads.ext",new[]{samples[11],samples[10]}.ToList());
            location=Path.Combine(Environment.CurrentDirectory,"Engine","target","debug");
            if(Directory.Exists(location)){
                var files=DiskFiles(new[]{location},false);
                log.WriteLine("build entries="+files.Count);
                scenarios.Add("build",new[]{Tuple.Create("build",SearchRequest("file:"),files)}.ToList());
            }
            var roots=audit.Where(s=>s.Item1.Contains(".root")).ToList();
            if(roots.Count>0)scenarios.Add("rotate",roots);
            scenarios.Add("change",new[]{samples[0]}.ToList());
        }
        location="";
        await Task.Run(delegate{
            string session=Guid.NewGuid().ToString("N");
            int serial=0;
            Func<Tuple<string,string,HashSet<string>>,bool,double[]> check=(sample,full)=>{
                var clock=Stopwatch.StartNew();
                string header=session+"\n"+(++serial)+"\n";
                var step=Service.Call<int[]>(5,header+sample.Item2);
                double first=clock.Elapsed.TotalMilliseconds;
                while(step[1]==0)step=Service.Call<int[]>(6,header);
                double count=clock.Elapsed.TotalMilliseconds;
                if(step[0]>1 && !Service.Call<bool>(8,header+"Date\ndesc"))throw new Exception("排序失败");
                double sorted=clock.Elapsed.TotalMilliseconds;
                var seen=new HashSet<string>(sample.Item3.Comparer);
                int bad=0,extra=0,extraFolders=0;
                for(int start=0;start<step[0];){
                    var rows=Service.Call<object[]>(7,header+start+"\n"+Math.Min(full?64:15,step[0]-start)+"\nmarks");
                    if(rows.Length==0)throw new Exception("分页未前进");
                    foreach(var row in rows){
                        var item=row as IList;
                        if(item==null || !seen.Add((string)item[0]))bad++;
                        else if(!sample.Item3.Contains((string)item[0])){
                            extra++;
                            if((bool)item[4])extraFolders++;
                        }
                    }
                    start+=rows.Length;
                    if(!full)break;
                }
                double total=clock.Elapsed.TotalMilliseconds;
                int missing=full?sample.Item3.Count-seen.Count+extra:0;
                bool ok=step[0]==sample.Item3.Count && missing==0 && extra==0 && bad==0 &&
                    (full || seen.Count==Math.Min(15,step[0]));
                if(full || !ok)log.WriteLine("{0} expected={1} count={2} missing={3} extra={4} invalid={5} first_ms={6:F2} count_ms={7:F2} sort_ms={8:F2} total_ms={9:F2}",
                    sample.Item1,sample.Item3.Count,step[0],missing,extra,bad,first,count,sorted-count,total);
                if(!ok){
                    if(full)log.WriteLine("extra_folders="+extraFolders);
                    failures++;
                }
                return new[]{first,count,total,sorted-count};
            };
            if(cases){
                foreach(var entry in scenarios){
                    var tests=entry.Value;
                    bool change=entry.Key=="change";
                    var data=new List<double[]>();
                    for(int i=0;i<=(change?8:Math.Max(24,tests.Count*3));i++){
                        string temp=null;
                        if(change && i>0){
                            string path=Path.Combine(Environment.CurrentDirectory,"Scope-"+Guid.NewGuid().ToString("N")+".tmp");
                            using(File.Open(path,FileMode.CreateNew,FileAccess.Write))temp=path;
                        }
                        try{
                            if(temp!=null)System.Threading.Thread.Sleep(350);
                            data.Add(check(tests[i%tests.Count],false));
                        }finally{
                            if(temp!=null)File.Delete(temp);
                        }
                    }
                    double initial=data[0][2];
                    data.RemoveAt(0);
                    log.WriteLine("{0} n={1} initial_ms={2:F2} count_p50={3:F2} sort_p50={4:F2} p50={5:F2} p95={6:F2}",
                        entry.Key,data.Count,initial,Percentile(data.Select(x=>x[1]),50),Percentile(data.Select(x=>x[3]),50),
                        Percentile(data.Select(x=>x[2]),50),Percentile(data.Select(x=>x[2]),95));
                    foreach(var test in tests)check(test,true);
                }
                log.WriteLine("cases={0} requests={1} failures={2} engine_mib={3}",scenarios.Count,serial,failures,Service.EnginePrivateMiB());
                return;
            }
            foreach(var test in audit)check(test,true);
            var timings=samples.ToDictionary(s=>s.Item1,s=>new List<double[]>());
            var timer=Stopwatch.StartNew();
            // 交错切换范围和过滤词，所有请求都取实际排序后的首屏。
            for(int round=0;round<40;round++){
                for(int j=0;j<samples.Count;j++){
                    var test=samples[(j*5+round)%samples.Count];
                    timings[test.Item1].Add(check(test,false));
                }
            }
            double seconds=timer.Elapsed.TotalSeconds;
            foreach(var entry in timings){
                var data=entry.Value;
                log.WriteLine("{0} n={1} first_p50={2:F2} count_p50={3:F2} total_p50={4:F2} total_p95={5:F2} max={6:F2}",
                    entry.Key,data.Count,Percentile(data.Select(x=>x[0]),50),Percentile(data.Select(x=>x[1]),50),
                    Percentile(data.Select(x=>x[2]),50),Percentile(data.Select(x=>x[2]),95),data.Max(x=>x[2]));
            }
            var all=timings.Values.SelectMany(x=>x).Select(x=>x[2]).ToArray();
            log.WriteLine("audit={0} rounds={1} failures={2} seconds={3:F2} qps={4:F1} p50={5:F2} p95={6:F2} engine_mib={7}",
                audit.Count,all.Length,failures,seconds,all.Length/seconds,Percentile(all,50),Percentile(all,95),Service.EnginePrivateMiB());
        });
        if(failures!=0)throw new Exception("位置核对不一致，见 LocationStress.log");
        if(cases)return;
        // 管道耗时之外，再经过实际的侧栏切换、输入事件和窗口虚拟化。
        for(int i=0;i<choices.Length;i++){
            Choose(choices[i]);await typed;
            for(int j=0;j<3;j++){
                string word=new[]{"","1 | 2","ext:txt;pdf;zip;docx;cs;jpg;mp4"}[j];
                if(input.Text!=word){input.Text=word;await typed;}
                var expected=samples[i*3+j].Item3;
                if(!connected || rows==null || grid.Items.Count!=expected.Count)throw new Exception("窗口计数不一致 "+labels[i]);
                if(expected.Count==0)continue;
                await waitRows();
                if(Visible().Any(row=>!expected.Contains(row.Full)))throw new Exception("窗口首屏越界 "+labels[i]);
                await checkLast();await waitRows();
                if(Visible().Any(row=>!expected.Contains(row.Full)))throw new Exception("窗口末屏越界 "+labels[i]);
            }
        }
        log.WriteLine("window_first_last=ok");
        await LocationChanges(layout,log);
    }
    async Task LocationChanges(Action layout,StreamWriter log){
        string root=Path.Combine(Environment.CurrentDirectory,"Scope-"+Guid.NewGuid().ToString("N"));
        string inside=Path.Combine(root,"指定 目录"),outside=inside+"副本";
        string child=Path.Combine(inside,"2026"),other=Path.Combine(outside,"2026");
        string file=Path.Combine(child,"同名.txt"),moved=Path.Combine(other,"同名.txt");
        string sibling=Path.Combine(outside,"同名.txt");
        Func<string,Task> expect=async expected=>{
            var elapsed=Stopwatch.StartNew();
            do{
                await Task.Delay(80);layout();await CheckChanges();layout();
                if(connected && rows!=null && (expected==null?grid.Items.Count==0:
                    grid.Items.Count==1 && Visible().Count==1 && Visible()[0].Full==expected)){
                    log.WriteLine("scoped_change_ms={0} count={1}",elapsed.ElapsedMilliseconds,grid.Items.Count);
                    return;
                }
            }while(elapsed.Elapsed.TotalSeconds<10);
            throw new Exception("目录变动后结果不一致");
        };
        Directory.CreateDirectory(root);
        try{
            Directory.CreateDirectory(child);Directory.CreateDirectory(outside);
            using(File.Create(sibling)){}
            overrides[Locations.QQ]=inside;
            Choose(Locations.QQ);await typed;
            input.Clear();await typed;await expect(null);
            using(File.Create(file)){}
            await expect(file);
            input.Text="2026 | 同名";await typed;await expect(file);
            Directory.Move(child,other);await expect(null);
            Directory.Move(other,child);await expect(file);
            File.Delete(file);await expect(null);
            log.WriteLine("scoped_changes=ok");
        }finally{
            foreach(string path in new[]{file,moved,sibling})if(File.Exists(path))File.Delete(path);
            foreach(string dir in new[]{child,other,inside,outside,root})if(Directory.Exists(dir))Directory.Delete(dir);
        }
    }
#endif
}
