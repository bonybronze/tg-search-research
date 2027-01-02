#!/usr/bin/env python3
"""Reproducible search regression baseline for tgsearch (metrics: hit rate, P50/P95, source mix)."""
import datetime
import json
import statistics
import sys
import time
import urllib.parse
import urllib.request

BASE = sys.argv[1] if len(sys.argv) > 1 else "http://127.0.0.1:8080"

# Diverse regression set spanning exact CJK, English, mixed, alias/fuzzy, and cold/fallback queries
CASES = [
    ("exact_cjk", "三体", True),
    ("exact_cjk", "王者荣耀", True),
    ("exact_cjk", "电影", True),
    ("exact_cjk", "明日方舟", True),
    ("exact_cjk", "碧蓝档案", True),
    ("exact_en", "blender", True),
    ("exact_en", "python", True),
    ("exact_en", "euphoria", True),
    ("mixed", "blender 3d", True),
    ("mixed", "王者荣耀 3D 模型", True),
    ("alias", "虚拟终点", True),
    ("alias", "十二神器", True),
    ("alias", "死馆", True),
    ("pinyin", "meiju", True),
    ("pinyin", "wangzherongyao", True),
    ("pinyin", "santi", True),
    ("pinyin", "mingrifangzhou", True),
    ("pinyin", "xunizhongdian", True),
    ("pinyin_fuzzy", "laoyouj", True),
    ("semantic_e5", "minecraft survival mod", True),
    ("typo", "eurphoria", True),
    ("typo", "死官", True),
    ("typo", "勇士大战魔王娘", True),
    ("prefix_typo", "+游戏勇士大战魔王娘", True),
    ("creator_fuzzy", "sunny777", True),
    ("code_norm", "fc2-5008686", True),
    ("fallback_cold", "自然之需", True),
    ("fallback_cold", "blender 王者模型", True),
]


def query_api(q):
    url = f"{BASE}/api/search?" + urllib.parse.urlencode({"q": q, "limit": 5})
    t0 = time.monotonic()
    with urllib.request.urlopen(url, timeout=10) as r:
        data = json.loads(r.read().decode("utf-8"))
    elapsed_ms = (time.monotonic() - t0) * 1000.0
    hits = data.get("hits") or []
    sources = sorted({h.get("source") or "unknown" for h in hits})
    return int(data.get("total") or 0), elapsed_ms, sources


def main():
    results = []
    latencies = []
    local_hits = 0
    total_hits = 0
    for group, q, expect_hit in CASES:
        total, ms, srcs = query_api(q)
        latencies.append(ms)
        ok = (total > 0) if expect_hit else True
        if total > 0:
            total_hits += 1
        if any(s != "web" for s in srcs):
            local_hits += 1
        results.append({
            "group": group,
            "query": q,
            "total": total,
            "ms": round(ms, 1),
            "sources": srcs,
            "ok": ok,
        })
        flag = "PASS" if ok else "FAIL"
        print(f"[{flag}] {group:13s} {q:20s} total={total:4d} {ms:6.1f}ms sources={srcs}")

    latencies.sort()
    p50 = statistics.median(latencies)
    p95 = latencies[min(len(latencies) - 1, int(len(latencies) * 0.95))]
    summary = {
        "timestamp": datetime.datetime.now(datetime.timezone(datetime.timedelta(hours=8))).isoformat(timespec="seconds"),
        "base": BASE,
        "cases": len(CASES),
        "hit_rate": round(total_hits / len(CASES), 3),
        "local_hit_rate": round(local_hits / len(CASES), 3),
        "zero_hit_rate": round((len(CASES) - total_hits) / len(CASES), 3),
        "p50_ms": round(p50, 1),
        "p95_ms": round(p95, 1),
        "results": results,
    }
    print("\nSUMMARY:", json.dumps({k: v for k, v in summary.items() if k != "results"}, ensure_ascii=False))
    if len(sys.argv) > 2:
        with open(sys.argv[2], "w", encoding="utf-8") as f:
            json.dump(summary, f, ensure_ascii=False, indent=2)
    return 0 if all(r["ok"] for r in results) else 1


if __name__ == "__main__":
    raise SystemExit(main())
