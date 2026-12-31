#!/usr/bin/env python3
"""Ultra-lightweight zero-hit web fallback via cn.bing.com (direct, 0 VPS bandwidth)."""
import html as htmllib
import json
import os
import re
import sys
import time
import urllib.parse
import urllib.request

CACHE_PATH = os.environ.get("TGSEARCH_WEB_CACHE", "/tmp/tgsearch_web_fallback_cache.json")
CACHE_TTL = 3600  # 1 hour
CACHE_MAX = 200
UA = "Mozilla/5.0 (X11; Linux aarch64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/128.0.0.0 Safari/537.36"


def clean(s):
    return htmllib.unescape(re.sub(r"<[^>]+>", "", s)).strip()


def load_cache():
    try:
        with open(CACHE_PATH, "r", encoding="utf-8") as f:
            data = json.load(f)
            return data if isinstance(data, dict) else {}
    except Exception:
        return {}


def save_cache(cache):
    try:
        if len(cache) > CACHE_MAX:
            items = sorted(cache.items(), key=lambda kv: kv[1].get("ts", 0))
            cache = dict(items[-CACHE_MAX:])
        tmp = CACHE_PATH + ".tmp"
        with open(tmp, "w", encoding="utf-8") as f:
            json.dump(cache, f, ensure_ascii=False)
        os.replace(tmp, CACHE_PATH)
    except Exception:
        pass


def fetch_bing(query, limit):
    url = "https://cn.bing.com/search?" + urllib.parse.urlencode({"q": query, "count": max(limit, 5)})
    req = urllib.request.Request(url, headers={
        "User-Agent": UA,
        "Accept-Language": "zh-CN,zh;q=0.9,en;q=0.8",
    })
    with urllib.request.urlopen(req, timeout=3.5) as r:
        body = r.read(300_000).decode("utf-8", "replace")
    blocks = re.findall(r'<li class="b_algo"[^>]*>(.*?)</li>', body, re.S)
    out = []
    for blk in blocks:
        m_h2 = re.search(r'<h2[^>]*>.*?<a[^>]*href="([^"]+)"[^>]*>(.*?)</a>', blk, re.S)
        if not m_h2:
            continue
        href = htmllib.unescape(m_h2.group(1)).strip()
        if not href.startswith(("http://", "https://")):
            continue
        title = clean(m_h2.group(2))[:100]
        m_sn = re.search(r"<p[^>]*>(.*?)</p>", blk, re.S)
        snippet = clean(m_sn.group(1))[:260] if m_sn else ""
        if not title:
            continue
        out.append({"title": title, "body": snippet, "link": href})
        if len(out) >= limit:
            break
    return out


def main():
    if len(sys.argv) < 2:
        print("[]")
        return 0
    query = sys.argv[1].strip()
    limit = int(sys.argv[2]) if len(sys.argv) >= 3 else 5
    limit = max(1, min(limit, 8))
    if not query or len(query) > 80:
        print("[]")
        return 0

    now = time.time()
    key = query.lower()
    cache = load_cache()
    ent = cache.get(key)
    if ent and now - ent.get("ts", 0) < CACHE_TTL:
        print(json.dumps((ent.get("items") or [])[:limit], ensure_ascii=False))
        return 0

    try:
        items = fetch_bing(query, limit)
    except Exception:
        items = []

    if items:
        cache[key] = {"ts": now, "items": items}
        save_cache(cache)

    print(json.dumps(items[:limit], ensure_ascii=False))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
