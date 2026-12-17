#!/usr/bin/env python3
"""evclean - 用 Everything 索引做秒级磁盘体检和清理候选的小工具.

依赖: Everything (voidtools) 正在运行 + es.exe (官方命令行工具).
本工具只负责「找」和「安全地移入回收站」, 不猜哪些文件该删.
"""
from __future__ import annotations

import argparse
import ctypes
import json
import os
import shutil
import subprocess
import sys
import time
from collections import defaultdict
from datetime import datetime, timedelta, timezone
from pathlib import Path

ES_CANDIDATES = [
    os.environ.get("EVCLEAN_ES", ""),
    shutil.which("es.exe") or "",
    str(Path(__file__).with_name("es.exe")),
]

JUNK_EXTS = "iso;zip;7z;rar;msi;exe;dmp;log;tmp;bak;old"


# ---------- 基础工具 ----------

def find_es() -> str:
    for c in ES_CANDIDATES:
        if c and os.path.isfile(c):
            return c
    sys.exit("找不到 es.exe: 请把 es.exe 放到本工具同目录, 或设环境变量 EVCLEAN_ES, 或 --es 指定")


class EsUnavailable(RuntimeError):
    pass


EVERYTHING_CANDIDATES = [
    os.environ.get("EVCLEAN_EVERYTHING", ""),
    str(Path(__file__).parent / "everything" / "Everything.exe"),
    shutil.which("Everything.exe") or "",
]


def _decode(raw: bytes) -> str:
    for enc in ("utf-8", "gbk", "mbcs"):
        try:
            return raw.decode(enc)
        except (UnicodeDecodeError, LookupError):
            continue
    return raw.decode("gbk", "replace")


def es_run(args: list[str], timeout: int = 120) -> str:
    p = subprocess.run([find_es()] + args, capture_output=True, timeout=timeout)
    text = _decode(p.stdout or b"")
    if "Everything IPC not found" in text or "Error 8" in text:
        raise EsUnavailable(text.strip())
    return text


def _es_alive() -> bool:
    try:
        out = es_run(["-get-result-count"], timeout=10).strip()
        return out.isdigit()
    except Exception:
        return False


def ensure_everything(wait: float = 90.0) -> None:
    """es.exe 连不上时, 用普通权限启动自带的 Everything(走 Everything 服务建索引)."""
    if _es_alive():
        return
    exe = next((p for p in EVERYTHING_CANDIDATES if p and os.path.isfile(p)), None)
    if not exe:
        sys.exit("es.exe 连不上 Everything, 也找不到自带的 Everything.exe; 请手动启动 Everything")
    flags = getattr(subprocess, "DETACHED_PROCESS", 0) | getattr(subprocess, "CREATE_NEW_PROCESS_GROUP", 0)
    subprocess.Popen([exe], creationflags=flags, close_fds=True)
    deadline = time.time() + wait
    while time.time() < deadline:
        time.sleep(2)
        if _es_alive():
            return
    sys.exit("已尝试启动普通权限的 Everything, 但 es.exe 仍连不上。"
             "可能你已用管理员身份运行了 Everything(管理员实例会屏蔽普通权限 IPC), 请先退出它再重试。")


def es_query(terms: list[str], *, path: str | None = None, limit: int | None = None,
             sort_size: bool = False, timeout: int = 120) -> list[dict]:
    ensure_everything()
    args = ["-json", "-size", "-dm"]
    if limit:
        args += ["-n", str(limit)]
    if sort_size:
        args += ["-sort", "size", "-sort-descending"]
    if path:
        args += ["-path", path]
    args += terms
    out = es_run(args, timeout=timeout).strip()
    if not out:
        return []
    try:
        return json.loads(out)
    except json.JSONDecodeError:
        # es -json 偶尔在极端情况下不是合法 JSON, 按行容错
        items = []
        for line in out.splitlines():
            line = line.strip().rstrip(",")
            if line.startswith("{"):
                try:
                    items.append(json.loads(line))
                except json.JSONDecodeError:
                    pass
        return items


def human(n: float) -> str:
    n = float(n)
    for unit in ("B", "KB", "MB", "GB", "TB"):
        if abs(n) < 1024 or unit == "TB":
            return f"{n:.1f} {unit}" if unit != "B" else f"{int(n)} B"
        n /= 1024
    return f"{n:.1f} TB"


