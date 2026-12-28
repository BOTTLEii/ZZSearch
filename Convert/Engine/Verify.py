"""0.5 独立回读测试，仅测试机需要 Python 扩展包。"""
from pathlib import Path
import csv
import json
from struct import pack, pack_into
import subprocess
import sys
import tempfile
import wave
import zipfile
import gzip
import bz2
import lzma

from PIL import Image
from fontTools.ttLib import TTFont
import av
import docx
import openpyxl
import pillow_heif
import py7zr
import pymupdf
from pptx import Presentation
import xlwt


exe = Path(sys.argv[1] if len(sys.argv) > 1 else "ZZConvert.exe").resolve()
calls = 0


def run(src, target, *args, fail=False):
    global calls
    p = subprocess.run([exe, "--builtin", "--json", "--to", target, "-o", root, src, *args],
                       capture_output=True, timeout=120)
    reply = json.loads(p.stdout)
    assert p.returncode == int(fail), (src, target, reply)
    calls += 1
    if fail:
        assert reply["failed"] == 1
        return
    paths = [Path(x) for x in reply["files"][0]["outputs"]]
    assert all(p.is_file() and p.stat().st_size for p in paths)
    return paths[0] if len(paths) == 1 else paths


def layered_psd():
    # 构造 1×1 RGB 文档，底层红色，顶层蓝色。图层名包含 Windows 路径分隔符。
    def section(data):
        return pack(">I", len(data)) + data

    def layer(name, hidden):
        record = pack(">4iH", 0, 0, 1, 1, 4)
        record += b"".join(pack(">hI", ch, 3) for ch in (-1, 0, 1, 2))
        record += b"8BIMnorm" + bytes([255, 0, 2 if hidden else 0, 0])
        return record + section(bytes(8) + pack(">4p", name))

    header = pack(">4sH6xHIIHHII", b"8BPS", 1, 3, 1, 1, 8, 3, 0, 0)
    records = pack(">h", 2) + layer(b"red", False) + layer(b"b/u", True)
    channels = b"".join(pack(">HB", 0, v) for v in (255, 255, 0, 0, 255, 0, 0, 255))
    psd = root / "图层.psd"
    psd.write_bytes(header + section(section(records + channels) + bytes(4)) + b"\0\0\xff\0\0")
    files = run(psd, "layers")
    assert len(files) == 2 and files[0].parent == files[1].parent and "b_u" in files[0].name
    for f, expected in zip(files, [(0, 0, 255, 255), (255, 0, 0, 255)]):
        with Image.open(f) as img:
            assert img.getpixel((0, 0)) == expected


def pictures():
    layered_psd()
    pillow_heif.register_heif_opener()
    rgb = (228, 114, 58)
    img = Image.new("RGB", (96, 64), rgb)
    for ext in ["dds", "heic", "avif", "tga", "tiff", "gif", "bmp", "png"]:
        p = root / ("甲." + ext)
        img.save(p)
        dest = run(p, "png")
        with Image.open(dest) as f:
            assert f.size == img.size and max(abs(a-b) for a, b in zip(f.convert("RGB").getpixel((32, 32)), rgb)) < 6, ext
    for ext in ["avif", "gif", "tiff", "webp", "ico", "dds", "jpg"]:
        with Image.open(run(p, ext)) as f:
            f.load()
            assert f.width == 96 or ext == "ico", ext
    with pymupdf.open(run(p, "pdf", "--merge", p)) as pdf:
        assert len(pdf) == 2 and pdf[0].get_images()
    svg = root / "图.svgz"
    svg.write_bytes(gzip.compress(b'<svg xmlns="http://www.w3.org/2000/svg" width="12" height="8"/>'))
    assert Image.open(run(svg, "png")).size == (12, 8)
    for ext, target in [("gif", "frames"), ("tiff", "pages")]:
        path = root / ("多张." + ext)
        other = Image.new("RGB", img.size, (11, 88, 123))
        img.save(path, save_all=True, append_images=[other], duration=[80, 120])
        files = run(path, target)
        assert len(files) == 2
        for f, expected in zip(files, [rgb, (11, 88, 123)]):
            with Image.open(f) as frame:
                assert frame.size == img.size and frame.convert("RGB").getpixel((40, 40)) == expected
        if ext == "gif":
            assert "80ms" in files[0].name and "120ms" in files[1].name
            broken = root / "后帧损坏.gif"
            broken.write_bytes(path.read_bytes()[:-10])
            before = set(root.iterdir())
            run(broken, "frames", fail=True)
            assert set(root.iterdir()) == before
    for web in ["woff", "woff2"]:
        path = run(Path("C:/Windows/Fonts/arial.ttf"), web)
        with TTFont(path) as font, TTFont(run(path, "ttf")) as back:
            assert font.getBestCmap() == back.getBestCmap()


def animations():
    src = root / "透明.gif"
    frames = [Image.new("RGBA", (32, 24)) for _ in range(3)]
    colors = ["red", "blue", "green"]
    for i, frame in enumerate(frames):
        frame.paste(colors[i], (i * 8, 0, i * 8 + 8, 8))
    delays = [70, 150, 80]
    frames[0].save(src, save_all=True, append_images=frames[1:], loop=0, disposal=2, duration=delays)
    for target in ["webp", "apng", "gif", "apng", "webp"]:
        src = run(src, target)
        with Image.open(src) as out:
            assert out.n_frames == 3
            for i in range(3):
                out.seek(i)
                out.load()
                assert out.info["duration"] == delays[i], (src, out.info)
                assert out.convert("RGBA").tobytes() == frames[i].tobytes(), (src, i)
        assert len(run(src, "frames")) == 3
        assert Image.open(run(src, "png")).convert("RGBA").tobytes() == frames[0].tobytes()


