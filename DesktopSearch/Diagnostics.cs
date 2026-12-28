using System;
using System.Collections.Generic;
using System.ComponentModel;
using System.Diagnostics;
using System.Globalization;
using System.IO;
using System.IO.Compression;
using System.Linq;
using System.Runtime.InteropServices;
using System.Security.Principal;
using System.Text;
using System.Text.RegularExpressions;
using System.Threading.Tasks;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Threading;
using Microsoft.Win32;

// 不提供接收任意文本的日志接口。查询、路径、异常消息、命令行和用户标识都不能进入记录。
enum DiagnosticEvent {
    Portable,Window,SpaceWindow,Windows,FrameworkRelease,FrameworkTooOld,MemoryMiB,Administrator,
    PreviousInterrupted,Service,ServiceUnavailable,Scan,Fast,ElevatedEngine,ElevationDeclined,
    LoadIndex,OpeningWindow,Ready,Stopping,Exit,Failure,Dispatcher,Unhandled,UnobservedTask,
    RustPanic,EngineExit,IndexUnavailable,WatchUnavailable,SnapshotInvalid,SnapshotWrite,
    Refresh,Rebuild,Prepare,Page,Sort,Query,Space,Conversion,ConversionExit,Management,Update,
    Exception,Frame,
    IndexState,IndexMissing,IndexSearchable,IndexReady,IndexDegraded,IndexRecovered,RebuildStarted,RebuildFinished,SupplementPaused,
    WatchRescan,PermissionFallback,ServiceRecovered,ServiceStopped,Tray,Resumed,Closing,
    PipeFailure,PipeTimeout,SlowPipe,SlowSearch,UiStall,UiResumed,Resources,Repeated,Truncated,DrainTimeout,
    Preview,PreviewExit,FileAction,FileType,Settings,Taskbar,Dialog,Hotkey,Locations,Recheck,Release,WorkerFallback,PriorityFallback,Diagnose,
    SpaceConnect,SpacePoll,SpaceCapacity,SpaceExpand,SpaceRelease,SpaceLaunch,ConversionFailed,AddFiles,
    UpdateHelper,UpdateApply,UpdateRollback,UpdateInstalled,AdminHelper,CacheCleanup,ManagementExit,EngineStopTimeout,
    LocationsPartial,SpaceSkipped,TitleBar,OpenLogs,ExportLogs
}

static class LocalDiagnostics {
    const int MaxBytes=256*1024,MaxFiles=40;
    const string Active=".active.log";
    static readonly object output=new object(),queue=new object();
    sealed class Rate {
        internal DiagnosticEvent Kind;
        internal int Operation;
        internal long Last,Skipped,Items;
    }
    static readonly Dictionary<int,Rate> recent=new Dictionary<int,Rate>();
    static readonly Stopwatch session=new Stopwatch();
    static volatile bool truncated;
    static System.Threading.Timer monitor;
    static long waiting;
    static bool stalled;
    static Func<int> activity;
    static readonly CultureInfo invariant=CultureInfo.InvariantCulture;
    static FileStream stream;
    static Task pending=Task.FromResult(0);
    static volatile bool enabled,unavailable;
    static bool started;
    internal static bool Available {get{return enabled && !unavailable;}}
    static readonly Type[] known={
        typeof(Exception),typeof(Win32Exception),typeof(IOException),typeof(InvalidDataException),
        typeof(FileNotFoundException),typeof(DirectoryNotFoundException),typeof(FileLoadException),
        typeof(UnauthorizedAccessException),typeof(System.Security.SecurityException),
        typeof(DllNotFoundException),typeof(EntryPointNotFoundException),typeof(BadImageFormatException),
        typeof(MissingMethodException),typeof(TypeLoadException),typeof(TypeInitializationException),
        typeof(PlatformNotSupportedException),typeof(NotSupportedException),typeof(TimeoutException),
        typeof(OutOfMemoryException),typeof(NullReferenceException),typeof(InvalidOperationException),
        typeof(ArgumentException),typeof(ArgumentNullException),typeof(ArgumentOutOfRangeException),
        typeof(IndexOutOfRangeException),typeof(ObjectDisposedException),typeof(AggregateException),
        typeof(System.Windows.Markup.XamlParseException),typeof(COMException),typeof(EndOfStreamException),
        typeof(System.Net.WebException),typeof(System.Runtime.Serialization.SerializationException),
        typeof(DecoderFallbackException),typeof(System.Xml.XmlException),typeof(ExternalException),
        typeof(FileFormatException),typeof(FormatException),typeof(System.Security.Cryptography.CryptographicException)
    };

    // 不依赖应用清单声明的 Windows 兼容版本。
    [StructLayout(LayoutKind.Sequential,Size=284)]
    struct VersionInfo {internal int Size,Major,Minor,Build;}
    [DllImport("ntdll.dll")] static extern int RtlGetVersion(ref VersionInfo version);
    [StructLayout(LayoutKind.Sequential,Size=48)]
    struct SystemInfo {internal ushort Architecture;}
    [DllImport("kernel32.dll")] static extern void GetNativeSystemInfo(out SystemInfo info);
    [DllImport("kernel32.dll")] static extern bool GetPhysicallyInstalledSystemMemory(out ulong kib);