def parse_size(s: str) -> int:
    s = s.strip().lower().replace(" ", "")
    if s.isdigit():
        return int(s)
    num = ""
    unit = ""
    for ch in s:
        if ch.isdigit() or ch == ".":
            num += ch
        else:
            unit += ch
    mult = {"": 1, "b": 1, "k": 1024, "kb": 1024, "kib": 1024, "m": 1024**2, "mb": 1024**2,
            "mib": 1024**2, "g": 1024**3, "gb": 1024**3, "gib": 1024**3, "t": 1024**4,
            "tb": 1024**4, "tib": 1024**4}.get(unit)
    if not num or mult is None:
        raise argparse.ArgumentTypeError(f"无法解析大小: {s!r} (例: 100mb / 1.5gb)")
    return int(float(num) * mult)


def norm_size_arg(s: str) -> str:
    """把 100MB / 1.5 gb 归一成 Everything 认的 100mb / 1.5gb."""
    s = s.strip().lower().replace(" ", "")
    num = "".join(c for c in s if c.isdigit() or c == ".")
    unit = s[len(num):]
    unit = {"": "", "b": "", "k": "kb", "kb": "kb", "kib": "kb", "m": "mb", "mb": "mb",
            "mib": "mb", "g": "gb", "gb": "gb", "gib": "gb", "t": "tb", "tb": "tb", "tib": "tb"}.get(unit, unit)
    if not num:
        raise argparse.ArgumentTypeError(f"无法解析大小: {s!r}")
    return f"{num}{unit}"


