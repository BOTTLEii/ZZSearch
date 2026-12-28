using System;
using System.ComponentModel;
using System.Diagnostics;
using System.IO;
using System.Linq;
using System.Runtime.InteropServices;
using System.Security.AccessControl;
using System.Security.Principal;
using System.ServiceProcess;
using System.Text.RegularExpressions;
using System.Windows;
using Microsoft.Win32;

static partial class Service {
    [DllImport("advapi32",CharSet=CharSet.Unicode,SetLastError=true)]
    static extern IntPtr CreateService(IntPtr manager,string name,string display,uint access,uint type,uint start,uint error,
        string image,string group,IntPtr tag,string dependencies,string account,string password);
    [DllImport("advapi32",SetLastError=true)] static extern bool DeleteService(IntPtr service);

    static readonly string programFiles=Environment.GetFolderPath(Environment.SpecialFolder.ProgramFiles);
    static readonly string serviceRoot=Path.Combine(programFiles,ServiceName);
    static readonly string serviceImage=Path.Combine(serviceRoot,"ZZIndexService.exe");
    static readonly string serviceCache=Path.Combine(serviceRoot,"Cache");
    static readonly string self=typeof(Service).Assembly.Location;
#if ISOLATED_TEST
    const string suffix=".Check";
#else
    const string suffix="";
#endif
    static readonly string fastCache=Path.Combine(programFiles,"ZZSearch.FastCache"+suffix);
    static readonly string scanCache=Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData),"ZZSearch.ScanCache"+suffix);
    internal static bool Exists {
        get{using(var key=Registry.LocalMachine.OpenSubKey(@"SYSTEM\CurrentControlSet\Services\"+ServiceName))return key!=null;}
    }
    internal static bool Running {
        get{
            if(!Exists)return false;
            using(var svc=new ServiceController(ServiceName))return svc.Status==ServiceControllerStatus.Running;
        }
    }
    static void CheckDirectory(string dir){
        if((File.GetAttributes(dir)&(FileAttributes.ReparsePoint|FileAttributes.Directory))!=FileAttributes.Directory)
            throw new IOException("无法确认目录，已停止操作。");
    }
    // 只处理本机固定名称和路径。备份、用户范围配置、子目录及其他服务均保留。
    static void CheckService(){
        using(var key=Registry.LocalMachine.OpenSubKey(@"SYSTEM\CurrentControlSet\Services\"+ServiceName)){
            if(key==null || !String.Equals(key.GetValue("ImagePath") as string,"\""+serviceImage+"\"",StringComparison.OrdinalIgnoreCase))
                throw new IOException("服务路径与本程序不一致，已停止操作。");
        }
        CheckDirectory(serviceRoot);
        CheckDirectory(serviceCache);
        if((File.GetAttributes(serviceImage)&FileAttributes.ReparsePoint)!=0)throw new IOException("服务程序路径无效。");
    }
    static void ClearCache(string dir){
        if(!Directory.Exists(dir))return;
        CheckDirectory(dir);
        foreach(string path in Directory.EnumerateFiles(dir)){
            if(!Regex.IsMatch(Path.GetFileName(path),@"\A[A-Z]\.(idx|scan|warm|([0-9]+\.)?tmp)\z"))continue;
            if((File.GetAttributes(path)&FileAttributes.ReparsePoint)==0)File.Delete(path);
        }
    }
    static void RemoveEmpty(string folder){
        if(Directory.Exists(folder) && !Directory.EnumerateFileSystemEntries(folder).Any())Directory.Delete(folder);
    }
    static void SetRunning(bool start){
        var status=start?ServiceControllerStatus.Running:ServiceControllerStatus.Stopped;
        using(var svc=new ServiceController(ServiceName)){
            if(svc.Status==status)return;
            if(start)svc.Start();else svc.Stop();
            svc.WaitForStatus(status,TimeSpan.FromSeconds(20));
        }
    }
    static void Install(){
        if(Exists || Directory.Exists(serviceRoot))throw new IOException("服务或安装目录已存在，未覆盖任何文件。");
        var acl=new DirectorySecurity();
        acl.SetAccessRuleProtection(true,false);
        foreach(var kind in new[]{WellKnownSidType.LocalSystemSid,WellKnownSidType.BuiltinAdministratorsSid}){
            acl.AddAccessRule(new FileSystemAccessRule(new SecurityIdentifier(kind,null),FileSystemRights.FullControl,
                InheritanceFlags.ContainerInherit|InheritanceFlags.ObjectInherit,PropagationFlags.None,AccessControlType.Allow));
        }
        Directory.CreateDirectory(serviceRoot);
        IntPtr manager=IntPtr.Zero,service=IntPtr.Zero;
        bool wrote=false;
        try{
            Directory.CreateDirectory(serviceCache,acl);
            using(var file=new FileStream(serviceImage,FileMode.CreateNew,FileAccess.Write,FileShare.None)){
                wrote=true;
                WriteIndex(file);
                file.Flush(true);
            }
            manager=OpenSCManager(null,null,3);
            if(manager==IntPtr.Zero)throw new Win32Exception(Marshal.GetLastWin32Error());
            service=CreateService(manager,ServiceName,"ZZ Search File Index"+suffix,0x10000,16,2,1,
                "\""+serviceImage+"\"",null,IntPtr.Zero,null,null,null);
            if(service==IntPtr.Zero)throw new Win32Exception(Marshal.GetLastWin32Error());
            SetRunning(true);
        }catch{
            if(service!=IntPtr.Zero){
                SetRunning(false);
                if(!DeleteService(service))throw new Win32Exception(Marshal.GetLastWin32Error());
            }
            if(wrote)File.Delete(serviceImage);
            RemoveEmpty(serviceCache);
            RemoveEmpty(serviceRoot);
            throw;
        }finally{
            if(service!=IntPtr.Zero)CloseServiceHandle(service);
            if(manager!=IntPtr.Zero)CloseServiceHandle(manager);
        }
    }
    static void RemoveService(){
        IntPtr manager=OpenSCManager(null,null,1),service=IntPtr.Zero;
        try{
            if(manager!=IntPtr.Zero)service=OpenService(manager,ServiceName,0x10000);
            if(service==IntPtr.Zero)throw new IOException("无法打开服务进行卸载。");
            SetRunning(false);
            if(!DeleteService(service))throw new Win32Exception(Marshal.GetLastWin32Error());
        }finally{
            if(service!=IntPtr.Zero)CloseServiceHandle(service);
            if(manager!=IntPtr.Zero)CloseServiceHandle(manager);
        }
        File.Delete(serviceImage);
        ClearCache(serviceCache);
        RemoveEmpty(serviceCache);
        RemoveEmpty(serviceRoot);
    }
    static void AdminAction(string action){
        using(var user=WindowsIdentity.GetCurrent()){
            if(!new WindowsPrincipal(user).IsInRole(WindowsBuiltInRole.Administrator))
                throw new UnauthorizedAccessException("此操作需要管理员授权。");
        }
        if(action=="install"){Install();return;}
        if(action=="fast-cache"){ClearCache(fastCache);RemoveEmpty(fastCache);return;}
        CheckService();
        if(action=="start"){SetRunning(true);return;}
        if(action=="remove"){RemoveService();return;}
        if(action!="service-cache")throw new ArgumentException("未知操作");
        bool started=Running;
        if(started)SetRunning(false);
        try{ClearCache(serviceCache);}finally{if(started)SetRunning(true);}
    }
    static string Describe(string action){
        switch(action){
            case "install":return "安装 "+ServiceName+" 到 "+serviceRoot+"？\n\n服务将由本地系统账户运行，随 Windows 启动，供本机用户共享。";
            case "start":return "启动已安装的 "+ServiceName+" 服务？";
            case "remove":return "卸载 "+ServiceName+" 并清除服务索引？\n\n会影响本机所有使用该服务的客户端。请先关闭其他搜索窗口。自定义设置、备份和被搜索的文件将保留。";
            case "service-cache":return "清除后台服务的索引缓存？\n\n运行中的服务会短暂重启，其他客户端需重新连接。";
            case "fast-cache":return "清除本机极速索引缓存？下次启动将重新建库。";
            default:throw new ArgumentException("未知操作");
        }
    }
    static int ConfirmAdmin(string action){
        if(!Dialogs.Confirm(Describe(action),"ZZ Search","确认执行"))return 2;
        AdminAction(action);
        return 0;
    }
    static bool Authorize(string action){
        using(var process=Process.Start(new ProcessStartInfo(self,"--admin-"+action){
            WorkingDirectory=Environment.SystemDirectory,UseShellExecute=true,Verb="runas"
        })){
            process.WaitForExit();
            if(process.ExitCode!=0 && process.ExitCode!=2)
                LocalDiagnostics.Error(DiagnosticEvent.ManagementExit,null,0,process.ExitCode);
            return process.ExitCode==0;
        }
    }
}
