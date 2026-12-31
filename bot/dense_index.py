"""Local-only E5 document embeddings: incrementally cache normalized vectors in SQLite."""
from contextlib import closing
import hashlib
import json
import re
import sqlite3
from pathlib import Path

import faiss
import numpy as np
import onnxruntime as ort
from tokenizers import Tokenizer

SCHEMA = 1
DIM = 384
PUBLIC_NAME = re.compile(r'[A-Za-z][A-Za-z0-9_]{3,31}\Z')
CATEGORIES = ('game', 'software', 'ebook', 'music', 'news', 'other', 'video', 'image')


def readonly(path):
    return sqlite3.connect(Path(path).resolve().as_uri() + '?mode=ro', uri=True)


class Encoder:
    def __init__(self, model, tokenizer):
        hashes = []
        for path in (model, tokenizer):
            with path.open('rb') as stream:
                hashes.append(hashlib.file_digest(stream, 'sha256').hexdigest())
        self.signature = f'e5:{SCHEMA}:192:' + ':'.join(hashes)
        self.tokens = Tokenizer.from_file(str(tokenizer))
        self.tokens.enable_truncation(max_length=192)
        self.tokens.enable_padding(pad_id=self.tokens.token_to_id('<pad>'), pad_token='<pad>')
        options = ort.SessionOptions()
        options.intra_op_num_threads = 4
        options.inter_op_num_threads = 1
        self.session = ort.InferenceSession(str(model), options, providers=['CPUExecutionProvider'])

    def encode(self, texts, prefix):
        tokens = self.tokens.encode_batch([prefix + ': ' + text for text in texts])
        ids = np.array([t.ids for t in tokens], dtype=np.int64)
        mask = np.array([t.attention_mask for t in tokens], dtype=np.int64)
        hidden, = self.session.run(['last_hidden_state'], {
            'input_ids': ids, 'attention_mask': mask, 'token_type_ids': np.zeros_like(ids),
        })
        weights = mask.astype(np.float32)[..., None]
        vectors = np.ascontiguousarray((hidden * weights).sum(1) / weights.sum(1), dtype=np.float32)
        if vectors.shape[1] != DIM:
            raise ValueError('Unexpected E5 embedding dimension')
        faiss.normalize_L2(vectors)
        return vectors


def public_documents(db, preview, cap):
    # Deterministic per-category sample for the pilot, not a whole-corpus index.
    with closing(readonly(db)) as conn:
        for category in CATEGORIES:
            rows = conn.execute('''SELECT m.channel,m.id,c.title,c.username,m.file_name,m.text,m.date_ts,m.size,m.category
               FROM messages AS m JOIN channels AS c ON m.channel=c.cid
               WHERE c.username<>'' AND c.kind='broadcast' AND m.category=? AND (length(m.text)>=25 OR length(m.file_name)>=8)
               ORDER BY m.date_ts DESC,m.channel,m.id LIMIT ?''', (category, cap))
            for cid, mid, source, username, filename, text, date, size, cat in rows:
                if PUBLIC_NAME.fullmatch(username) and mid > 0:
                    yield document(cid, mid, source, username, filename, text, date, size, cat, 'indexed')
    for r in json.loads(preview.read_text())[:10000] if preview else []:
        username = r['username']
        if PUBLIC_NAME.fullmatch(username) and r['id'] > 0:
            yield document('public:' + username.lower(), r['id'], r['title'], username,
                           '', r['text'], r['date'], None, 'other', 'public')


def document(cid, mid, channel_title, username, filename, body, date, size, category, source):
    url = f'https://t.me/{username}/{mid}'
    return dict(channel=cid, msg_id=mid, channel_title=channel_title, channel_username=username,
                fname=filename, title=filename or body[:60], body=body[:900], date=date, size=size,
                category=category, source=source, link=url, link_app=url, match_kind='vector')


def passage(doc):
    # Skip explicit ad/recruitment preambles in this quality-first sample.
    body = doc['body'].lstrip()
    if body.startswith(('广告', '赞助商:', '赞助商：')):
        return ''
    return ' '.join((doc['fname'][:240] + '\n' + body).split())


def update(path, docs, encoder):
    # One transaction means readers see a complete old or new snapshot, even if interrupted.
    with closing(sqlite3.connect(path)) as conn, conn:
        conn.execute('CREATE TABLE IF NOT EXISTS dense (key TEXT PRIMARY KEY, sig TEXT, meta TEXT, vec BLOB NOT NULL) WITHOUT ROWID')
        conn.execute('CREATE TABLE IF NOT EXISTS encoder_info (signature TEXT NOT NULL)')
        conn.execute('BEGIN IMMEDIATE')
        conn.execute('CREATE TEMP TABLE keep (key TEXT PRIMARY KEY) WITHOUT ROWID')
        previous = dict(conn.execute('SELECT key,sig FROM dense'))
        pending = []
        reused = encoded = 0

        def flush():
            for (key, sig, meta, _), v in zip(pending, encoder.encode([r[3] for r in pending], 'passage'), strict=True):
                conn.execute('INSERT OR REPLACE INTO dense VALUES (?,?,?,?)', (key, sig, meta, v.tobytes()))
            pending.clear()

        for doc in docs:
            key = f"{doc['channel_username'].lower()}:{doc['msg_id']}"
            text = passage(doc)
            if not text or not conn.execute('INSERT OR IGNORE INTO keep VALUES (?)', (key,)).rowcount:
                continue
            sig = hashlib.sha256((encoder.signature + '\0' + text).encode()).hexdigest()
            meta = json.dumps(doc, ensure_ascii=False)
            if previous.get(key) == sig:
                conn.execute('UPDATE dense SET meta=? WHERE key=? AND meta<>?', (meta, key, meta))
                reused += 1
            else:
                pending.append((key, sig, meta, text))
                encoded += 1
                if len(pending) == 24:
                    flush()
                    if encoded % 480 == 0:
                        print(f'encoded {encoded}', flush=True)
        if pending:
            flush()
        if not (encoded or reused):
            raise ValueError('Empty input; refusing to replace index')
        removed = conn.execute('DELETE FROM dense WHERE key NOT IN (SELECT key FROM keep)').rowcount
        conn.execute('DELETE FROM encoder_info')
        conn.execute('INSERT INTO encoder_info VALUES (?)', (encoder.signature,))
    return {'encoded': encoded, 'reused': reused, 'removed': removed}


class DenseSearch:
    def __init__(self, path, encoder):
        self.encoder = encoder
        with closing(readonly(path)) as conn:
            stored = conn.execute('SELECT signature FROM encoder_info').fetchone()
            if stored != (encoder.signature,):
                raise ValueError('Vector DB uses a different encoder; run build with these weights')
            rows = conn.execute('SELECT meta, vec FROM dense ORDER BY key').fetchall()
        self.docs = [json.loads(meta) for meta, _ in rows]
        self.index = faiss.IndexFlatIP(DIM)
        self.index.add(np.vstack([np.frombuffer(vec, dtype=np.float32) for _, vec in rows]))

    def search(self, q, limit):
        vector = self.encoder.encode([q], 'query')
        scores, positions = self.index.search(vector, min(limit, len(self.docs)))
        return [dict(self.docs[pos], vector_score=round(float(score), 4))
                for score, pos in zip(scores[0], positions[0], strict=True) if pos >= 0]