    static void EnvironmentInfo(){
        var version=new VersionInfo{Size=Marshal.SizeOf(typeof(VersionInfo))};
        SystemInfo system;
        GetNativeSystemInfo(out system);
        if(RtlGetVersion(ref version)==0)
            Record(DiagnosticEvent.Windows,version.Major,version.Minor,version.Build,system.Architecture,IntPtr.Size*8);
        int release=Registry.GetValue(@"HKEY_LOCAL_MACHINE\SOFTWARE\Microsoft\NET Framework Setup\NDP\v4\Full","Release",0) as int? ?? 0;
        Record(DiagnosticEvent.FrameworkRelease,release);
        if(release>0 && release<528040)Record(DiagnosticEvent.FrameworkTooOld);
        ulong kib;
        if(GetPhysicallyInstalledSystemMemory(out kib))Record(DiagnosticEvent.MemoryMiB,(long)(kib/1024));
        using(var identity=WindowsIdentity.GetCurrent())
            Record(DiagnosticEvent.Administrator,new WindowsPrincipal(identity).IsInRole(WindowsBuiltInRole.Administrator)?1:0);
    }
    static void TryLog(Action action){
        try{action();}
        catch(Exception error){
            // 诊断本身出错不能覆盖原始异常，也不能递归调用日志。
            unavailable=true;
            Trace.TraceWarning("本地诊断不可用，错误码 "+error.HResult);
        }
    }
    static string Folder(){
        string root=Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData);
        if(String.IsNullOrEmpty(root))throw new IOException("无法访问本地应用目录。");
#if ISOLATED_TEST
        return Path.Combine(root,"ZZSearch.Check","Logs");
#else
        return Path.Combine(root,"ZZSearch","Logs");
#endif
    }
    static void EnsureFolder(string folder){
        foreach(string path in new[]{Path.GetDirectoryName(folder),folder}){
            Directory.CreateDirectory(path);
            if((File.GetAttributes(path)&FileAttributes.ReparsePoint)!=0)
                throw new IOException("诊断目录不能使用链接。");
        }
    }
    static IEnumerable<FileInfo> Files(string folder){
        return new DirectoryInfo(folder).EnumerateFiles("zz-*.log")
            .Where(f=>Regex.IsMatch(f.Name,@"\Azz-[0-9a-f]{32}(\.active|\.interrupted)?\.log\z") &&
                (f.Attributes&FileAttributes.ReparsePoint)==0)
            .OrderByDescending(f=>f.LastWriteTimeUtc);
    }
    static void Maintain(string folder){
        int count=0;
        var cutoff=DateTime.UtcNow.AddDays(-7);
        foreach(var file in Files(folder)){
            if(file.FullName==stream.Name)continue;
            TryLog(delegate{
                if(file.LastWriteTimeUtc<cutoff || ++count>=MaxFiles){file.Delete();return;}
                if(!file.Name.EndsWith(Active,StringComparison.Ordinal))return;
                // 活跃实例始终持有不共享删除的句柄。进程被强杀后才可认领遗留记录。
                string target=file.FullName.Substring(0,file.FullName.Length-Active.Length)+".interrupted.log";
                try{file.MoveTo(target);}
                catch(IOException){return;}
                Record(DiagnosticEvent.PreviousInterrupted);
            });
        }
    }
    // 单实例互斥量和唤醒流程发生异常时还没有窗口会话。正常的重复启动不创建日志。
    internal static void StartupFailure(DiagnosticEvent kind,Exception error){
        if(!started)Run(kind,delegate{Fatal(DiagnosticEvent.Failure,error);return 1;});
    }
    internal static int Run(DiagnosticEvent kind,Func<int> start){
        started=true;
        TryLog(delegate{Begin(Folder(),kind);});
        int code=1;
        try{code=start();return code;}
        catch(Exception error){Fatal(DiagnosticEvent.Failure,error);throw;}
        finally{Finish(code);}
    }
    static void Begin(string folder,DiagnosticEvent kind){
        EnsureFolder(folder);
        stream=new FileStream(Path.Combine(folder,"zz-"+Guid.NewGuid().ToString("N")+Active),
            FileMode.CreateNew,FileAccess.Write,FileShare.Read);
        // 退出后清理缓存的 STA 线程可在同一进程内新开独立会话。
        lock(queue){
            recent.Clear();
            pending=Task.FromResult(0);
        }
        activity=null;waiting=0;stalled=false;disconnected=false;
        lastVolumes=-1;lastBuilding=lastUnavailable=0;
        lastMissing=lastDenied=lastReparse=lastSkipped=0;
        previousIssues=Issue.None;previousCause=Cause.Unknown;
        searchable=ready=false;
        truncated=false;unavailable=false;
        session.Restart();
        enabled=true;
        AppDomain.CurrentDomain.UnhandledException+=OnUnhandled;
        TaskScheduler.UnobservedTaskException+=OnTask;
        Dispatcher.CurrentDispatcher.UnhandledException+=OnDispatcher;
        var assembly=typeof(LocalDiagnostics).Assembly;
        var v=assembly.GetName().Version;
        Record(kind,v.Major,v.Minor,v.Build,v.Revision,assembly.ManifestModule.ModuleVersionId.GetHashCode());
        TryLog(EnvironmentInfo);
        TryLog(delegate{Maintain(folder);});
    }
    static void OnDispatcher(object sender,DispatcherUnhandledExceptionEventArgs e){
        Fatal(DiagnosticEvent.Dispatcher,e.Exception);
    }
    static void OnUnhandled(object sender,UnhandledExceptionEventArgs e){
        Fatal(DiagnosticEvent.Unhandled,e.ExceptionObject as Exception);
    }
    static void OnTask(object sender,UnobservedTaskExceptionEventArgs e){
        Error(DiagnosticEvent.UnobservedTask,e.Exception);
    }
    static void Finish(int code){
        if(!enabled)return;
        TryLog(delegate{
            Task last;
            lock(queue){
                enabled=false;
                if(monitor!=null){monitor.Dispose();monitor=null;}
                last=FlushRates();
            }
            bool drained=last.Wait(1500);
            AppDomain.CurrentDomain.UnhandledException-=OnUnhandled;
            TaskScheduler.UnobservedTaskException-=OnTask;
            Dispatcher.CurrentDispatcher.UnhandledException-=OnDispatcher;
            lock(output){
                string path=stream.Name;
                try{
                    if(!drained)Write(DiagnosticEvent.DrainTimeout,null,null);
                    Write(DiagnosticEvent.Exit,null,new long[]{code});
                }
                finally{stream.Dispose();stream=null;}
                File.Move(path,path.Substring(0,path.Length-Active.Length)+".log");
            }
        });
    }
    internal static void Record(DiagnosticEvent kind,params long[] values){
        if(enabled)TryLog(delegate{lock(output)Write(kind,null,values);});
    }
    static void Fatal(DiagnosticEvent kind,Exception error){
        if(enabled)TryLog(delegate{lock(output)Write(kind,error,null);});
    }
    // 窗口状态变化和可恢复故障共用串行后台队列。事件时间以入队为准。
    static void Enqueue(DiagnosticEvent kind,Exception error,params long[] values){
        var time=DateTime.UtcNow;
        var destination=stream;
        pending=pending.ContinueWith(delegate(Task ignored){
            // 上次退出等待超时的任务不能写到新会话。
            TryLog(delegate{lock(output)if(stream==destination)Write(kind,error,values,time);});
        },TaskScheduler.Default);
    }
    internal static void Changed(DiagnosticEvent kind,params long[] values){
        if(enabled && !truncated)TryLog(delegate{lock(queue)if(enabled)Enqueue(kind,null,values);});
    }
    static void FlushRate(Rate rate){
        if(rate.Skipped==0)return;
        Enqueue(DiagnosticEvent.Repeated,null,(int)rate.Kind,rate.Operation,rate.Skipped,rate.Items);
        rate.Skipped=rate.Items=0;
    }
    static Task FlushRates(){
        foreach(var rate in recent.Values)FlushRate(rate);
        return pending;
    }
    // 分类编号只来自固定操作，不把退出码、耗时或外部数据用作字典键。
    internal static void Error(DiagnosticEvent kind,Exception error=null,int code=0,params long[] details){
        if(!enabled || truncated || error is OperationCanceledException)return;
        TryLog(delegate{
            lock(queue){
                if(!enabled)return;
                int op=code>0 && code<=33?code:0;
                int key=(int)kind*64+op;
                Rate rate;
                long now=Stopwatch.GetTimestamp();
                if(!recent.TryGetValue(key,out rate)){
                    rate=new Rate{Kind=kind,Operation=op};
                    recent.Add(key,rate);
                }else if(now-rate.Last<60*Stopwatch.Frequency){
                    rate.Skipped++;
                    if(kind==DiagnosticEvent.ConversionFailed && details.Length>0)rate.Items+=details[0];
                    return;
                }
                FlushRate(rate);
                rate.Last=now;
                var values=new long[1+details.Length];
                values[0]=code;
                details.CopyTo(values,1);
                Enqueue(kind,error,values);
            }
        });
    }

    // 只处理已有的状态响应。兼容旧服务，解析不到的补扫计数记为 -1，绝不落盘原始卷描述。
    [Flags]
    enum Issue { None=0,Volume=1,Watch=2,Paused=4,Permission=8,NoJournal=16,Pending=32,Missing=64,Skipped=128,Write=256 }
    [Flags]
    enum Cause { Unknown=0,Manual=1,Snapshot=2,Watch=4,Cache=8 }
    static int lastVolumes=-1,lastBuilding,lastUnavailable;
    static Issue previousIssues;
    static Cause previousCause,rebuildCause;
    static long rebuildStart,lastMissing,lastDenied,lastReparse,lastSkipped;
    static bool searchable,ready;
    static readonly Regex counts=new Regex(@"，([0-9]{1,10}) 个目录未补充属性（拒绝访问 ([0-9]{1,10})，其中重解析点 ([0-9]{1,10})），待核查 ([0-9]{1,10})(?![0-9])");
    internal static void Volumes(object[][] rows,bool manual=false){
        if(!enabled || truncated)return;
        TryLog(delegate{
            long paths=0,skipped=0,missing=0,pendingCount=0,denied=0,reparse=0;
            int building=0,unavailableCount=0;
            Issue issues=Issue.None;
            Cause cause=manual?Cause.Manual:Cause.Unknown;
            foreach(var row in rows){
                string status=Convert.ToString(row[3]);
                paths+=Convert.ToInt64(row[1]);
                skipped+=Convert.ToInt64(row[2]);
                if(status=="正在重建" || status=="正在核查缓存"){
                    building++;
                    if(status=="正在核查缓存" && !manual)cause|=Cause.Cache;
                    continue;
                }
                if(status.Contains("卷不可用"))unavailableCount++;
                if(status.Contains("监听不可用"))issues|=Issue.Watch;
                if(status.Contains("补充索引暂停"))issues|=Issue.Paused;
                if(status.Contains("权限监听降级"))issues|=Issue.Permission;
                if(status.Contains("无可用日志") || status.Contains("按 F5 重新索引"))issues|=Issue.NoJournal;
                if(status.Contains("快照保存失败") || status.Contains("目录缓存保存失败"))issues|=Issue.Write;
                if(status.Contains("快照校验失败"))cause|=Cause.Snapshot;
                if(status.Contains("监听中断后重扫") || status.Contains("旧索引监听中断"))cause|=Cause.Watch;
                if(status.Contains("手动重建"))cause|=Cause.Manual;
                var match=counts.Match(status);
                if(!match.Success){missing=pendingCount=-1;continue;}
                long missed=Int64.Parse(match.Groups[1].Value,invariant),left=Int64.Parse(match.Groups[4].Value,invariant);
                denied+=Int64.Parse(match.Groups[2].Value,invariant);
                reparse+=Int64.Parse(match.Groups[3].Value,invariant);
                if(missed>0)issues|=Issue.Missing;
                if(left>0)issues|=Issue.Pending;
                if(missing>=0){missing+=missed;pendingCount+=left;}
            }
            if(rows.Length==0 || unavailableCount>0)issues|=Issue.Volume;
            if(skipped>0)issues|=Issue.Skipped;
            // 补扫结束或暂停后也比较异常计数。不跟踪正常文件增删和逐批进度。
            if(building>0)issues|=previousIssues;
            bool usable=building==0 && (issues & Issue.Volume)==0;
            bool complete=usable && pendingCount==0 && (issues & Issue.Paused)==0;
            bool countsChanged=building==0 && (pendingCount<=0 || (issues & Issue.Paused)!=0) &&
                (missing!=lastMissing || denied!=lastDenied || reparse!=lastReparse || skipped!=lastSkipped);
            if(!countsChanged && building==lastBuilding && rows.Length==lastVolumes && unavailableCount==lastUnavailable &&
                issues==previousIssues && cause==previousCause && complete==ready)return;
            long now=session.ElapsedMilliseconds;
            Changed(DiagnosticEvent.IndexState,rows.Length,paths,skipped,building>0?-1:missing,building>0?-1:pendingCount);
            if(building==0 && missing>0)Changed(DiagnosticEvent.IndexMissing,missing,denied,reparse);
            if(building!=0 && lastBuilding==0){
                rebuildStart=now;
                rebuildCause=cause;
                Changed(DiagnosticEvent.RebuildStarted,building,(int)cause);
            }else if(building==0 && lastBuilding!=0){
                Changed(DiagnosticEvent.RebuildFinished,now-rebuildStart,(int)(rebuildCause|cause),unavailableCount);
            }else if(building!=0)rebuildCause|=cause;
            var added=issues & ~previousIssues;
            if(added!=0 || unavailableCount>lastUnavailable)
                Changed(DiagnosticEvent.IndexDegraded,(int)added,(int)issues,unavailableCount);
            if(building==0 && ((previousIssues & ~issues)!=0 || unavailableCount<lastUnavailable))
                Changed(DiagnosticEvent.IndexRecovered,(int)(previousIssues & ~issues),(int)issues,unavailableCount);
            if((added & Issue.Volume)!=0)Error(DiagnosticEvent.IndexUnavailable);
            if((added & Issue.Watch)!=0)Error(DiagnosticEvent.WatchUnavailable);
            if((added & Issue.Write)!=0)Error(DiagnosticEvent.SnapshotWrite);
            if((added & Issue.Paused)!=0)Error(DiagnosticEvent.SupplementPaused);
            if((added & Issue.Permission)!=0)Error(DiagnosticEvent.PermissionFallback);
            if((cause & ~previousCause & Cause.Snapshot)!=0)Error(DiagnosticEvent.SnapshotInvalid);
            if((cause & ~previousCause & Cause.Watch)!=0)Changed(DiagnosticEvent.WatchRescan);
            if(usable && !searchable)Changed(DiagnosticEvent.IndexSearchable,now,(int)issues);
            searchable=usable;
            if(complete && !ready)Changed(DiagnosticEvent.IndexReady,now,(int)issues);
            ready=complete;
            lastVolumes=rows.Length;lastBuilding=building;lastUnavailable=unavailableCount;
            lastMissing=missing;lastDenied=denied;lastReparse=reparse;lastSkipped=skipped;
            previousIssues=issues;
            previousCause=cause;
        });
    }

    // 复用查询已有的闭包，不创建计时对象、委托或逐请求日志。超时时只有阶段号跨线程读取。
    internal struct PipeProbe {
        long start,previous,maximum;
        volatile int stage;
        int longest;
        internal int Reason;
        internal void Start(){
            if(enabled && !truncated)start=previous=Stopwatch.GetTimestamp();
        }
        internal void Enter(int next){
            if(start==0)return;
            long now=Stopwatch.GetTimestamp(),elapsed=now-previous;
            if(elapsed>maximum){maximum=elapsed;longest=stage;}
            previous=now;
            stage=next;
        }
        internal void Failed(byte op,Exception error){
            if(start==0 || error is OperationCanceledException)return;
            int failedAt=stage;
            if(failedAt==5 && Reason!=0){
                // 用户输入错误、视图被替换及旧协议重试有各自的正常处理分支。
                string message=error.Message;
                if(Reason==7 || message=="结果已过期，请刷新" || message=="搜索已变更，请刷新" ||
                    message.StartsWith("查询条件",StringComparison.Ordinal) || message.StartsWith("正则表达式",StringComparison.Ordinal) ||
                    message.StartsWith("查询分组",StringComparison.Ordinal) || message.StartsWith("trailing characters",StringComparison.Ordinal))return;
            }else if(failedAt>0 && failedAt<=5)disconnected=true;
            Error(error is TimeoutException?DiagnosticEvent.PipeTimeout:DiagnosticEvent.PipeFailure,error,op,
                failedAt,Reason,(Stopwatch.GetTimestamp()-start)*1000/Stopwatch.Frequency);
        }
        internal void Completed(byte op){
            if(start==0)return;
            Enter(7);
            if(disconnected){disconnected=false;Changed(DiagnosticEvent.ServiceRecovered,op);}
            long total=(previous-start)*1000/Stopwatch.Frequency;
            if(total>=1500)Error(DiagnosticEvent.SlowPipe,null,op,total,longest,maximum*1000/Stopwatch.Frequency);
        }
    }
    static volatile bool disconnected;

    // 每两秒至多投递一个低优先级探针，界面卡住时不堆积消息，也不依赖界面恢复才报错。
    internal static void WindowReady(Func<int> current){
        Record(DiagnosticEvent.Ready);
        if(!enabled)return;
        TryLog(delegate{
            activity=current;
            var ui=Dispatcher.CurrentDispatcher;
            monitor=new System.Threading.Timer(delegate{
                TryLog(delegate{
                    lock(queue){
                        if(!enabled || ui.HasShutdownStarted)return;
                        long now=Stopwatch.GetTimestamp();
                        foreach(var rate in recent.Values)
                            if(rate.Skipped!=0 && now-rate.Last>=60*Stopwatch.Frequency)FlushRate(rate);
                        if(waiting!=0){
                            long delay=session.ElapsedMilliseconds-waiting;
                            if(!stalled && delay>=4000){
                                stalled=true;
                                Error(DiagnosticEvent.UiStall,null,0,delay,current());
                            }
                            return;
                        }
                        waiting=session.ElapsedMilliseconds;
                        ui.BeginInvoke(DispatcherPriority.Background,new Action(delegate{
                            lock(queue){
                                if(stalled && enabled)Enqueue(DiagnosticEvent.UiResumed,null,session.ElapsedMilliseconds-waiting);
                                waiting=0;stalled=false;
                            }
                        }));
                    }
                });
            },null,2000,2000);
        });
    }

