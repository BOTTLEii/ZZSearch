using System;
using System.ComponentModel;
using System.Diagnostics;
using System.IO;
using System.IO.Compression;
using System.IO.Pipes;
using System.Linq;
using System.Runtime.InteropServices;
using System.Security.Cryptography;
using System.Security.Principal;
using System.Text;
using System.Threading.Tasks;
using System.Windows;
using System.Windows.Controls;
#if ISOLATED_TEST
using System.Security.AccessControl;
using System.Windows.Input;
#endif

partial class Search {
    MenuItem ManagementMenu(){
        var menu=Entry("管理后台服务和缓存",null);
        menu.IsEnabled=true;
        try{
            if(!Service.Exists)menu.Items.Add(Entry("安装后台服务…",delegate{Service.Manage("install");}));
            else{
                if(!Service.Running)menu.Items.Add(Entry("启动后台服务…",delegate{Service.Manage("start");}));
                menu.Items.Add(Entry(Service.UsingService?"卸载后台服务并退出…":"卸载后台服务…",delegate{
                    if(Service.Manage("remove") && Service.UsingService)ExitSearch();
                }));
                menu.Items.Add(Entry("清除后台服务缓存…",delegate{Service.Manage("service-cache");}));
            }
        }catch(Exception e){LocalDiagnostics.Error(DiagnosticEvent.Management,e);menu.Items.Add(Entry("无法读取服务状态，"+e.Message,null));}
        menu.Items.Add(new Separator());
        // 正在使用的本地缓存要等引擎保存快照并退出后再清理。
        Action<string,string,bool> cache=(title,action,active)=>{
            menu.Items.Add(Entry((active?"退出并清除":"清除")+title+"…",delegate{
                if(!active){Service.Manage(action);return;}
                Service.ClearOnExit=action;
                ExitSearch();
            }));
        };
        cache("极速索引缓存","fast-cache",!Service.UsingService && !Service.Scanning);
        cache("目录扫描缓存","scan-cache",Service.Scanning);
        return menu;
    }
}

static partial class Service {
    static readonly string nonce=Guid.NewGuid().ToString("N");
    static string PipeName {get{return UsingService?ServiceName+".v1":"ZZSearch.Portable."+nonce;}}
    static Process engine;
    static Task<int> localIndex;
    static readonly int windowPid=CurrentPid();
    static int CurrentPid(){
        using(var current=Process.GetCurrentProcess())return current.Id;
    }
    static string choice="service";
    internal const string Preferences=@"Software\ZZSearch\Standalone"+suffix;
    internal static string ClearOnExit;
    internal static bool UsingService {get{return choice=="service";}}
    internal static bool Scanning {get{return choice=="scan";}}
    internal static bool InProcess {get{return localIndex!=null;}}

    static void VerifyLocal(NamedPipeClientStream pipe){
        uint pid;
        int expected=localIndex!=null && !localIndex.IsCompleted?windowPid:
            engine!=null && !engine.HasExited?engine.Id:0;
        if(expected==0 || !GetNamedPipeServerProcessId(pipe.SafePipeHandle,out pid) || pid!=expected)
            throw new IOException("无法连接本窗口的索引引擎，请重新打开程序。");
    }
    // 只保留一个解压块和嵌入资源的摘要，避免启动时在大对象堆上复制整个索引程序。
    static byte[] WriteIndex(Stream output,string resource="Index.gz"){
        using(var stream=typeof(Service).Assembly.GetManifestResourceStream(resource))
        using(var zip=new GZipStream(stream,CompressionMode.Decompress))
        using(var hash=new SHA256Cng()){
            byte[] block=new byte[64*1024];
            int n;
            while((n=zip.Read(block,0,block.Length))>0){
                hash.TransformBlock(block,0,n,block,0);
                output.Write(block,0,n);
            }
            hash.TransformFinalBlock(block,0,0);
            return hash.Hash;
        }
    }
    [DllImport("kernel32.dll",EntryPoint="CreateDirectoryW",ExactSpelling=true,CharSet=CharSet.Unicode,SetLastError=true)]
    static extern bool CreateDirectory(string path,IntPtr security);
    // 目录和文件都必须由当前实例新建。即使写入中断，也只清理已取得所有权的路径。
    static byte[] Extract(string folder,string file,ref bool created,ref bool written){
        if(!CreateDirectory(folder,IntPtr.Zero))throw new Win32Exception(Marshal.GetLastWin32Error());
        created=true;
        CheckDirectory(folder);
        using(var output=new FileStream(file,FileMode.CreateNew,FileAccess.Write,FileShare.None)){
            written=true;
            return WriteIndex(output);
        }
    }
    static void Cleanup(string folder,string file,bool created,bool written){
        if(!created || !Directory.Exists(folder))return;
        CheckDirectory(folder);
        if(written)File.Delete(file);
        RemoveEmpty(folder);
    }
    [DllImport("kernel32.dll",CharSet=CharSet.Unicode,SetLastError=true)]
    static extern IntPtr LoadLibraryEx(string file,IntPtr reserved,uint flags);
    [DllImport("kernel32.dll",ExactSpelling=true,SetLastError=true)]
    static extern IntPtr GetProcAddress(IntPtr module,string name);
    [UnmanagedFunctionPointer(CallingConvention.Winapi)]
    delegate int RunIndex(ulong high,ulong low,int scan,PanicCallback report);
    [UnmanagedFunctionPointer(CallingConvention.Winapi)]
    delegate void PanicCallback(int source,int line,int column);
    // 原生计算线程可能比管道线程活得更久，回调随模块保留到进程退出。
    static readonly PanicCallback reportPanic=(source,line,column)=>
        LocalDiagnostics.Record(DiagnosticEvent.RustPanic,source,line,column);

