"""Regression for the December 2026 LAN demo snapshot; run on the search host."""
import argparse
import collections
import json
import urllib.parse
import urllib.request


def search(port, query, **opts):
    params = urllib.parse.urlencode({'q': query, 'limit': 50} | opts)
    with urllib.request.urlopen(f'http://127.0.0.1:{port}/api/search?{params}', timeout=12) as res:
        return json.load(res)


def labels(result):
    return collections.Counter(h['match_kind'] for h in result['hits'])


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('--candidate', type=int, required=True)
    p.add_argument('--baseline', type=int)
    args = p.parse_args()
    port = args.candidate
    for query in ['十二神器', '12神器', 'twelve sacred treasures', '十二の神器',
                  'light novel', '배경화면', 'GeForce NOW', 'Gift Premium', '誰が殺したコマドリを']:
        result = search(port, query)
        old = search(args.baseline, query)['total'] if args.baseline else '-'
        print(query, 'baseline', old, 'candidate', result['total'], dict(labels(result)), f"{result['ms']:.1f}ms")
        hits = result['hits']
        if query == '十二神器':
            assert hits[0]['source'] == 'indexed' and hits[0]['match_kind'] == 'exact'
            assert any(h['source'] == 'indexed' and h['match_kind'] == 'topic' for h in hits)
            assert 'semantic' in labels(result)
            assert {h['msg_id'] for h in hits if h['source'] == 'catalog'} == {24814, 30533}
        elif query == 'Gift Premium':
            assert any(h['source'] == 'public' and h['match_kind'] == 'exact' for h in hits)
        elif query == 'GeForce NOW':
            assert any(h['source'] == 'indexed' and h['match_kind'] == 'exact' for h in hits)
        elif query == '誰が殺したコマドリを':
            assert any(h['source'] == 'catalog' and h['msg_id'] == 24814 for h in hits)
        else:
            assert any(h['source'] == 'indexed' and h['match_kind'] == 'alias' for h in hits)

    safe = search(port, '十二神器', safe='true')
    assert safe['hits'] and all(h['source'] not in ('public', 'catalog') and
                                not h['category'].endswith('adult') and h['match_kind'] != 'topic'
                                for h in safe['hits'])
    files = search(port, '十二神器', file='true')
    assert files['hits'] and all(h['source'] == 'indexed' and h['size'] > 0 for h in files['hits'])
    filtered = search(port, '十二神器', cat='game_adult')
    assert filtered['hits'] and all(h['category'] == 'game_adult' for h in filtered['hits'])
    page1 = search(port, '十二神器', limit=2)
    page2 = search(port, '十二神器', limit=2, page=1)
    ids = lambda r: {(h['channel'], h['msg_id']) for h in r['hits']}
    assert len(ids(page1)) == len(ids(page2)) == 2 and not ids(page1) & ids(page2)
    print('safe, file, category and pagination passed')


if __name__ == '__main__':
    main()