#if PORTABLE
    static int exitRecorded;
    internal static void TrackEngine(Process engine){
        if(!enabled)return;
        TryLog(delegate{
            engine.Exited+=delegate{EngineExited(engine);};
            engine.EnableRaisingEvents=true;
        });
    }
    internal static void EngineExited(Process engine){
        if(!enabled)return;
        TryLog(delegate{
            int code=engine.ExitCode;
            if(code!=0 && System.Threading.Interlocked.Exchange(ref exitRecorded,1)==0)
                Record(DiagnosticEvent.EngineExit,code);
        });
    }
#endif
    static string Symbol(int token){
        var method=typeof(LocalDiagnostics).Module.ResolveMethod(token);
        return method.DeclaringType.Name+"."+method.Name;
    }
    static void Write(DiagnosticEvent kind,Exception error,long[] values,DateTime? queued=null){
        if(stream==null)return;
        bool essential=kind==DiagnosticEvent.Exit || kind==DiagnosticEvent.Failure || kind==DiagnosticEvent.Unhandled ||
            kind==DiagnosticEvent.Dispatcher || kind==DiagnosticEvent.RustPanic || kind==DiagnosticEvent.EngineExit ||
            kind==DiagnosticEvent.Truncated || kind==DiagnosticEvent.DrainTimeout;
        if(!essential && truncated)return;
        string time=(queued??DateTime.UtcNow).ToString("yyyy-MM-ddTHH:mm:ss.fffZ",invariant)+" ";
        var text=new StringBuilder(time).Append(kind);
        if(values!=null)for(int i=0;i<values.Length;i++){
            if(kind==DiagnosticEvent.Repeated && i==0)text.Append(' ').Append((DiagnosticEvent)values[i]);
            else text.Append(' ').Append(values[i].ToString(invariant));
        }
        text.AppendLine();
        // 仅保存本程序的代码符号、元数据标记和 IL 偏移，不请求源文件或异常文本。
        bool outOfMemory=false;
        for(int depth=0;error!=null && depth<4;depth++,error=error.InnerException){
            outOfMemory|=error is OutOfMemoryException;
            var win=error as Win32Exception;
            var type=known.Contains(error.GetType())?error.GetType():typeof(Exception);
            text.Append(time).Append("Exception ").Append(type.Name).Append(' ').Append(error.HResult.ToString(invariant))
                .Append(' ').Append((win==null?0:win.NativeErrorCode).ToString(invariant)).AppendLine();
            TryLog(delegate{
                var trace=new StackTrace(error,false);
                for(int i=0,frames=0;i<trace.FrameCount && frames<8;i++){
                    var frame=trace.GetFrame(i);
                    var method=frame.GetMethod();
                    if(method==null || method.Module!=typeof(LocalDiagnostics).Module)continue;
                    string name=Symbol(method.MetadataToken);
                    text.Append(time).Append("Frame ").Append(method.MetadataToken.ToString(invariant)).Append(' ')
                        .Append(frame.GetILOffset().ToString(invariant)).Append(' ').AppendLine(name);
                    frames++;
                }
            });
        }
        // 仅严重故障采样。先保住异常本身，即使资源枚举失败也要能写出。
        if(kind==DiagnosticEvent.Failure || kind==DiagnosticEvent.Dispatcher || kind==DiagnosticEvent.Unhandled ||
            kind==DiagnosticEvent.EngineExit || kind==DiagnosticEvent.RustPanic || kind==DiagnosticEvent.PipeTimeout ||
            kind==DiagnosticEvent.UiStall || outOfMemory){
            TryLog(delegate{
                using(var process=Process.GetCurrentProcess()){
                    text.AppendFormat(invariant,"{0}Resources {1} {2} {3} {4} {5}",time,process.WorkingSet64/1048576,
                        process.PrivateMemorySize64/1048576,process.Threads.Count,process.HandleCount,activity==null?0:activity()).AppendLine();
                }
            });
        }
        byte[] bytes=Encoding.UTF8.GetBytes(text.ToString());
        if(!essential && stream.Position+bytes.Length>MaxBytes-16384){
            truncated=true;
            Write(DiagnosticEvent.Truncated,null,null);
            return;
        }
        if(stream.Position+bytes.Length>MaxBytes)return;
        stream.Write(bytes,0,bytes.Length);
        stream.Flush();
    }

    // 导出时重新验证每一行，不打包目录、原始文件名、未知字段或外部追加的自由文本。
    static string SafeLine(string line,string cutoff){
        if(line.Length>300)return null;
        string[] fields=line.Split(' ');
        if(fields.Length<2 || fields.Length>7 || String.CompareOrdinal(fields[0],cutoff)<0 ||
            !Regex.IsMatch(fields[0],@"\A[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}\.[0-9]{3}Z\z") ||
            !Enum.IsDefined(typeof(DiagnosticEvent),fields[1]))return null;
        int first=2,end=fields.Length;
        if(fields[1]=="Repeated"){
            if(end!=6 || !Enum.IsDefined(typeof(DiagnosticEvent),fields[2]))return null;
            first++;
        }
        if(fields[1]=="Exception"){
            if(end!=5 || !known.Any(t=>t.Name==fields[2]))return null;
            first++;
        }
        if(fields[1]=="Frame"){
            if(end!=5)return null;
            int token;
            if(!Int32.TryParse(fields[2],out token) || (token>>24)!=6)return null;
            // 升级前的程序集可能使用不同标记，仍可保留原标记和偏移。
            string name=null;
            try{name=Symbol(token);}catch(ArgumentException){}
            if(name!=fields[4])line=String.Join(" ",fields,0,4);
            end--;
        }
        for(int i=first;i<end;i++)if(!Regex.IsMatch(fields[i],@"\A-?[0-9]{1,19}\z"))return null;
        return line;
    }
    static void Export(string folder,string destination){
        Task last;
        lock(queue)last=FlushRates();
        if(!last.Wait(5000))throw new TimeoutException("仍在写入诊断记录，请稍后重试。");
        EnsureFolder(folder);
        string cutoff=DateTime.UtcNow.AddDays(-7).ToString("yyyy-MM-ddTHH:mm:ss.fffZ",invariant);
        using(var result=new MemoryStream()){
            int count=0;
            using(var archive=new ZipArchive(result,ZipArchiveMode.Create,true)){
                // Windows 可能在句柄关闭后才刷新写入时间。长期驻留的会话按行内时间过滤。
                foreach(var file in Files(folder).Where(f=>f.Name.EndsWith(Active,StringComparison.Ordinal) ||
                    f.LastWriteTimeUtc>=DateTime.UtcNow.AddDays(-7)).OrderByDescending(f=>f.Name.EndsWith(Active,StringComparison.Ordinal)).Take(MaxFiles)){
                    var content=new StringBuilder();
                    try{
                        using(var input=new FileStream(file.FullName,FileMode.Open,FileAccess.Read,FileShare.ReadWrite|FileShare.Delete)){
                            byte[] data;
                            lock(output){
                                long length=input.Length;
                                if(length>MaxBytes)continue;
                                data=new BinaryReader(input).ReadBytes((int)length);
                            }
                            using(var reader=new StringReader(Encoding.UTF8.GetString(data))){
                                string line;
                                while((line=reader.ReadLine())!=null){
                                    string safe=SafeLine(line,cutoff);
                                    if(safe!=null)content.AppendLine(safe);
                                }
                            }
                        }
                    }catch(FileNotFoundException){continue;}
                    if(content.Length==0)continue;
                    string suffix=file.Name.EndsWith(".interrupted.log",StringComparison.Ordinal)?"-interrupted":"";
                    var entry=archive.CreateEntry("session-"+(++count).ToString("D2",invariant)+suffix+".log");
                    using(var writer=new StreamWriter(entry.Open()))writer.Write(content);
                }
            }
            if(count==0)throw new IOException("没有可导出的本地诊断记录。");
            using(var file=new FileStream(destination,FileMode.CreateNew,FileAccess.Write,FileShare.None))result.WriteTo(file);
        }
    }
