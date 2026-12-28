using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Runtime.InteropServices;
using System.Runtime.Serialization;
using System.Runtime.Serialization.Json;
using System.Text;
using System.Text.RegularExpressions;

// 只在窗口进程以当前用户身份解析软件配置。服务只接收已选中的本地目录。
sealed class Locations {
    public const string WeChat="微信", QQ="QQ", Browser="下载";
    public static readonly string[] Apps={WeChat,QQ,Browser};
    public readonly Dictionary<string,List<string>> Paths=Apps.ToDictionary(x=>x,x=>new List<string>());
    public readonly HashSet<string> Incomplete=new HashSet<string>();

    public static string Local(string path){
        if(String.IsNullOrWhiteSpace(path))return null;
        path=path.Replace('/','\\');
        if(!Regex.IsMatch(path,@"^[a-zA-Z]:\\") || path.IndexOfAny(Path.GetInvalidPathChars())>=0 ||
            path.IndexOfAny(new[]{'*','?',':'},2)>=0)return null;
        try{
            string full=Path.GetFullPath(path);
            if(new DriveInfo(full.Substring(0,1)).DriveType==DriveType.Network)return null;
            return full.Length==3?full:full.TrimEnd('\\');
        }catch(Exception e){
            if(!Expected(e))throw;
            return null;
        }
    }
    static bool Expected(Exception e){
        return e is IOException || e is InvalidDataException || e is UnauthorizedAccessException || e is ArgumentException ||
            e is NotSupportedException || e is System.Security.SecurityException ||
            e is SerializationException || e is System.Xml.XmlException;
    }
    void TryRead(string app,Action action){
        try{action();}
        catch(Exception e){
            if(!Expected(e))throw;
            Incomplete.Add(app);
        }
    }
    void Add(string app,string path){
        string full=Local(path);
        if(full!=null && full.Length>3 && Directory.Exists(full) && !Paths[app].Contains(full,StringComparer.OrdinalIgnoreCase))
            Paths[app].Add(full);
    }
    static string ReadConfig(string file,int limit){
        using(var stream=new FileStream(file,FileMode.Open,FileAccess.Read,FileShare.ReadWrite|FileShare.Delete)){
            if(stream.Length>limit)throw new InvalidDataException("配置文件过大");
            byte[] data=new byte[stream.Length];
            int n=0;
            while(n<data.Length){
                int read=stream.Read(data,n,data.Length-n);
                if(read==0)throw new EndOfStreamException();
                n+=read;
            }
            // 旧版 QQ 配置可能按系统代码页保存，微信和浏览器通常使用 UTF-8。
            using(var reader=new StreamReader(new MemoryStream(data),new UTF8Encoding(false,true),true)){
                try{return reader.ReadToEnd().Trim().TrimEnd('\0');}
                catch(DecoderFallbackException){return Encoding.Default.GetString(data).Trim().TrimEnd('\0');}
            }
        }
    }
    static string Child(string root,string name){
        return String.IsNullOrEmpty(root)?null:Path.Combine(root,name);
    }
    void Accounts(string app,string configured,string docs,string name,params string[] folders){
        bool useDefault=String.IsNullOrEmpty(configured) || configured=="MyDocument:";
        string root=Local(useDefault?docs:configured);
        if(root==null){Incomplete.Add(app);return;}
        // 配置可能指向数据目录本身，也可能指向其父目录。只认账号下的接收目录。
        string named=Path.Combine(root,name);
        if(useDefault || root.Length==3 || Directory.Exists(named))root=named;
        if(!Directory.Exists(root)){if(!useDefault)Incomplete.Add(app);return;}
        foreach(string account in Directory.EnumerateDirectories(root)){
            if(app==QQ && !Regex.IsMatch(Path.GetFileName(account),@"^[0-9]+$"))continue;
            foreach(string folder in folders)Add(app,Path.Combine(account,folder));
        }
    }
    void Messaging(string docs,string roaming,string shared,string oldPath){
        TryRead(WeChat,delegate{
            string file=Child(roaming,@"Tencent\WeChat\All Users\config\3ebffe94.ini");
            string path=File.Exists(file)?ReadConfig(file,8192):oldPath;
            Accounts(WeChat,path,docs,"WeChat Files",@"FileStorage\File",@"FileStorage\Video");
        });
        TryRead(WeChat,delegate{
            string dir=Child(roaming,@"Tencent\xwechat\config");
            bool configured=false;
            if(Directory.Exists(dir))foreach(string file in Directory.EnumerateFiles(dir,"*.ini")){
                if(!Regex.IsMatch(Path.GetFileNameWithoutExtension(file),"^[0-9a-fA-F]{32}$"))continue;
                configured=true;
                TryRead(WeChat,()=>Accounts(WeChat,ReadConfig(file,8192),docs,"xwechat_files",@"msg\file",@"msg\video"));
            }
            if(!configured)Accounts(WeChat,null,docs,"xwechat_files",@"msg\file",@"msg\video");
        });
        TryRead(QQ,delegate{
            string file=Child(shared,@"Tencent\QQ\UserDataInfo.ini"),path=null;
            if(File.Exists(file)){
                var match=Regex.Match(ReadConfig(file,65536),@"(?im)^\s*UserDataSavePath[ \t]*=([^\r\n]*)");
                if(match.Success)path=match.Groups[1].Value.Trim().Trim('"');
            }
            Accounts(QQ,path,docs,"Tencent Files","FileRecv",@"nt_qq\nt_data\File",@"nt_qq\nt_data\Video");
        });
    }
    [DataContract] sealed class Preferences {
        [DataMember(Name="download")] public Download Download {get;set;}
    }
    [DataContract] sealed class Download {
        [DataMember(Name="default_directory")] public string Directory {get;set;}
    }
    static T Json<T>(string value){
        using(var data=new MemoryStream(Encoding.UTF8.GetBytes(value)))
            return (T)new DataContractJsonSerializer(typeof(T)).ReadObject(data);
    }
    void Browsers(string local,string roaming,string downloads){
        bool found=false;
        Action<string> save=path=>{
            found=true;
            string dir=Local(String.IsNullOrEmpty(path)?downloads:path);
            // 下载位置如果被改成磁盘根目录，不把整盘当作浏览器文件。
            if(dir==null || dir.Length==3 || !Directory.Exists(dir))Incomplete.Add(Browser);
            else Add(Browser,dir);
        };
        foreach(string browser in new[]{@"Google\Chrome",@"Microsoft\Edge"})TryRead(Browser,delegate{
            string root=Child(local,browser+@"\User Data");
            if(!Directory.Exists(root))return;
            foreach(string profile in Directory.EnumerateDirectories(root)){
                if(!Regex.IsMatch(Path.GetFileName(profile),@"^(Default|Profile [0-9]+)$"))continue;
                string file=Path.Combine(profile,"Preferences");
                if(!File.Exists(file))continue;
                TryRead(Browser,delegate{
                    var prefs=Json<Preferences>(ReadConfig(file,8388608));
                    if(prefs==null)throw new InvalidDataException();
                    save(prefs.Download==null?null:prefs.Download.Directory);
                });
            }
        });
        TryRead(Browser,delegate{
            string root=Child(roaming,@"Mozilla\Firefox\Profiles");
            if(!Directory.Exists(root))return;
            foreach(string profile in Directory.EnumerateDirectories(root)){
                string file=Path.Combine(profile,"prefs.js");
                if(!File.Exists(file))continue;
                TryRead(Browser,delegate{
                    string prefs=ReadConfig(file,4194304);
                    var mode=Regex.Match(prefs,@"(?m)^user_pref\(""browser\.download\.folderList"",\s*(\d+)\);");
                    var path=Regex.Match(prefs,@"(?m)^user_pref\(""browser\.download\.dir"",\s*("".*"")\);");
                    if(mode.Groups[1].Value=="0")save(Environment.GetFolderPath(Environment.SpecialFolder.DesktopDirectory));
                    else if(mode.Groups[1].Value=="2"){
                        if(!path.Success)throw new InvalidDataException();
                        save(Json<string>(path.Groups[1].Value));
                    }
                    else save(null);
                });
            }
        });
        if(!found && !Incomplete.Contains(Browser))save(null);
    }
    public static Locations Detect(string docs,string roaming,string shared,string local,string downloads,string oldPath){
        var result=new Locations();
        result.Messaging(docs,roaming,shared,oldPath);
        result.Browsers(local,roaming,downloads);
        return result;
    }
    [DllImport("shell32.dll")] static extern int SHGetKnownFolderPath(ref Guid id,uint flags,IntPtr token,out IntPtr path);
    public static Locations Detect(){
        var id=new Guid("374DE290-123F-4565-9164-39C4925E467B");
        IntPtr path;
        string downloads=null,oldPath=null;
        bool failed=false;
        int hr=SHGetKnownFolderPath(ref id,0x4000,IntPtr.Zero,out path);
        try{if(hr>=0)downloads=Marshal.PtrToStringUni(path);}
        finally{Marshal.FreeCoTaskMem(path);}
        try{oldPath=Microsoft.Win32.Registry.GetValue(@"HKEY_CURRENT_USER\Software\Tencent\WeChat","FileSavePath",null) as string;}
        catch(Exception e){if(!Expected(e))throw;failed=true;}
        var result=Detect(Environment.GetFolderPath(Environment.SpecialFolder.MyDocuments),
            Environment.GetFolderPath(Environment.SpecialFolder.ApplicationData),
            Environment.GetFolderPath(Environment.SpecialFolder.CommonDocuments),
            Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData),downloads,oldPath);
        if(failed)result.Incomplete.Add(WeChat);
        return result;
    }
}
