using System;
using System.Collections;
using System.Collections.Generic;
using System.Globalization;
using System.Linq;
using System.Windows;
using System.Windows.Media;

sealed class SpaceItem {
    public string Full,Name;
    public bool Folder;
    public ulong Bytes;
    public int Files;
    public List<SpaceItem> Children=new List<SpaceItem>();
    public string Label {get{return Name.Length==0?"其他":Name;}}
    static readonly string[] units={"B","KB","MB","GB","TB","PB","EB"};
    string size;
    public string Size {get{return size??(size=Format(Bytes));}}
    internal static string Format(ulong value){
        int u=0;double n=value;
        while(n>=1024 && u<units.Length-1){n/=1024;u++;}
        return n.ToString(u==0?"N0":"0.##")+" "+units[u];
    }
    string detail;
    double share;
    public string Detail {get{
        return detail??(detail=String.Format("{0}   ·   {1:P1}   ·   {2:N0} 个文件    {3}",Size,share,Files,Full??"其他（合并小项或未显示名称的项目）"));
    }}
    int color;
    public Brush Swatch {get{return colors[color];}}
    internal Brush Fill(bool dark,bool alternate){
        if(alternate)return dark?darkFolder:lightFolder;
        return dark?darkFills[color]:fills[color];
    }
    static SolidColorBrush Lighten(Brush brush,double white){
        var c=((SolidColorBrush)brush).Color;
        Func<byte,byte> mix=x=>(byte)Math.Round(x+(255-x)*white);
        var fill=new SolidColorBrush(Color.FromRgb(mix(c.R),mix(c.G),mix(c.B)));
        fill.Freeze();
        return fill;
    }
    static Brush FrozenBrush(string value){
        // 后台容量查询可能先初始化此类型。冻结只读画刷，供界面线程绑定和绘制。
        var brush=(Brush)new BrushConverter().ConvertFromString(value);
        brush.Freeze();
        return brush;
    }
    static readonly Brush[] colors=new[]{"#A4B49A","#A5ADCE","#84B7AB","#D9B77F","#89AEC9","#ADB4B9","#D39C83","#CFC7B9"}
        .Select(FrozenBrush).ToArray();
    // 将白色覆盖层预混到调色板中，避免每个矩形单独建立透明层。
    static readonly Brush[] fills=colors.Select(c=>Lighten(c,.3)).ToArray();
    static readonly Brush lightFolder=Lighten(colors[0],.58);
    static readonly Brush[] darkFills=new[]{"#435D4D","#424D78","#235F60","#79562D","#32577D","#434F62","#76483F","#514E51"}
        .Select(FrozenBrush).ToArray();
    static readonly Brush darkFolder=FrozenBrush("#2C403B");
    static int ColorIndex(string name,bool folder){
        if(folder)return 0;
        if(name.Length==0)return 7;
        int dot=name.LastIndexOf('.');
        switch(dot<0?"":name.Substring(dot).ToLowerInvariant()){
            case ".mp4":case ".mkv":case ".avi":case ".mov":case ".wav":case ".flac":case ".mp3":return 1;
            case ".png":case ".jpg":case ".jpeg":case ".webp":case ".gif":case ".psd":return 2;
            case ".zip":case ".rar":case ".7z":case ".iso":case ".tar":case ".gz":return 3;
            case ".pdf":case ".doc":case ".docx":case ".txt":case ".xls":case ".xlsx":case ".pptx":return 4;
            case ".exe":case ".dll":case ".msi":case ".pdb":return 6;
            default:return 5;
        }
    }
    // 目录总量不变时文件也可能改名或重新分配大小，需逐层核对已排序的图块。
    public bool SameTree(SpaceItem other){
        if(this==other)return true;
        if(Name!=other.Name || Folder!=other.Folder || Bytes!=other.Bytes ||
            Files!=other.Files || Children.Count!=other.Children.Count)return false;
        for(int i=0;i<Children.Count;i++)
            if(!Children[i].SameTree(other.Children[i]))return false;
        return true;
    }
    public static SpaceItem Read(string path,IList data,ulong? scopeBytes=null){
        var root=new SpaceItem{Full=path,Name=path,Folder=true};
        var nodes=new List<SpaceItem>{root};
        foreach(IList row in data){
            int index=Convert.ToInt32(row[0]);
            // 局部展开只接入直接子项，百分比仍相对地址栏中的整个分析范围。
            if(scopeBytes.HasValue && index!=0)continue;
            var parent=nodes[index];
            var item=new SpaceItem{Name=(string)row[1],Folder=(bool)row[2],Bytes=Convert.ToUInt64(row[3]),Files=Convert.ToInt32(row[4])};
            item.color=ColorIndex(item.Name,item.Folder);
            if(item.Name.Length!=0)item.Full=parent.Full.TrimEnd('\\')+"\\"+item.Name;
            parent.Children.Add(item);
            if(parent==root){root.Bytes+=item.Bytes;root.Files+=item.Files;}
            nodes.Add(item);
        }
        ulong total=scopeBytes??root.Bytes;
        foreach(var item in nodes){
            item.Children.Sort((a,b)=>b.Bytes!=a.Bytes?b.Bytes.CompareTo(a.Bytes):String.CompareOrdinal(a.Name,b.Name));
            item.share=total==0?0:(double)item.Bytes/total;
        }
        return root;
    }
}