def mobi():
    hdr=bytearray(104)
    body=b'<html><body><p>Example MOBI text</p></body></html>'
    hdr[:4]=b'Book'
    hdr[60:68]=b'BOOKMOBI'
    pack_into('>H',hdr,76,3)
    rec=bytearray(256)
    pack_into('>HHIHHI',rec,0,1,0,len(body),1,4096,0)
    pack_into('>4sIIIII',rec,16,b'MOBI',232,2,65001,1,6)
    pack_into('>II',rec,84,248,4)
    pack_into('>I',rec,108,2)
    pack_into('>I',rec,168,0xffffffff)
    rec[248:252]=b'Book'
    pack_into('>IIIIII',hdr,78,len(hdr),0,len(hdr)+len(rec),1,len(hdr)+len(rec)+len(body),2)
    (root / "sample.mobi").write_bytes(hdr+rec+body+b'\xe9\x8e\r\n')
    assert "Example MOBI text" in run(root / "sample.mobi", "txt").read_text("utf8")


def pdf_tools():
    global calls
    src = root / "三页.pdf"
    with pymupdf.open() as doc:
        for i in range(3):
            page = doc.new_page(width=420 + i * 10, height=500)
            page.insert_text((45, 80), "Page %d" % (i+1))
            if i == 1:
                page.set_rotation(90)
        doc.save(src)
    deck = Presentation(run(src, "pptx"))
    assert len(deck.slides) == 3 and len(deck.slide_layouts) == 1
    for slide in deck.slides:
        shape = slide.shapes[0]
        assert shape.image.ext == "png" and shape.left >= 0 and shape.top >= 0
        assert shape.left + shape.width <= deck.slide_width
        assert shape.top + shape.height <= deck.slide_height
    parts = run(src, "split")
    assert len(parts) == 3
    merged = run(parts[2], "pdf", "--merge", parts[1], parts[0])
    subset = run(src, "extract", "--pages", "3,1-2")
    batch = subprocess.run([exe, "--builtin", "--json", "--to", "extract", "--pages", "1",
                            "-o", root, src, subset], capture_output=True, check=True, timeout=60)
    calls += 1
    paths = [entry["outputs"][0] for entry in json.loads(batch.stdout)["files"]]
    assert len(paths) == 2
    for path, label in zip(paths, ["Page 1", "Page 3"]):
        with pymupdf.open(path) as pdf:
            assert len(pdf) == 1 and pdf[0].get_text().strip() == label
    for path, expected in [(merged, [3,2,1]), (subset, [3,1,2]), (run(src,"compress"), [1,2,3])]:
        with pymupdf.open(path) as doc:
            assert len(doc) == 3
            for page, i in zip(doc, expected):
                assert page.get_text().strip() == "Page %d" % i
                assert page.rotation == (90 if i == 2 else 0)
    run(src, "extract", "--pages", "1,4", fail=True)
    photo = root / "降采样.png"
    Image.effect_noise((1800, 400), 40).convert("RGB").save(photo)
    full = run(photo,"pdf")
    run(full, "xlsx", fail=True)
    tab = root / "表格.pdf"
    with pymupdf.open() as doc:
        for index in range(2):
            page = doc.new_page()
            for i, row in enumerate([["ID", "Name", "Qty"], ["012", "", "37"], ["013", "Alice", "=1+2"]]):
                for j, value in enumerate(row):
                    if value:
                        page.insert_text((48 + 130 * j, 50 + 25 * i), value)
        doc.save(tab)
    sheet = openpyxl.load_workbook(run(tab, "xlsx")).active
    assert sheet["A2"].value == "012" and sheet["C2"].value == "37"
    assert sheet["C7"].value == "=1+2" and sheet["C7"].data_type == "s"
    smaller = run(full,"shrink","--quality","65")
    assert smaller.stat().st_size < full.stat().st_size
    with pymupdf.open(smaller) as doc:
        assert doc[0].get_images()[0][2] == 1600


