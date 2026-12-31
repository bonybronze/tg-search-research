"""Compile multilingual E5 term neighbours locally, without sending messages to a model API."""
import argparse
import json
import re
import sqlite3
from pathlib import Path

import numpy as np
import onnxruntime as ort
from opencc import OpenCC
from tokenizers import Tokenizer


def embed(terms, tokenizer, model):
    # E5 symmetric retrieval uses query: on both sides. Mask padding before pooling.
    tok = Tokenizer.from_file(str(tokenizer))
    tok.enable_padding(pad_id=tok.token_to_id('<pad>'), pad_token='<pad>')
    tok.enable_truncation(max_length=48)
    opts = ort.SessionOptions()
    opts.intra_op_num_threads = 4
    session = ort.InferenceSession(str(model), opts, providers=['CPUExecutionProvider'])
    batches = []
    for start in range(0, len(terms), 64):
        encoded = tok.encode_batch(['query: ' + s for s in terms[start:start + 64]])
        ids = np.array([e.ids for e in encoded], dtype=np.int64)
        mask = np.array([e.attention_mask for e in encoded], dtype=np.int64)
        inputs = {'input_ids': ids, 'attention_mask': mask, 'token_type_ids': np.zeros_like(ids)}
        hidden, = session.run(['last_hidden_state'], inputs)
        vec = (hidden * mask[..., None].astype('f')).sum(1) / mask.sum(1, keepdims=True).astype('f')
        batches.append(vec / np.maximum(np.linalg.norm(vec, axis=1, keepdims=True), 1e-8))
    return np.vstack(batches)


def vocabulary(db):
    with sqlite3.connect(db.resolve().as_uri() + '?mode=ro', uri=True) as conn:
        # Do not export private group vocabulary into a publicly searchable graph.
        rows = conn.execute('''SELECT tag, count(*) AS n FROM tags JOIN channels ON channel=cid
            WHERE username <> '' AND length(tag) BETWEEN 2 AND 28
            GROUP BY tag HAVING n >= 2 ORDER BY n DESC,tag LIMIT 30000''')
        return {s.lower().strip() for s, _ in rows if re.fullmatch(r'[\w +.-]+', s)
                and any(c.isalpha() for c in s) and not re.search(r'\d{5}|_bot$', s, re.I)}


def neighbours(terms, vec, threshold):
    # Blocked exact k-NN: keep only reciprocal neighbours, never materialise N².
    k = min(5, len(terms))
    best = []
    for start in range(0, len(terms), 256):
        scores = vec[start:start + 256] @ vec.T
        for i, row in enumerate(scores, start):
            row[i] = -1
            best.append({int(j): round(float(row[j]), 5) for j in np.argpartition(-row, k-1)[:k]
                         if row[j] >= threshold})
    for i, row in enumerate(best):
        for j, score in sorted(row.items(), key=lambda pair: -pair[1]):
            if i not in best[j]:
                continue
            a, b = terms[i], terms[j]
            if re.findall(r'\d+', a) != re.findall(r'\d+', b):
                continue
            # A shared string stem alone is weak evidence for entity equivalence.
            if a in b or b in a:
                continue
            yield a, b, score


def main():
    p = argparse.ArgumentParser(description=__doc__)
    for name in ['db', 'model', 'tokenizer', 'out']:
        p.add_argument('--' + name, type=Path, required=True)
    p.add_argument('--threshold', type=float, default=0.94)
    args = p.parse_args()
    vocab = vocabulary(args.db)
    groups = [line.strip().split('|') for line in Path(__file__).with_name('aliases.txt').read_text().splitlines()
              if line.strip() and not line.startswith('#')]
    vocab.update(s for group in groups for s in group)
    if not vocab:
        raise ValueError('No vocabulary')
    terms = sorted(vocab, key=lambda t: (len(t), t))
    print('Encoding', len(terms), 'terms', flush=True)
    vec = embed(terms, args.tokenizer, args.model)
    graph = {}
    for a, b, score in neighbours(terms, vec, args.threshold):
        graph.setdefault(a, []).append([b, score])
    s2t, t2s = OpenCC('s2t'), OpenCC('t2s')
    variants = sorted({tuple(sorted({s, s2t.convert(s), t2s.convert(s)})) for s in terms})
    data = {'model': 'multilingual-e5-small', 'neighbors': graph,
            'variants': [v for v in variants if len(v) > 1]}
    tmp = args.out.with_suffix('.tmp')
    tmp.write_text(json.dumps(data, ensure_ascii=False, separators=(',', ':')))
    tmp.replace(args.out)
    print(len(graph), 'E5 keys;', len(data['variants']), 'script groups')


if __name__ == '__main__':
    main()
