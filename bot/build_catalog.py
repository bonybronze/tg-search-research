"""Build name pairs and narrowly scoped tag-to-title links from a Bangumi Archive zip."""
import argparse
from collections import defaultdict
import json
from pathlib import Path
from zipfile import ZipFile


def compile_catalog(lines):
    subjects = []
    topics = defaultdict(list)
    for line in lines:
        item = json.loads(line)
        if item['type'] not in (1, 2, 4):
            continue
        cn, original = (item[k].strip() for k in ('name_cn', 'name'))
        tags = item.get('tags') or []
        if not (3 <= len(cn) <= 48 and 3 <= len(original) <= 48 and cn.lower() != original.lower()):
            continue
        if not any(t['count'] >= 5 for t in tags):
            continue
        subjects.append([item['id'], cn, original, bool(item['nsfw']), item['type']])
        for tag in tags:
            key = tag['name'].lower().strip()
            if tag['count'] < 5 or not 4 <= len(key) <= 24 or key.isdecimal():
                continue
            topics[key].append((tag['count'], item['id']))
    # Common tags (e.g. a genre or release year) are not small collections.
    return {'subjects': subjects, 'topics': {
        key: [mid for _, mid in sorted(items, reverse=True)]
        for key, items in topics.items() if 2 <= len(items) <= 12
    }}


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('archive', type=Path)
    p.add_argument('--out', type=Path, required=True)
    args = p.parse_args()
    with ZipFile(args.archive) as archive, archive.open('subject.jsonlines') as stream:
        data = compile_catalog(stream)
    if not data['subjects']:
        raise ValueError('No title pairs; refusing to replace catalog')
    tmp = args.out.with_suffix('.tmp')
    tmp.write_text(json.dumps(data, ensure_ascii=False, separators=(',', ':')))
    tmp.replace(args.out)
    print(len(data['subjects']), 'name pairs;', len(data['topics']), 'narrow tags')


if __name__ == '__main__':
    main()
