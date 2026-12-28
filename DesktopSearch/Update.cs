using System;
using System.Diagnostics;
using System.IO;
using System.Linq;
using System.Net;
using System.Runtime.Serialization;
using System.Runtime.Serialization.Json;
using System.Security.Cryptography;
using System.Threading;
using System.Threading.Tasks;
using System.Windows;
using Microsoft.Win32;
using Forms=System.Windows.Forms;

[DataContract]
sealed class SearchUpdate {
    [DataContract]
    sealed class Source {
        [DataMember] public string repository {get;set;}
        [DataMember] public string publicKey {get;set;}
    }
    [DataMember] string name {get;set;}
    [DataMember] string channel {get;set;}
    [DataMember] string platform {get;set;}
    [DataMember] string url {get;set;}
    [DataMember] string sha256 {get;set;}
    [DataMember] internal string version {get;set;}
    [DataMember] internal string[] changelog {get;set;}
    [DataMember] internal long size {get;set;}
    byte[] manifest,signature;

    static readonly string program=typeof(SearchUpdate).Assembly.Location;
    static readonly Source source=ReadSource();
    internal static readonly Version Current=typeof(SearchUpdate).Assembly.GetName().Version;
    internal static bool Enabled {get{return !String.IsNullOrEmpty(source.repository);}}
    static string Releases {get{return "https://github.com/"+source.repository+"/releases/";}}
    static Source ReadSource(){
        using(var stream=typeof(SearchUpdate).Assembly.GetManifestResourceStream("Update.json"))
            return (Source)new DataContractJsonSerializer(typeof(Source)).ReadObject(stream);
    }
    static SearchUpdate Parse(byte[] json,byte[] sig,bool publishing){
        if(!Enabled)throw new InvalidOperationException("此版本未配置更新仓库。");
        using(var rsa=new RSACryptoServiceProvider()){
            rsa.PersistKeyInCsp=false;
            rsa.ImportParameters(new RSAParameters{Modulus=Convert.FromBase64String(source.publicKey),Exponent=new byte[]{1,0,1}});
            if(!rsa.VerifyData(json,CryptoConfig.MapNameToOID("SHA256"),sig))
                throw new InvalidDataException("更新清单签名无效。");
        }
        SearchUpdate release;
        using(var stream=new MemoryStream(json))
            release=(SearchUpdate)new DataContractJsonSerializer(typeof(SearchUpdate)).ReadObject(stream);
        Version target;
        if(release==null || release.name!="ZZSearch" || release.platform!="windows-x64" || release.channel!="stable" ||
           !Version.TryParse(release.version+".0",out target) || target.ToString(3)!=release.version ||
           release.url!=Releases+"download/v"+release.version+"/ZZSearch.exe" ||
           release.size<=0 || release.size>128*1024*1024 || release.changelog==null)
            throw new InvalidDataException("更新清单格式或下载地址不正确。");
        if(publishing && target!=Current)throw new InvalidDataException("发布版本不匹配。");
        if(!publishing && target<=Current)return null;
        release.manifest=json;
        release.signature=sig;
        return release;
    }
    static string Hash(string path){
        using(var file=File.OpenRead(path))
        using(var hash=SHA256.Create())return BitConverter.ToString(hash.ComputeHash(file)).Replace("-","");
    }
    void VerifyFile(string path){
        if(new FileInfo(path).Length!=size || !String.Equals(Hash(path),sha256,StringComparison.OrdinalIgnoreCase) ||
            FileVersionInfo.GetVersionInfo(path).ProductVersion!=version+".0")
            throw new InvalidDataException("下载文件的大小、摘要或版本不匹配。");
    }
    static SearchUpdate ReadLocal(string dir,bool publishing){
        return Parse(File.ReadAllBytes(Path.Combine(dir,"latest.json")),File.ReadAllBytes(Path.Combine(dir,"latest.json.sig")),publishing);
    }
    internal static int VerifyRelease(){
        try{
            ReadLocal(Path.GetDirectoryName(program),true).VerifyFile(program);
            return 0;
        }catch(Exception ex){Console.Error.WriteLine(ex.Message);return 1;}
    }
    // 只允许 GitHub 的 HTTPS 发布附件跳转，不把外部地址交给系统下载器。
    static void Fetch(string address,Stream output,long limit,Action<int> progress,CancellationToken cancel){
        var uri=new Uri(address);
        for(int hop=0;hop<5;hop++){
            if(uri.Scheme!="https" || !uri.IsDefaultPort || uri.UserInfo!="" ||
               !(uri.Host=="github.com" || uri.Host=="release-assets.githubusercontent.com" ||
                 uri.Host=="objects.githubusercontent.com" || uri.Host=="github-releases.githubusercontent.com"))
                throw new InvalidDataException("更新地址不受信任。");
            var request=(HttpWebRequest)WebRequest.Create(uri);
            request.AllowAutoRedirect=false;
            request.UserAgent="ZZSearch/"+Current;
            request.Timeout=15000;request.ReadWriteTimeout=30000;
            ServicePointManager.SecurityProtocol=SecurityProtocolType.Tls12;
            using(cancel.Register(request.Abort))
            using(var response=(HttpWebResponse)request.GetResponse()){
                if((int)response.StatusCode>=300 && (int)response.StatusCode<400){
                    uri=new Uri(uri,response.Headers["Location"]);
                    continue;
                }
                if(response.StatusCode!=HttpStatusCode.OK || response.ContentLength>limit)
                    throw new InvalidDataException("更新响应异常。");
                using(var input=response.GetResponseStream()){
                    byte[] buffer=new byte[65536];
                    int n,last=-1;
                    while((n=input.Read(buffer,0,buffer.Length))>0){
                        if(output.Length+n>limit)throw new InvalidDataException("更新文件超出大小限制。");
                        output.Write(buffer,0,n);
                        int percent=(int)(output.Length*100/limit);
                        if(progress!=null && percent!=last)progress(last=percent);
                    }
                }
                return;
            }
        }
        throw new IOException("下载重定向次数过多。");
    }
    static byte[] Latest(string file,int limit){
        using(var data=new MemoryStream()){
            Fetch(Releases+"latest/download/"+file,data,limit,null,CancellationToken.None);
            return data.ToArray();
        }
    }
    internal static SearchUpdate Check(){
        return Parse(Latest("latest.json",65536),Latest("latest.json.sig",384),false);
    }

