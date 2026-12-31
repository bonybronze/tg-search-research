"""Import text metadata from an explicit list of public Telegram preview feeds. No login/join."""
import argparse
import datetime
import json
import re
import time
import urllib.error
import urllib.request
from pathlib import Path

from bs4 import BeautifulSoup


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args):
        return None


def parse(html, username):
    soup = BeautifulSoup(html, 'html.parser')
    for node in soup.select('.tgme_widget_message[data-post]'):
        name, _, mid = node['data-post'].partition('/')
        if name.lower() != username.lower() or not mid.isdecimal() or not 0 < int(mid) < 2**32:
            continue
        body = node.select_one('.tgme_widget_message_text')
        date = node.select_one('time[datetime]')
        author = node.select_one('.tgme_widget_message_author')
        if not body or not date:
            continue
        for br in body.select('br'):
            br.replace_with('\n')
        text = body.get_text().strip()
        if text:
            yield dict(username=name, title=author.get_text(strip=True) if author else name,
                       id=int(mid), text=text[:1600],
                       date=int(datetime.datetime.fromisoformat(date['datetime']).timestamp()))


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('--out', type=Path, required=True)
    p.add_argument('--pages', type=int, choices=range(1, 11), default=1)
    p.add_argument('channels', nargs='+')
    args = p.parse_args()
    feeds = {s.lower() for s in args.channels}
    if not all(re.fullmatch('[a-z][a-z0-9_]{3,31}', s) for s in feeds):
        p.error('Public usernames only, no URLs, invites or private IDs')
    rows = {}
    if args.out.exists():
        for row in json.loads(args.out.read_text()):
            key = row['username'].lower(), row['id']
            if key[0] in feeds:
                rows[key] = row
    client = urllib.request.build_opener(NoRedirect())
    succeeded = 0
    for name in sorted(feeds):
        before = None
        for _ in range(args.pages):
            url = f'https://t.me/s/{name}' + (f'?before={before}' if before else '')
            try:
                time.sleep(1)
                with client.open(url, timeout=12) as res:
                    page = list(parse(res.read(2_000_000).decode('utf-8'), name))
            except urllib.error.HTTPError as err:
                if err.code == 429:
                    raise SystemExit('Rate limited; stopping, previous snapshot unchanged') from err
                print(name, 'HTTP', err.code)
                break
            except (ValueError, OSError) as err:
                print(name, type(err).__name__)
                break
            if not page:
                print(name, 'no public preview text')
                break
            succeeded += 1
            for row in page:
                rows[name, row['id']] = row
            lowest = min(r['id'] for r in page)
            if before is not None and lowest >= before:
                break
            before = lowest
    if not succeeded:
        raise SystemExit('No feeds available; previous snapshot unchanged')
    # Limit the in-memory supplement independently of the main Tantivy index.
    snapshot = sorted(rows.values(), key=lambda row: -row['date'])[:10000]
    tmp = args.out.with_suffix('.tmp')
    tmp.write_text(json.dumps(snapshot, ensure_ascii=False))
    tmp.replace(args.out)
    print(len(snapshot), 'posts from', len({r['username'] for r in snapshot}), 'public feeds')


if __name__ == '__main__':
    main()