    static RunIndex LoadIndex(string file){
        if((File.GetAttributes(file)&FileAttributes.ReparsePoint)!=0)throw new IOException("本地索引库路径无效。");
        using(var hash=new SHA256Cng())
        using(var check=File.OpenRead(file)){
            if(BitConverter.ToString(hash.ComputeHash(check)).Replace("-","")!=LocalIndexDigest)
                throw new InvalidDataException("本地索引库校验失败："+file);
            // 持有只读句柄直到加载完成。依赖仅从系统目录解析，避免搜索当前工作目录。
            const uint LoadLibrarySearchSystem32=0x800;
            var module=LoadLibraryEx(file,IntPtr.Zero,LoadLibrarySearchSystem32);
            if(module==IntPtr.Zero)throw new Win32Exception(Marshal.GetLastWin32Error());
            var entry=GetProcAddress(module,"zz_search_index_report");
            if(entry==IntPtr.Zero)throw new Win32Exception(Marshal.GetLastWin32Error());
            // 引擎的计算线程池可能晚于管道线程退出，模块由系统在进程结束时统一卸载。
            return (RunIndex)Marshal.GetDelegateForFunctionPointer(entry,typeof(RunIndex));
        }
    }
    static void StartLocal(bool admin){
        // 提权窗口不加载用户可写目录里的库。按内容命名，让并行窗口复用已校验的同一版本。
        string root=admin?programFiles:Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData);
        string dir=Path.Combine(root,"ZZSearch.Engine"+suffix);
        Directory.CreateDirectory(dir);
        CheckDirectory(dir);
        string file=Path.Combine(dir,LocalIndexDigest+".dll");
        if(!File.Exists(file)){
            string temp=Path.Combine(dir,nonce+".tmp");
            bool written=false;
            try{
                using(var output=new FileStream(temp,FileMode.CreateNew,FileAccess.Write,FileShare.None)){
                    written=true;
                    WriteIndex(output,"LocalIndex.gz");
                }
                try{File.Move(temp,file);written=false;}
                catch(IOException){if(!File.Exists(file))throw;}
            }finally{if(written)File.Delete(temp);}
        }
        LocalDiagnostics.Record(DiagnosticEvent.LoadIndex);
        var run=LoadIndex(file);
        ulong high=Convert.ToUInt64(nonce.Substring(0,16),16),low=Convert.ToUInt64(nonce.Substring(16),16);
        localIndex=Task.Factory.StartNew(()=>{
            int code=run(high,low,Scanning?1:0,reportPanic);
            if(code!=0)LocalDiagnostics.Record(DiagnosticEvent.EngineExit,code);
            return code;
        },
            System.Threading.CancellationToken.None,TaskCreationOptions.LongRunning,TaskScheduler.Default);
    }
    static Process Launch(string file,byte[] expected){
        using(var hash=new SHA256Cng())
        using(var check=new FileStream(file,FileMode.Open,FileAccess.Read,FileShare.Read,64*1024,FileOptions.SequentialScan)){
            if(!hash.ComputeHash(check).SequenceEqual(expected))throw new InvalidDataException("索引程序校验失败");
            return Process.Start(new ProcessStartInfo(file,"--portable "+windowPid+" "+nonce+" fast"){
                UseShellExecute=true,WorkingDirectory=Environment.SystemDirectory,Verb="runas"
            });
        }
    }
    static void Stop(){
        if(localIndex==null && engine==null)return;
        using(engine){
            if(engine!=null && engine.HasExited){
                LocalDiagnostics.EngineExited(engine);
                return;
            }
            // 仍通过关闭命令保存快照，等待管道线程退出后才能清理缓存。
            var probe=new LocalDiagnostics.PipeProbe();
            try{
                if(localIndex==null || !localIndex.IsCompleted){
                    probe.Start();
                    var closing=Task.Run(()=>Call<bool>(13,"",null,null,ref probe));
                    if(!closing.Wait(15000))throw new TimeoutException("保存索引超时。");
                    probe.Completed(13);
                }
            }catch(AggregateException e){
                var error=e.GetBaseException();
                probe.Failed(13,error);
                throw error;
            }catch(TimeoutException e){
                probe.Failed(13,e);
                throw;
            }finally{
                if(localIndex!=null){
                    if(!localIndex.Wait(3000))throw new TimeoutException("本地索引未能及时退出。");
                    if(localIndex.Result!=0)throw new Win32Exception(localIndex.Result);
                }else if(engine.WaitForExit(3000))LocalDiagnostics.EngineExited(engine);
                else LocalDiagnostics.Error(DiagnosticEvent.EngineStopTimeout);
            }
        }
    }
    static bool Cancelled(Exception error){
        var win=error as Win32Exception;
        return win!=null && win.NativeErrorCode==1223;
    }
    internal static bool Manage(string action){
        try{
            if(action=="scan-cache"){
                if(!Dialogs.Confirm("清除当前用户的目录扫描缓存？下次扫描将重新建库。","ZZ Search","清除缓存"))return false;
                ClearCache(scanCache);
                RemoveEmpty(scanCache);
            }else if(!Authorize(action))return false;
            string result=action=="install" || action=="start"?"服务已启动，下次完全退出并重新打开时将自动连接。":
                action=="remove"?"后台服务已卸载。":"已清除索引缓存。";
            Dialogs.Info(result,"ZZ Search");
            return true;
        }catch(Exception e){
            if(!Cancelled(e)){
                LocalDiagnostics.Error(DiagnosticEvent.Management,e);
                Dialogs.Info(e.Message,"无法完成操作");
            }
            return false;
        }
    }
    static bool ServiceAvailable(){
        try{
            if(!Running){
                if(Exists)LocalDiagnostics.Record(DiagnosticEvent.ServiceStopped);
                return false;
            }
            // 服务状态为运行中时，管道仍可能尚未就绪。验证进程后才采用共享索引。
            using(var pipe=NewPipe()){
                pipe.Connect(800);
                Verify(pipe);
            }
            return true;
        }catch(Exception e){
            if(!(e is IOException || e is TimeoutException || e is UnauthorizedAccessException ||
                e is InvalidOperationException || e is Win32Exception || e is System.Security.SecurityException))throw;
            LocalDiagnostics.Error(DiagnosticEvent.ServiceUnavailable,e);
            return false;
        }
    }
    static int Run(string[] args,bool test){
        string folder=Path.Combine(Path.GetTempPath(),"ZZSearch-"+nonce);
        string file=Path.Combine(folder,"ZZPortableIndex.exe");
        bool created=false,written=false;
        try{
            bool admin;
            using(var user=WindowsIdentity.GetCurrent())
                admin=new WindowsPrincipal(user).IsInRole(WindowsBuiltInRole.Administrator);
            if(!test && args.Contains("--space-local"))choice="scan";
            // 显式试用随包引擎时保留后台服务和它的缓存，授权失败沿用原有扫描回退。
            else if(args.Contains("--local-fast"))choice="fast";
            else if(test && !args.Contains("--auto-check")){
                choice=args.Contains("--service")?"service":args.Contains("--fast")?"fast":"scan";
                if(UsingService && !Running)throw new IOException("测试服务未运行");
            }else if(!ServiceAvailable())choice=admin?"fast":"scan";
            // 只有普通权限窗口显式要求极速模式时，才单独提权，避免提高整个窗口的权限。
            bool elevate=choice=="fast" && !admin;
#if ISOLATED_TEST
            int refusal=test && args.Contains("--cancel-check")?1223:test && args.Contains("--denied-check")?5:0;
            if(refusal!=0){choice="fast";elevate=true;}
#endif
            if(elevate){
                byte[] expected=Extract(folder,file,ref created,ref written);
                try{
#if ISOLATED_TEST
                    if(refusal!=0)throw new Win32Exception(refusal);
#endif
                    engine=Launch(file,expected);
                    LocalDiagnostics.Record(DiagnosticEvent.ElevatedEngine);
                    LocalDiagnostics.TrackEngine(engine);
                }catch(Win32Exception e){
                    // 仅在请求提权被取消或拒绝时回退，程序内容校验失败必须终止。
                    if(!Cancelled(e) && e.NativeErrorCode!=5)throw;
                    LocalDiagnostics.Record(DiagnosticEvent.ElevationDeclined,e.NativeErrorCode);
                    choice="scan";
                }
            }
            LocalDiagnostics.Record(UsingService?DiagnosticEvent.Service:Scanning?DiagnosticEvent.Scan:DiagnosticEvent.Fast);
            if(!UsingService && engine==null)StartLocal(admin);
            return Search.Main(args);
        }finally{
            LocalDiagnostics.Record(DiagnosticEvent.Stopping);
            try{Stop();}finally{
                Cleanup(folder,file,created,written);
            }
        }
    }
#if ISOLATED_TEST
    static int CheckCleanup(){
        string folder=Path.Combine(Environment.CurrentDirectory,"cleanup-"+nonce);
        string file=Path.Combine(folder,"ZZPortableIndex.exe");
        bool created=false,written=false;
        try{
            var expected=Extract(folder,file,ref created,ref written);
            CheckConverterImage(folder);
            using(var hash=SHA256.Create())
            using(var stream=typeof(Service).Assembly.GetManifestResourceStream("Index.gz"))
            using(var zip=new GZipStream(stream,CompressionMode.Decompress))
                if(!hash.ComputeHash(zip).SequenceEqual(expected))throw new Exception("分块解压与完整资源不符");
            bool otherDir=false,otherFile=false;
            try{
                Extract(folder,file,ref otherDir,ref otherFile);
                throw new Exception("重复使用了已有目录");
            }catch(Win32Exception e){if(e.NativeErrorCode!=183)throw;}
            finally{Cleanup(folder,file,otherDir,otherFile);}
            using(var hash=SHA256.Create())
            using(var copy=File.OpenRead(file))
                if(!hash.ComputeHash(copy).SequenceEqual(expected))throw new Exception("临时文件被覆盖");
            // 服务程序也来自可信资源，但不能当作进程内索引库加载。
            try{LoadIndex(file);throw new Exception("未阻止加载与内嵌索引库不一致的文件");}
            catch(InvalidDataException){}
            // 改动预期值，文件本身保持原样。
            expected[0]^=1;
            try{engine=Launch(file,expected);throw new Exception("未阻止校验失败的索引程序");}
            catch(InvalidDataException){}
            string cache=Path.Combine(folder,"D.123.tmp");
            File.WriteAllText(cache,"test");
            string keep=Path.Combine(folder,"D.idx.backup");
            File.WriteAllText(keep,"keep");
            try{
                ClearCache(folder);
                if(File.Exists(cache) || File.ReadAllText(keep)!="keep")throw new Exception("缓存清理范围错误");
            }finally{File.Delete(cache);File.Delete(keep);}
        }finally{
            try{Stop();}finally{Cleanup(folder,file,created,written);}
        }
        if(Directory.Exists(folder))throw new Exception("未清理临时目录");
        return 0;
    }
    internal static long EnginePrivateMiB(){
        if(localIndex!=null){
            using(var current=Process.GetCurrentProcess())return current.PrivateMemorySize64/1048576;
        }
        if(engine==null)return 0;
        engine.Refresh();
        return engine.PrivateMemorySize64/1048576;
    }
    static int CheckInstance(){
        var app=new Application{ShutdownMode=ShutdownMode.OnExplicitShutdown};
        int opened=0;
        SearchInstance.Activate=()=>opened++;
        app.Startup+=async delegate{
            try{
                // 子进程若取得主实例锁会返回非零，避免误启动索引。
                await Task.WhenAll(Enumerable.Range(0,8).Select(i=>Task.Run(delegate{
                    string args="--self-test --instance-check --child";
                    using(var child=Process.Start(new ProcessStartInfo(self,args){UseShellExecute=false,WindowStyle=ProcessWindowStyle.Hidden})){
                        if(!child.WaitForExit(25000) || child.ExitCode!=0)throw new IOException("重复启动未复用已有进程");
                    }
                })));
                for(int i=0;opened<8 && i<100;i++)await Task.Delay(20);
                if(opened!=8)throw new IOException("窗口唤醒计数异常 "+opened);
                File.WriteAllText("PortableTest.log","instance=ok open="+opened);
                app.Shutdown(0);
            }catch(Exception e){
                File.WriteAllText("PortableError.log",e.ToString());
                app.Shutdown(1);
            }
        };
        return app.Run();
    }