def image_streams():
    import random

    src = root / "原始像素.pdf"
    noise = random.Random(17).randbytes(640 * 640 * 3)
    solid = b"\x11\x22\x33" * (640 * 640)
    pixels = [noise, noise[:len(noise)//2] + bytes(len(noise)//2),
              solid, solid[:-1] + b"\x44"]
    with pymupdf.open() as doc:
        images = []
        for data in pixels:
            page = doc.new_page(width=640, height=640)
            image = pymupdf.Pixmap(pymupdf.csRGB, 640, 640, data, False)
            images.append(page.insert_image(page.rect, pixmap=image))
        for i in (2, 0, 1, 2):
            page = doc.new_page(width=640, height=640)
            page.insert_image(page.rect, xref=images[i])
            pixels.append(pixels[i])
        doc.save(src, deflate=False)
    parts = run(src, "split")
    assert len(parts) == len(pixels)
    order = [2, 2, 3, 1, 0]
    merged = run(parts[order[0]], "pdf", "--merge", *(parts[i] for i in order[1:]))
    extracted = run(src, "extract", "--pages", "8,7,6,5,4,3,2,1")
    checks = [(src, pixels), (merged, [pixels[i] for i in order]), (extracted, pixels[::-1])]
    checks.extend((path, [data]) for path, data in zip(parts, pixels))
    for path, expected in checks:
        with pymupdf.open(path) as doc:
            assert len(doc) == len(expected)
            for page, data in zip(doc, expected):
                images = page.get_images()
                assert len(images) == 1
                assert doc.xref_stream(images[0][0]) == data


def ofd():
    from io import BytesIO
    pic = BytesIO()
    Image.new("RGB", (30, 20), (20, 70, 90)).save(pic, format="PNG")
    path = root / "版式.ofd"
    with zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED) as z:
        def write(file, xml):
            tag = xml[1:].split(">")[0].split()[0]
            start = "<" + tag
            z.writestr(file, xml.replace(start, start + ' xmlns="http://www.ofdspec.org/2016"', 1))
        write("OFD.xml", "<OFD><DocBody><DocRoot>Doc_0/Document.xml</DocRoot></DocBody></OFD>")
        write("Doc_0/Document.xml", '<Document><CommonData><PageArea><PhysicalBox>0 0 210 297</PhysicalBox></PageArea><DocumentRes>DocumentRes.xml</DocumentRes></CommonData><Pages><Page ID="1" BaseLoc="Pages/0.xml"/><Page ID="2" BaseLoc="Pages/1.xml"/></Pages></Document>')
        write("Doc_0/DocumentRes.xml", '<Res BaseLoc="Res"><MultiMedias><MultiMedia ID="8" Type="Image"><MediaFile>img.png</MediaFile></MultiMedia></MultiMedias></Res>')
        z.writestr("Doc_0/Res/img.png", pic.getvalue())
        for i in range(2):
            write(f"Doc_0/Pages/{i}.xml", f'<Page><Content><Layer ID="11"><TextObject ID="12" Boundary="10 10 180 20" Size="6"><TextCode X="1" Y="8" DeltaX="g 3 6">中文第{i+1}页</TextCode></TextObject><PathObject ID="13" Boundary="10 50 30 30" Fill="true" Stroke="false"><FillColor Value="25 110 40"/><AbbreviatedData>M 0 0 L 30 0 L 30 30 L 0 30 C</AbbreviatedData></PathObject><ImageObject ID="14" ResourceID="8" Boundary="60 50 30 20" CTM="30 0 0 20 0 0"/></Layer></Content></Page>')
    text = run(path, "txt").read_text("utf8")
    assert text.index("中文第1页") < text.index("中文第2页")
    with pymupdf.open(run(path, "pdf")) as doc:
        assert len(doc) == 2 and abs(doc[0].rect.width - 595.276) < 0.01
    for ext in ("png", "jpg"):
        files = run(path, ext)
        assert len(files) == 2
        with Image.open(files[0]) as img:
            assert img.size == (893, 1263), img.size
            assert img.crop((42, 38, 250, 110)).convert("L").getextrema()[0] < 120
            assert img.getpixel((80, 250))[1] in range(105, 116)
            assert img.getpixel((300, 250))[2] in range(85, 96)
    bad = root / "越界.ofd"
    with zipfile.ZipFile(bad, "w") as z:
        z.writestr("OFD.xml", "<OFD><DocBody><DocRoot>../outside.xml</DocRoot></DocBody></OFD>")
    run(bad, "png", fail=True)


