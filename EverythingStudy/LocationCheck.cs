using System;
using System.IO;
using System.Linq;
using System.Text;

static class LocationCheck {
    static void Check(bool ok,string step){
        if(!ok)throw new Exception(step);
    }
    static void Main(){
        string root=Path.Combine(Environment.CurrentDirectory,"LocationCheck-"+Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(root);
        Func<string,string> make=name=>Directory.CreateDirectory(Path.Combine(root,name)).FullName;
        Action<string,string> config=(name,text)=>File.WriteAllText(Path.Combine(make(Path.GetDirectoryName(name)),Path.GetFileName(name)),text,new UTF8Encoding(false));
        Func<string,string> json=path=>"\""+path.Replace("\\","\\\\")+"\"";
        try{
            string docs=make("文档"),downloads=make("系统下载");
            Func<Locations> detect=()=>Locations.Detect(docs,root,root,root,downloads,null);
            string old=make(@"文档\WeChat Files\示例\FileStorage\File");
            string qq=make(@"文档\Tencent Files\10001\FileRecv");
            make(@"文档\Tencent Files\Test\FileRecv");
            make(@"文档\WeChat Files\示例\FileStorage\Cache");
            var initial=detect();
            Check(initial.Paths[Locations.WeChat].Single()==old && initial.Paths[Locations.QQ].Single()==qq &&
                initial.Paths[Locations.Browser].Single()==downloads,"默认目录或误匹配");
            string file=make(@"迁移 A\xwechat_files\one\msg\file"),video=make(@"迁移 A\xwechat_files\two\msg\video");
            string moved=make(@"迁移 B\WeChat Files\别名\FileStorage\File");
            config(@"Tencent\xwechat\config\0123456789abcdef0123456789abcdef.ini",make("迁移 A"));
            config(@"Tencent\WeChat\All Users\config\3ebffe94.ini",make(@"迁移 B\WeChat Files"));
            make(@"文档\xwechat_files\old\msg\file");
            make(@"迁移 A\xwechat_files\one\msg\attach");
            string nt=make(@"QQ 文件\12345\nt_qq\nt_data\File");
            config(@"Tencent\QQ\UserDataInfo.ini","[UserDataSet]\r\nUserDataSavePathType=1\r\nUserDataSavePath="+make("QQ 文件"));
            string chrome=make("Chrome 下载"),firefox=make("Firefox 下载");
            string prefs="{\"other\":{\"default_directory\":\"bad\"},\"download\":{\"default_directory\":"+json(chrome)+"}}";
            config(@"Google\Chrome\User Data\Default\Preferences",prefs);
            config(@"Google\Chrome\User Data\Profile 1\Preferences",prefs);
            config(@"Microsoft\Edge\User Data\Default\Preferences","{}");
            config(@"Mozilla\Firefox\Profiles\test\prefs.js","user_pref(\"browser.download.folderList\", 2);\r\nuser_pref(\"browser.download.dir\", "+json(firefox)+");");
            var custom=detect();
            Check(custom.Paths[Locations.WeChat].OrderBy(x=>x).SequenceEqual(new[]{file,video,moved}.OrderBy(x=>x)),"微信迁移及多账号");
            Check(custom.Paths[Locations.QQ].Single()==nt,"QQ 自定义路径");
            Check(custom.Paths[Locations.Browser].OrderBy(x=>x).SequenceEqual(new[]{downloads,chrome,firefox}.OrderBy(x=>x)),"浏览器多配置及去重");
            Check(custom.Incomplete.Count==0,"有效配置");
            config(@"Microsoft\Edge\User Data\Default\Preferences","{");
            config(@"Tencent\QQ\UserDataInfo.ini","UserDataSavePath="+Path.Combine(root,"不存在"));
            var missing=detect();
            Check(missing.Incomplete.Contains(Locations.Browser) && missing.Paths[Locations.Browser].Count==2 &&
                missing.Paths[Locations.QQ].Count==0 && missing.Incomplete.Contains(Locations.QQ),"损坏配置或过期目录");
            config(@"Microsoft\Edge\User Data\Default\Preferences","{\"download\":{\"default_directory\":"+json(Path.GetPathRoot(root))+"}}");
            var drive=detect();
            Check(drive.Incomplete.Contains(Locations.Browser) && drive.Paths[Locations.Browser].Count==2,"下载目录不能退回整盘");
            config(@"Tencent\WeChat\All Users\config\3ebffe94.ini",new string('x',8193));
            var broken=detect();
            Check(broken.Incomplete.Contains(Locations.WeChat) && broken.Paths[Locations.WeChat].Count==2 &&
                broken.Paths[Locations.Browser].Count==2,"单项异常不能影响其他版本和软件");
            foreach(string path in new[]{"X:","relative",@"\\server\share",@"\\?\C:\dir",@"D:\*.zip","C:\\dir\n"})
                Check(Locations.Local(path)==null,"非本地或非法路径");
            Check(Locations.Local(docs+@"\..\文档\")==docs,"路径规范化");
            Console.WriteLine("位置识别样本通过");
        }finally{Directory.Delete(root,true);}
        // 真实配置只汇总数量，不记录账号名、个人路径和配置内容。
        var actual=Locations.Detect();
        foreach(string app in Locations.Apps){
            Check(actual.Paths[app].All(Directory.Exists),"失效路径");
            Console.WriteLine("{0} directories={1} incomplete={2}",app,actual.Paths[app].Count,actual.Incomplete.Contains(app));
        }
    }
}
