using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.IO.Pipes;
using System.Text;
using System.Security.Principal;
using System.Runtime.InteropServices;
using Microsoft.Win32.SafeHandles;

// 直接调用已安装服务的计数和视口接口，不改服务、不清除其他用户的缓存。
public static class ZZMeasure {
    [DllImport("kernel32",CharSet=CharSet.Unicode,SetLastError=true)]
    static extern SafeFileHandle CreateFile(string path,uint access,int share,IntPtr sa,int mode,uint flags,IntPtr template);
    [DllImport("kernel32",SetLastError=true)]
    static extern bool GetFileInformationByHandle(SafeFileHandle file,[Out] uint[] data);
    // 仅复核差集。同样要求能列出父目录并打开子项属性，不读取文件内容或输出路径。
    static string InspectPath(string path){
        if(!Path.IsPathFullyQualified(path) || path.Length<3 || path[1]!=':')return "unsupported";
        string raw=@"\\?\"+path;
        const uint flags=0x02200000;
        using(var dir=CreateFile(Path.GetDirectoryName(raw),1,7,IntPtr.Zero,3,flags,IntPtr.Zero)){
            if(dir.IsInvalid)return "parentError"+Marshal.GetLastWin32Error();
        }
        using var file=CreateFile(raw,0x80,7,IntPtr.Zero,3,flags,IntPtr.Zero);
        if(file.IsInvalid)return "fileError"+Marshal.GetLastWin32Error();
        var info=new uint[13];
        if(!GetFileInformationByHandle(file,info))return "infoError"+Marshal.GetLastWin32Error();
        if((info[0]&16)!=0)return "directory";
        return info[10]>1?"multipleLinks":"singleLink";
    }
    public static Dictionary<string,int> InspectOnly(HashSet<string> source,HashSet<string> other){
        var counts=new Dictionary<string,int>();
        foreach(var path in source){
            if(other.Contains(path))continue;
            string category=InspectPath(path);
            counts.TryGetValue(category,out int n);
            counts[category]=n+1;
        }
        return counts;
    }
    [DllImport("kernel32",SetLastError=true)]static extern bool GetNamedPipeServerProcessId(SafePipeHandle h,out int pid);
    static int server;
    static string session;
    static int version;
    static byte[] Call(int op,string args){
        using var p=new NamedPipeClientStream(".","ZZSearchIndex.v1",(PipeAccessRights)0x12008b,
            PipeOptions.None,TokenImpersonationLevel.Impersonation,HandleInheritability.None);
        p.Connect(5000);
        if(!GetNamedPipeServerProcessId(p.SafePipeHandle,out var pid) || pid!=server)throw new Exception("Unexpected service PID");
        var w=new BinaryWriter(p);var r=new BinaryReader(p);
        var q=Encoding.UTF8.GetBytes(session+"\n"+version+"\n"+args);
        w.Write(q.Length+1);w.Write((byte)op);w.Write(q);w.Flush();
        int len=r.ReadInt32();
        if(len<1||len>8388608)throw new InvalidDataException();
        var code=r.ReadByte();var data=r.ReadBytes(len-1);
        if(data.Length!=len-1)throw new EndOfStreamException();
        w.Write(1);w.Write((byte)107);w.Flush();
        if(code!=0)throw new IOException(Encoding.UTF8.GetString(data));
        return data;
    }
    static int[] Count(int op,string args){
        var s=Encoding.ASCII.GetString(Call(op,args));
        return Array.ConvertAll(s.Trim('[',']').Split(','),int.Parse);
    }
    public static IEnumerable<string> Pages(int service,string word,bool reuse=false){
        server=service;
        if(!reuse || session==null)session=Guid.NewGuid().ToString("N");
        version++;
        var step=Count(5,"0\n"+word);
        while(step[1]==0)step=Count(6,"");
        for(int i=0;i<step[0];i+=64)
            yield return Encoding.UTF8.GetString(Call(7,i+"\n64"));
    }
    static string Query(int turn,string word,bool refresh=false,string order=null){
        version++;
        var sw=Stopwatch.StartNew();
        var step=Count(5,(refresh?"1\n":"0\n")+word);
        double partial=sw.Elapsed.TotalMilliseconds;
        int checks=step[2],batches=1;
        while((order!=null || step[0]<15) && step[1]==0){
            step=Count(6,"");
            checks+=step[2];
            batches++;
        }
        // 对齐列排序时先完成计数，只取一次排好的首屏，避免把预览耗时当作完整耗时。
        double counted=sw.Elapsed.TotalMilliseconds;
        if(order!=null && step[0]>1 && Encoding.ASCII.GetString(Call(8,order))!="true")
            throw new InvalidDataException("Sort failed");
        var bytes=Call(7,"0\n15");
        double first=sw.Elapsed.TotalMilliseconds;
        int expected=Math.Min(step[0],15);
        if(bytes.Length<2 || bytes[0]!=91 || bytes[bytes.Length-1]!=93 ||
           (expected==0 ? bytes.Length!=2 : bytes.Length<expected*10 || bytes[1]!=91))
            throw new InvalidDataException("Invalid viewport response");
        while(step[1]==0){
            step=Count(6,"");
            checks+=step[2];
            batches++;
        }
        double final=order!=null?counted:batches==1?partial:sw.Elapsed.TotalMilliseconds;
        return FormattableString.Invariant($"{turn},{word},{step[0]},{checks},{batches},{partial:F3},{first:F3},{final:F3},{Math.Max(first,final):F3}");
    }
    public static string[] Measure(int service,int rounds,string[] words=null,bool refresh=false,string order=null){
        server=service;
        session=Guid.NewGuid().ToString("N");
        // 只用无匹配的字符串完成运行时预热，不提前核验任何测试命中。
        Count(5,"0\nZZUnmatched"+session);
        var log=new List<string>{"cycle,query,total,checked,batches,initial_ms,first15_ms,count_ms,both_ms"};
        for(int i=0;i<rounds;i++)foreach(string term in words??new[]{"5","52","53","2026"})log.Add(Query(i,term,refresh,order));
        return log.ToArray();
    }
    // 轮换列头，每轮分别测已有结果重排和取回首屏的时间，不输出文件路径。
    public static string[] MeasureColumns(int service,int rounds,string word){
        server=service;
        session=Guid.NewGuid().ToString("N");
        var row=Query(0,word);
        var log=new List<string>{"cycle,query,count,field,sort_ms,first15_ms"};
        for(int cycle=0;cycle<rounds;cycle++){
            foreach(string field in new[]{"Date","Bytes"}){
                var timer=Stopwatch.StartNew();
                var command=field=="Date"?"Date\ndesc":"Bytes\nasc";
                if(Encoding.ASCII.GetString(Call(8,command))!="true")throw new InvalidDataException("Sort failed");
                double sorted=timer.Elapsed.TotalMilliseconds;
                var bytes=Call(7,"0\n15");
                if(bytes.Length<2 || bytes[0]!=91)throw new InvalidDataException("Invalid viewport response");
                log.Add(FormattableString.Invariant($"{cycle},{word},{row.Split(',')[2]},{field},{sorted:F3},{timer.Elapsed.TotalMilliseconds:F3}"));
            }
        }
        return log.ToArray();
    }
    // 两版均在同一组宽查询后排序，记录进程自启动以来的工作集峰值。
    public static string MeasureSort(int service){
        server=service;
        session=Guid.NewGuid().ToString("N");
        var row=Query(0,"file:a");
        using var process=Process.GetProcessById(service);
        var before=process.WorkingSet64;
        var peakBefore=process.PeakWorkingSet64;
        var timer=Stopwatch.StartNew();
        if(Encoding.ASCII.GetString(Call(8,"Bytes\nasc"))!="true")throw new InvalidDataException("Sort failed");
        timer.Stop();
        process.Refresh();
        return FormattableString.Invariant($"{row} sort_ms={timer.Elapsed.TotalMilliseconds:F2} beforeMiB={before/1048576.0:F2} afterMiB={process.WorkingSet64/1048576.0:F2} peakBeforeMiB={peakBefore/1048576.0:F2} peakMiB={process.PeakWorkingSet64/1048576.0:F2}");
    }
    // 在完成权限准备后执行，区分持有结果时的工作集与合并时的进程峰值。
    public static string[] MeasureWide(int service,int rounds){
        server=service;
        session=Guid.NewGuid().ToString("N");
        var log=new List<string>{"cycle,query,total,checked,batches,initial_ms,first15_ms,count_ms,both_ms,wsMiB,peakMiB"};
        using var process=Process.GetProcessById(service);
        for(int i=0;i<rounds;i++){
            foreach(string term in new[]{"5","52","a","txt","dll","EXE",".","5"}){
                var item=Query(i,term);
                process.Refresh();
                log.Add(FormattableString.Invariant($"{item},{process.WorkingSet64/1048576.0:F2},{process.PeakWorkingSet64/1048576.0:F2}"));
            }
        }
        return log.ToArray();
    }
}