// 一张图只有一个 WPF 绘制元素，命中测试逆序查找，让内层文件优先响应。
sealed class SpaceMap : FrameworkElement {
    SpaceItem root,selected,hovered;
    // 单独保留展开层，避免把局部查询写回两层快照，干扰自动更新时的比较。
    readonly Dictionary<string,SpaceItem> expanded=new Dictionary<string,SpaceItem>();
    // 鼠标经过、切换选择只改覆盖层，保留底图和文字的绘制指令。
    readonly DrawingVisual outline=new DrawingVisual();
    static readonly DependencyProperty DarkModeProperty=DependencyProperty.Register(
        "DarkMode",typeof(bool),typeof(SpaceMap),new FrameworkPropertyMetadata(false,FrameworkPropertyMetadataOptions.AffectsRender,
            (o,e)=>((SpaceMap)o).labels.Clear()));
    bool DarkMode {get{return (bool)GetValue(DarkModeProperty);}}
    public SpaceMap(){
        AddVisualChild(outline);
        SetResourceReference(DarkModeProperty,"IsDark");
    }
    protected override int VisualChildrenCount {get{return 1;}}
    protected override Visual GetVisualChild(int index){
        if(index!=0)throw new ArgumentOutOfRangeException("index");
        return outline;
    }
    readonly List<KeyValuePair<Rect,SpaceItem>> boxes=new List<KeyValuePair<Rect,SpaceItem>>();
    public void Show(SpaceItem value,List<SpaceItem> details=null){
        root=value;selected=hovered=null;
        expanded.Clear();boxes.Clear();labels.Clear();
        if(details!=null)foreach(var detail in details)expanded.Add(detail.Full,detail);
        InvalidateVisual();
    }
    public bool SameDetails(List<SpaceItem> details){
        if(details==null)return expanded.Count==0;
        if(details.Count!=expanded.Count)return false;
        foreach(var item in details){
            SpaceItem previous;
            if(!expanded.TryGetValue(item.Full,out previous) || !previous.SameTree(item))return false;
        }
        return true;
    }
    public IEnumerable<string> ExpandedPaths {get{return expanded.Keys.OrderBy(x=>x.Length);}}
    public static SpaceItem Find(SpaceItem root,IEnumerable<SpaceItem> details,string path){
        if(root==null || path==null)return null;
        return root.Children.Concat(root.Children.SelectMany(x=>x.Children))
            .Concat(details.SelectMany(x=>x.Children)).FirstOrDefault(x=>x.Full==path);
    }
    public SpaceItem Find(string path){return Find(root,expanded.Values,path);}
    public bool CanExpand(SpaceItem item){
        return item!=null && item.Folder && item.Full!=null && item.Children.Count==0 && !expanded.ContainsKey(item.Full);
    }
    static bool FitsChildren(Rect box){return box.Width>86 && box.Height>78;}
    public bool HasRoom(SpaceItem item){return boxes.Any(pair=>pair.Value==item && FitsChildren(pair.Key));}
    public void Expand(SpaceItem detail){
        expanded.Add(detail.Full,detail);
        InvalidateVisual();
    }
    public void Select(SpaceItem value){if(value!=selected){selected=value;Highlight();}}
    public void Hover(SpaceItem value){if(value!=hovered){hovered=value;Highlight();}}
    void Highlight(){
        using(var dc=outline.RenderOpen()){
            if(selected==null && hovered==null)return;
            foreach(var pair in boxes){
                if(pair.Value==selected)dc.DrawRoundedRectangle(null,DarkMode?darkFocus:focus,pair.Key,5,5);
                else if(pair.Value==hovered)dc.DrawRoundedRectangle(null,DarkMode?darkHover:hover,pair.Key,5,5);
            }
        }
    }
    public SpaceItem At(Point p,bool folderOnly=false){
        for(int i=boxes.Count-1;i>=0;i--)
            if((!folderOnly || boxes[i].Value.Folder) && boxes[i].Key.Contains(p))return boxes[i].Value;
        return null;
    }
    // Squarified Treemaps 按短边分条，加入下一项会使最差长宽比变大时结束当前条。
    static double Worst(double side,double sum,double largest,double smallest){
        double k=side*side/(sum*sum);
        return Math.Max(k*largest,1/(k*smallest));
    }
    internal static void Layout(SpaceItem parent,Rect area,Action<SpaceItem,Rect> draw){
        if(parent.Bytes==0 || area.Width<=0 || area.Height<=0)return;
        var items=parent.Children;
        double scale=area.Width*area.Height/parent.Bytes;
        for(int start=0;start<items.Count && items[start].Bytes!=0;){
            bool column=area.Width>=area.Height;
            double side=Math.Min(area.Width,area.Height);
            if(side<=0)return;
            double largest=items[start].Bytes*scale,sum=largest,worst=Worst(side,sum,largest,largest);
            int end=start+1;
            while(end<items.Count && items[end].Bytes!=0){
                double size=items[end].Bytes*scale;
                double next=Worst(side,sum+size,largest,size);
                if(next>worst)break;
                sum+=size;worst=next;end++;
            }
            double thickness=Math.Min(sum/side,Math.Max(area.Width,area.Height));
            double offset=0;
            for(int i=start;i<end;i++){
                double length=Math.Max(0,i+1==end?side-offset:side*(items[i].Bytes*scale/sum));
                draw(items[i],column?new Rect(area.X,area.Y+offset,thickness,length):new Rect(area.X+offset,area.Y,length,thickness));
                offset+=length;
            }
            if(column){area.X+=thickness;area.Width-=thickness;}
            else{area.Y+=thickness;area.Height-=thickness;}
            start=end;
        }
    }
    static readonly Brush ink=new SolidColorBrush(Color.FromRgb(38,49,49));
    static readonly Pen hover=new Pen(new SolidColorBrush(Color.FromArgb(160,38,83,74)),1.5);
    static readonly Pen focus=new Pen(new SolidColorBrush(Color.FromRgb(38,83,74)),2);
    static readonly Brush darkInk=new SolidColorBrush(Color.FromRgb(244,248,255));
    static readonly Pen darkHover=new Pen(new SolidColorBrush(Color.FromRgb(142,216,255)),1.5);
    static readonly Pen darkFocus=new Pen(new SolidColorBrush(Color.FromRgb(255,210,95)),2);
    static readonly Typeface normal=new Typeface("Microsoft YaHei UI");
    static readonly Typeface strong=new Typeface(normal.FontFamily,FontStyles.Normal,FontWeights.SemiBold,FontStretches.Normal);
    // 同名标签可能同时出现在多个宽度的图块中。每种字号和字重保留少量截断版本，
    // 换图或 DPI 改变时整批释放，避免每帧重复排版。
    sealed class Label {
        public double Width;
        public readonly List<KeyValuePair<double,DrawingGroup>> Drawings=new List<KeyValuePair<double,DrawingGroup>>();
    }
    readonly Dictionary<Tuple<string,double,bool>,Label> labels=new Dictionary<Tuple<string,double,bool>,Label>();
    double dpi;
    void Text(DrawingContext dc,string value,Rect box,double y,double size,bool bold){
        var key=Tuple.Create(value,size,bold);
        double available=box.Width-16;
        Label label;
        if(!labels.TryGetValue(key,out label))labels[key]=label=new Label();
        double limit=label.Width<=available?0:Math.Floor(available/4)*4;
        DrawingGroup drawing=null;
        foreach(var pair in label.Drawings){
            if(pair.Key==limit){drawing=pair.Value;break;}
        }
        if(drawing==null){
            var text=new FormattedText(value,CultureInfo.CurrentCulture,FlowDirection.LeftToRight,bold?strong:normal,size,DarkMode?darkInk:ink,dpi);
            text.MaxLineCount=1;text.Trimming=TextTrimming.CharacterEllipsis;
            if(label.Drawings.Count==0){
                label.Width=text.WidthIncludingTrailingWhitespace;
                if(label.Width>available)limit=Math.Floor(available/4)*4;
            }
            if(limit>0)text.MaxTextWidth=limit;
            drawing=new DrawingGroup();
            using(var content=drawing.Open())content.DrawText(text,new Point());
            drawing.Freeze();
            if(label.Drawings.Count==6)label.Drawings.RemoveAt(0);
            label.Drawings.Add(new KeyValuePair<double,DrawingGroup>(limit,drawing));
        }
        dc.PushTransform(new TranslateTransform(box.X+8,box.Y+y));
        dc.DrawDrawing(drawing);
        dc.Pop();
    }
    void Draw(DrawingContext dc,SpaceItem item,Rect r,int depth){
        bool top=depth==0;
        double gap=top?2:1;
        if(r.Width<=gap*2 || r.Height<=gap*2)return;
        r.Inflate(-gap,-gap);
        boxes.Add(new KeyValuePair<Rect,SpaceItem>(r,item));
        double radius=top?8:4;
        // 相邻目录交替使用两种底色，连续展开时仍能看清每层的标题和边界。
        var fill=item.Fill(DarkMode,item.Folder && depth%2==0);
        dc.DrawRoundedRectangle(fill,null,r,radius,radius);
        if(r.Width>=56 && r.Height>=24){
            SpaceItem content;
            if(!item.Folder || item.Full==null || !expanded.TryGetValue(item.Full,out content))content=item;
            if(content.Children.Count>0 && FitsChildren(r)){
                Text(dc,item.Label+"   "+item.Size,r,5,13,true);
                Layout(content,new Rect(r.X+4,r.Y+28,r.Width-8,r.Height-32),(child,box)=>Draw(dc,child,box,depth+1));
            }else{
                bool two=r.Height>=48;
                Text(dc,item.Label,r,two?7:(r.Height-18)/2,top?14:12,item.Folder);
                if(two)Text(dc,item.Size,r,26,12,false);
            }
        }
    }
    protected override void OnRender(DrawingContext dc){
        double scale=VisualTreeHelper.GetDpi(this).PixelsPerDip;
        if(scale!=dpi){dpi=scale;labels.Clear();}
        boxes.Clear();
        dc.DrawRectangle(Brushes.Transparent,null,new Rect(RenderSize));
        if(root!=null)Layout(root,new Rect(RenderSize),(item,box)=>Draw(dc,item,box,0));
        Highlight();
    }
}
