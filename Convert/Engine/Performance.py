"""对比两份 Windows 发行版，含启动和写盘。依赖与 Verify.py 相同。"""
import argparse
import csv
import hashlib
import json
from pathlib import Path
import random
import statistics
import subprocess
import tempfile
import time
import zipfile

import openpyxl
from PIL import Image
import psutil
import pymupdf


def samples(root, groups):
    if "data" in groups:
        row = b'{"a":"123","b":"abc","c":"456"}'
        for ext, data in [("json", b"[" + b",".join([row] * 250000) + b"]"),
                          ("jsonl", (row + b"\n") * 250000)]:
            src = root / ("rows." + ext)
            src.write_bytes(data)
            yield ext, [src], "csv"
        table = root / "rows.csv"
        table.write_bytes(b"a,b,c\n" + b"123,abc,456\n" * 250000)
        yield "csv", [table], "json"
        text = root / "lines.txt"
        text.write_bytes((b"abc " * 30 + b"\r\nxyz\n") * 150000)
        yield "lines", [text], "crlf"
        yield "lines-lf", [text], "lf"
        yield "lines-utf16", [text], "utf16"
        text.write_bytes(("编号🚲中文\r\nabc" * 800000).encode())
        yield "unicode-utf16be", [text], "utf16be"
    if "focus" in groups:
        lines = root / "mixed.jsonl"
        with lines.open("w", encoding="utf-8") as out:
            for i in range(100000):
                row = {"id": 10**25 + i, "name": f'甲,"{i}"\n乙', "paid": i % 2 == 0,
                       "value": None if i % 3 else i / 10}
                if i % 2:
                    row = dict(reversed(row.items()))
                out.write(json.dumps(row, ensure_ascii=False) + "\n")
        yield "jsonl-mixed", [lines], "csv"
        wide = root / "wide.jsonl"
        rng = random.Random(73)
        keys = [f"field{i:02}" for i in range(48)]
        with wide.open("w", encoding="utf-8") as out:
            for i in range(12000):
                rng.shuffle(keys)
                out.write(json.dumps({key: str(i + j) for j, key in enumerate(keys)}) + "\n")
        yield "jsonl-wide", [wide], "csv"
        # 分别测异色图和跨文件的同色图，各份 PDF 的路径、页面尺寸均不同。
        colors = (b"\x11\x22\x33", b"\xee\xee\xee", b"\x12\x34\x56")
        for name, pixels in [("pdf-colors", colors), ("pdf-same-rgb", (colors[0],) * 3)]:
            pdfs = []
            for i, color in enumerate(pixels):
                src = root / f"{name}-{i}.pdf"
                with pymupdf.open() as doc:
                    image = pymupdf.Pixmap(pymupdf.csRGB, 2048, 2048, color * 2048**2, False)
                    page = doc.new_page(width=500 + i, height=640)
                    page.insert_image(page.rect, pixmap=image)
                    doc.save(src, deflate=False)
                pdfs.append(src)
            yield name, pdfs, "pdf"
    if "pipeline" in groups:
        array = root / "format.json"
        row = b'{"z":"123","b":"abc","a":"456"}'
        array.write_bytes(b"[" + b",".join([row] * 250000) + b"]")
        yield "pretty", [array], "pretty"
        yield "minify", [array], "minify"
        changing = root / "changing.json"
        records = ({"id": f"{i:08d}", "name": f"甲,{i}\n乙", "active": bool(i % 2),
                    "value": i / 10 if i % 3 else None} for i in range(100000))
        changing.write_text("[" + ",".join(json.dumps(r, ensure_ascii=False) for r in records) + "]",
                            encoding="utf-8")
        for target in ("pretty", "minify", "csv", "jsonl"):
            yield "changing-" + target, [changing], target
        lines = root / "workbook.jsonl"
        lines.write_bytes((row + b"\n") * 100000)
        yield "jsonl-xlsx", [lines], "xlsx"
        yield "json-html", [array], "html"
        table = root / "export.csv"
        table.write_bytes(b"id,text,cost\n" + '001,"甲&乙,<>""",124.25\n'.encode() * 100000)
        yield "csv-xlsx", [table], "xlsx"
        yield "csv-html", [table], "html"
        varied = root / "changing.csv"
        with varied.open("w", encoding="utf-8", newline="") as stream:
            stream.write("id,text,cost\n")
            for n in range(100000):
                stream.write(f'{n:08d},"甲&{n},乙<>""",{n * 137 % 3003}.25\n')
        yield "changing-xlsx", [varied], "xlsx"
        yield "changing-ods", [varied], "ods"
    if "sheet" in groups:
        sparse = root / "sparse.xlsx"
        wb = openpyxl.Workbook()
        wb.active["A1"] = 1
        wb.active["OJ10001"] = 2
        wb.save(sparse)
        yield "sparse", [sparse], "csv"
        book = root / "table.xlsx"
        wb = openpyxl.Workbook(write_only=True)
        sheet = wb.create_sheet()
        sheet.append(["id", "name", "value"])
        for n in range(50000):
            sheet.append([n, '带引号"和,逗号', n / 10])
        wb.save(book)
        yield "xlsx", [book], "json"
    if "image" in groups:
        png = root / "rgba.png"
        Image.new("RGBA", (4096, 4096), (11, 22, 33, 255)).save(png)
        yield "rgba", [png], "jpg"
        # BMP 单独衡量透明度合成，减少 JPEG 编码时间对测量的干扰。
        mixed = root / "alpha.png"
        band = Image.frombytes("RGBA", (4093, 1), random.Random(13).randbytes(4093 * 4))
        band.resize((4093, 4097), Image.Resampling.NEAREST).save(mixed)
        yield "alpha", [mixed], "bmp"
        for name, inner in [("comment", "<!-- text -->"), ("text", '<text x="1" y="16">hello</text>')]:
            svg = root / (name + ".svg")
            svg.write_text(f'<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100">'
                           f'<rect width="10" height="10"/>{inner}</svg>', encoding="utf-8")
            yield name, [svg] * 6, "png"
    if "animation" in groups:
        gif = root / "frames.gif"
        frames = [Image.new("RGB", (640, 360), (i * 5, 42, 52)) for i in range(40)]
        frames[0].save(gif, save_all=True, append_images=frames[1:], duration=70, loop=2)
        yield "gif", [gif], "apng"
        yield "gif-webp", [gif], "webp"
    if "pdf" in groups:
        noise = random.Random(42).randbytes(2048**2 * 3)
        for name, data in [("pdf", noise), ("pdf-solid", b"\x7f" * len(noise)),
                           ("pdf-mixed", bytes(len(noise) // 2) + noise[len(noise) // 2:])]:
            pdf = root / (name + ".pdf")
            with pymupdf.open() as doc:
                image = pymupdf.Pixmap(pymupdf.csRGB, 2048, 2048, data, False)
                for _ in range(2):
                    page = doc.new_page()
                    page.insert_image(page.rect, pixmap=image)
                doc.save(pdf)
            yield name, [pdf] * 3, "pdf"
        # 显式引用相同的图像对象，避免生成器是否自动去重影响拆分计时。
        shared = root / "shared.pdf"
        with pymupdf.open() as doc:
            pixmap = pymupdf.Pixmap(pymupdf.csRGB, 896, 896, b"\x01\x50\xff" * 896**2, False)
            for i in range(15):
                page = doc.new_page(width=896, height=896)
                if i == 0:
                    xref = page.insert_image(page.rect, pixmap=pixmap)
                else:
                    page.insert_image(page.rect, xref=xref)
                page.insert_text((28, 35), f"Split check {i+1}")
            doc.save(shared, deflate=False)
        yield "pdf-shared", [shared], "split"
        pages = root / "pages.pdf"
        with pymupdf.open() as doc:
            for i in range(400):
                doc.new_page().insert_text((28, 35), f"Page {i+1}")
            doc.save(pages)
        yield "pdf-pages", [pages, pages], "pdf"
    if "batch" in groups:
        yield "batch", batch_images(root), "jpg"
        tiny = root / "tiny.png"
        Image.new("RGB", (16, 16)).save(tiny)
        yield "collision", [tiny] * 100, "jpg"
        yield "existing", [tiny], "jpg"


def batch_images(root):
    items = [root / f"batch-{i}.png" for i in range(8)]
    for i, src in enumerate(items):
        Image.new("RGB", (1920, 1080), (i, 60, 80)).save(src)
    return items


def fingerprints(path):
    with path.open("rb") as file:
        raw = hashlib.file_digest(file, "sha256").hexdigest()
    if path.suffix not in (".xlsx", ".ods"):
        return raw, raw
    # 缓冲写入可以改变 DEFLATE 的分块。另核对每个部件的顺序、元数据和解压后全部字节。
    with zipfile.ZipFile(path) as archive:
        parts = []
        for info in archive.infolist():
            with archive.open(info) as part:
                sha = hashlib.file_digest(part, "sha256").hexdigest()
            parts.append((info.filename, info.compress_type, info.date_time, info.external_attr,
                          info.flag_bits, info.extra, info.comment, sha))
        return raw, (archive.comment, parts)


def measure(binary, name, inputs, target, out, jobs):
    args = [binary, "--builtin", "--json", "-o", out, "--to", target]
    if target == "pdf":
        args.append("--merge")
    if name == "batch" and jobs:
        args.extend(["--jobs", str(jobs)])
    if name == "existing":
        (out / "tiny.jpg").touch()
        for i in range(1, 500):
            (out / f"tiny ({i}).jpg").touch()
    start = time.perf_counter()
    peak = 0
    with tempfile.TemporaryFile() as log, psutil.Popen(args + inputs, stdout=log) as proc:
        while proc.poll() is None:
            try:
                peak = max(peak, proc.memory_info().peak_wset)
            except psutil.NoSuchProcess:
                break
            if time.perf_counter() - start > 120:
                proc.kill()
                raise TimeoutError(name)
            time.sleep(0.001)
        status = proc.wait(timeout=120)
        elapsed = time.perf_counter() - start
        log.seek(0)
        reply = json.load(log)
        if name == "sparse":
            assert status == 1 and "400 万" in reply["files"][0]["error"], reply
            assert not list(out.iterdir())
        else:
            assert status == 0 and reply["converted"] == (1 if target == "pdf" else len(inputs)), reply
    hashes = {}
    raw = {}
    for item in reply["files"]:
        for file in item["outputs"]:
            path = Path(file)
            raw[path.name], hashes[path.name] = fingerprints(path)
    if target == "split":
        with pymupdf.open(inputs[0]) as src:
            assert len(hashes) == len(src) == len(reply["files"][0]["outputs"])
    else:
        assert len(hashes) == reply["converted"]
    if name == "existing":
        assert list(hashes) == ["tiny (500).jpg"]
        assert len(list(out.iterdir())) == 501
    return elapsed * 1000, peak / 2**20, hashes, raw


def worker_fonts(root, binaries):
    reference = None
    svg = root / "worker.svg"
    for binary in binaries:
        times = []
        with tempfile.TemporaryDirectory(dir=root) as out, psutil.Popen(
                [binary.resolve(), "--worker"], stdin=subprocess.PIPE, stdout=subprocess.PIPE) as proc:
            try:
                for i in range(12):
                    body = '<text x="1" y="16">hello</text>' if i else '<rect width="8" height="8"/>'
                    svg.write_text(f'<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100">'
                                   f'{body}</svg>', encoding="utf-8")
                    command = ["--builtin", "--to", "png", "-o", out, str(svg)]
                    start = time.perf_counter()
                    proc.stdin.write((json.dumps(command) + "\n").encode())
                    proc.stdin.flush()
                    reply = json.loads(proc.stdout.readline())
                    elapsed = (time.perf_counter() - start) * 1000
                    if i == 0:
                        initial = proc.memory_info().rss
                        continue
                    digest = hashlib.sha256(Path(reply["output"]).read_bytes()).digest()
                    if reference is None:
                        reference = digest
                    assert digest == reference
                    if i > 1:
                        times.append(elapsed)
                mem = proc.memory_info()
                proc.stdin.close()
                assert proc.wait(timeout=15) == 0
                print("worker", binary, "warm ms / initial, final, peak MiB", round(statistics.median(times), 2),
                      *[round(n / 2**20, 2) for n in (initial, mem.rss, mem.peak_wset)], flush=True)
            finally:
                if proc.poll() is None:
                    proc.kill()


def worker_batch(root, binaries, rounds, items, target, label):
    def run(binary, lanes, limit):
        with tempfile.TemporaryDirectory(dir=root) as out:
            files = []
            queued = 0
            start = time.perf_counter()
            with psutil.Popen([binary.resolve(), "--worker"], stdin=subprocess.PIPE, stdout=subprocess.PIPE) as proc:
                try:
                    for i in range(limit):
                        if queued:
                            command = ["--next"]
                        else:
                            group = items[i:i + lanes]
                            command = ["--prefetch"] if len(group) > 1 else []
                            command += ["--builtin", "--to", target, "-o", out, "--", *map(str, group)]
                        proc.stdin.write((json.dumps(command) + "\n").encode())
                        proc.stdin.flush()
                        reply = json.loads(proc.stdout.readline())
                        if i == 0:
                            first = time.perf_counter() - start
                        assert reply.get("queued", 0) == (queued or len(group)) - 1, reply
                        queued = reply.get("queued", 0)
                        files.append(Path(reply["output"]))
                    peak = proc.memory_info().peak_wset
                    proc.stdin.close()
                    assert proc.wait(timeout=30) == 0
                finally:
                    if proc.poll() is None:
                        proc.kill()
            elapsed = time.perf_counter() - start
            assert len(set(files)) == limit and set(files) == set(Path(out).iterdir())
            return (first * 1000, elapsed * 1000, peak / 2**20), [(f.name, fingerprints(f)[0]) for f in files]

    reference = None
    stats = [[], []]
    for i in range(rounds + 1):
        for index in ([1, 0] if i % 2 else [0, 1]):
            timing, files = run(binaries[index], (1, 4)[index], len(items))
            if reference is None:
                reference = files
            assert files == reference
            if i:
                stats[index].append(timing)
    for limit in (1, 2, 3):
        assert run(binaries[1], 4, limit)[1] == reference[:limit]
    print(label, "first ms / total ms / peak MiB",
          *[[round(statistics.median(v), 2) for v in zip(*runs)] for runs in stats], flush=True)


def compatibility(root, binaries):
    for flags in (["--formats"], ["--formats", "--builtin"]):
        tables = [subprocess.check_output([binary.resolve(), *flags], timeout=30) for binary in binaries]
        assert tables[0] == tables[1], flags
    cases = []
    rng = random.Random(10)
    for i in range(7):
        data = [{"id": 10**30 + i, "姓名": rng.choice(["", "第一行\n第二行", '测试"逗号,"', "A", "中文🚲"]),
                 "n": rng.random(), "bool": bool(i % 2), "null": None} for _ in range(27)]
        for ext in ("json", "jsonl"):
            src = root / f"sample{i}.{ext}"
            text = json.dumps(data, ensure_ascii=False) if ext == "json" else "\n\n".join(json.dumps(x) for x in data)
            src.write_text(("\ufeff" if i % 2 else "") + text, encoding="utf-8")
            targets = ["csv", "tsv", "xlsx", "ods", "html"]
            targets.extend(["json"] if ext == "jsonl" else ["jsonl", "pretty", "minify"])
            cases.extend((src, t) for t in targets)
        image = root / f"pic{i}.png"
        Image.frombytes("RGBA", (160, 112), rng.randbytes(160 * 112 * 4)).save(image)
        cases.extend((image, t) for t in ("bmp", "jpg"))
        src = root / f"lines{i}.txt"
        src.write_bytes("".join(rng.choice(["甲", "B", "\n", "\r", "\r\n", "中文✈️"]) for _ in range(500)).encode())
        cases.extend((src, t) for t in ("lf", "crlf", "utf16", "utf16be", "utf8bom"))
        book = root / f"book{i}.xlsx"
        wb = openpyxl.Workbook()
        wb.active.append(["key", "value", "quote"])
        for k in range(1, 70):
            wb.active.append([k, rng.choice([None, True, False, "0001", rng.random()]),
                              rng.choice(['a,"b', "换\n行", "末尾\t"])])
        wb.active["B80"] = "end"
        wb.save(book)
        cases.extend((book, t) for t in ("json", "jsonl", "tsv", "csv", "html"))
    # 另用独立种子打乱每行的列顺序，保留原有样本序列。
    rng = random.Random(37)
    for width in [1, 2, 3, 7, 16, 48, 127]:
        keys = [f'列_{i},"\n\\' for i in range(width)]
        src = root / f"escaped{width}.jsonl"
        with src.open("w", encoding="utf-8") as file:
            for row in range(20):
                rng.shuffle(keys)
                data = {k: rng.choice([None, "", False, '甲,"\n乙', 10**34 + row, row / 10]) for k in keys}
                file.write(json.dumps(data, ensure_ascii=row % 2 == 0) + "\n")
        cases.extend((src, t) for t in ("csv", "tsv"))
        table = root / f"escaped{width}.csv"
        with table.open("w", newline="", encoding="utf-8") as file:
            writer = csv.writer(file)
            writer.writerow(keys)
            writer.writerow(["0001"] * width)
            writer.writerow(keys[::-1])
        cases.extend((table, t) for t in ("json", "jsonl"))
    originals = {src: src.read_bytes() for src, _ in cases}
    expected = {}
    raw_hashes = {}
    changed = []
    for index, binary in enumerate(binaries):
        commands = [["--builtin", "--to", t, "-o", str(root / str(index)), str(src)] for src, t in cases]
        requests = "".join(json.dumps(command) + "\n" for command in commands)
        output = subprocess.check_output([binary.resolve(), "--worker"], input=requests.encode(), timeout=120)
        for case, line in zip(cases, output.splitlines(), strict=True):
            reply = json.loads(line)
            assert "output" in reply, (case, reply)
            raw, digest = fingerprints(Path(reply["output"]))
            assert expected.setdefault(case, digest) == digest, case
            if raw_hashes.setdefault(case, raw) != raw:
                assert case[1] in ("xlsx", "ods")
                changed.append(case[1])
        assert all(src.read_bytes() == data for src, data in originals.items())
    print("formats, contents and originals OK", len(cases), "different ZIP bytes",
          {ext: changed.count(ext) for ext in ("xlsx", "ods")})


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("before", type=Path)
    parser.add_argument("after", type=Path)
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--jobs", type=int, choices=range(1, 5), help="仅用于后一个版本的 batch 样本")
    groups = "data focus pipeline sheet image animation pdf batch worker prefetch compatibility".split()
    parser.add_argument("--groups", nargs="+", choices=groups, default=groups)
    parser.add_argument("--only", nargs="+", help="只跑指定名称的命令行样本，如 jsonl pdf-solid")
    args = parser.parse_args()
    assert args.rounds > 0
    with tempfile.TemporaryDirectory() as folder:
        remaining = set(args.only or [])
        for name, inputs, target in samples(Path(folder), args.groups):
            if args.only and name not in remaining:
                continue
            remaining.discard(name)
            stats = [[], []]
            reference = None
            raw_hashes = {}
            for i in range(args.rounds + 1):
                for index in ([1, 0] if i % 2 else [0, 1]):
                    with tempfile.TemporaryDirectory(dir=folder) as out:
                        binary = [args.before, args.after][index].resolve()
                        ms, peak, hashes, raw = measure(binary, name, inputs, target, Path(out),
                                                        args.jobs if index else None)
                        assert raw_hashes.setdefault(index, raw) == raw, (name, index)
                        if reference is None:
                            reference = hashes
                        assert hashes == reference, (name, index, hashes, reference)
                        if i:
                            stats[index].append((ms, peak))
            if raw_hashes[0] != raw_hashes[1]:
                assert target in ("xlsx", "ods")
                print(name, "different ZIP bytes, identical members")
            print(name, "ms / peak MiB", *[[round(statistics.median(v), 2) for v in zip(*runs)]
                                            for runs in stats], flush=True)

            pairs = [new[0] / old[0] for old, new in zip(*stats)]
            print("paired median %", round(100 * (statistics.median(pairs) - 1), 2),
                  "faster", sum(x < 1 for x in pairs), "/", len(pairs), flush=True)
        if remaining:
            parser.error(f"分组中没有这些样本 {sorted(remaining)}")
        if not args.only and "worker" in args.groups:
            worker_fonts(Path(folder), [args.before, args.after])
        if not args.only and "prefetch" in args.groups:
            root = Path(folder)
            binaries = [args.before, args.after]
            worker_batch(root, binaries, args.rounds, batch_images(root), "jpg", "prefetch")
            items = []
            for i in range(640):
                src = root / f"item-{i}" / "复用.csv"
                src.parent.mkdir()
                src.write_text(f"idx,txt\n{i},示例\n", encoding="utf-8")
                items.append(src)
            worker_batch(root, binaries, args.rounds, items, "json", "prefetch-collision")
        if not args.only and "compatibility" in args.groups:
            compatibility(Path(folder), [args.before, args.after])


if __name__ == "__main__":
    main()