def slides():
    from pptx.util import Inches, Pt
    from pptx.enum.shapes import MSO_SHAPE
    from pptx.dml.color import RGBColor
    doc = Presentation()
    pic = root / "图.png"
    Image.new("RGB", (90, 90), "green").save(pic)
    slide = doc.slides.add_slide(doc.slide_layouts[6])
    shape = slide.shapes.add_shape(MSO_SHAPE.RECTANGLE, Inches(1), Inches(1), Inches(2), Inches(1))
    shape.fill.solid()
    shape.fill.fore_color.rgb = RGBColor(180, 30, 20)
    slide.shapes.add_picture(str(pic), Inches(4), Inches(1), Inches(1), Inches(1))
    box = slide.shapes.add_textbox(Inches(1), Inches(3), Inches(5), Inches(1))
    box.text = "第一张 Slide <1>"
    box.text_frame.paragraphs[0].runs[0].font.size = Pt(22)
    two = doc.slides.add_slide(doc.slide_layouts[5])
    two.shapes.title.text = "第二张"
    table = two.shapes.add_table(2, 2, Inches(1), Inches(2), Inches(5), Inches(2)).table
    table.cell(0, 0).text = "Data"
    table.cell(1, 1).text = "123"
    path = root / "幻灯片.pptx"
    doc.save(path)
    for ext in ["txt", "md", "docx"]:
        dest = run(path, ext)
        text = dest.read_text("utf8") if ext != "docx" else " ".join(p.text for p in docx.Document(dest).paragraphs)
        assert text.index("第一张") < text.index("第二张") < text.index("123")
    pages = run(path, "png")
    assert len(pages) == 2
    with Image.open(pages[0]) as img:
        assert img.size == (1080, 810)
        assert img.getpixel((130, 145))[:3] == (180, 30, 20)
        assert img.getpixel((456, 145))[:3] == (0, 128, 0)
        assert img.crop((100, 315, 620, 440)).convert("L").getextrema()[0] < 90
    assert len(run(path, "jpg")) == 2
    with pymupdf.open(run(path, "pdf")) as pdf:
        assert len(pdf) == 2 and pdf[0].rect.width == 720
        assert pdf[0].get_pixmap().pixel(90, 90) == (180, 30, 20)
    original = run(pic, "pdf")
    picture_slides = run(original, "pptx")
    run(picture_slides, "md", fail=True)
    back = run(picture_slides, "png")
    with Image.open(back) as img:
        assert img.getpixel((img.width//2, img.height//2))[:3] == (0, 128, 0)


def json_export():
    for ext in ("json", "jsonl"):
        src = root / f"记录.{ext}"
        records = [{"id": "001", "text": "=1+2", "value": 10**27 + 1},
                   {"id": "002", "value": None, "text": '甲&乙<>"\'\n丙'}]
        original = json.dumps(records) if ext == "json" else "\n".join(map(json.dumps, records))
        src.write_text(original, encoding="utf-8-sig")
        with run(src, "csv").open(encoding="utf-8", newline="") as file:
            assert list(csv.reader(file)) == [
                ["id", "text", "value"], ["001", "=1+2", str(records[0]["value"])],
                ["002", records[1]["text"], ""],
            ]
        sheet = openpyxl.load_workbook(run(src, "xlsx")).active
        assert sheet["A2"].value == "001" and sheet["B2"].data_type == "s"
        assert sheet["B3"].value == records[1]["text"]
        assert sheet["C2"].value == str(records[0]["value"])
        assert "甲&amp;乙&lt;&gt;&quot;&apos;\n丙" in run(src, "html").read_text("utf-8")
        if ext == "json":
            for target in ("pretty", "minify"):
                assert json.loads(run(src, target).read_bytes()) == records
        assert src.read_text("utf-8-sig") == original
    lines = root / "转义列.jsonl"
    lines.write_text(
        r'{"b":false,"a\n":"0","c":null}' + "\n" +
        r'{"\u0063":123456789012345678901234567890,"a\n":"甲,\"乙\"","b":0,"b":true}',
        encoding="utf-8")
    table = run(lines, "csv")
    expected = [{"a\n": "0", "b": "false", "c": ""},
                {"a\n": '甲,"乙"', "b": "true", "c": "123456789012345678901234567890"}]
    assert json.loads(run(table, "json").read_bytes()) == expected
    assert [json.loads(line) for line in run(table, "jsonl").read_bytes().splitlines()] == expected
    for tail in ['{"a":1,"a":2}', '{"a":1,"b":2} extra', '{"a":1,"b":[]}']:
        lines.write_text('{"a":1,"b":2}\n' + tail, encoding="utf-8")
        before = set(root.iterdir())
        run(lines, "csv", fail=True)
        assert set(root.iterdir()) == before
    bad = root / "错误记录.json"
    bad.write_text('[{"id":1},{"id":2}] trailing', encoding="utf-8")
    before = set(root.iterdir())
    for target in ("pretty", "minify", "xlsx", "ods", "html"):
        run(bad, target, fail=True)
    assert set(root.iterdir()) == before


def office():
    csvfile = root / "编号.csv"
    csvfile.write_text("id,text\n001,=1+2\n", encoding="utf8")
    book = openpyxl.load_workbook(run(csvfile, "xlsx"))
    assert book.active["A2"].value == "001" and book.active["B2"].data_type == "s"
    book.create_sheet().append(["中文", "乙"])
    multi = root / "multi.xlsx"
    book.save(multi)
    prints = run(multi, "pdf")
    assert len(prints) == 2
    for f,s in zip(prints, ["001", "中文"]):
        with pymupdf.open(f) as doc:
            assert s in doc[0].get_text() and doc[0].get_drawings()
    sheets = run(multi, "csv")
    assert len(sheets) == 2 and "中文" in sheets[1].read_text("utf8")
    custom = openpyxl.Workbook()
    sheet = custom.active
    sheet.append(["Title", None, "Notes"])
    sheet.append(["Merged", "001", "Data"])
    sheet.append([None, "002", "Done"])
    sheet.merge_cells("A1:B1")
    sheet.merge_cells("A2:A3")
    sheet["A1"].font = openpyxl.styles.Font(bold=True, color="FFFFFF", size=16)
    sheet["A1"].alignment = openpyxl.styles.Alignment(horizontal="center")
    sheet["A1"].fill = openpyxl.styles.PatternFill("solid", fgColor="1020AA")
    sheet.column_dimensions["A"].width = 24
    src = root / "样式表.xlsx"
    custom.save(src)
    html = run(src, "html").read_text("utf8")
    assert all(s in html for s in ('colspan="2"', 'rowspan="2"', '#1020AA', '24ch', 'text-align:center'))
    with pymupdf.open(run(src, "pdf")) as pdf:
        page = pdf[0]
        assert 190 < page.search_for("Title")[0].x0 < 300
        pixel = page.get_pixmap().pixel(56, 52)
        assert pixel == (16, 32, 170), pixel
        assert "002" in page.get_text()
    book = xlwt.Workbook()
    book.add_sheet("表").write(0, 0, "中文")
    xls = root / "旧表.xls"
    book.save(str(xls))
    assert "中文" in run(xls, "csv").read_text("utf8")
    txt = root / "正文.txt"
    txt.write_text("分行测试 001\n" * 100, encoding="utf8")
    assert docx.Document(run(txt, "docx")).paragraphs[0].text == "分行测试 001"
    split = docx.Document()
    split.add_paragraph("中文测试 ZZ-123")
    split.add_page_break()
    split.add_paragraph("第二页 ZZ-456")
    split.save(root / "分页.docx")
    with pymupdf.open(run(root / "分页.docx", "pdf")) as paged:
        assert len(paged) == 2 and "ZZ-456" in paged[1].get_text()
    inherited = docx.Document()
    base = inherited.styles.add_style("TestBase", docx.enum.style.WD_STYLE_TYPE.PARAGRAPH)
    base.font.bold = True
    base.font.color.rgb = docx.shared.RGBColor(0x21, 0x43, 0x65)
    base.paragraph_format.left_indent = docx.shared.Pt(48)
    child = inherited.styles.add_style("TestChild", docx.enum.style.WD_STYLE_TYPE.PARAGRAPH)
    child.base_style = base
    inherited.add_paragraph("Inherited", style=child)
    inherited.add_paragraph("first", style="List Number")
    inherited.add_paragraph("second", style="List Number")
    inherited.add_paragraph("Next").paragraph_format.page_break_before = True
    src = root / "继承.docx"
    inherited.save(src)
    html = run(src, "html").read_text("utf8")
    assert all(s in html for s in ("color:#214365", "48pt", "<strong>", "1. ", "2. ", "break-before:page"))
    with pymupdf.open(run(src, "pdf")) as pages:
        assert len(pages) == 2 and pages[0].search_for("Inherited")[0].x0 > 90
        assert "2. second" in pages[0].get_text() and "Next" in pages[1].get_text()
    styled = docx.Document()
    title = styled.add_heading("测试标题", level=1)
    title.alignment = docx.enum.text.WD_ALIGN_PARAGRAPH.CENTER
    strong = styled.add_paragraph().add_run("加粗正文")
    strong.bold = True
    strong.font.color.rgb = docx.shared.RGBColor(0x12, 0x34, 0x56)
    styled.add_paragraph("安全 <script> &")
    table = styled.add_table(rows=2, cols=2)
    table.cell(0, 0).merge(table.cell(0, 1)).text = "总计"
    table.cell(1, 0).text = "编号"
    table.cell(1, 1).text = "001"
    pic = root / "内嵌.png"
    Image.new("RGB", (32, 16), (90, 200, 10)).save(pic)
    styled.add_picture(str(pic), width=docx.shared.Inches(1))
    word = root / "排版.docx"
    styled.save(word)
    html = run(word, "html").read_text("utf8")
    assert all(s in html for s in ("<h1 ", "text-align:center", "<strong>", "color:#123456",
                                  "&lt;script&gt; &amp;", '<td colspan="2">', "data:image/png;base64,"))
    md = run(word, "md").read_text("utf8")
    assert "# 测试标题" in md and "**加粗正文**" in md and "001" in md, md
    with pymupdf.open(run(word, "pdf")) as paged:
        page = paged[0]
        assert len(paged) == 1 and len(page.get_images()) == 1
        assert len(page.get_drawings()) >= 3
        assert page.search_for("测试标题")[0].x0 > 200
        assert all(s in page.get_text() for s in ["编号", "001", "总计", "安全", "加粗正文"])
        assert abs(page.get_image_info()[0]["bbox"][2] - 120) < 2
    external = root / "外部引用.docx"
    with zipfile.ZipFile(word) as old, zipfile.ZipFile(external, "w") as new:
        for name in old.namelist():
            data = old.read(name)
            if name == "word/_rels/document.xml.rels":
                data = data.replace(b'Target="media/image1.png"', b'Target="https://example.invalid/tracker.png" TargetMode="External"')
            new.writestr(name, data)
    safe = run(external, "html").read_text("utf8")
    assert "测试标题" in safe and "tracker" not in safe and "<img " not in safe
    pdf = run(txt, "pdf")
    with pymupdf.open(pdf) as doc:
        assert len(doc) == 3 and "分行测试" in doc[0].get_text()
    pages = run(pdf, "png")
    assert len(pages) == 3 and Image.open(pages[0]).convert("L").getextrema()[0] < 100
    assert "分行测试" in run(pdf, "txt").read_text("utf8")
    eml = root / "信.eml"
    eml.write_bytes(b"Subject: Mail\r\nContent-Type: text/plain; charset=UTF-8\r\n\r\nMessage")
    assert "Message" in run(eml, "txt").read_text("utf8")
    for target in ["gbk", "utf16", "utf8bom"]:
        file = run(txt, target)
        assert run(file, "utf8").read_bytes() == txt.read_bytes()
    for target, read in [("gz", gzip.decompress), ("bz2", bz2.decompress), ("xz", lzma.decompress), ("zst", None)]:
        file = run(txt, target)
        if read:
            assert read(file.read_bytes()) == txt.read_bytes()
        assert run(file, "unpack").read_bytes() == txt.read_bytes()
    z = root / "例.zip"
    with zipfile.ZipFile(z, "w") as f:
        f.writestr("目录/例.txt", txt.read_bytes())
        f.writestr("空/", b"")
        f.writestr("zero", b"")
    seven = run(z, "7z")
    with py7zr.SevenZipFile(seven) as f:
        assert "目录/例.txt" in f.getnames()
    for fmt in ["tar.gz", "tar.xz", "tar.zst", "tar.bz2"]:
        with zipfile.ZipFile(run(run(seven, fmt), "zip")) as f:
            assert f.read("目录/例.txt") == txt.read_bytes() and f.read("zero") == b"" and "空/" in f.namelist()
    legacy = root / "old.doc"
    legacy.write_bytes(b"test")
    run(legacy, "docx", fail=True)


def aiff():
    for width in (1, 2, 3, 4):
        wav = root / f"PCM{width}.wav"
        raw = bytes((i * 37) % 256 for i in range(301 * width))
        with wave.open(str(wav), "wb") as f:
            f.setparams((1, width, 44100, 301, "NONE", ""))
            f.writeframes(raw)
        aif = run(wav, "aiff")
        with av.open(str(aif)) as f:
            assert f.streams.audio[0].rate == 44100
            assert sum(b.samples for b in f.decode(audio=0)) == 301
        back = run(aif, "wav")
        with av.open(str(back)) as f:
            assert sum(b.samples for b in f.decode(audio=0)) == 301
        data = back.read_bytes()
        pos = data.index(b"data") + 8
        assert data[pos:pos + len(raw)] == raw
    bad = root / "缺块.aif"
    bad.write_bytes(aif.read_bytes()[:-1])
    run(bad, "wav", fail=True)


def advanced_audio():
    for rate, channels in [(44100, 1), (48000, 2), (16000, 1)]:
        wav = root / f"声音{rate}.wav"
        with wave.open(str(wav), "wb") as f:
            f.setparams((channels, 2, rate, rate, "NONE", ""))
            f.writeframes(b"\x00\x08\x00\xf8" * (rate * channels // 2))
        encoded = run(wav, "opus")
        with av.open(str(encoded)) as f:
            assert f.streams.audio[0].channels == channels
            n = sum(b.samples for b in f.decode(audio=0))
            assert abs(n - 48000) < 100, n
        with wave.open(str(run(encoded, "wav"))) as back:
            assert back.getnchannels() == channels and back.getnframes() == n
    op = root / "独立编码.opus"
    with av.open(str(op), "w", format="ogg") as container:
        audio = container.add_stream("libopus", rate=48000)
        with av.open(str(wav)) as f:
            for frame in f.decode(audio=0):
                container.mux(audio.encode(frame))
        container.mux(audio.encode())
    with wave.open(str(run(op, "wav"))) as f:
        assert f.getnframes() == 48000
    alternate = root / "Opus音轨.ogg"
    alternate.write_bytes(op.read_bytes())
    with wave.open(str(run(alternate, "wav"))) as f:
        assert f.getnframes() == 48000
    vorbis = run(op, "ogg")
    run(vorbis, "opus")
    run(vorbis, "aiff")
    run(op, "aiff")
    bad = root / "截断.opus"
    bad.write_bytes(op.read_bytes()[:-8])
    run(bad, "wav", fail=True)
    for ape in Path.home().glob(".cargo/registry/src/*/oxideav-ape-*/tests/fixtures/*.ape"):
        with av.open(str(ape)) as f:
            reference = [x.to_ndarray().T.tobytes() for x in f.decode(audio=0)]
        with av.open(str(run(ape, "wav"))) as f:
            assert b"".join(reference) == b"".join(x.to_ndarray().tobytes() for x in f.decode(audio=0)), ape


def media():
    wav = root / "sample.wav"
    with wave.open(str(wav), "wb") as w:
        w.setparams((1, 2, 44100, 44100, "NONE", ""))
        w.writeframes(b"\x10\x00\x00\x01" * 22050)
    for to in ["mp3", "m4a", "aac", "ogg", "flac"]:
        with av.open(str(run(wav, to))) as out:
            assert sum(b.samples for b in out.decode(audio=0)) >= 40000
    av_src = root / "音画.mp4"
    with av.open(str(av_src), "w") as out:
        video = out.add_stream("libx264", rate=24)
        video.width, video.height, video.pix_fmt = 160, 90, "yuv420p"
        audio = out.add_stream("aac", rate=44100)
        with av.open(str(wav)) as sample:
            for chunk in sample.decode(audio=0):
                out.mux(audio.encode(chunk))
        for i in range(24):
            frame = av.VideoFrame.from_image(Image.new("RGB", (160, 90), (i * 10, 78, 23)))
            out.mux(video.encode(frame))
        out.mux(audio.encode())
        out.mux(video.encode())
    animation = run(av_src, "gif")
    with Image.open(animation) as img:
        assert img.n_frames == 12 and img.size == (160, 90)
        img.seek(11)
        assert img.convert("RGB").getpixel((80, 44))[0] > 200
    for dst in ["webm", "mp4"]:
        with av.open(str(run(animation, dst))) as f:
            assert not f.streams.audio
            frames = list(f.decode(video=0))
            assert len(frames) == 12 and abs(frames[-1].time - 0.92) < 0.03, (dst, [x.time for x in frames])
            assert frames[-1].to_image().getpixel((80, 44))[0] > 190
    odd = root / "非等时.gif"
    Image.new("RGB", (127, 93), "red").save(odd, save_all=True, duration=[150, 310, 80],
        append_images=[Image.new("RGB", (127, 93), c) for c in ("blue", "green")])
    for dst in ["mp4", "webm"]:
        with av.open(str(run(odd, dst))) as f:
            frames = list(f.decode(video=0))
            assert frames[0].width == 128 and frames[0].height == 94
            assert [round(x.time, 2) for x in frames] == [0, 0.15, 0.46], dst
    for dst in ["mkv", "mov", "wav", "mp3", "webm"]:
        path = run(av_src, dst)
        with av.open(str(path)) as out:
            assert sum(x.samples for x in out.decode(audio=0)) >= 40000
        if dst in ("mkv", "mov", "webm"):
            with av.open(str(path)) as out:
                frames = list(out.decode(video=0))
                if dst == "webm":
                    assert [s.name for s in out.streams] == ["vp8", "vorbis"]
                    assert frames[0].width == 160 and frames[0].height == 90
                    for i, frame in enumerate(frames):
                        rgb = frame.to_image().getpixel((80, 44))
                        assert max(abs(a-b) for a,b in zip(rgb, (i * 10, 78, 23))) < 12, (i, rgb)
                times = [frame.time for frame in frames]
                assert len(times) == 24 and all(a < b for a, b in zip(times, times[1:])), (dst, times)
                assert abs(times[-1] - 23 / 24) < 0.01
    for ext, codec in [("mp4", "libx264"), ("mov", "libx264"), ("avi", "mpeg4"), ("mkv", "libx264"), ("webm", "libvpx-vp9")]:
        src = root / ("video." + ext)
        with av.open(str(src), "w") as out:
            stream = out.add_stream(codec, rate=24)
            stream.width, stream.height, stream.pix_fmt = 160, 90, "yuv420p"
            for i in range(24):
                frame = av.VideoFrame.from_image(Image.new("RGB", (160, 90), (i * 10, 78, 23)))
                out.mux(stream.encode(frame))
            out.mux(stream.encode())
        with Image.open(run(src, "gif")) as animation:
            assert 10 <= animation.n_frames <= 13 and animation.size == (160, 90)
        for dst in ["mp4", "mov", "mkv", "avi", "webm"]:
            if ext == dst:
                continue
            converted = run(src, dst)
            if ext == "webm" and dst == "mkv":
                converted = run(converted, "webm")
            with av.open(str(converted)) as out:
                if ext == "webm" and dst == "mkv":
                    assert out.streams.video[0].name == "vp9"
                if dst == "webm":
                    assert not out.streams.audio
                assert sum(1 for _ in out.decode(video=0)) == 24, (ext, dst)


def jobs():
    import hashlib

    def digest(path):
        return hashlib.sha256(path.read_bytes()).digest()

    inputs = []
    for i in range(8):
        folder = root / f"并发输入-{i}"
        folder.mkdir()
        src = folder / "同名.png"
        Image.new("RGBA", (512, 256), (20 * i, 128, 0, 127 + i)).save(src)
        if i == 2:
            src.write_bytes(src.read_bytes()[:40])
        inputs.append(src)
    original = [digest(src) for src in inputs]
    for jobs_count in (1, 2, 4):
        output = root / f"并发输出-{jobs_count}"
        output.mkdir()
        existing = output / "同名.jpg"
        existing.write_bytes(b"keep")
        p = subprocess.run([exe, "--builtin", "--json", "--jobs", str(jobs_count),
                            "-o", output, "--to", "jpg", *inputs], capture_output=True, timeout=60)
        report = json.loads(p.stdout)
        assert p.returncode == 1 and report["failed"] == 1 and report["converted"] == 7, report
        assert [Path(entry["source"]) for entry in report["files"]] == inputs
        assert report["files"][2]["state"] == "failed" and not report["files"][2]["outputs"]
        files = [Path(item) for entry in report["files"] for item in entry["outputs"]]
        assert files == [output / f"同名 ({i}).jpg" for i in range(1, 8)]
        assert set(output.iterdir()) == set(files + [existing]) and existing.read_bytes() == b"keep"
        if jobs_count == 1:
            expected = [digest(f) for f in files]
        else:
            assert [digest(f) for f in files] == expected
    output = root / "跨组编号"
    output.mkdir()
    files = [output / ("同名.jpg" if not i else f"同名 ({i}).jpg") for i in range(5)]
    with subprocess.Popen([exe, "--worker"], stdin=subprocess.PIPE, stdout=subprocess.PIPE) as proc:
        def send(*sources):
            command = ["--next"]
            if sources:
                command = ["--prefetch"] if len(sources) > 1 else []
                command.extend(["--builtin", "--to", "jpg", "-o", str(output), "--", *map(str, sources)])
            proc.stdin.write((json.dumps(command) + "\n").encode())
            proc.stdin.flush()
            return Path(json.loads(proc.stdout.readline())["output"])

        published = [send(inputs[0], inputs[1]), send()]
        assert published == files[:2]
        files[0].unlink()
        files[2].write_bytes(b"keep")
        published = [send(inputs[3]), send(inputs[4], inputs[5]), send(inputs[6])]
        assert published == [files[3], files[4], files[0]]
        proc.stdin.close()
        assert proc.wait(timeout=15) == 0
    assert set(output.iterdir()) == set(files) and files[2].read_bytes() == b"keep"
    assert [digest(files[i]) for i in (0, 1, 3, 4)] == [expected[i] for i in (5, 1, 2, 3)]
    assert [digest(src) for src in inputs] == original
    print("jobs 1/2/4 OK")


def stress():
    import psutil

    image = root / "批量.png"
    Image.new("RGBA", (640, 360), (100, 200, 0, 100)).save(image)
    bad = root / "损坏.png"
    bad.write_bytes(b"broken")
    table = root / "表.csv"
    table.write_text("id,name\n001,中文\n", encoding="utf8")
    text = root / "批量.txt"
    text.write_text("批量转换 001", encoding="utf8")
    cases = [
        (image, "jpg"), (table, "xlsx"), (image, "webp"), (table, "json"),
        (bad, "png"), (image, "ico"), (text, "pdf"), (text, "docx"),
        (image, "tiff"), (image, "gif"),
    ]
    names = set()
    with psutil.Popen([exe, "--worker"], stdin=subprocess.PIPE, stdout=subprocess.PIPE) as proc:
        try:
            for i in range(300):
                src, target = cases[i % len(cases)]
                command = ["--builtin", "--to", target, "--", str(src)]
                proc.stdin.write((json.dumps(command) + "\n").encode())
                proc.stdin.flush()
                response = json.loads(proc.stdout.readline())
                if src == bad:
                    assert "error" in response
                else:
                    path = response["output"]
                    assert path not in names and Path(path).is_file()
                    names.add(path)
                if i in (9, 99, 199, 299):
                    memory = proc.memory_info()
                    print(i + 1, "RSS / peak MiB", round(memory.rss / 2**20, 2),
                          round(memory.peak_wset / 2**20, 2))
            proc.stdin.close()
            assert proc.wait(timeout=15) == 0 and len(names) == 270
        finally:
            if proc.poll() is None:
                proc.kill()


def mixed_stress():
    import psutil
    import hashlib

    invalid = root / "无效.pptx"
    invalid.write_bytes(b"PK")
    cases = [
        ("幻灯片.pptx", "pdf"), ("版式.ofd", "png"), ("样式表.xlsx", "pdf"),
        ("表格.pdf", "xlsx"), ("继承.docx", "pdf"), ("无效.pptx", "pdf"),
        ("声音48000.wav", "opus"), ("截断.opus", "wav"), ("PCM3.wav", "aiff"),
        ("透明.gif", "apng"), ("非等时.gif", "webm"), ("音画.mp4", "gif"),
    ]
    def digest(s):
        return hashlib.sha256((root / s).read_bytes()).digest()
    originals = {s: digest(s) for s, _ in cases}
    errors = 0
    expected = {}
    with psutil.Popen([exe, "--worker"], stdin=subprocess.PIPE, stdout=subprocess.PIPE) as proc:
        try:
            for i in range(10):
                for source, target in cases:
                    command = ["--builtin", "--to", target, "--", str(root / source)]
                    proc.stdin.write((json.dumps(command) + "\n").encode())
                    proc.stdin.flush()
                    response = json.loads(proc.stdout.readline())
                    if source in ["无效.pptx", "截断.opus"]:
                        assert "error" in response, response
                        errors += 1
                    else:
                        assert "outputs" in response, response
                        paths = [Path(s) for s in response["outputs"]]
                        assert len(paths) == (2 if source == "版式.ofd" else 1)
                        assert all(p.is_file() and p.stat().st_size for p in paths)
                        if target in ("gif", "png", "apng", "aiff"):
                            hashes = [hashlib.sha256(p.read_bytes()).digest() for p in paths]
                            assert expected.setdefault(source, hashes) == hashes
                if i in (0, 4, 9):
                    memory = proc.memory_info()
                    print("mixed", (i+1) * len(cases), "RSS / peak MiB", round(memory.rss / 2**20, 2),
                          round(memory.peak_wset / 2**20, 2))
            proc.stdin.close()
            assert proc.wait(timeout=15) == 0 and errors == 20
        finally:
            if proc.poll() is None:
                proc.kill()
    assert originals == {s: digest(s) for s, _ in cases}


def compare(original):
    import hashlib
    import psutil
    import statistics
    import time

    image = root / "sample.png"
    Image.effect_noise((1920, 1080), 100).convert("RGB").save(image)
    table = root / "sample.csv"
    table.write_bytes(b"id,name,cost\n" + b"001,abc,124.25\n" * 100000)
    for src, target, count in [(image, "jpg", 5), (table, "json", 3)]:
        times = {original: [], exe: []}
        peaks = {original: [], exe: []}
        hashes = set()
        for i in range(10):
            for binary in ([original, exe] if i % 2 == 0 else [exe, original]):
                with tempfile.TemporaryDirectory(dir=root) as output:
                    args = [binary, "--builtin", "--json", "-o", output, "--to", target] + [src] * count
                    peak = 0
                    start = time.perf_counter()
                    with psutil.Popen(args, stdout=subprocess.DEVNULL) as proc:
                        while proc.poll() is None:
                            try:
                                peak = max(peak, proc.memory_info().peak_wset)
                            except psutil.NoSuchProcess:
                                break
                            if time.perf_counter() - start > 120:
                                proc.kill()
                                raise TimeoutError(binary)
                            time.sleep(0.002)
                        assert proc.wait(timeout=120) == 0
                    elapsed = time.perf_counter() - start
                    files = list(Path(output).glob("*." + target))
                    assert len(files) == count
                    hashes.add(hashlib.sha256(files[0].read_bytes()).digest())
                    if i:
                        times[binary].append(elapsed * 1000 / count)
                        peaks[binary].append(peak / 2**20)
        assert len(hashes) == 1, target
        for binary in times:
            print(target, binary, "ms / peak MiB", round(statistics.median(times[binary]), 2),
                  round(max(peaks[binary]), 2))


with tempfile.TemporaryDirectory(prefix="ZZConvert-验证-") as folder:
    root = Path(folder)
    if "--compare" in sys.argv[2:]:
        compare(Path(sys.argv[sys.argv.index("--compare") + 1]).resolve())
        sys.exit()
    for check in (pictures, animations, pdf_tools, image_streams, slides, ofd, json_export, office, mobi, aiff, advanced_audio, media):
        check()
        print(check.__name__, "OK", calls)
    if "--stress" in sys.argv[2:]:
        jobs()
        stress()
        mixed_stress()