def ft_to_dt(ft: int | None) -> datetime | None:
    if not ft:
        return None
    try:
        return datetime(1601, 1, 1, tzinfo=timezone.utc) + timedelta(microseconds=ft // 10)
    except (OverflowError, ValueError):
        return None


def fmt_date(ft: int | None) -> str:
    dt = ft_to_dt(ft)
    return dt.astimezone().strftime("%Y-%m-%d") if dt else "?"


def fmt_age(ft: int | None) -> str:
    dt = ft_to_dt(ft)
    if not dt:
        return "?"
    days = (datetime.now(timezone.utc) - dt).days
    return f"{days}天"


def print_table(rows: list[list[str]], headers: list[str]) -> None:
    if not rows:
        print("(无结果)")
        return
    widths = [max(len(str(r[i])) for r in [headers] + rows) for i in range(len(headers))]
    fmt = "  ".join(f"{{:<{w}}}" for w in widths)
    print(fmt.format(*headers))
    print("  ".join("-" * w for w in widths))
    for r in rows:
        print(fmt.format(*r))


# ---------- 安全判断 ----------

_BLOCKED_REL = (
    "windows", "program files", "program files (x86)", "programdata\\microsoft",
    "system volume information", "$recycle.bin", "recovery", "boot",
)
_BLOCKED_NAMES = {"pagefile.sys", "hiberfil.sys", "swapfile.sys"}


def is_protected(path: str) -> bool:
    p = os.path.abspath(path).lower().rstrip("\\")
    drive, rest = os.path.splitdrive(p)
    if not rest or rest == "\\":
        return True  # 盘根
    rel = rest.lstrip("\\")
    if rel == "users":
        return True  # \Users 根
    for b in _BLOCKED_REL:
        if rel == b or rel.startswith(b + "\\"):
            return True
    home = os.path.expanduser("~").lower().rstrip("\\")
    if p == home:
        return True  # 用户主目录根
    if os.path.basename(p) in _BLOCKED_NAMES:
        return True
    return False


# ---------- 回收站 ----------

class SHFILEOPSTRUCTW(ctypes.Structure):
    _fields_ = [
        ("hwnd", ctypes.c_void_p),
        ("wFunc", ctypes.c_uint),
        ("pFrom", ctypes.c_wchar_p),
        ("pTo", ctypes.c_wchar_p),
        ("fFlags", ctypes.c_ushort),
        ("fAnyOperationsAborted", ctypes.c_int),
        ("hNameMappings", ctypes.c_void_p),
        ("lpszProgressTitle", ctypes.c_wchar_p),
    ]


FO_DELETE = 3
FOF_ALLOWUNDO = 0x0040
FOF_NOCONFIRMATION = 0x0010
FOF_SILENT = 0x0004
FOF_NOERRORUI = 0x0400
FOF_NOCONFIRMMKDIR = 0x0200


def delete_path(path: str, permanent: bool = False) -> tuple[bool, str]:
    """删除文件/目录. 默认移入回收站(可恢复); permanent=True 直接永久删除. 返回 (成功, 错误信息)."""
    abspath = os.path.abspath(path)
    buf = ctypes.create_unicode_buffer(abspath, len(abspath) + 2)  # 双 \0 结尾
    op = SHFILEOPSTRUCTW()
    op.wFunc = FO_DELETE
    op.pFrom = ctypes.cast(buf, ctypes.c_wchar_p)
    flags = FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI | FOF_NOCONFIRMMKDIR
    if not permanent:
        flags |= FOF_ALLOWUNDO
    op.fFlags = flags
    res = ctypes.windll.shell32.SHFileOperationW(ctypes.byref(op))
    if res != 0:
        return False, f"SHFileOperationW code={res}"
    if op.fAnyOperationsAborted:
        return False, "操作被中止"
    return True, ""


# ---------- 子命令 ----------

def cmd_top(args) -> None:
    terms = [f"size:>{norm_size_arg(args.min_size)}"]
    t0 = time.time()
    items = es_query(terms, path=args.path, limit=args.limit, sort_size=True)
    elapsed = time.time() - t0
    rows = []
    for it in items:
        rows.append([human(it.get("size", 0)), fmt_date(it.get("date_modified")), it["filename"]])
    if args.json:
        print(json.dumps([{"size": i.get("size", 0), "date": fmt_date(i.get("date_modified")),
                           "path": i["filename"]} for i in items], ensure_ascii=False, indent=1))
        return
    scope = args.path or "全部盘符"
    print(f"# 大文件 Top {len(rows)} (范围: {scope}, 阈值: >{args.min_size}, 查询用时 {elapsed:.2f}s)")
    print_table(rows, ["大小", "修改日期", "路径"])
    print(f"\n合计 {len(items)} 个, {human(sum(i.get('size', 0) for i in items))}")


def cmd_dirs(args) -> None:
    root = (args.path or "C:\\").rstrip("\\")
    items = es_query([f"size:>{norm_size_arg(args.min_file_size)}"], path=root + "\\", timeout=300)
    depth = max(1, args.depth)
    agg = defaultdict(lambda: [0, 0])
    total = 0
    for it in items:
        fn = it["filename"]
        if not fn.lower().startswith(root.lower() + "\\"):
            continue
        rel = fn[len(root) + 1:]
        parts = rel.split("\\")
        key_parts = parts[:-1][:depth]
        label = "\\".join([root] + key_parts) if key_parts else root + "\\ (根目录文件)"
        agg[label][0] += it.get("size", 0)
        agg[label][1] += 1
        total += it.get("size", 0)
    ranked = sorted(agg.items(), key=lambda kv: -kv[1][0])[:args.limit]
    rows = [[human(sz), str(cnt), f"{sz * 100 / total:.1f}%" if total else "-", label]
            for label, (sz, cnt) in ranked]
    if args.json:
        print(json.dumps([{"path": label, "size": sz, "files": cnt} for label, (sz, cnt) in ranked],
                         ensure_ascii=False, indent=1))
        return
    print(f"# 目录占用 Top {len(rows)} (范围: {root}, 深度: {depth}, 只统计 >{args.min_file_size} 的文件)")
    print_table(rows, ["占用", "文件数", "占比", "目录"])
    print(f"\n参与统计 {len(items)} 个文件, 共 {human(total)}; junction/硬链接可能重复计数")


def _junk_skip(path: str) -> bool:
    low = path.lower()
    return any(x in low for x in ("\\node_modules\\", "\\site-packages\\", "\\preinstalled-tools\\"))


def cmd_junk(args) -> None:
    cutoff = (datetime.now() - timedelta(days=args.days)).strftime("%Y-%m-%d")
    terms = [f"size:>{norm_size_arg(args.min_size)}", f"dm:<{cutoff}", f"ext:{args.ext}"]
    items = es_query(terms, path=args.path, sort_size=True, timeout=300)
    if not args.all:
        items = [i for i in items if not is_protected(i["filename"]) and not _junk_skip(i["filename"])]
    limited = items[:args.limit]
    rows = [[human(i.get("size", 0)), fmt_age(i.get("date_modified")), fmt_date(i.get("date_modified")),
             i["filename"]] for i in limited]
    if args.json:
        print(json.dumps([{"size": i.get("size", 0), "date": fmt_date(i.get("date_modified")),
                           "path": i["filename"]} for i in limited], ensure_ascii=False, indent=1))
        return
    print(f"# 老旧大文件候选 (修改早于 {cutoff}, >{args.min_size}, 扩展名 [{args.ext}])")
    print_table(rows, ["大小", "年龄", "修改日期", "路径"])
    print(f"\n共 {len(items)} 个符合条件, 合计 {human(sum(i.get('size', 0) for i in items))}。"
          f"默认跳过系统目录; --all 包含; 只是候选, 删前请人工确认")


def cmd_clean(args) -> None:
    if args.paths == "-":
        lines = sys.stdin.read().splitlines()
    else:
        lines = Path(args.paths).read_text(encoding="utf-8", errors="replace").splitlines()
    targets = [ln.strip().strip('"') for ln in lines if ln.strip() and not ln.strip().startswith("#")]
    results = []
    ok_bytes = 0
    for t in targets:
        ap = os.path.abspath(t)
        ok, err = False, ""
        sz = 0
        if not os.path.exists(ap):
            err = "不存在"
        else:
            try:
                sz = os.path.getsize(ap) if os.path.isfile(ap) else 0
            except OSError:
                sz = 0
            if is_protected(ap) and not args.force:
                err = "受保护路径(系统目录/盘根/用户主目录), 需 --force"
            elif not args.apply:
                ok, err = True, "dry-run"
            else:
                ok, err = delete_path(ap, permanent=args.permanent)
            if ok and err != "dry-run":
                ok_bytes += sz
        results.append({"path": ap, "size": sz, "status": "ok" if ok else "skip", "note": err})
        mark = "OK" if ok else "SKIP"
        print(f"[{mark}] {human(sz) if sz else '-':>10}  {ap}  {err}")
    n_ok = sum(1 for r in results if r["status"] == "ok")
    if args.apply:
        mode = "已永久删除" if args.permanent else "已移入回收站"
    else:
        mode = "dry-run(未改动)"
    print(f"\n{mode}: {n_ok}/{len(targets)} 个, {human(ok_bytes) if ok_bytes else '-'}")
    if args.json:
        print(json.dumps(results, ensure_ascii=False, indent=1))


def cmd_audit(args) -> None:
    disk = shutil.disk_usage(args.path)
    top_items = es_query([f"size:>{norm_size_arg(args.min_size)}"], path=args.path,
                         limit=args.top, sort_size=True)
    dir_items = es_query(["size:>10mb"], path=args.path, timeout=300)
    root = args.path.rstrip("\\")
    agg = defaultdict(int)
    for it in dir_items:
        fn = it["filename"]
        if not fn.lower().startswith(root.lower() + "\\"):
            continue
        rel = fn[len(root) + 1:]
        parts = rel.split("\\")
        key = "\\".join([root] + parts[:-1][:2]) if len(parts) > 1 else root
        agg[key] += it.get("size", 0)
    top_dirs = sorted(agg.items(), key=lambda kv: -kv[1])[:args.top]
    cutoff = (datetime.now() - timedelta(days=90)).strftime("%Y-%m-%d")
    junk_items = es_query([f"size:>{norm_size_arg(args.min_size)}", f"dm:<{cutoff}", f"ext:{JUNK_EXTS}"],
                          path=args.path, sort_size=True, timeout=300)
    junk_items = [i for i in junk_items if not is_protected(i["filename"]) and not _junk_skip(i["filename"])]

    if args.json:
        print(json.dumps({
            "path": args.path, "total": disk.total, "used": disk.used, "free": disk.free,
            "top_files": [{"size": i.get("size", 0), "date": fmt_date(i.get("date_modified")),
                           "path": i["filename"]} for i in top_items],
            "top_dirs": [{"path": k, "size": v} for k, v in top_dirs],
            "junk90d": {"count": len(junk_items), "size": sum(i.get("size", 0) for i in junk_items),
                        "items": [{"size": i.get("size", 0), "date": fmt_date(i.get("date_modified")),
                                   "path": i["filename"]} for i in junk_items[:args.top]]},
        }, ensure_ascii=False, indent=1))
        return

    print("=" * 70)
    print(f"磁盘 {args.path}: 总 {human(disk.total)} / 已用 {human(disk.used)} / 剩余 {human(disk.free)}")
    print("=" * 70)
    print(f"\n## 最大文件 Top {len(top_items)} (> {args.min_size})")
    print_table([[human(i.get("size", 0)), fmt_date(i.get("date_modified")), i["filename"]]
                 for i in top_items], ["大小", "修改日期", "路径"])
    print(f"\n## 目录占用 Top {len(top_dirs)} (按前两级目录聚合, 只算 >10MB 文件)")
    print_table([[human(v), k] for k, v in top_dirs], ["占用", "目录"])
    print(f"\n## 老旧大文件候选 (> {args.min_size}, 90 天未改, 安装包/压缩包/日志/临时文件)")
    print(f"共 {len(junk_items)} 个, 合计 {human(sum(i.get('size', 0) for i in junk_items))}")
    print_table([[human(i.get("size", 0)), fmt_age(i.get("date_modified")), i["filename"]]
                 for i in junk_items[:args.top]], ["大小", "年龄", "路径"])
    print("\n提示: 以上只是体检结果。把想删的路径写进文件后运行 `evclean.py clean --paths 文件 --apply` 移入回收站")


# ---------- CLI ----------

def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(
        prog="evclean.py",
        description="用 Everything 索引(es.exe)做秒级磁盘体检与清理候选的小工具。默认只读, 删除走回收站。",
        formatter_class=argparse.RawDescriptionHelpFormatter,
        epilog="示例:\n"
               "  evclean.py audit --path C:\\\n"
               "  evclean.py top --min-size 200mb --limit 25\n"
               "  evclean.py dirs --path C:\\ --depth 2 --limit 20\n"
               "  evclean.py junk --days 90 --min-size 50mb\n"
               "  evclean.py clean --paths to_delete.txt --apply\n")
    p.add_argument("--es", help="es.exe 路径")
    sub = p.add_subparsers(dest="cmd", required=True)

    t = sub.add_parser("top", help="全盘最大文件排行")
    t.add_argument("--path", help="限定范围, 如 C:\\Users")
    t.add_argument("--min-size", default="100mb")
    t.add_argument("--limit", type=int, default=30)
    t.add_argument("--json", action="store_true")
    t.set_defaults(func=cmd_top)

    d = sub.add_parser("dirs", help="目录占用排行 (按深度聚合)")
    d.add_argument("--path", default="C:\\")
    d.add_argument("--depth", type=int, default=2)
    d.add_argument("--min-file-size", default="10mb")
    d.add_argument("--limit", type=int, default=20)
    d.add_argument("--json", action="store_true")
    d.set_defaults(func=cmd_dirs)

    j = sub.add_parser("junk", help="老旧安装包/压缩包/日志/临时文件候选")
    j.add_argument("--path")
    j.add_argument("--days", type=int, default=90, help="多少天前修改的文件 (默认 90)")
    j.add_argument("--min-size", default="50mb")
    j.add_argument("--ext", default=JUNK_EXTS)
    j.add_argument("--limit", type=int, default=40)
    j.add_argument("--all", action="store_true", help="包含系统目录 (默认跳过)")
    j.add_argument("--json", action="store_true")
    j.set_defaults(func=cmd_junk)

    c = sub.add_parser("clean", help="把清单里的路径移入回收站 (默认 dry-run)")
    c.add_argument("--paths", required=True, help="路径清单文件, 一行一个; '-' 从 stdin 读")
    c.add_argument("--apply", action="store_true", help="真正删除 (不加只预览)")
    c.add_argument("--permanent", action="store_true", help="配合 --apply: 直接永久删除(不进回收站), 适合缓存类")
    c.add_argument("--force", action="store_true", help="允许受保护路径 (慎用)")
    c.add_argument("--json", action="store_true")
    c.set_defaults(func=cmd_clean)

    a = sub.add_parser("audit", help="一站式体检: 磁盘+大文件+目录+老旧候选")
    a.add_argument("--path", default="C:\\")
    a.add_argument("--min-size", default="100mb")
    a.add_argument("--top", type=int, default=10)
    a.add_argument("--json", action="store_true")
    a.set_defaults(func=cmd_audit)
    return p


def main() -> None:
    args = build_parser().parse_args()
    if getattr(args, "es", None):
        ES_CANDIDATES.insert(0, args.es)
    args.func(args)


if __name__ == "__main__":
    main()