#endif
    // 单文件版在编译后追加 32 字节摘要。先校验，再处理提权、更新和普通启动。
    static bool CheckProgram(){
        using(var file=File.OpenRead(self))
        using(var reader=new BinaryReader(file))
        using(var hash=SHA256.Create()){
            const int digestSize=32;
            var header=reader.ReadBytes(4096);
            if(header.Length!=4096)return false;
            int pe=BitConverter.ToInt32(header,60);
            if(pe<64 || pe>header.Length-176 || BitConverter.ToUInt16(header,pe+24)!=0x20b)return false;
            long end=file.Length;
            // x64 PE 签名会改写校验和及证书目录，证书表追加在摘要之后。签名信任由 Windows 验证。
            long cert=BitConverter.ToUInt32(header,pe+168);
            long size=BitConverter.ToUInt32(header,pe+172);
            if(cert!=0 || size!=0){
                if(cert==0 || size<8 || cert+size!=end || cert%8!=0)return false;
                Array.Clear(header,pe+88,4);
                Array.Clear(header,pe+168,8);
                end=cert;
            }
            long left=end-digestSize-header.Length;
            if(left<0)return false;
            hash.TransformBlock(header,0,header.Length,null,0);
            var buffer=new byte[64*1024];
            while(left>0){
                int n=file.Read(buffer,0,(int)Math.Min(left,buffer.Length));
                if(n==0)return false;
                hash.TransformBlock(buffer,0,n,null,0);
                left-=n;
            }
            hash.TransformFinalBlock(buffer,0,0);
            return hash.Hash.SequenceEqual(reader.ReadBytes(digestSize));
        }
    }
    [STAThread] public static int Main(string[] args){
        bool verify=args.Length==1 && args[0]=="--verify-integrity";
        try{
            if(!CheckProgram())throw new InvalidDataException("校验值不匹配。");
        }catch(Exception e){
            if(verify || args.Contains("--self-test") || args.Contains("--verify-release") || args.Contains("--apply-update"))
                Console.Error.WriteLine(e.Message);
            else MessageBox.Show("程序完整性校验失败，请从可信发布页重新下载 ZZSearch.exe。\n"+e.Message,
                "ZZSearch",MessageBoxButton.OK,MessageBoxImage.Error);
            return 3;
        }
        if(verify)return 0;
        if(args.Length>0 && args[0]=="--verify-release")return SearchUpdate.VerifyRelease();
        if(args.Length>0 && args[0]=="--apply-update")
            return LocalDiagnostics.Run(DiagnosticEvent.UpdateHelper,()=>SearchUpdate.Apply(args));
        bool test=args.Contains("--self-test");
        try{
#if ISOLATED_TEST
            if(test && args.Contains("--diagnostics-check"))return LocalDiagnostics.Check();
            if(test && args.Contains("--with-diagnostics"))return LocalDiagnostics.Run(DiagnosticEvent.Portable,()=>Run(args,true));
            if(test && args.Contains("--safety-check"))return CheckCleanup();
            if(test && args.Contains("--instance-check"))
                return SearchInstance.Run(()=>args.Contains("--child")?2:CheckInstance());
            if(test && args.Contains("--install-check")){AdminAction("install");return 0;}
            if(test && args.Contains("--remove-check")){AdminAction("remove");return 0;}
            if(test && args.Contains("--clear-check")){
                ClearCache(scanCache);RemoveEmpty(scanCache);AdminAction("fast-cache");
                if(Exists)AdminAction("service-cache");
                return 0;
            }
#endif
            if(args.Length==1 && args[0].StartsWith("--admin-",StringComparison.Ordinal))
                return LocalDiagnostics.Run(DiagnosticEvent.AdminHelper,()=>ConfirmAdmin(args[0].Substring(8)));
            if(test)return Run(args,true);
            // 独立空间窗口不唤起托盘搜索，旧服务的本地回退仍使用自己的实例。
            string instance=args.Contains("--space-local")?".Space":args.Contains("--space")?".SpaceAuto":"";
            var kind=instance==""?DiagnosticEvent.Portable:DiagnosticEvent.SpaceWindow;
            int code=SearchInstance.Run(()=>Run(args,false),instance,kind);
            if(ClearOnExit!=null){
                // 搜索窗口的 Dispatcher 已退出，清理确认框需要独立的 STA 线程。
                var cleanup=new System.Threading.Thread(()=>LocalDiagnostics.Run(DiagnosticEvent.CacheCleanup,
                    ()=>Manage(ClearOnExit)?0:1));
                cleanup.SetApartmentState(System.Threading.ApartmentState.STA);
                cleanup.Start();
                cleanup.Join();
            }
            return code;
        }catch(Exception e){
            if(test)File.WriteAllText("PortableError.log",e.ToString());
            else{
                LocalDiagnostics.StartupFailure(DiagnosticEvent.Portable,e);
                Dialogs.Info(e.Message,"ZZ Search");
            }
            return 1;
        }
    }
}

