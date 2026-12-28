using System;
using System.Collections.Generic;
using System.Collections.Specialized;
using System.ComponentModel;
using System.IO;
using System.Linq;
using System.Runtime.InteropServices;
using System.Text.RegularExpressions;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Interop;

// 菜单、命令与确认由窗口负责，仅把具体文件操作交给当前用户的 Windows 文件接口。
static class FileActions {
    static readonly string[] operations={"Open","Folder","OpenWith","Properties","Rename","Recycle","Paste","Copy","CopyName","CopyFiles","Cut"};
    internal static void Report(string action,Exception error){
        LocalDiagnostics.Error(DiagnosticEvent.FileAction,error,Array.IndexOf(operations,action)+1);
    }
    const string Effect="Preferred DropEffect";
    internal static DataObject FileList(string[] paths,bool cut){
        var files=new StringCollection();
        files.AddRange(paths);
        var data=new DataObject();
        data.SetFileDropList(files);
        data.SetData(Effect,new MemoryStream(BitConverter.GetBytes(cut?2:1)));
        return data;
    }
    internal static bool IsCut(IDataObject data){
        var effect=data.GetData(Effect,false) as MemoryStream;
        return effect!=null && effect.Length==4 && BitConverter.ToInt32(effect.ToArray(),0)==2;
    }
    static string Local(string path){
        string full=Locations.Local(path);
        if(full==null || full.Length<=3 || !String.Equals(full,path,StringComparison.OrdinalIgnoreCase))
            throw new IOException("仅支持本机磁盘上的普通文件或文件夹，请检查路径。");
        return full;
    }
    internal static FileSystemInfo Inspect(string path){
        var attr=File.GetAttributes(Local(path));
        return (attr&FileAttributes.Directory)!=0?(FileSystemInfo)new DirectoryInfo(path):new FileInfo(path);
    }
    [DllImport("shell32.dll",CharSet=CharSet.Unicode,ExactSpelling=true)]
    static extern bool SHObjectProperties(IntPtr owner,uint type,string path,string page);
    internal static void ShowProperties(Window owner,string path){
        const uint SHOP_FILEPATH=2;
        var target=Inspect(path);
        if(!SHObjectProperties(new WindowInteropHelper(owner).Handle,SHOP_FILEPATH,target.FullName,null))
            throw new IOException("无法打开 Windows 属性窗口，请检查项目是否仍可访问。");
    }
    [DllImport("kernel32.dll",CharSet=CharSet.Unicode,SetLastError=true)]
    static extern bool MoveFile(string existing,string target);
    internal static string Rename(string path,string name){
        if(String.IsNullOrWhiteSpace(name) || name.EndsWith(".") || name.EndsWith(" ") ||
            name.IndexOfAny(Path.GetInvalidFileNameChars())>=0 || name.Length>255 ||
            Regex.IsMatch(name,@"^(CON|PRN|AUX|NUL|CONIN\$|CONOUT\$|COM[0-9¹²³]|LPT[0-9¹²³]) *(?:\.|$)",RegexOptions.IgnoreCase|RegexOptions.CultureInvariant))
            throw new IOException("名称无效。请避开保留名、特殊字符以及结尾的句点和空格。");
        string target=Path.Combine(Path.GetDirectoryName(Local(path)),name);
        // 直接移动，避免先检查再覆盖时的竞争，也允许只改变大小写。
        if(target!=path && !MoveFile(path,target))throw new Win32Exception();
        return target;
    }
    internal static bool RenameDialog(Window owner,string path){
        string name=Path.GetFileName(path);
        var original=Inspect(path);
        var stamp=original.CreationTimeUtc;
        var dialog=Dialogs.Create("重命名",Path.GetDirectoryName(path),owner);
        var input=(TextBox)dialog.FindName("Input");
        input.Visibility=Visibility.Visible;
        input.Text=name;
        Service.EditMenu(dialog,input);
        var accept=(Button)dialog.FindName("Accept");
        accept.Content="重命名";accept.IsDefault=true;
        ((Button)dialog.FindName("Cancel")).Visibility=Visibility.Visible;
        dialog.Loaded+=delegate{
            input.Focus();
            int dot=name.LastIndexOf('.');
            input.Select(0,original is FileInfo && dot>0?dot:name.Length);
        };
        accept.Click+=delegate{
            try{
                if(original is FileInfo && !String.Equals(Path.GetExtension(input.Text),Path.GetExtension(name),StringComparison.OrdinalIgnoreCase) &&
                    !Dialogs.Confirm("更改扩展名可能导致原来的应用无法打开该文件。\n\n"+name+" → "+input.Text,"更改扩展名","仍要更改",dialog))return;
                var now=Inspect(path);
                if(now.GetType()!=original.GetType() || now.CreationTimeUtc!=stamp)throw new IOException("项目已变更，请刷新。");
                dialog.DialogResult=Rename(path,input.Text)!=path;
            }catch(Exception e){
                Report("Rename",e);
                var error=(TextBlock)dialog.FindName("Error");
                error.Text=e.Message;error.Visibility=Visibility.Visible;
                input.Focus();
            }
        };
        return dialog.ShowDialog()==true;
    }

