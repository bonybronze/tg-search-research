#!/usr/bin/env python3
"""Build a general, zero-hardcode corpus_vocab.json for non-ACG creators, channels, hashtags & codes."""
import collections
import json
import os
import pathlib
import re
import sys

ROOT = pathlib.Path(sys.argv[1] if len(sys.argv) > 1 else os.environ.get("TGSEARCH_ROOT", "/mnt/usb/radxa-home/tgs"))
OUT = pathlib.Path(sys.argv[2] if len(sys.argv) > 2 else str(ROOT / "corpus_vocab.json"))
MAX_TERMS = 12000

TOKEN_ASCII = re.compile(r"[A-Za-z][A-Za-z0-9_]{2,23}")
TOKEN_TAG = re.compile(r"[#@]([A-Za-z0-9_\u4e00-\u9fff]{2,20})")
TOKEN_CJK = re.compile(r"[\u4e00-\u9fff]{2,12}")
STOP_ASCII = {
    "http", "https", "www", "com", "org", "net", "top", "html", "php", "mp4", "mkv",
    "avi", "mov", "zip", "rar", "7z", "apk", "exe", "pdf", "jpg", "jpeg", "png", "gif",
    "webp", "json", "txt", "the", "and", "for", "with", "from", "this", "that", "you",
    "your", "are", "was", "have", "has", "not", "but", "all", "new", "one", "out", "can",
    "get", "more", "now", "like", "time", "video", "file", "link", "free", "click",
    "join", "channel", "group", "share", "update", "version", "download", "telegram",
}


def load_json(path):
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except Exception:
        return None


def main():
    counts = collections.Counter()
    priority = set()

    def add(term, weight=1, prio=False):
        t = (term or "").strip().strip("#@").lower()
        if not (3 <= len(t) <= 24) and not (len(t) == 2 and re.fullmatch(r"[\u4e00-\u9fff]{2}", t)):
            return
        if t in STOP_ASCII or t.isdigit() or t.startswith("/"):
            return
        if not re.search(r"[a-z\u4e00-\u9fff]", t):
            return
        counts[t] += weight
        if prio:
            priority.add(t)

    # 1. Indexed channel titles & usernames (highest signal)
    ch = load_json(ROOT / "index" / "channels.json") or []
    for item in ch:
        if not isinstance(item, dict):
            continue
        add(item.get("username"), weight=8, prio=True)
        title = item.get("title") or ""
        if re.fullmatch(r"[A-Za-z0-9_\u4e00-\u9fff]{2,20}", title.strip()):
            add(title, weight=5, prio=True)
        for m in TOKEN_ASCII.findall(title):
            add(m, weight=4, prio=True)
        for m in TOKEN_CJK.findall(title):
            add(m, weight=3)

    # 2. Public directory channel usernames & titles
    di = load_json(ROOT / "directory.json") or []
    if isinstance(di, dict):
        di = di.get("items") or di.get("channels") or []
    for item in di:
        if not isinstance(item, dict):
            continue
        add(item.get("username"), weight=4, prio=True)
        for m in TOKEN_ASCII.findall(item.get("title") or ""):
            add(m, weight=2)
        for m in TOKEN_CJK.findall(item.get("title") or ""):
            add(m, weight=2)

    # 3. Public posts: hashtags, @mentions, usernames, ASCII identifiers
    posts = load_json(ROOT / "public_posts.json") or []
    for p in posts:
        if not isinstance(p, dict):
            continue
        add(p.get("username"), weight=5, prio=True)
        text = p.get("text") or ""
        for m in TOKEN_TAG.findall(text):
            add(m, weight=3)
        for m in TOKEN_ASCII.findall(text):
            add(m, weight=1)

    # 4. Self-learning from behavior.json: queries with stays > 0 or searches >= 2
    beh = load_json(ROOT / "behavior.json") or {}
    for q, info in (beh.get("queries") or {}).items():
        if not isinstance(info, dict):
            continue
        if float(info.get("stays", 0)) > 0 or float(info.get("searches", 0)) >= 2.0:
            if re.fullmatch(r"[A-Za-z0-9_\u4e00-\u9fff]{2,20}", q.strip()):
                add(q, weight=6, prio=True)

    # Keep all priority terms + top frequency terms up to MAX_TERMS
    selected = sorted(
        counts.keys(),
        key=lambda t: (0 if t in priority else 1, -counts[t], t),
    )[:MAX_TERMS]
    selected.sort()

    tmp = OUT.with_suffix(".json.tmp")
    tmp.write_text(json.dumps(selected, ensure_ascii=False, separators=(",", ":")), encoding="utf-8")
    tmp.replace(OUT)
    print(f"Built {OUT}: {len(selected)} vocab terms ({OUT.stat().st_size / 1024:.1f} KiB)")


if __name__ == "__main__":
    main()