partial class Search {
#if ISOLATED_TEST
    static async Task ExpireView(Search ui){
        for(int i=0;i<4;i++){
            string id=Guid.NewGuid().ToString("N");
            await Request<int[]>(5,id+"\n1\n0\n"+id);
        }
        try{
            await Request<object[]>(7,ui.Args(ui.version,"0\n1"));
            throw new Exception("已淘汰的会话仍能读取旧页");
        }catch(IOException ex){if(!ExpiredView(ex))throw;}
    }
    [DllImport("kernel32.dll",EntryPoint="CreateFileW",ExactSpelling=true,CharSet=CharSet.Unicode,SetLastError=true)]
    static extern Microsoft.Win32.SafeHandles.SafeFileHandle OpenTestHandle(string path,uint access,uint share,
        IntPtr security,uint mode,uint flags,IntPtr template);
    [DllImport("kernel32.dll",CharSet=CharSet.Unicode,SetLastError=true)]
    static extern bool CreateHardLink(string link,string existing,IntPtr security);
    static void CheckDeniedFile(string child,Action check){
        // 只拒绝其中一个文件的属性和同步访问。用原始 ACE 保留同步位。
        var denied=File.GetAccessControl(child);
        var original=denied.GetSecurityDescriptorBinaryForm();
        var descriptor=new RawSecurityDescriptor(original,0);
        using(var user=WindowsIdentity.GetCurrent())
            descriptor.DiscretionaryAcl.InsertAce(0,new CommonAce(AceFlags.None,AceQualifier.AccessDenied,
                (int)(FileSystemRights.ReadAttributes|FileSystemRights.Synchronize),user.User,false,null));
        var bytes=new byte[descriptor.BinaryLength];
        descriptor.GetBinaryForm(bytes,0);
        denied.SetSecurityDescriptorBinaryForm(bytes,AccessControlSections.Access);
        try{
            File.SetAccessControl(child,denied);
            using(var direct=OpenTestHandle(child,0x80,7,IntPtr.Zero,3,0x02200000,IntPtr.Zero)){
                int error=Marshal.GetLastWin32Error();
                if(!direct.IsInvalid || error!=5)throw new IOException("子项测试未触发拒绝访问 "+error);
            }
            check();
        }finally{
            denied.SetSecurityDescriptorBinaryForm(original,AccessControlSections.Access);
            File.SetAccessControl(child,denied);
        }
    }
    // 仅修改自检新建的目录。先读取旧页验证撤权立即生效，再等日志重放验证计数和恢复。
    static void TestAccess(StreamWriter log){
        string token=Guid.NewGuid().ToString("N");
        string dir=Path.Combine(Environment.CurrentDirectory,"Acl-"+token);
        // 首批 32 项后还有 128 项，覆盖多个核验线程共享同一父目录的情况。
        var files=Enumerable.Range(0,160).Select(i=>Path.Combine(dir,token+i+".txt")).ToArray();
        string header=Guid.NewGuid().ToString("N")+"\n1\n";
        Directory.CreateDirectory(dir);
        int created=0;
        try{
            var content=Enumerable.Repeat((byte)'x',1000).ToArray();
            foreach(string file in files)using(var stream=File.Open(file,FileMode.CreateNew)){
                created++;
                stream.Write(content,0,file==files[96]?1000:created);
            }
            Func<string,int[]> count=flag=>{
                var step=Service.Call<int[]>(5,header+flag+"\nfile:"+token);
                int checks=step[2];
                while(step[1]==0){
                    step=Service.Call<int[]>(6,header);
                    checks+=step[2];
                }
                step[2]=checks;
                return step;
            };
            Action<int> check=expected=>{
                for(int i=0;i<50;i++){
                    var step=count("0");
                    if(step[1]==1 && step[0]==expected){
                        log.WriteLine("access_count="+expected+" attempt="+(i+1)+" checks="+step[2]);
                        return;
                    }
                    if(i==0 || i==49)log.WriteLine("access_pending="+String.Join(",",step));
                    System.Threading.Thread.Sleep(100);
                }
                throw new IOException("权限变更后计数错误，期望 "+expected);
            };
            Func<bool> visible=()=>Service.Call<object[]>(7,header+"0\n1").Single()!=null;
            // 旧接口首批上限为 128 项。跨页后仍要复核每个文件，保留可见项的真实属性。
            string liveSession=Guid.NewGuid().ToString("N");
            int liveVersion=0;
            Action<string[]> checkPages=expected=>{
                var paths=new System.Collections.Generic.List<string>();
                ulong cursor=0;
                do{
                    var page=Service.Call<object[]>(3,cursor+"\nfile:"+token);
                    var rows=(object[])page[1];
                    ulong next=Convert.ToUInt64(page[0]);
                    if(rows.Length!=Math.Min(cursor==0?128:1024,expected.Length-paths.Count) ||
                        (next!=0 && (next<=cursor || rows.Length==0)))throw new IOException("旧分页游标或数量错误");
                    foreach(object[] row in rows){
                        var path=(string)row[0];
                        int slot=Array.IndexOf(files,path);
                        if(slot<0 || Convert.ToInt64(row[1])!=(slot==96?1000:slot+1) || Convert.ToInt64(row[2])<=0)
                            throw new IOException("旧分页属性错误");
                        paths.Add(path);
                    }
                    cursor=next;
                }while(cursor!=0);
                if(!paths.OrderBy(p=>p).SequenceEqual(expected.OrderBy(p=>p)))throw new IOException("旧分页包含重复、缺失或无权项");
                var preview=Service.Call<string[]>(2,"file:"+token);
                var ranked=Service.Call<object[]>(10,"file:"+token).Select(r=>(string)((object[])r)[1]);
                if(!paths.Take(50).SequenceEqual(preview) || !ranked.SequenceEqual(preview))
                    throw new IOException("预览与分页的可访问路径或顺序不同");
                // 实时正文筛选在各线程独立使用本次调用者。旧会话已读过文件也不能绕过撤权。
                var query=liveSession+"\n"+(++liveVersion)+"\n";
                var step=Service.Call<int[]>(5,query+"0\nfile:"+token+" content:x");
                while(step[1]==0)step=Service.Call<int[]>(6,query);
                if(step[0]!=expected.Length)throw new IOException("正文筛选可访问数量错误 "+step[0]);
                paths.Clear();
                for(int offset=0;offset<step[0];offset+=64){
                    var page=Service.Call<object[]>(7,query+offset+"\n"+Math.Min(64,step[0]-offset));
                    foreach(object[] row in page){
                        if(row==null)throw new IOException("正文筛选出现空行");
                        paths.Add((string)row[0]);
                    }
                }
                if(!paths.OrderBy(p=>p).SequenceEqual(expected.OrderBy(p=>p)))
                    throw new IOException("正文筛选包含重复、缺失或无权项");
            };
            check(files.Length);
            if(!visible())throw new IOException("样本不可见");
            checkPages(files);
            // 验证重复查询和新增一项。首末页之间插入匹配文件时，旧版本仍保持原行号，新版本只增加一条。
            string extra=Path.Combine(dir,token+"-added.txt");
            Func<int,string[]> snapshot=length=>Enumerable.Range(0,(length+63)/64)
                .SelectMany(i=>Service.Call<object[]>(7,header+(i*64)+"\n"+Math.Min(64,length-i*64)))
                .Select(r=>r==null?null:(string)((object[])r)[0]).ToArray();
            var initial=snapshot(created);
            if(!initial.OrderBy(x=>x).SequenceEqual(files.OrderBy(x=>x)))throw new IOException("原始分页有重复或缺项");
            using(File.Open(extra,FileMode.CreateNew)){}
            try{
                if(!initial.SequenceEqual(snapshot(created)))throw new IOException("新增文件改变了旧页行号");
                check(created+1);
                for(int repeat=0;repeat<3;repeat++){
                    if(count("0")[0]!=created+1 || !snapshot(created+1).OrderBy(x=>x).SequenceEqual(files.Concat(new[]{extra}).OrderBy(x=>x)))
                        throw new IOException("新增一项后重复查询计数或路径不符");
                }
            }finally{File.Delete(extra);}
            check(created);
            if(!snapshot(created).OrderBy(x=>x).SequenceEqual(files.OrderBy(x=>x)))throw new IOException("移除新增文件后分页未恢复");
            log.WriteLine("repeat_pages=160,161,161,161,160");
            // 强制在排队之前和身份核验之后淘汰旧请求，服务端仍应保留上一份查询。
            foreach(int cutoff in new[]{0,2}){
                int stage=0;
                try{
                    Service.Call<int[]>(5,header.Replace("\n1\n","\n2\n")+"0\nfile:"+token+"missing",
                        n=>stage=n,()=>stage>=cutoff);
                    throw new IOException("过时查询仍被发送");
                }catch(OperationCanceledException){
                    if(stage!=cutoff || !visible())throw new IOException("取消查询破坏了原会话");
                }
            }
            log.WriteLine("cancel_before_send=ok");
            // 模拟超时后旧请求仍在运行。新请求必须能独立取页，失败任务也不能占住队列。
            using(var started=new System.Threading.ManualResetEventSlim())
            using(var resume=new System.Threading.ManualResetEventSlim()){
                var blocked=QueryWorker.Submit(true,delegate{
                    started.Set();
                    return resume.Wait(15000);
                });
                try{
                    if(!started.Wait(5000))throw new IOException("管道工作线程未启动");
                    var next=QueryWorker.Submit(true,visible);
                    if(!next.Wait(5000) || !next.Result || blocked.IsCompleted)
                        throw new IOException("管道等待阻塞新查询");
                }finally{resume.Set();blocked.GetAwaiter().GetResult();}
            }
            try{
                QueryWorker.Submit<bool>(true,delegate{throw new OperationCanceledException();}).GetAwaiter().GetResult();
                throw new IOException("未传播管道取消");
            }catch(OperationCanceledException){}
            if(!QueryWorker.Submit(true,visible).GetAwaiter().GetResult())throw new IOException("管道线程未恢复");
            log.WriteLine("query_worker=busy,cancel,recover:ok");
            // 不经过 F5，验证监听能使已缓存的允许和拒绝同时失效。强制刷新另测。
            CheckDeniedFile(files[96],()=>check(files.Length-1));
            check(files.Length);
            log.WriteLine("access_notifications=ok");
            CheckDeniedFile(files[96],delegate{
                checkPages(files.Where(p=>p!=files[96]).ToArray());
                try{
                    FilePreview.Read(files[96],System.Threading.CancellationToken.None);
                    throw new IOException("预览读取了无访问权限的文件");
                }catch(UnauthorizedAccessException){
                    log.WriteLine("file_preview_denied=ok");
                }
                var step=count("1");
                if(step[0]!=files.Length-1 || step[2]!=files.Length)throw new IOException("子项撤权时同目录计数错误 "+String.Join(",",step));
                log.WriteLine("child_access_count="+step[0]);
                // 最大文件已撤权。预览应跳过它，按大小选中末尾的文件，续批后不重复也不漏项。
                step=Service.Call<int[]>(5,header+"1\nfile:"+token+" size:>0");
                while(step[0]==0 && step[1]==0)step=Service.Call<int[]>(6,header);
                if(step[1]!=0 || step[0]<15)throw new IOException("未进入分批核验");
                var first=Service.Call<object[]>(7,header+"0\n15\nmarks\nBytes:desc");
                if(!first.Select(r=>(string)((object[])r)[0]).SequenceEqual(files.Reverse().Take(15),StringComparer.OrdinalIgnoreCase))
                    throw new IOException("大小预览未选中可访问的最大文件");
                while(step[1]==0)step=Service.Call<int[]>(6,header);
                var page=Enumerable.Range(0,(step[0]+63)/64)
                    .SelectMany(i=>Service.Call<object[]>(7,header+(i*64)+"\n64"))
                    .Select(r=>(string)((object[])r)[0]).OrderBy(p=>p,StringComparer.OrdinalIgnoreCase);
                if(!page.SequenceEqual(files.Where(p=>p!=files[96]).OrderBy(p=>p,StringComparer.OrdinalIgnoreCase),StringComparer.OrdinalIgnoreCase))
                    throw new IOException("预览分页包含重复、缺失或无权项");
                CheckDeniedFile(files[159],delegate{
                    if(visible())throw new IOException("预览撤权后仍能获取原路径");
                });
                log.WriteLine("preview_access=ok");
            });
            if(count("1")[0]!=files.Length)throw new IOException("子项权限恢复后计数错误");
            // 合并请求与独立排序分页应给出相同顺序。先确认最大、最小项，再分别撤权。
            Func<object[]> sortedPage=delegate{
                var result=Service.Call<object[]>(33,header+"Bytes\ndesc\n15");
                if(result.Length!=3 || Convert.ToDouble(result[0])<0 || Convert.ToDouble(result[1])<0)
                    throw new IOException("合并排序响应无效");
                return (object[])result[2];
            };
            var sorted=sortedPage();
            if(sorted.Length!=15 || !String.Equals((string)((object[])sorted[0])[0],files[96],StringComparison.OrdinalIgnoreCase))
                throw new IOException("合并排序未返回最大项");
            if(!Service.Call<bool>(8,header+"Bytes\ndesc"))throw new IOException("独立排序失败");
            var separate=Service.Call<object[]>(7,header+"0\n15\nmarks");
            if(!sorted.Select(r=>(string)((object[])r)[0]).SequenceEqual(separate.Select(r=>(string)((object[])r)[0])))
                throw new IOException("合并排序与分页顺序不一致");
            CheckDeniedFile(files[0],delegate{
                if(sortedPage().Length!=0)throw new IOException("撤权后未通知窗口继续检查末页");
            });
            if(count("1")[0]!=files.Length)throw new IOException("末行权限恢复后计数错误");
            CheckDeniedFile(files[96],delegate{
                var first=sortedPage();
                if(first.Length!=15 || first.OfType<object[]>().Any(r=>String.Equals((string)r[0],files[96],StringComparison.OrdinalIgnoreCase)))
                    throw new IOException("合并排序返回无权路径");
            });
            if(count("1")[0]!=files.Length)throw new IOException("首行权限恢复后计数错误");
            log.WriteLine("sorted_page_access=ok");
            Action denyDirectory=delegate{
                var prior=Directory.GetAccessControl(dir);
                var limited=Directory.GetAccessControl(dir);
                using(var user=WindowsIdentity.GetCurrent())
                    limited.AddAccessRule(new FileSystemAccessRule(user.User,FileSystemRights.ListDirectory,AccessControlType.Deny));
                try{
                    Directory.SetAccessControl(dir,limited);
                    if(visible())throw new IOException("撤权后旧页仍返回路径");
                    checkPages(new string[0]);
                    check(0);
                }finally{
                    // 写回原始描述符，确保 .NET 将访问规则标为已修改。
                    limited.SetSecurityDescriptorBinaryForm(prior.GetSecurityDescriptorBinaryForm(),AccessControlSections.Access);
                    Directory.SetAccessControl(dir,limited);
                }
            };
            denyDirectory();
            if(Directory.GetFiles(dir).Length!=files.Length)throw new IOException("样本目录权限未恢复");
            check(files.Length);
            if(!visible())throw new IOException("恢复权限后样本不可见");
            checkPages(files);
            log.WriteLine("legacy_page_access=160,159,0,160");
            log.WriteLine("content_page_access=160,159,0,160");
            // 独占目录不改变子项版本。解除占用后仅靠窗口轮询和普通查询恢复。
            using(var handle=OpenTestHandle(dir,1,0,IntPtr.Zero,3,0x02200000,IntPtr.Zero)){
                if(handle.IsInvalid)throw new Win32Exception(Marshal.GetLastWin32Error());
                var step=count("1");
                if(step[0]!=0 || step[1]!=1 || step[2]!=files.Length)throw new IOException("目录独占时子项计数错误");
            }
            var wait=Stopwatch.StartNew();
            while(!Service.Call<bool>(11,header)){
                if(wait.ElapsedMilliseconds>10000)throw new IOException("目录解锁后未通知重查");
                System.Threading.Thread.Sleep(100);
            }
            check(files.Length);
            if(!visible())throw new IOException("目录解锁后样本不可见");
            log.WriteLine("directory_retry_ms="+wait.ElapsedMilliseconds);
            // 同一批样本缩至局部复核范围，验证小目录的旧页、计数和拒绝缓存都随权限变化。
            while(created>12){
                File.Delete(files[created-1]);
                created--;
            }
            check(created);
            denyDirectory();
            check(created);
            if(!visible())throw new IOException("小目录恢复权限后样本不可见");
            log.WriteLine("small_directory_access=ok");
            // 跨目录别名与原文件共享权限，旧页和新查询都必须同时撤权、同时恢复。
            string folder=Path.Combine(dir,"别名");
            string alias=Path.Combine(folder,token+".txt");
            Directory.CreateDirectory(folder);
            try{
                if(!CreateHardLink(alias,files[0],IntPtr.Zero))throw new Win32Exception(Marshal.GetLastWin32Error());
                check(created+1);
                Func<object[]> page=()=>Service.Call<object[]>(7,header+"0\n"+(created+1));
                Func<int[]> positions=()=>page().Select((r,i)=>new {r,i})
                    .Where(p=>p.r!=null && new[]{files[0],alias}.Contains((string)((object[])p.r)[0],StringComparer.OrdinalIgnoreCase))
                    .Select(p=>p.i).ToArray();
                var slots=positions();
                if(slots.Length!=2)throw new IOException("缺少硬链接路径");
                CheckDeniedFile(alias,delegate{
                    var old=page();
                    if(slots.Any(i=>old[i]!=null))throw new IOException("硬链接撤权后旧页仍可见");
                    check(created-1);
                });
                check(created+1);
                if(positions().Length!=2)throw new IOException("硬链接未恢复");
                log.WriteLine("link_access=ok");
            }finally{
                File.Delete(alias);
                Directory.Delete(folder);
            }
            log.WriteLine("access_check=ok");
        }finally{
            for(int i=0;i<created;i++)File.Delete(files[i]);
            Directory.Delete(dir);
        }
    }
    // 只在隔离版自检中运行。进度请求与真实换词分开计时，保留窗口原有的后台权限预热。
    async Task TestCatalog(StreamWriter log,Stopwatch clock,string token,string file,bool queries){
        string probe=Guid.NewGuid().ToString("N");
        int n=0;
        do{
            if(clock.Elapsed.TotalMinutes>=8)throw new IOException("补扫未完成 "+volumeStatus);
            await Task.Delay(50);
            if(queries){
                string header=probe+"\n"+(++n)+"\n";
                string word=(n%2==0?"file:":"ext:txt ")+token;
                var query=Stopwatch.StartNew();
                await gate.WaitAsync();
                try{
                    var step=await Request<int[]>(5,header+"0\n"+word);
                    while(step[1]==0){
                        if(query.Elapsed.TotalSeconds>=30)throw new IOException("补扫期间查询超时");
                        step=await Request<int[]>(6,header);
                    }
                    if(step[0]!=1)throw new IOException("补扫期间查询计数错误 "+step[0]);
                    var page=await Request<object[]>(7,header+"0\n1");
                    var row=page.Single() as System.Collections.IList;
                    if(row==null || !String.Equals((string)row[0],file,StringComparison.OrdinalIgnoreCase)
                        || Convert.ToInt64(row[1])!=1)throw new IOException("补扫期间首行错误");
                }finally{gate.Release();}
                log.WriteLine("query_ms="+query.ElapsedMilliseconds);
            }
            var status=Stopwatch.StartNew();
            ShowVolumes(await Request<object[][]>(0,"progress"));
            log.WriteLine("progress_ms="+status.ElapsedMilliseconds);
        }while(rebuilding.Length!=0 || volumeRows.Any(v=>!v[3].ToString().EndsWith("待核查 0")));
        log.WriteLine("end_ms="+clock.ElapsedMilliseconds+" "+volumeStatus);
        log.WriteLine(Get<TextBlock>("IndexStatus").ToolTip);
    }
    // 通过实际管道分开测量权限核验、计数、排序及首屏，避免把窗口布局时间算进引擎。
    static void TestTimings(StreamWriter log){
        string session=Guid.NewGuid().ToString("N");
        for(int i=0;i<12;i++){
            string header=session+"\n"+i+"\n";
            bool fresh=i<3;
            string word=fresh || i%2==0?"file:a":"a";
            var batches=new System.Collections.Generic.List<double>();
            var sw=Stopwatch.StartNew();
            int[] step=Service.Call<int[]>(5,header+(fresh?"1\n":"0\n")+word);
            double first=sw.Elapsed.TotalMilliseconds;
            int checks=step[2];
            while(step[1]==0){
                double start=sw.Elapsed.TotalMilliseconds;
                step=Service.Call<int[]>(6,header);
                batches.Add(sw.Elapsed.TotalMilliseconds-start);
                checks+=step[2];
            }
            double count=sw.Elapsed.TotalMilliseconds;
            if(step[0]<1000000 || (fresh && checks<1000000))
                throw new Exception("计时样本或权限核验数不足 matches="+step[0]+" checks="+checks);
            if(!Service.Call<bool>(8,header+"Date\ndesc"))throw new Exception("修改时间排序失败");
            double sorted=sw.Elapsed.TotalMilliseconds;
            var rows=Service.Call<object[]>(7,header+"0\n15");
            double total=sw.Elapsed.TotalMilliseconds;
            if(rows.Length!=15 || rows.All(r=>r==null))throw new Exception("计时首屏错误");
            batches.Sort();
            if(batches.Count>0)log.WriteLine("first_batch_ms="+first.ToString("F1")+" batches="+batches.Count+
                " p95_ms="+batches[(batches.Count*95-1)/100].ToString("F1")+" max_ms="+batches.Last().ToString("F1"));
            log.WriteLine("bench="+word+" fresh="+fresh+" count_ms="+count.ToString("F1")+" sort_ms="+
                (sorted-count).ToString("F1")+" total_ms="+total.ToString("F1")+" checks="+checks+" mib="+Service.EnginePrivateMiB()+
                " matches="+step[0]+(fresh?" excluded="+(checks-step[0]):""));
        }
    }
    async Task TestWideResults(Action layout,StreamWriter log){
        // 走窗口实际的查询、列头、滚动条命令和行详情通路，不把控件布局时间当成显示器帧率。
        var timer=Stopwatch.StartNew();
        Func<Task> settled=async delegate{
            for(int i=0;i<300;i++){
                layout();
                var shown=Visible();
                if(!loading && !pending && !rows.WheelTarget.HasValue && shown.Count>0 && shown.All(h=>h.Ready))return;
                await Task.Delay(5);
            }
            throw new Exception("宽查询视口超时");
        };
        foreach(string word in new[]{"a","file:a","a","file:a","a"}){
            timer.Restart();
            input.Text=word;
            var search=typed;
            while(!search.IsCompleted){layout();await Task.WhenAny(search,Task.Delay(10));}
            await search;
            if(!connected)throw new IOException("宽查询连接失败 "+word+" "+Get<TextBlock>("Status").Text);
            if(grid.Items.Count<1000000)throw new Exception("宽查询不足百万行 "+word+" count="+grid.Items.Count);
            // 等待布局时，失效行可能触发新一轮实时核验。先检查本次输入的首屏，再核对稳定后的排序。
            if(!previewed || firstDetails<=0)throw new Exception("宽查询未预先取得首屏详情 "+word+" preview="+previewed+" ms="+firstDetails);
            double first=firstDetails,counted=countTime;
            int queryVersion=version,checks=checkedFiles;
            await settled();
            var dates=Visible().Where(h=>h.Full!=null).Select(h=>h.Date).ToArray();
            if(DateColumn.SortDirection!=ListSortDirection.Descending || dates.Length<2 || !dates.SequenceEqual(dates.OrderByDescending(d=>d)))
                throw new Exception("宽查询未按修改时间降序展示");
            log.WriteLine("wide="+word+" count="+rows.Count+" first_ms="+first.ToString("F1")+" count_ms="+counted.ToString("F1")+" total_ms="+timer.ElapsedMilliseconds+" checked="+checks+" refreshes="+(version-queryVersion));
        }
        int blanks=0,frames=0;
        var viewer=Viewer;
        timer.Restart();
        foreach(int percent in new[]{10,35,80,100,75,45,20,0}){
            int target=(int)(viewer.ScrollableHeight*percent/100);
            System.Windows.Controls.Primitives.ScrollBar.ScrollToVerticalOffsetCommand.Execute((double)target,viewer);
            do{
                layout();frames++;
                var shown=Visible();
                if(shown.Count==0 || shown.Any(h=>!h.Ready))blanks++;
                if(timer.Elapsed.TotalSeconds>10)throw new Exception("拖动滚动条未到达目标位置 "+target+" "+viewer.VerticalOffset);
                if(viewer.VerticalOffset==target)break;
                await Task.Delay(5);
            }while(true);
            await settled();
        }
        log.WriteLine("drag_ms="+timer.ElapsedMilliseconds+" frames="+frames+" unready="+blanks);
        if(blanks!=0)throw new Exception("拖动滚动条出现未就绪行");
        int peak=0;
        frames=0;
        timer.Restart();
        foreach(int delta in new[]{-120,120}){
            for(int i=0;i<30;i++){
                viewer.RaiseEvent(new MouseWheelEventArgs(Mouse.PrimaryDevice,Environment.TickCount,delta){RoutedEvent=Mouse.PreviewMouseWheelEvent});
                layout();await Task.Delay(8);layout();frames++;
                var shown=Visible();
                if(shown.Count==0 || shown.Any(h=>!h.Ready))blanks++;
            }
            await settled();
            peak=Math.Max(peak,(int)viewer.VerticalOffset);
        }
        int lines=SystemParameters.WheelScrollLines;
        if(lines<0)lines=(int)viewer.ViewportHeight;
        log.WriteLine("wheel_ms="+timer.ElapsedMilliseconds+" samples="+frames+" unready="+blanks+" peak="+peak+" end="+viewer.VerticalOffset);
        if(blanks!=0 || peak!=Math.Min(30L*lines,viewer.ScrollableHeight) || viewer.VerticalOffset!=0)
            throw new Exception("宽查询快速滚轮校验失败");
        bool invalid=false;
        for(int round=0;round<3;round++){
            foreach(var column in new[]{grid.Columns[3],grid.Columns[4]}){
                timer.Restart();await ToggleSort(column);await settled();
                var shown=Visible().Where(h=>h.Full!=null).ToArray();
                if(column.SortDirection!=(column.SortMemberPath=="Date"?ListSortDirection.Descending:ListSortDirection.Ascending) ||
                    (column.SortMemberPath=="Date"? !shown.Select(h=>h.Date).SequenceEqual(shown.Select(h=>h.Date).OrderByDescending(t=>t)):
                    !shown.Select(h=>h.Bytes).SequenceEqual(shown.Select(h=>h.Bytes).OrderBy(b=>b))))
                {
                    invalid=true;
                    log.WriteLine("order_error="+column.SortDirection+" "+String.Join(",",shown.Select(h=>(h.IsFolder?"D":"F")+h.Modified+"/"+h.Bytes)));
                }
                log.WriteLine("sort="+column.SortMemberPath+" round="+round+" ms="+timer.ElapsedMilliseconds);
            }
        }
        if(invalid)throw new Exception("宽查询排序结果不正确");
        for(int i=0;i<3;i++){
            var previous=rows;
            timer.Restart();
            await Sort(grid.Columns[0],false);await settled();
            var names=Visible().Where(h=>h.Full!=null).Select(h=>h.Name).ToArray();
            if(!connected || grid.Columns[0].SortDirection!=ListSortDirection.Ascending || names.Length<2 ||
                !names.SequenceEqual(names.OrderBy(n=>n.ToLowerInvariant(),StringComparer.Ordinal)))
                throw new Exception("名称排序首屏异常，路径数="+names.Length+" 方向="+grid.Columns[0].SortDirection+" "+Get<TextBlock>("Status").Text);
            log.WriteLine("sort=Name round="+i+" ms="+timer.ElapsedMilliseconds+" reused="+(rows==previous));
            if(grid.SelectedIndex!=0 || Current.Full!=Visible()[0].Full)
                throw new Exception("换列后未选中新首行");
            await Sort(grid.Columns[3],false);await settled();
        }
        // 大列表换词后，旧查询的延迟排序不能覆盖新词或拖住会话。
        input.Text="file:a";
        var prior=typed;
        while(!prior.IsCompleted && waitingSort==null){layout();await Task.WhenAny(prior,Task.Delay(5));}
        bool interrupted=waitingSort!=null;
        timer.Restart();
        input.Text="ZZSearch.exe";
        await Task.WhenAll(prior,typed);await settled();
        if(!connected || Visible().Any(h=>h.Full==null || h.Name.IndexOf("ZZSearch.exe",StringComparison.OrdinalIgnoreCase)<0))
            throw new Exception("过期排序覆盖新查询");
        log.WriteLine("switch_ms="+timer.ElapsedMilliseconds+" skipped_sort="+interrupted);
        input.Text="a";await typed;await settled();
        if(rows.Count<1000000)throw new Exception("切回宽查询失败");
        if(Environment.GetCommandLineArgs().Contains("--resident-check")){
            log.WriteLine("render_mode="+System.Windows.Media.RenderOptions.ProcessRenderMode);
            Action<string> sample=label=>{
                using(var p=Process.GetCurrentProcess())
                    log.WriteLine("resident="+label+" gui_mib="+p.PrivateMemorySize64/1048576+
                        " engine_mib="+Service.EnginePrivateMiB()+" gc2="+GC.CollectionCount(2));
            };
            // 静止时关闭实时查询，单独检查清空与迅速换词，避免磁盘更新改变结果版本。
            bool priorWatch=watch;
            watch=false;
            this.timer.Start();
            try{
                sample("active");
                input.Clear();await typed;
                input.Text="a";await typed;await settled();
                await Task.Delay(3500);
                if(!connected || rows.Count<1000000)throw new Exception("快速换词丢失结果");
                int id=version;
                await Request<object[]>(7,Args(id,"0\n1"));
                sample("idle");
                input.Clear();await typed;
                await Task.Delay(3500);
                sample("empty");
                try{
                    await Request<object[]>(7,Args(id,"0\n1"));
                    throw new Exception("清空查询后仍持有旧页");
                }catch(IOException ex){if(!ExpiredView(ex))throw;}
                input.Text="a";await typed;await settled();
                if(!connected || rows.Count<1000000)throw new Exception("清空后未恢复宽查询");
                log.WriteLine("idle_release=ok");
            }finally{this.timer.Stop();watch=priorWatch;}
        }
        if(Environment.GetCommandLineArgs().Contains("--tray-check")){
            var before=Service.EnginePrivateMiB();
            string query=input.Text;
            await HideSearch();
            if(!inTray || rows!=null || grid.ItemsSource!=null)throw new Exception("托盘未释放结果");
            await Task.Delay(500);
            log.WriteLine("tray_private_mib="+before+"->"+Service.EnginePrivateMiB());
            inTray=false;
            await Update(false,true);await settled();
            if(!connected || input.Text!=query || rows.Count<1000000)throw new Exception("恢复托盘查询失败");
        }
        if(Environment.GetCommandLineArgs().Contains("--soak-check")){
            // 让真实轮询定时器在百万行排序结果上运行五分钟，定期检查视口及进程占用。
            int initial=version,samples=0;
            long missingSince=-1,longestGap=0;
            timer.Restart();
            this.timer.Start();
            try{
                for(int sample=1;sample<=10;sample++){
                    while(timer.Elapsed.TotalSeconds<sample*30){
                        await Task.Delay(50);
                        layout();samples++;
                        var visible=Visible();
                        if(!connected || Viewer.VerticalOffset!=0 || visible.Count==0 || visible.Any(h=>!h.Ready))
                            throw new Exception("长时间运行时视口失效");
                        if(visible.Any(h=>h.Full==null)){
                            if(missingSince<0)missingSince=timer.ElapsedMilliseconds;
                            longestGap=Math.Max(longestGap,timer.ElapsedMilliseconds-missingSince);
                            if(longestGap>1200)throw new Exception("长时间运行时失效路径未恢复");
                        }else missingSince=-1;
                    }
                    using(var process=Process.GetCurrentProcess())
                        log.WriteLine("soak_s="+timer.ElapsedMilliseconds/1000+" samples="+samples+" updates="+(version-initial)+
                            " ws_mib="+process.WorkingSet64/1048576+" private_mib="+process.PrivateMemorySize64/1048576+" handles="+process.HandleCount+
                            " engine_mib="+Service.EnginePrivateMiB()+" max_unavailable_ms="+longestGap);
                }
            }finally{this.timer.Stop();}
            while(polling)await Task.Delay(20);
        }
    }
    async Task TestLiveScroll(string file,Action layout,StreamWriter log){
        input.Text="3";
        await typed;
        if(grid.Items.Count<500)throw new Exception("滚动测试样本不足");
        string probe=file+".3.txt";
        bool created=false;
        try{
            bool failed=false;
            for(int step=0;step<3;step++){
                int offset=step==0?0:240;
                Viewer.ScrollToVerticalOffset(offset);
                for(int i=0;i<100;i++){
                    layout();await Task.Delay(15);
                    var shown=Visible();
                    if(Viewer.VerticalOffset==offset && shown.Count>0 && shown.All(h=>h.Ready))break;
                }
                if(Viewer.VerticalOffset!=offset || Visible().Count==0 || Visible().Any(h=>!h.Ready))throw new Exception("无法定位滚动测试行");
                // 首屏失效行会主动重查，可能早于手动轮询。变更前就记录基线并检查等待期间的每一帧。
                int id=version,count=grid.Items.Count,frames=0,resets=0,jumps=0,partial=0,blanks=0;
                var source=grid.ItemsSource;
                if(step==0){
                    using(var f=new FileStream(probe,FileMode.CreateNew,FileAccess.Write)){created=true;f.WriteByte(1);}
                }else if(step==1){
                    File.AppendAllText(probe,"3");
                }else{
                    File.Delete(probe);created=false;
                }
                var elapsed=Stopwatch.StartNew();
                Task check=null;
                int atCheck=0;
                bool early=false;
                do{
                    if(check==null && elapsed.ElapsedMilliseconds>=200){
                        early=id!=version;
                        atCheck=frames;
                        check=CheckChanges();
                    }
                    layout();
                    frames++;
                    var visible=Visible();
                    if(visible.Count==0 || visible.Any(h=>!h.Ready))blanks++;
                    if(grid.ItemsSource!=source || Get<UIElement>("Empty").Visibility==Visibility.Visible)resets++;
                    if(Viewer.VerticalOffset!=offset || (visible.Count>0 && visible[0].Index!=offset))jumps++;
                    if(grid.Items.Count<count/2 || Get<TextBlock>("Status").Text.StartsWith("已确认"))partial++;
                    await Task.Delay(8);
                    if(elapsed.Elapsed.TotalSeconds>15)throw new TimeoutException("实时刷新未完成");
                }while(check==null || !check.IsCompleted || frames-atCheck<12 || liveUpdate!=null);
                await check;layout();
                log.WriteLine("offset="+offset+" frames="+frames+" resets="+resets+" jumps="+jumps+" partial="+partial+" unready="+blanks+" count="+count+"->"+grid.Items.Count+" refreshed="+(id!=version)+" early="+early);
                failed|=!connected || id==version || resets+jumps+partial+blanks!=0 || Viewer.VerticalOffset!=offset;
            }
            if(failed)throw new Exception("实时刷新时列表不稳定或没有触发刷新");
            // 在已开始重查、尚未拿到新行号时输入滚轮，再检查快速换词不会被旧查询覆盖。
            int lines=SystemParameters.WheelScrollLines;
            if(lines<0)lines=(int)Viewer.ViewportHeight;
            int start=(int)Viewer.VerticalOffset,end=start+12*lines;
            var moving=RefreshResults();
            for(int i=0;i<12;i++)
                Viewer.RaiseEvent(new MouseWheelEventArgs(Mouse.PrimaryDevice,Environment.TickCount,-120){RoutedEvent=Mouse.PreviewMouseWheelEvent});
            await moving;
            for(int i=0;i<100;i++){
                layout();
                if(Viewer.VerticalOffset<start || Visible().Count==0 || Visible().Any(h=>!h.Ready))
                    throw new Exception("刷新中滚动出现空行或回跳");
                if(Viewer.VerticalOffset==end)break;
                await Task.Delay(10);
            }
            if(Viewer.VerticalOffset!=end)throw new Exception("刷新期间丢失滚轮输入");
            var previous=RefreshResults();
            input.Text=Path.GetFileName(file);
            await previous;await typed;layout();
            if(grid.Items.Count!=1 || Current==null || Current.Full!=file)throw new Exception("重查覆盖了新搜索词");
            log.WriteLine("live_wheel="+start+"->"+end+" switch_query=ok");
        }finally{if(created)File.Delete(probe);}
    }
    Action beforeFirstRead;
    async Task TestMissingPage(Action layout,StreamWriter log){
        var prefix=Guid.NewGuid().ToString("N");
        var files=new System.Collections.Generic.List<string>();
        var column=sortColumn;
        bool descending=sortDescending;
        try{
            layout();
            int page=Math.Min(64,ViewRows);
            if(page<2)throw new IOException("未能取得首屏尺寸");
            for(int i=0;i<page+4;i++){
                string path=Path.Combine(Environment.CurrentDirectory,prefix+i.ToString("D3")+".txt");
                using(var stream=File.Open(path,FileMode.CreateNew)){
                    files.Add(path);
                    stream.SetLength(i+1);
                }
            }
            sortColumn=grid.Columns.First(c=>c.SortMemberPath=="Name");
            sortDescending=true;
            input.Text="file:"+prefix;
            await typed;
            for(int i=0;i<50 && (rows==null || rows.Count!=files.Count);i++){
                await Task.Delay(100);
                await Update(false,true);
            }
            if(Current==null || Current.Full!=files.Last())throw new IOException("首屏样本排序错误");
            // 排序和末行复核完成后，模拟首屏文件同时消失。第一次取页必须保留空位，重查后才选择新路径。
            int reads=0;
            beforeFirstRead=delegate{
                if(++reads==1)foreach(var path in files.Skip(4))File.Delete(path);
            };
            await Update(false,true);
            layout();
            if(reads!=2 || rows==null || rows.Count!=4 || Current==null || Current.Full!=files[3] ||
                !Visible().Select(h=>h.Full).SequenceEqual(files.Take(4).Reverse()))
                throw new IOException("整屏失效后重查错误 取页="+reads+" 条数="+grid.Items.Count);
            log.WriteLine("missing_first_page="+page+" recovered=4 reads="+reads);
        }finally{
            beforeFirstRead=null;
            sortColumn=column;sortDescending=descending;
            foreach(var path in files)File.Delete(path);
        }
    }
    async Task TestChanges(string file,string token,Action layout,StreamWriter log){
        var drive=Path.GetPathRoot(file).Substring(0,2);
        string moved=file+".moved";
        string renamed=file+".renamed";
        Func<string,Task> verify=async expected=>{
            var elapsed=Stopwatch.StartNew();
            do{
                await Task.Delay(100);
                layout();await CheckChanges();layout();
                // 改名后旧路径不再选中，直接核对列表中实际可见的完整路径。
                var visible=Visible();
                if(expected==null?rows!=null && rows.Count==0 && grid.Items.Count==0:
                    grid.Items.Count==1 && visible.Count==1 && visible[0].Ready && visible[0].Full==expected){
                    log.WriteLine("change_ms="+elapsed.ElapsedMilliseconds+" count="+grid.Items.Count);
                    return;
                }
            }while(elapsed.Elapsed.TotalSeconds<15);
            throw new Exception("变更未同步 "+grid.Items.Count+" 可见 "+Visible().Count+" "+volumeStatus);
        };
        input.Text=token;
        await typed;
        await verify(file);
        if(!(await Diagnose(file)).StartsWith("索引可以找到"))throw new Exception("完整路径检查失败");
        if(IndexMenu().Items.Count<4)throw new Exception("索引状态菜单缺失");
        File.Delete(file);
        await verify(null);
        using(var f=new FileStream(file,FileMode.CreateNew,FileAccess.Write))f.WriteByte(2);
        await verify(file);
        try{
            File.Move(file,moved);
            await verify(moved);
            File.Move(moved,renamed);
            await verify(renamed);
            File.Move(renamed,file);
            await verify(file);
        }finally{File.Delete(moved);File.Delete(renamed);}
        if(Environment.GetCommandLineArgs().Contains("--repair-check")){
            await RebuildVolume(drive);
            var elapsed=Stopwatch.StartNew();
            while(rebuilding.Length>0 && elapsed.Elapsed.TotalMinutes<5){
                await Task.Delay(200);layout();await CheckChanges();
            }
            if(rebuilding.Length>0 || !volumeRows.Any(x=>x[0].ToString()==drive && x[3].ToString().Contains("手动重建")))
                throw new Exception("分盘重建失败");
            await verify(file);
            log.WriteLine("repair_ms="+elapsed.ElapsedMilliseconds+" "+drive);
        }
        string probe=Environment.GetCommandLineArgs().FirstOrDefault(x=>x.StartsWith("--probe="));
        if(probe!=null){
            input.Text=probe.Substring(8);
            await typed;
            log.WriteLine("probe_hits="+grid.Items.Count);
            if(grid.Items.Count==0)throw new Exception("指定样本无结果");
            input.Text=token;
            await typed;
        }
    }
#endif
    // 自检使用隐藏的 WPF 控件树，不依赖已安装的服务或开发机特有的文件名。
    int TestPortable(Application app){
        app.ShutdownMode=ShutdownMode.OnExplicitShutdown;
        var root=(FrameworkElement)win.Content;
        win.Content=null;
        root.Resources.MergedDictionaries.Add(win.Resources);
        Action layout=delegate{
            root.Measure(new Size(1064,610));
            root.Arrange(new Rect(0,0,1064,610));
            root.UpdateLayout();
        };
        app.Startup+=async delegate{
            string token=Guid.NewGuid().ToString("N");
#if ISOLATED_TEST
            string file=Path.Combine(Environment.CurrentDirectory,"重庆银行"+token+".txt");
#else
            string file=Path.Combine(Path.GetTempPath(),"重庆银行"+token+".txt");
#endif
            try{
                using(var log=new StreamWriter("PortableTest.log",false,Encoding.UTF8)){
                    log.AutoFlush=true;
                    log.WriteLine(Service.CheckTaskbarIcon(win));
                    log.WriteLine("index="+(Service.Scanning?"scan":Service.UsingService?"service":"fast"));
                    log.WriteLine("in_process="+Service.InProcess);
                    if(Service.Scanning && !Service.InProcess)throw new IOException("目录扫描未在窗口进程内运行");
#if ISOLATED_TEST
                    if(Environment.GetCommandLineArgs().Any(a=>a=="--cancel-check" || a=="--denied-check") && !Service.Scanning)
                        throw new IOException("取消或拒绝授权后未回退到目录扫描");
#endif
                    using(var f=new FileStream(file,FileMode.CreateNew,FileAccess.Write))f.WriteByte(1);
                    var sw=Stopwatch.StartNew();
                    layout();
                    input.Text="jp:cqyh "+token+" ext:txt";
                    await typed;
                    log.WriteLine("connect_ms="+sw.ElapsedMilliseconds+" "+volumeStatus);
                    log.WriteLine(Get<TextBlock>("IndexStatus").ToolTip);
                    Func<Task> ready=async delegate{
                        while(rebuilding.Length>0 && connected && sw.Elapsed.TotalMinutes<8){
                            await Task.Delay(250);layout();await CheckChanges();
                        }
                        if(!connected || rebuilding.Length>0)throw new IOException("等待索引失败 "+volumeStatus);
                    };
                    await ready();
                    for(int i=0;i<100 && (Current==null || !Current.Ready);i++){
                        layout();await Task.Delay(30);
                        // 隐藏窗口没有正常的轮询时钟，启动查询可能早于新样本的索引通知。
                        if(grid.Items.Count==0 && i%5==4)await CheckChanges();
                    }
                    if(Current==null || Path.GetFileName(file)!=Path.GetFileName(Current.Full) || grid.Items.Count!=1)
                        throw new Exception("拼音结果校验失败 "+grid.Items.Count);
                    log.WriteLine("ready_ms="+sw.ElapsedMilliseconds+" "+volumeStatus);
#if ISOLATED_TEST
                    log.WriteLine(Get<TextBlock>("IndexStatus").ToolTip);
                    if(Environment.GetCommandLineArgs().Contains("--catalog-check")){
                        await TestCatalog(log,sw,token,file,Environment.GetCommandLineArgs().Contains("--query-probes"));
                        closed=true;app.Shutdown(0);return;
                    }
                    if(Environment.GetCommandLineArgs().Contains("--access-check")){
                        await Task.Run(()=>TestAccess(log));
                        // 监听失效时，普通扫描会回退到后台重建，后续查询要等待各卷就绪。
                        if(Service.Scanning){
                            ShowVolumes(await Request<object[][]>(0,"progress"));
                            log.WriteLine("access_rebuilding="+rebuilding);
                            await ready();
                        }
                        await TestMissingPage(layout,log);
                    }
                    if(Environment.GetCommandLineArgs().Contains("--timing-check")){
                        await Task.Run(()=>TestTimings(log));
                        if(Service.Scanning && (await Request<object[][]>(0,"progress")).Any(IsBuilding))
                            throw new IOException("查询权限刷新触发了额外的目录重建");
                        closed=true;app.Shutdown(0);return;
                    }
                    if(Environment.GetCommandLineArgs().Contains("--wide-check"))await TestWideResults(layout,log);
                    await TestChanges(file,token,layout,log);
                    await CheckConversion(layout,log);
                    if(Environment.GetCommandLineArgs().Contains("--scroll-check")){
                        await TestLiveScroll(file,layout,log);
                        input.Text=token;await typed;
                    }
#endif
                    File.Delete(file);
                    await Update(true,true);
                    await ready();
                    if(grid.Items.Count!=0)throw new Exception("重新索引后仍有已删除文件");
                    log.WriteLine("refresh_ms="+sw.ElapsedMilliseconds);
                    closed=true;
                    app.Shutdown(0);
                }
            }catch(Exception e){
                File.WriteAllText("PortableError.log",e.ToString());
                app.Shutdown(1);
            }finally{File.Delete(file);}
        };
        return app.Run();
    }
}
