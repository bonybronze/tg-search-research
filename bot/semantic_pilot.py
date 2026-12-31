"""Local CLI pilot. Keep verified knowledge separate from recall scores."""
import argparse
import functools
import json
import os
from pathlib import Path
import subprocess
import sys
from time import perf_counter
import unicodedata
from urllib.parse import urlsplit

# -I keeps the working directory off sys.path. Only import sibling project code.
sys.path.insert(0, str(Path(__file__).resolve().parent))
from dense_index import DenseSearch, Encoder, public_documents, update


def key(text):
    return ''.join(unicodedata.normalize('NFKC', text).casefold().split())


def allowed(hit, safe):
    category = hit['category']
    return not safe or (hit['source'] != 'public' and category != 'adult' and not category.endswith('_adult'))


class HybridSearch:
    def __init__(self, lexical, dense, knowledge):
        self.lexical = functools.lru_cache(maxsize=128)(lexical)
        self.dense = dense
        self.entities = {r['id']: r for r in knowledge['entities']}
        self.relations = knowledge['relations']
        self.aliases = {}
        for entity in self.entities.values():
            for name in [entity['title'], *entity['aliases']]:
                k = key(name)
                old = self.aliases.get(k, entity['id'])
                self.aliases[k] = entity['id'] if old == entity['id'] else None

    def search(self, q, limit=12, safe=False):
        started = perf_counter()
        q = q.strip()
        if not 0 < len(q) <= 64 or '\0' in q:
            raise ValueError('Query must be 1–64 characters, without NULs')
        limit = min(max(limit, 1), 50)
        qkey = key(q)
        original = self.lexical(q)
        entity = self.entities.get(self.aliases.get(qkey))
        has_known_entity = entity is not None
        if safe and entity and entity.get('adult'):
            entity = None
        direct = [dict(hit, entity_id=entity['id'], evidence=entity['source'], match_kind='verified_alias')
                  for hit in self.lexical(entity['title']) if hit['match_kind'] == 'exact'] if entity else []
        related = []
        known_topic = False
        for rel in self.relations:
            if qkey not in {key(t) for t in rel['topics']} or rel['kind'] != 'related_not_member':
                continue
            known_topic = True
            target = self.entities[rel['entity']]
            if safe and target.get('adult'):
                continue
            related.extend(dict(hit, entity_id=target['id'], evidence=rel['source'],
                                relation_note=rel['note'], match_kind='related_not_member')
                           for hit in self.lexical(target['title']) if hit['match_kind'] == 'exact')
        # Always encode the original unexpanded question, including unseen phrases.
        encoded_start = perf_counter()
        vectors = self.dense.search(q, 50)
        vector_ms = round((perf_counter() - encoded_start) * 1000, 2)
        strong = {'exact', 'alias', 'topic'}
        # Entity and known-topic queries already have better evidence than cosine.
        # Do not show generic vector neighbours as if they were associated works.
        supplement = [] if has_known_entity or known_topic else [h for h in vectors if h['vector_score'] >= 0.82][:5]
        groups = [direct, (h for h in original if h['match_kind'] in strong), related,
                  (h for h in original if h['match_kind'] not in strong and h['source'] != 'catalog'),
                  (h for h in original if h['source'] == 'catalog'),
                  supplement]
        hits, seen, bodies = [], set(), set()
        for group in groups:
            for hit in group:
                url = urlsplit(hit['link'])
                if (url.scheme != 'https' or url.hostname not in {'t.me', 'bgm.tv'} or not allowed(hit, safe)):
                    continue
                identity = (url.hostname, url.path.lower())
                fingerprint = key(hit['body']) if not hit.get('fname') else ''
                if identity in seen or (hit['match_kind'] == 'vector' and len(fingerprint) >= 40 and fingerprint in bodies):
                    continue
                hits.append(hit)
                seen.add(identity)
                if len(fingerprint) >= 40:
                    bodies.add(fingerprint)
        return dict(query=q, encoder='multilingual-e5-small', vectors_searched=len(self.dense.docs),
                    baseline_top50=len(original), vector_ms=vector_ms,
                    elapsed_ms=round((perf_counter() - started) * 1000, 2), hits=hits[:limit])


def parser():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('--model', type=Path, required=True)
    p.add_argument('--tokenizer', type=Path, required=True)
    p.add_argument('--dense-db', type=Path, required=True)
    sub = p.add_subparsers(dest='mode', required=True)
    build = sub.add_parser('build')
    build.add_argument('--db', type=Path, required=True)
    build.add_argument('--public-posts', type=Path)
    build.add_argument('--per-category', type=int, default=230)
    query = sub.add_parser('query')
    query.add_argument('--tgsearch', type=Path, required=True)
    query.add_argument('--relations', type=Path, default=Path(__file__).with_name('relations.example.json'))
    query.add_argument('--limit', type=int, default=12)
    query.add_argument('--safe', action='store_true')
    query.add_argument('queries', nargs='*', help='Read one query per line from stdin if omitted')
    return p


def main():
    args = parser().parse_args()
    encoder = Encoder(args.model, args.tokenizer)
    if args.mode == 'build':
        if args.per_category <= 0 or (args.db.resolve() == args.dense_db.resolve() or
                args.dense_db.exists() and os.path.samefile(args.dense_db, args.db)):
            raise ValueError('Use a separate vector DB and a positive sample cap')
        print(json.dumps(update(args.dense_db, public_documents(args.db, args.public_posts, args.per_category), encoder)))
        return

    def lexical(q):
        result = subprocess.run([str(args.tgsearch.resolve()), 'cli', 'search', '--q=' + q, '--limit=50'],
                                capture_output=True, timeout=8, check=True)
        return json.loads(result.stdout)['hits']

    engine = HybridSearch(lexical, DenseSearch(args.dense_db, encoder), json.loads(args.relations.read_text()))
    for q in args.queries or sys.stdin:
        if q.strip():
            print(json.dumps(engine.search(q, args.limit, args.safe), ensure_ascii=False), flush=True)


if __name__ == '__main__':
    main()
