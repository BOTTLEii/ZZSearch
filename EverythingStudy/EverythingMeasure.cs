using System;
using System.Diagnostics;
using System.Text;
using System.Runtime.InteropServices;
using System.ComponentModel;
using System.Globalization;
using System.Collections.Generic;

// 采用 voidtools SDK 的 QUERY2W。仅创建消息接收句柄，无可见窗口。
public static class EverythingMeasure {
    [StructLayout(LayoutKind.Sequential,CharSet=CharSet.Unicode)]
    struct WC {
        public uint style;
        public Handler proc;
        public int clsExtra, wndExtra;
        public IntPtr instance,icon,cursor,background,menu;
        public string name;
    }
    delegate IntPtr Handler(IntPtr window,uint msg,IntPtr wp,IntPtr lp);
    [StructLayout(LayoutKind.Sequential)]
    struct Data { public IntPtr tag;public int count;public IntPtr data; }
    [StructLayout(LayoutKind.Sequential)]
    struct Msg { public IntPtr hwnd;public uint msg; public IntPtr wp,lp; public uint time;public int x,y,extra; }
    [DllImport("user32",CharSet=CharSet.Unicode)]static extern IntPtr FindWindow(string name,string title);
    [DllImport("user32")]static extern uint GetWindowThreadProcessId(IntPtr hwnd,out int pid);
    [DllImport("user32",CharSet=CharSet.Unicode,SetLastError=true)]static extern ushort RegisterClass(ref WC wc);
    [DllImport("user32",CharSet=CharSet.Unicode)]static extern bool UnregisterClass(string name,IntPtr instance);
    [DllImport("user32",CharSet=CharSet.Unicode,SetLastError=true)]static extern IntPtr CreateWindowEx(int ex,string cls,string name,uint style,int x,int y,int w,int h,IntPtr parent,IntPtr menu,IntPtr instance,IntPtr arg);
    [DllImport("user32")]static extern bool DestroyWindow(IntPtr h);
    [DllImport("user32",CharSet=CharSet.Unicode)]static extern IntPtr DefWindowProc(IntPtr win,uint msg,IntPtr wp,IntPtr lp);
    [DllImport("user32",CharSet=CharSet.Unicode,SetLastError=true)]static extern IntPtr SendMessageTimeout(IntPtr win,uint msg,IntPtr wp,IntPtr lp,uint flags,uint wait,out IntPtr result);
    [DllImport("user32",CharSet=CharSet.Unicode)]static extern bool PeekMessage(out Msg m,IntPtr hwnd,uint min,uint max,uint remove);
    [DllImport("user32")]static extern uint MsgWaitForMultipleObjectsEx(uint n,IntPtr handles,uint wait,uint mask,uint flags);
    [DllImport("kernel32",CharSet=CharSet.Unicode)]static extern IntPtr GetModuleHandle(string name);
    static readonly Handler proc=Receive;
    static IntPtr host,reply;
    static int seq=17700,total,n,flags,bytes,actualSort;
    static long received;
    static byte[] page;
    static HashSet<string> paths;
    static int offset;
    static IntPtr Receive(IntPtr hwnd,uint msg,IntPtr wp,IntPtr lp){
        if(msg==74 && lp!=IntPtr.Zero){
            var data=Marshal.PtrToStructure<Data>(lp);
            if(data.tag==(IntPtr)seq && data.count>=20 && data.data!=IntPtr.Zero){
                received=Stopwatch.GetTimestamp();
                total=Marshal.ReadInt32(data.data,0);
                n=Marshal.ReadInt32(data.data,4);
                flags=Marshal.ReadInt32(data.data,12);
                actualSort=Marshal.ReadInt32(data.data,16);
                bytes=data.count;
                if(paths!=null && bytes<=32*1024*1024){
                    page=new byte[bytes];
                    Marshal.Copy(data.data,page,0,bytes);
                }
                return (IntPtr)1;
            }
        }
        return DefWindowProc(hwnd,msg,wp,lp);
    }
    static int Info(int what,int value=0){
        if(SendMessageTimeout(host,1024,(IntPtr)what,(IntPtr)value,2,2500,out var result)==IntPtr.Zero) throw new Win32Exception();
        return (int)result;
    }
    static string Query(string q,int max,int cycle,int sort=1){
        int request=paths!=null?4:max==0 ? 1 : 0x53;
        page=null;
        var text=Encoding.Unicode.GetBytes(q+"\0");
        var buf=Marshal.AllocHGlobal(28+text.Length);
        var copy=Marshal.AllocHGlobal(Marshal.SizeOf<Data>());
        try{
            int[] header={unchecked((int)reply.ToInt64()),++seq,0,offset,max,request,sort};
            Marshal.Copy(header,0,buf,7);
            Marshal.Copy(text,0,buf+28,text.Length);
            Marshal.StructureToPtr(new Data{tag=(IntPtr)18,count=28+text.Length,data=buf},copy,false);
            received=0;
            long start=Stopwatch.GetTimestamp();
            if(SendMessageTimeout(host,74,reply,copy,2,5000,out var ok)==IntPtr.Zero)throw new Win32Exception();
            if(ok==IntPtr.Zero)throw new Exception("QUERY2W rejected");
            while(received==0){
                PeekMessage(out _,reply,0,0,1);
                if(received!=0)break;
                if(Stopwatch.GetTimestamp()-start>5*Stopwatch.Frequency)throw new TimeoutException();
                MsgWaitForMultipleObjectsEx(0,IntPtr.Zero,200,64,4);
            }
            if(total<offset || n!=Math.Min(max,total-offset) || (flags&request)!=request || bytes<20+n*8)throw new Exception("invalid response n="+n+" total="+total+" flags="+flags);
            if(actualSort!=sort)throw new Exception("Everything 未按指定列排序");
            return FormattableString.Invariant($"{cycle},{q},{max},{total},{n},{bytes},{(received-start)*1000.0/Stopwatch.Frequency:F3}");
        }finally{Marshal.FreeHGlobal(copy);Marshal.FreeHGlobal(buf);}
    }
    // 逐页读取完整路径，在当前进程内比对。日志只输出集合大小。
    public static HashSet<string> Paths(int pid,string word){
        paths=new HashSet<string>(StringComparer.OrdinalIgnoreCase);
        try{
            Measure(pid,0,new[]{word});
            return paths;
        }finally{paths=null;offset=0;page=null;}
    }
    public static string[] Measure(int pid,int rounds,string[] words=null,int sort=1){
        host=FindWindow("EVERYTHING_TASKBAR_NOTIFICATION",null);
        if(host==IntPtr.Zero || GetWindowThreadProcessId(host,out int actual)==0 || actual!=pid)throw new Exception("No matching Everything IPC host");
        string state=$"version={Info(0)}.{Info(1)}.{Info(2)}.{Info(3)} loaded={Info(401)} size={Info(411,1)} modified={Info(411,4)}";
        if(Info(401)==0)throw new Exception(state);
        if(paths==null)Console.Error.WriteLine(state);
        WC wc=new WC{proc=proc,name="ZZCountBench"+Guid.NewGuid().ToString("N"),instance=GetModuleHandle(null)};
        if(RegisterClass(ref wc)==0)throw new Win32Exception();
        var log=new List<string>{"cycle,query,max,total,rows,bytes,ms"};
        try{
            reply=CreateWindowEx(0,wc.name,null,0,0,0,0,0,(IntPtr)(-3),IntPtr.Zero,wc.instance,IntPtr.Zero);
            if(reply==IntPtr.Zero)throw new Win32Exception();
            if(paths!=null){
                int expected=-1;
                do{
                    Query(words[0],4096,0);
                    if(page==null || (expected>=0 && total!=expected))throw new Exception("索引变化或响应过大，请重试");
                    expected=total;
                    for(int i=0;i<n;i++){
                        int pos=BitConverter.ToInt32(page,24+8*i);
                        int len=BitConverter.ToInt32(page,pos);
                        paths.Add(Encoding.Unicode.GetString(page,checked(pos+4),checked(len*2)));
                    }
                    offset+=n;
                }while(offset<total);
                return Array.Empty<string>();
            }
            for(int i=0;i<rounds;i++){
                if(words!=null){
                    foreach(string word in words)log.Add(Query(word,15,i,sort));
                    continue;
                }
                foreach(string term in new[]{"file:5","5","file:52","file:53","file:2026"}){
                    log.Add(Query(term,15,i));
                }
                foreach(string term in new[]{"5","file:5","file:52","file:53","file:2026"})log.Add(Query(term,0,i));
            }
            log.Add(Query("file:",0,-1));
            log.Add(Query("folder:5",0,-1));
        }finally{
            if(reply!=IntPtr.Zero)DestroyWindow(reply);
            UnregisterClass(wc.name,wc.instance);
        }
        return log.ToArray();
    }
}