    [StructLayout(LayoutKind.Sequential,CharSet=CharSet.Unicode)]
    struct OpenAs { public string file,kind; public uint flags; }
    [DllImport("shell32.dll")] static extern int SHOpenWithDialog(IntPtr owner,ref OpenAs info);
    internal static void OpenWith(Window owner,string path){
        if(!(Inspect(path) is FileInfo))throw new IOException("请选择一个文件。");
        var info=new OpenAs{file=path,flags=4};
        int hr=SHOpenWithDialog(new WindowInteropHelper(owner).Handle,ref info);
        if(hr!=unchecked((int)0x800704C7))Marshal.ThrowExceptionForHR(hr);
    }

    // 保留 IFileOperation 的原始方法次序，未使用的方法只占据对应的接口槽位。
    [ComImport,Guid("43826D1E-E718-42EE-BC55-A1E261C37BFE"),InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IShellItem {}
    [ComImport,Guid("947AAB5F-0A5C-4C13-B4D6-4BF7836FC9F8"),InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IFileOperation {
        void Advise();void Unadvise();
        void SetOperationFlags(uint flags);
        void SetProgressMessage();void SetProgressDialog();void SetProperties();
        void SetOwnerWindow(IntPtr owner);
        void ApplyPropertiesToItem();void ApplyPropertiesToItems();void RenameItem();void RenameItems();
        void MoveItem(IShellItem item,IShellItem directory,IntPtr name,IntPtr sink);
        void MoveItems();
        void CopyItem(IShellItem item,IShellItem directory,IntPtr name,IntPtr sink);
        void CopyItems();
        void DeleteItem(IShellItem item,IntPtr sink);
        void DeleteItems();void NewItem();
        void PerformOperations();
        void GetAnyOperationsAborted([MarshalAs(UnmanagedType.Bool)] out bool aborted);
    }
    [DllImport("shell32.dll",CharSet=CharSet.Unicode,PreserveSig=false)]
    static extern void SHCreateItemFromParsingName(string path,IntPtr context,ref Guid iid,out IShellItem item);
    static IShellItem Item(string path){
        var id=typeof(IShellItem).GUID;
        IShellItem item;
        SHCreateItemFromParsingName(path,IntPtr.Zero,ref id,out item);
        return item;
    }
    static void Perform(Window owner,string[] paths,string destination,bool move){
        var type=Type.GetTypeFromCLSID(new Guid("3AD05575-8857-4850-9277-11B85BDB8E09"));
        var op=(IFileOperation)Activator.CreateInstance(type);
        IShellItem directory=null;
        try{
            op.SetOwnerWindow(new WindowInteropHelper(owner).Handle);
            const uint undo=0x20000000,earlyFailure=0x100000,noErrorUI=0x400;
            const uint recycle=0x80000,warnPermanent=0x4000,noConfirmation=0x10,renameCollision=8;
            // 回收操作要求系统保留不可回收时的警告。粘贴在预检后若再次发生重名也不能覆盖。
            op.SetOperationFlags(undo|earlyFailure|noErrorUI|(destination==null?recycle|warnPermanent|noConfirmation:renameCollision));
            if(destination!=null)directory=Item(destination);
            foreach(string path in paths){
                var source=Item(path);
                try{
                    if(directory==null)op.DeleteItem(source,IntPtr.Zero);
                    else if(move)op.MoveItem(source,directory,IntPtr.Zero,IntPtr.Zero);
                    else op.CopyItem(source,directory,IntPtr.Zero,IntPtr.Zero);
                }finally{Marshal.ReleaseComObject(source);}
            }
            op.PerformOperations();
            bool cancelled;
            op.GetAnyOperationsAborted(out cancelled);
            if(cancelled)throw new IOException("操作未全部完成，请刷新并检查文件。");
        }finally{
            if(directory!=null)Marshal.ReleaseComObject(directory);
            Marshal.ReleaseComObject(op);
        }
    }
    internal static bool Recycle(Window owner,string path){
        var original=Inspect(path);
        if(new DriveInfo(path.Substring(0,1)).DriveType!=DriveType.Fixed ||
            (original.Attributes&(FileAttributes.ReparsePoint|FileAttributes.System))!=0)
            throw new IOException("仅支持将本机固定磁盘上的非系统文件或普通目录移入回收站。");
        var stamp=original.CreationTimeUtc;
        if(!Dialogs.Confirm("将以下"+(original is DirectoryInfo?"文件夹及全部内容":"文件")+"移入回收站？\n\n"+path,
            "移入回收站","移入回收站",owner))return false;
        var current=Inspect(path);
        if(current.GetType()!=original.GetType() || current.CreationTimeUtc!=stamp ||
            (current.Attributes&(FileAttributes.ReparsePoint|FileAttributes.System))!=0)
            throw new IOException("项目已变更，请刷新后再操作。");
        Perform(owner,new[]{path},null,false);
        return true;
    }
    internal static void CheckPaste(string[] paths,string destination){
        if(paths==null || paths.Length==0)throw new IOException("请先复制或剪切文件。");
        if(!(Inspect(destination) is DirectoryInfo))throw new IOException("请选择目标文件夹。");
        var targets=new HashSet<string>(StringComparer.OrdinalIgnoreCase);
        var selected=new HashSet<string>(paths,StringComparer.OrdinalIgnoreCase);
        foreach(string path in paths){
            var source=Inspect(path);
            if(source is DirectoryInfo && (destination+"\\").StartsWith(path+"\\",StringComparison.OrdinalIgnoreCase))
                throw new IOException("不能将文件夹粘贴到它自己或其子目录中。");
            for(string parent=Path.GetDirectoryName(path);parent!=null;parent=Path.GetDirectoryName(parent))
                if(selected.Contains(parent))throw new IOException("同时选择了父目录和其中的项目，请只选择父目录。");
            string target=Path.Combine(destination,source.Name);
            if(!targets.Add(target) || Directory.Exists(target) || File.Exists(target))
                throw new IOException("存在同名项目，已取消粘贴："+source.Name);
        }
    }
    internal static bool Paste(Window owner,string destination){
        var data=Clipboard.GetDataObject();
        string[] files=data==null?null:data.GetData(DataFormats.FileDrop,false) as string[];
        CheckPaste(files,destination);
        bool move=IsCut(data);
        if(move){
            string sources=String.Join("\n",files.Take(4))+(files.Length>4?"\n…":"");
            if(!Dialogs.Confirm("将 "+files.Length.ToString("N0")+" 个项目移动到以下文件夹？\n"+destination+"\n\n"+sources,"移动文件","移动",owner))return false;
            CheckPaste(files,destination);
        }
        Perform(owner,files,destination,move);
        return true;
    }
}