    const string Prefix=".ZZSearch-";
    static string Stage(string id){return Path.Combine(Path.GetDirectoryName(program),Prefix+id);}
    static string Helper(string dir){return Path.Combine(dir,Path.GetFileName(program));}
    internal static void Cleanup(string dir){
        try{
            foreach(string file in new[]{"latest.json","latest.json.sig","download.tmp",Path.GetFileName(program)})
                File.Delete(Path.Combine(dir,file));
            Directory.Delete(dir);
        }catch(IOException e){ReportApply(11,e);}
        catch(UnauthorizedAccessException e){ReportApply(11,e);}
    }
    internal string Download(Action<int> progress,CancellationToken cancel){
        string dir=Stage(Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(dir);
        try{
            string file=Path.Combine(dir,"download.tmp");
            using(var output=new FileStream(file,FileMode.CreateNew,FileAccess.Write,FileShare.None))
                Fetch(url,output,size,progress,cancel);
            cancel.ThrowIfCancellationRequested();
            VerifyFile(file);
            File.WriteAllBytes(Path.Combine(dir,"latest.json"),manifest);
            File.WriteAllBytes(Path.Combine(dir,"latest.json.sig"),signature);
            File.Copy(program,Helper(dir));
            return dir;
        }catch{Cleanup(dir);throw;}
    }
    static Process Start(string path,string args){
        return Process.Start(new ProcessStartInfo(path,args){UseShellExecute=false,WorkingDirectory=Path.GetDirectoryName(path)});
    }
    internal static void Install(string dir){
        using(var self=Process.GetCurrentProcess())
        using(var helper=Start(Helper(dir),"--apply-update "+self.Id)){
            if(helper==null)throw new IOException("无法启动更新进程。");
        }
    }
    static string Signal(string id){return @"Local\ZZSearch.Updated."+id;}
    internal static void Started(){
        var args=Environment.GetCommandLineArgs();
        Guid guid;
        if(args.Length!=3 || args[1]!="--updated" || !Guid.TryParseExact(args[2],"N",out guid))return;
        string id=guid.ToString("N");
        try{
            using(var ready=EventWaitHandle.OpenExisting(Signal(id)))ready.Set();
        }catch(WaitHandleCannotBeOpenedException){return;}
        Task.Run(()=>{
            string dir=Stage(id);
            for(int i=0;i<30 && Directory.Exists(dir);i++){
                Thread.Sleep(500);
                if(!File.Exists(Path.Combine(dir,"previous.bak")))Cleanup(dir);
            }
        });
    }
    // 独立的更新回归程序只编译本文件，不随附窗口诊断。
    static void ReportApply(int step,Exception error){
#if PORTABLE
        if(step==10)LocalDiagnostics.Record(DiagnosticEvent.UpdateInstalled);
        else if(step==8)LocalDiagnostics.Record(DiagnosticEvent.UpdateRollback,step);
        else LocalDiagnostics.Error(step==6 || step==7?DiagnosticEvent.UpdateRollback:DiagnosticEvent.UpdateApply,error,step);
#endif
    }
    // 目标只能是临时目录上一级的同名旧程序，替换前再次核对签名和两份程序。
    internal static int Apply(string[] args){
        var dir=new DirectoryInfo(Path.GetDirectoryName(program));
        Guid guid;
        int pid;
        if(args.Length!=2 || !Int32.TryParse(args[1],out pid) || !dir.Name.StartsWith(Prefix,StringComparison.Ordinal) ||
           !Guid.TryParseExact(dir.Name.Substring(Prefix.Length),"N",out guid) || dir.Parent==null)return 1;
        string id=guid.ToString("N"),target=Helper(dir.Parent.FullName);
        string file=Path.Combine(dir.FullName,"download.tmp"),backup=Path.Combine(dir.FullName,"previous.bak");
        bool replaced=false;
        int step=1;
        try{
            Process parent=null;
            try{parent=Process.GetProcessById(pid);}catch(ArgumentException){}
            using(parent){
                if(parent!=null && !parent.WaitForExit(120000))throw new IOException("原程序仍在退出，请稍后重试。");
            }
            step=2;
            var release=ReadLocal(dir.FullName,false);
            if(release==null || File.Exists(backup) || Hash(program)!=Hash(target) ||
               (File.GetAttributes(target)&FileAttributes.ReparsePoint)!=0)
                throw new IOException("原程序已更改或更新版本不正确。");
            release.VerifyFile(file);
            using(var ready=new EventWaitHandle(false,EventResetMode.ManualReset,Signal(id))){
                step=3;
                File.Replace(file,target,backup);
                replaced=true;
                try{
                    step=4;
                    release.VerifyFile(target);
                    step=5;
                    using(var child=Start(target,"--updated "+id)){
                        // 等待窗口实际加载，允许用户处理索引授权提示，不能强制终止仍在启动的进程。
                        while(!ready.WaitOne(500)){
                            if(child.HasExited && !ready.WaitOne(0))throw new IOException("新版在窗口加载前退出。");
                        }
                    }
                }catch(Exception failure){
                    ReportApply(step,failure);
                    step=6;
                    File.Replace(backup,target,null);
                    replaced=false;
                    step=7;
                    using(Start(target,"")){}
                    step=8;
                    throw;
                }
                step=9;
                File.Delete(backup);
            }
            ReportApply(10,null);
            return 0;
        }catch(Exception ex){
            ReportApply(step,step==8?null:ex);
            string message=ex.Message+"\n"+(replaced?"旧版备份位置："+backup:"原版本已保留，请关闭其他窗口后重试。");
#if ISOLATED_TEST
            Console.Error.WriteLine(message);
#else
            Dialogs.Info(message,"ZZ Search 更新");
#endif
            return 1;
        }
    }
}

#if !ISOLATED_TEST
partial class Search {
    bool updating;
    System.Windows.Controls.MenuItem updateItem;
    Forms.NotifyIcon updateIcon;
    readonly System.Windows.Threading.DispatcherTimer updateTimer=new System.Windows.Threading.DispatcherTimer();
    const string UpdateKey=@"HKEY_CURRENT_USER\"+Service.Preferences;
    static bool AutoUpdate {get{return !Object.Equals(Registry.GetValue(UpdateKey,"AutoCheck",1),0);}}
    System.Windows.Controls.MenuItem UpdateMenu(){
        var menu=Entry("软件更新    v"+SearchUpdate.Current.ToString(3),null);
        menu.IsEnabled=true;
        menu.Items.Add(Entry(updating?updateItem.Header.ToString():"检查更新…",updating?null:(Action)(()=>CheckUpdate(true))));
        menu.Items.Add(Entry("每天自动检查",delegate{
            try{Registry.SetValue(UpdateKey,"AutoCheck",AutoUpdate?0:1);}
            catch(Exception e){LocalDiagnostics.Error(DiagnosticEvent.Settings,e,6);Dialogs.Info(e.Message,"无法保存更新设置",win);}
        },AutoUpdate));
        return menu;
    }
    void SetupUpdates(System.Windows.Controls.ContextMenu menu,Forms.NotifyIcon tray){
        updateIcon=tray;
        updateItem=Entry("检查更新…",delegate{CheckUpdate(true);},icon:"\uE72C");
        menu.Items.Add(updateItem);
        tray.BalloonTipClicked+=delegate{CheckUpdate(true);};
        win.Loaded+=delegate{
            SearchUpdate.Started();
            if(SearchUpdate.Enabled){
                updateTimer.Interval=TimeSpan.FromSeconds(5);
                updateTimer.Tick+=delegate{
                    updateTimer.Interval=TimeSpan.FromHours(1);
                    CheckUpdate(false);
                };
                updateTimer.Start();
            }
        };
        win.Closed+=delegate{updateTimer.Stop();};
    }
    async Task<string> DownloadUpdate(SearchUpdate release){
        var dialog=Dialogs.Create("下载更新","正在连接更新服务器…",win);
        var bar=(System.Windows.Controls.ProgressBar)dialog.FindName("Progress");
        bar.Visibility=Visibility.Visible;
        var cancelButton=(System.Windows.Controls.Button)dialog.FindName("Accept");
        cancelButton.Content="取消下载";
        cancelButton.Click+=delegate{dialog.Close();};
        using(var cancel=new CancellationTokenSource()){
            dialog.Closed+=delegate{cancel.Cancel();};
            IProgress<int> progress=new Progress<int>(p=>{
                bar.IsIndeterminate=false;bar.Value=p;
                updateItem.Header="正在下载更新 "+p+"%";
                ((System.Windows.Controls.TextBox)dialog.FindName("Message")).Text=updateItem.Header.ToString();
            });
            dialog.Show();
            try{
                string dir=await Task.Run(()=>release.Download(progress.Report,cancel.Token));
                if(!cancel.IsCancellationRequested)return dir;
                SearchUpdate.Cleanup(dir);
                return null;
            }catch(Exception){
                if(!cancel.IsCancellationRequested)throw;
                return null;
            }finally{if(dialog.IsVisible)dialog.Close();}
        }
    }
    async void CheckUpdate(bool manual){
        if(updating || exiting || closed)return;
        string dir=null;
        int step=1;
        updating=true;
        updateItem.IsEnabled=false;
        updateItem.Header="正在检查更新…";
        try{
            if(!SearchUpdate.Enabled)throw new InvalidOperationException("此版本未配置 GitHub 更新仓库。");
            if(!manual){
                long last=Convert.ToInt64(Registry.GetValue(UpdateKey,"LastCheck",0L));
                long elapsed=DateTime.UtcNow.Ticks-last;
                if(!AutoUpdate || (elapsed>=0 && elapsed<TimeSpan.TicksPerDay))return;
            }
            var release=await Task.Run(()=>SearchUpdate.Check());
            if(exiting || closed)return;
            Registry.SetValue(UpdateKey,"LastCheck",DateTime.UtcNow.Ticks,RegistryValueKind.QWord);
            if(release==null){
                if(manual)Dialogs.Info("当前已是最新版本 v"+SearchUpdate.Current.ToString(3),"ZZ Search");
                return;
            }
            if(!manual){
                updateIcon.ShowBalloonTip(10000,"ZZ Search v"+release.version,"发现新版本，点击查看更新内容。",Forms.ToolTipIcon.Info);
                return;
            }
            string title="ZZ Search  v"+SearchUpdate.Current.ToString(3)+" → v"+release.version;
            string prompt=String.Join("\n",release.changelog)+"\n\n下载 "+(release.size/1048576.0).ToString("F1")+" MB 并重启？"+
                "\n仅更新当前单文件程序，已安装的后台服务保持不变。";
            if(!Dialogs.Confirm(prompt,title,"下载并重启",win))return;
            if(converter!=null || spaceWindow!=null)throw new InvalidOperationException("请先完成任务并关闭格式转换和空间分析窗口。");
            step=2;
            dir=await DownloadUpdate(release);
            if(dir==null || exiting || closed)return;
            if(converter!=null || spaceWindow!=null)throw new InvalidOperationException("请关闭格式转换和空间分析窗口后重试。");
            step=3;
            SearchUpdate.Install(dir);
            dir=null;
            ExitSearch();
        }catch(Exception ex){
            LocalDiagnostics.Error(DiagnosticEvent.Update,ex,step);
            if(manual && !closed)Dialogs.Info(ex.Message,"ZZ Search 更新",win);
        }finally{
            if(dir!=null)SearchUpdate.Cleanup(dir);
            updating=false;
            if(!closed){updateItem.IsEnabled=true;updateItem.Header="检查更新…";}
        }
    }
}
#endif