#if ISOLATED_TEST
    internal static int Check(){
        string folder=Path.Combine(Environment.CurrentDirectory,"diagnostics-"+Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(folder);
        Func<string> id=()=>Path.Combine(folder,"zz-"+Guid.NewGuid().ToString("N"));
        string other=Path.Combine(folder,"unrelated.log"),old=id()+".log",live=id()+Active,stale=id()+Active;
        const string secret=@"C:\Users\TEST_PRIVATE\搜索词_机密.pdf";
        File.WriteAllText(other,secret);
        File.WriteAllText(old,secret);
        File.SetLastWriteTimeUtc(old,DateTime.UtcNow.AddDays(-8));
        for(int i=0;i<MaxFiles+2;i++)File.WriteAllText(id()+".log","");
        string prefix=DateTime.UtcNow.ToString("yyyy-MM-ddTHH:mm:ss.fffZ",invariant)+" ";
        File.WriteAllText(stale,"2001-01-01T00:00:00.000Z WatchUnavailable 0\n"+prefix+"Ready\n"+prefix+"Query "+secret+"\n"+prefix+"Frame 100663297 0 "+secret+"\n");
        using(var active=new FileStream(live,FileMode.CreateNew,FileAccess.Write,FileShare.Read)){
            Begin(folder,DiagnosticEvent.Portable);
            try{
                if(File.Exists(old) || !File.Exists(live) || File.Exists(stale) || File.ReadAllText(other)!=secret ||
                    Files(folder).Count()>MaxFiles)throw new Exception("日志保留范围或异常退出检测错误");
                try{throw new IOException(secret,new Win32Exception(5,secret));}
                catch(IOException error){
                    for(int i=0;i<100;i++)Error(DiagnosticEvent.Query,error);
                    Fatal(DiagnosticEvent.Failure,error);
                }
                Error(DiagnosticEvent.Sort,new OperationCanceledException(secret));
                Volumes(new[]{new object[]{secret,0,0,"正在核查缓存"}});
                var rows=new[]{new object[]{secret,120,3,secret+"，监听中断后重扫，补充索引暂停，权限监听降级，2 个目录未补充属性（拒绝访问 1，其中重解析点 0），待核查 7"}};
                Volumes(rows);
                rows[0][1]=121;
                Volumes(rows);
                rows[0][3]=((string)rows[0][3]).Replace("2 个目录","3 个目录").Replace("拒绝访问 1","拒绝访问 2");
                Volumes(rows);
                Volumes(rows);
                Volumes(new[]{new object[]{secret,125,0,"目录扫描，实时监听，0 个目录未补充属性（拒绝访问 0，其中重解析点 0），待核查 0"}});
                var probe=new PipeProbe();
                probe.Start();probe.Enter(1);
                probe.Failed(0,new TimeoutException(secret));
                probe.Start();probe.Enter(4);
                WindowReady(()=>8);
                // 阻塞本次自检的调度器，等探针确认一次卡顿后再恢复消息处理。
                var watch=Stopwatch.StartNew();
                while(watch.ElapsedMilliseconds<12000){
                    lock(queue)if(stalled)break;
                    System.Threading.Thread.Sleep(50);
                }
                probe.Completed(5);
                var frame=new DispatcherFrame();
                Dispatcher.CurrentDispatcher.BeginInvoke(DispatcherPriority.ApplicationIdle,new Action(()=>frame.Continue=false));
                Dispatcher.PushFrame(frame);
                probe.Start();probe.Enter(5);probe.Reason=3;
                probe.Failed(7,new IOException(secret));
                probe.Failed(8,new IOException("查询条件"+secret));
                Error(DiagnosticEvent.ConversionFailed,null,3,1);
                Error(DiagnosticEvent.ConversionFailed,null,3,4);
                if(!pending.Wait(5000))throw new Exception("后台写入超时");
                string log;
                using(var reader=new StreamReader(new FileStream(stream.Name,FileMode.Open,FileAccess.Read,FileShare.ReadWrite)))
                    log=reader.ReadToEnd();
                if(log.Contains(secret) || log.Contains(" Sort ") || Regex.Matches(log," Query ").Count!=1 ||
                    !log.Contains(" PreviousInterrupted") || !log.Contains(" Windows ") || !log.Contains(" FrameworkRelease ") ||
                    !log.Contains(" Frame ") || !log.Contains(" Exception Win32Exception ") || !log.Contains(" Failure"))
                    throw new Exception("异常脱敏、环境、限频或堆栈记录错误");
                string zip=Path.Combine(folder,"report.zip");
                Error(DiagnosticEvent.Preview,new InvalidDataException(secret));
                Export(folder,zip);
                using(var input=File.OpenRead(zip))
                using(var archive=new ZipArchive(input,ZipArchiveMode.Read)){
                    var all=new StringBuilder();
                    foreach(var entry in archive.Entries){
                        if(!entry.FullName.StartsWith("session-",StringComparison.Ordinal))throw new Exception("导出文件名错误");
                        using(var reader=new StreamReader(entry.Open()))all.Append(reader.ReadToEnd());
                    }
                    string report=all.ToString();
                    if(archive.Entries.Count!=2 || report.Contains(secret) || report.Contains("WatchUnavailable") || !report.Contains(" Ready") ||
                        !report.Contains(" Exception IOException ") || !report.Contains(" Frame "))
                        throw new Exception("诊断包隐私或内容校验失败");
                    foreach(string expected in new[]{"IndexState 1 120 3 2 7","IndexMissing 2 1 0","IndexMissing 3 2 0","RebuildStarted","RebuildFinished","IndexSearchable","IndexReady",
                        "SupplementPaused","PermissionFallback","WatchRescan","IndexRecovered","PipeTimeout 0 1",
                        "ServiceRecovered","SlowPipe 5","PipeFailure 7 5 3","UiStall","UiResumed","Resources",
                        "Repeated Query 0 99 0","Repeated ConversionFailed 3 1 4","Preview 0"})
                        if(!report.Contains(" "+expected))throw new Exception("诊断包缺少 "+expected);
                    if(!Regex.IsMatch(report,@" RebuildFinished [0-9]+ 12 0\b"))throw new Exception("重建完成时丢失原因");
                    if(report.Contains("PipeFailure 8") || Regex.Matches(report," IndexState ").Count!=4)
                        throw new Exception("误记输入错误或重复卷状态");
                }
                File.Delete(zip);
                lock(output){
                    stream.Position=MaxBytes-16384;
                    Record(DiagnosticEvent.Prepare);
                    Record(DiagnosticEvent.Prepare);
                    Fatal(DiagnosticEvent.Failure,new IOException(secret));
                }
            }finally{Finish(0);}
        }
        if(Files(folder).Count(f=>f.Name.EndsWith(Active,StringComparison.Ordinal))!=1 ||
            !Files(folder).Any(f=>{
                var data=File.ReadAllText(f.FullName);
                return f.Length<=MaxBytes && !data.Contains(secret) && Regex.Matches(data," Truncated").Count==1 &&
                    data.LastIndexOf(" Failure",StringComparison.Ordinal)>data.IndexOf(" Truncated",StringComparison.Ordinal) &&
                    data.Contains(" Exit 0");
            }))
            throw new Exception("退出记录错误");
        foreach(var file in Files(folder))file.Delete();
        File.Delete(other);
        Directory.Delete(folder);
        return 0;
    }
#endif
    internal static void OpenFolder(Window owner){
        try{
            string folder=Folder();
            EnsureFolder(folder);
            Process.Start(new ProcessStartInfo(folder){UseShellExecute=true});
        }catch(Exception e){
            if(Available)Error(DiagnosticEvent.OpenLogs,e);
            Dialogs.Info("无法打开本地诊断目录，"+e.Message,"本地诊断",owner);
        }
    }
    internal static async void Save(Window owner){
        try{
            var dialog=new SaveFileDialog{Title="保存本地诊断包（含系统版本和错误代码，仅保存在本机）",
                Filter="ZIP 压缩包|*.zip",FileName="ZZSearch-"+DateTime.Now.ToString("yyyyMMdd-HHmmss",invariant)+".zip",
                OverwritePrompt=false};
            if(dialog.ShowDialog(owner)!=true)return;
            string path=dialog.FileName;
            if(File.Exists(path)){Dialogs.Info("文件已存在，请选择新的文件名。","本地诊断",owner);return;}
            await Task.Run(()=>Export(Folder(),path));
            Dialogs.Info("已保存诊断包。分享前可解压查看内容。","本地诊断",owner);
        }catch(Exception e){
            if(Available)Error(DiagnosticEvent.ExportLogs,e);
            Dialogs.Info("导出失败，"+e.Message,"本地诊断",owner);
        }
    }
}

partial class Search {
    MenuItem DiagnosticsMenu(){
        var menu=Entry("本地诊断",null);
        menu.IsEnabled=true;
        menu.Items.Add(Entry(LocalDiagnostics.Available?"仅保留最近 7 天的运行和异常记录，不自动上传":"本次诊断记录可能不完整，请检查目录权限",null));
        menu.Items.Add(Entry("不记录搜索词、文件路径或文件内容",null));
        menu.Items.Add(Entry("打开日志目录",delegate{LocalDiagnostics.OpenFolder(win);}));
        menu.Items.Add(Entry("导出诊断包…",delegate{LocalDiagnostics.Save(win);}));
        return menu;
    }
}
