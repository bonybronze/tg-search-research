#!/usr/bin/env python3
"""Build a compact, general corpus-derived pinyin -> Chinese title index from catalog.json."""
import json
import pathlib
import re
import sys
from collections import defaultdict

from pypinyin import lazy_pinyin

# High-frequency general domain terms so pure-pinyin category queries also resolve
GENERAL_TERMS = [
    "美剧", "韩剧", "日剧", "英剧", "泰剧", "电影", "动漫", "动画", "里番", "番剧",
    "漫画", "本子", "小说", "电子书", "音乐", "游戏", "软件", "工具", "教程", "课程",
    "插件", "脚本", "源码", "破解", "汉化", "存档", "模组", "模型", "素材", "壁纸",
    "写真", "视频", "直播", "吃瓜", "资讯", "新闻", "学信网", "王者荣耀", "和平精英",
    "原神", "星铁", "崩坏", "明日方舟", "碧蓝档案", "绝区零", "火影忍者", "海贼王",
    "三体", "老友记", "黑神话", "我的世界", "自然之需", "虚拟终点", "十二神器", "死馆",
]

CJK_ONLY = re.compile(r"^[\u4e00-\u9fff]{2,10}$")


def to_pinyin(text):
    return "".join(lazy_pinyin(text)).lower()


def main():
    catalog_path = pathlib.Path(sys.argv[1] if len(sys.argv) > 1 else "/tmp/tgsearch_catalog.json")
    out_path = pathlib.Path(sys.argv[2] if len(sys.argv) > 2 else "/tmp/pinyin_index.json")

    data = json.loads(catalog_path.read_text(encoding="utf-8"))
    subjects = data.get("subjects") or []

    mapping = defaultdict(list)
    seen_pair = set()

    def add(title):
        t = (title or "").strip()
        if not CJK_ONLY.match(t):
            return
        py = to_pinyin(t)
        if not (4 <= len(py) <= 32) or not py.isascii() or not py.isalpha():
            return
        if (py, t) in seen_pair:
            return
        if len(mapping[py]) >= 3:
            return
        seen_pair.add((py, t))
        mapping[py].append(t)

    # Seed general category/domain terms first so they win top slot on collisions
    for t in GENERAL_TERMS:
        add(t)

    # Index all pure-CJK titles from Bangumi catalog (40k+ subjects)
    for s in subjects:
        if isinstance(s, dict):
            add(s.get("title"))
        elif isinstance(s, (list, tuple)) and len(s) >= 2:
            add(s[1])

    out = dict(sorted(mapping.items()))
    out_path.write_text(json.dumps(out, ensure_ascii=False, separators=(",", ":")), encoding="utf-8")
    print(f"Built {out_path}: {len(out)} pinyin keys from {len(subjects)} subjects ({out_path.stat().st_size / 1024:.1f} KiB)")


if __name__ == "__main__":
    main()
