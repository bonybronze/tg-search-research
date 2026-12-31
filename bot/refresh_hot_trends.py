#!/usr/bin/env python3
"""Auto-update hot search keywords & industry recommendations (direct, 0 VPS bandwidth)."""
import datetime
import json
import os
import pathlib
import re
import urllib.request

ROOT = pathlib.Path(os.environ.get("TGSEARCH_ROOT", "/mnt/usb/radxa-home/tgs"))
OUT_FILE = ROOT / "hot_trends.json"
BEH_FILE = ROOT / "behavior.json"
UA = "Mozilla/5.0 (X11; Linux aarch64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/128.0.0.0 Safari/537.36"

# Curated industry/domain recommendation seeds (auto-augmented with live behavior + hot lists)
INDUSTRY_RULES = {
    "AI与编程": ["ai", "gpt", "deepseek", "llm", "大模型", "ai模型", "lora", "python", "rust", "源码", "开源", "github", "api", "agent"],
    "游戏与模组": ["游戏", "王者荣耀", "3d模型", "blender", "原神", "黑神话", "我的世界", "mod", "破解", "apk", "switch", "steam", "自瞄", "辅助"],
    "影视与动漫": ["电影", "4k", "动漫", "里番", "漫画", "euphoria", "三体", "美剧", "日剧", "番剧", "mmd"],
    "软件与工具": ["破解", "vip", "软件", "插件", "脚本", "教程", "windows", "android", "工具", "汉化"],
}


def is_clean_term(s):
    s = (s or "").strip()
    if not (2 <= len(s) <= 24):
        return False
    if s.startswith(("/", "#", "@")):
        return False
    return bool(re.search(r"[A-Za-z\u4e00-\u9fff]", s))


def http_get_json(url, timeout=6):
    req = urllib.request.Request(url, headers={"User-Agent": UA, "Accept-Language": "zh-CN,zh;q=0.9"})
    with urllib.request.urlopen(req, timeout=timeout) as r:
        return json.loads(r.read(500_000).decode("utf-8", "replace"))


def fetch_bilibili_hot(limit=12):
    try:
        data = http_get_json("https://api.bilibili.com/x/web-interface/search/square?limit=15")
        items = (((data.get("data") or {}).get("trending") or {}).get("list")) or []
        out = []
        for it in items:
            kw = (it.get("keyword") or it.get("show_name") or "").strip()
            if 2 <= len(kw) <= 20:
                out.append(kw)
            if len(out) >= limit:
                break
        return out
    except Exception:
        return []


def fetch_baidu_hot(limit=12):
    try:
        req = urllib.request.Request(
            "https://top.baidu.com/board?tab=realtime",
            headers={"User-Agent": UA, "Accept-Language": "zh-CN,zh;q=0.9"},
        )
        with urllib.request.urlopen(req, timeout=6) as r:
            html = r.read(600_000).decode("utf-8", "replace")
        words = re.findall(r'"word":"([^"]{2,24})"', html)
        out = []
        seen = set()
        for w in words:
            w = w.strip()
            if w and w not in seen and not w.startswith("http"):
                seen.add(w)
                out.append(w)
            if len(out) >= limit:
                break
        return out
    except Exception:
        return []


def load_behavior_queries(limit=20):
    if not BEH_FILE.exists():
        return []
    try:
        d = json.loads(BEH_FILE.read_text(encoding="utf-8"))
        qs = d.get("queries") or {}
        ranked = sorted(
            qs.items(),
            key=lambda kv: -float(kv[1].get("searches", 0)) if isinstance(kv[1], dict) else 0,
        )
        return [k for k, _ in ranked if isinstance(k, str) and is_clean_term(k)][:limit]
    except Exception:
        return []


def build_industries(pool):
    out = {k: [] for k in INDUSTRY_RULES}
    for term in pool:
        low = term.lower()
        for ind, keys in INDUSTRY_RULES.items():
            if any(k in low for k in keys) and term not in out[ind]:
                out[ind].append(term)
    # Keep top 8 per industry with clean fallback seeds
    seeds = {
        "AI与编程": ["DeepSeek", "Blender", "AI", "GitHub", "Python"],
        "游戏与模组": ["王者荣耀", "我的世界", "自然之需", "APK", "破解"],
        "影视与动漫": ["4K电影", "动漫", "三体", "MMD", "Euphoria"],
        "软件与工具": ["VIP", "插件", "脚本", "教程", "工具"],
    }
    for ind, s_list in seeds.items():
        for s in s_list:
            if len(out[ind]) >= 8:
                break
            if not any(x.lower() == s.lower() for x in out[ind]):
                out[ind].append(s)
        out[ind] = out[ind][:8]
    return out


def main():
    bili = fetch_bilibili_hot(10)
    baidu = fetch_baidu_hot(10)
    beh = load_behavior_queries(20)

    # Blend: local real behavior first, then Bilibili (tech/ACG/gaming), then Baidu realtime
    hot_queries = []
    seen = set()
    for term in beh[:6] + bili[:6] + baidu[:6]:
        low = term.lower()
        if low not in seen:
            seen.add(low)
            hot_queries.append(term)

    industries = build_industries(beh + bili + baidu)
    now_iso = datetime.datetime.now(datetime.timezone(datetime.timedelta(hours=8))).isoformat(timespec="seconds")
    payload = {
        "updated_at": now_iso,
        "sources": {
            "behavior": len(beh),
            "bilibili": len(bili),
            "baidu": len(baidu),
        },
        "hot_queries": hot_queries[:16],
        "industries": industries,
    }
    tmp = OUT_FILE.with_suffix(".json.tmp")
    tmp.write_text(json.dumps(payload, ensure_ascii=False, indent=2), encoding="utf-8")
    tmp.replace(OUT_FILE)
    print(f"Updated hot_trends.json: {len(payload['hot_queries'])} hot_queries, sources={payload['sources']}")


if __name__ == "__main__":
    main()
