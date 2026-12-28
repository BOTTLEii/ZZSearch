using System;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Input;

static class Dialogs {
    internal static Window Create(string title,string message,Window owner=null){
        var app=Application.Current;
        if(owner==null && app!=null)owner=app.MainWindow;
        var dialog=Service.LoadWindow("Dialog.xaml");
        // 安装、更新助手也能在搜索窗口创建之前独立显示提示。
        var theme=owner??Service.LoadWindow("Search.xaml");
        if(owner==null){
            bool dark=false;
            try{
                using(var key=Microsoft.Win32.Registry.CurrentUser.OpenSubKey(Service.Preferences))
                    dark=key!=null && Equals(key.GetValue("DarkMode"),1);
            }catch(Exception e){System.Diagnostics.Trace.TraceWarning("无法读取窗口主题："+e.Message);}
            Service.ApplyPalette(theme,dark);
        }
        dialog.Resources.MergedDictionaries.Add(theme.Resources);
        if(owner==null)theme.Close();
        if(owner!=null && owner.IsVisible && owner.WindowState!=WindowState.Minimized){
            dialog.Owner=owner;
            dialog.ShowInTaskbar=false;
            dialog.WindowStartupLocation=WindowStartupLocation.CenterOwner;
        }
        dialog.Title=title;
        var area=SystemParameters.WorkArea;
        dialog.MaxWidth=Math.Max(240,area.Width-20);
        var body=(TextBox)dialog.FindName("Message");
        body.Text=message;
        body.MaxHeight=Math.Max(64,Math.Min(280,area.Height-260));
        Service.EditMenu(dialog,body);
        ((Border)dialog.FindName("Caption")).MouseLeftButtonDown+=(s,e)=>{
            if(e.LeftButton==MouseButtonState.Pressed)dialog.DragMove();
        };
        foreach(string name in new[]{"Cancel","CloseDialog"})
            ((Button)dialog.FindName(name)).Click+=delegate{dialog.Close();};
        dialog.PreviewKeyDown+=(s,e)=>{if(e.Key==Key.Escape){e.Handled=true;dialog.Close();}};
        return dialog;
    }
    internal static void Info(string message,string title,Window owner=null){
        // 索引进程退出后或主界面自身加载失败时，仍须能报告启动错误。
        try{
            var dialog=Create(title,message,owner);
            var ok=(Button)dialog.FindName("Accept");
            ok.IsDefault=true;
            ok.Click+=delegate{dialog.Close();};
            dialog.Loaded+=delegate{ok.Focus();};
            dialog.ShowDialog();
        }catch(Exception error){
            System.Diagnostics.Trace.TraceWarning("提示窗口不可用："+error.Message);
            MessageBox.Show(message,title);
        }
    }
    internal static bool Confirm(string message,string title,string action,Window owner=null){
        var dialog=Create(title,message,owner);
        var accept=(Button)dialog.FindName("Accept");
        accept.Content=action;
        accept.Click+=delegate{dialog.DialogResult=true;};
        var cancel=(Button)dialog.FindName("Cancel");
        cancel.Visibility=Visibility.Visible;
        cancel.IsDefault=true;
        dialog.Loaded+=delegate{cancel.Focus();};
        return dialog.ShowDialog()==true;
    }
}
