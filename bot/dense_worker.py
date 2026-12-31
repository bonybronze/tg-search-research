"""Private loopback encoder for Bot zero-result fallback. No Telegram API or query logs."""
import argparse
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
from pathlib import Path
import sys
from urllib.parse import parse_qs, urlsplit

sys.path.insert(0, str(Path(__file__).resolve().parent))
from dense_index import DenseSearch, Encoder


class LoopbackServer(HTTPServer):
    def get_request(self):
        request, address = super().get_request()
        request.settimeout(2)
        return request, address


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass  # do not retain user queries

    def reply(self, status, value):
        body = json.dumps(value, ensure_ascii=False).encode()
        self.send_response(status)
        self.send_header('Content-Type', 'application/json; charset=utf-8')
        self.send_header('Cache-Control', 'no-store')
        self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        if len(self.path) > 1200:
            self.reply(414, {'error': 'query too long'})
            return
        path = urlsplit(self.path)
        if path.path == '/health':
            self.reply(200, {'ok': True, 'model': 'multilingual-e5-small', 'documents': len(self.server.dense.docs)})
            return
        if path.path != '/search':
            self.reply(404, {'error': 'not found'})
            return
        fields = parse_qs(path.query, max_num_fields=4)
        q = fields.get('q', [''])[0].strip()
        if not 8 <= len(q) <= 64 or '\0' in q:
            self.reply(400, {'error': 'query must be 8–64 characters'})
            return
        results = []
        seen = set()
        for hit in self.server.dense.search(q, 16):
            if hit['vector_score'] < 0.82:
                break
            key = ' '.join(hit['body'].casefold().split()) or hit['link']
            if key not in seen:
                results.append(dict(hit, body=hit['body'][:500]))
                seen.add(key)
            if len(results) == 5:
                break
        self.reply(200, results)


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('--model', type=Path, required=True)
    p.add_argument('--tokenizer', type=Path, required=True)
    p.add_argument('--dense-db', type=Path, required=True)
    p.add_argument('--port', type=int, default=18088)
    a = p.parse_args()
    encoder = Encoder(a.model, a.tokenizer)
    with LoopbackServer(('127.0.0.1', a.port), Handler) as server:
        server.dense = DenseSearch(a.dense_db, encoder)
        print(f'dense ready: {len(server.dense.docs)} documents', flush=True)
        server.serve_forever()


if __name__ == '__main__':
    main()
