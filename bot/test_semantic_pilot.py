"""Unit checks for the local search pilot (no external services or model weights)."""
from pathlib import Path
from tempfile import TemporaryDirectory
import json
import sys
import unittest

import numpy as np

sys.path.insert(0, str(Path(__file__).resolve().parent))
from dense_index import DIM, document, update, DenseSearch
from semantic_pilot import HybridSearch


class FakeEncoder:
    signature = 'fixture'

    def encode(self, texts, prefix):
        vectors = np.zeros((len(texts), DIM), dtype=np.float32)
        for i, text in enumerate(texts):
            vectors[i, 0 if 'one' in text else 1] = 1
        return vectors


class TestPilot(unittest.TestCase):
    def test_incremental_cache_replace_and_delete(self):
        with TemporaryDirectory() as directory:
            file = Path(directory) / 'dense.db'
            one = document('c', 1, 'Channel', 'channel', '', 'one test', None, None, 'other', 'indexed')
            two = dict(one, msg_id=2, body='second')
            encoder = FakeEncoder()
            self.assertEqual(update(file, [one, two], encoder), dict(encoded=2, reused=0, removed=0))
            self.assertEqual(update(file, [one, two], encoder), dict(encoded=0, reused=2, removed=0))
            self.assertEqual(update(file, [dict(one, body='one new')], encoder), dict(encoded=1, reused=0, removed=1))
            with self.assertRaises(ValueError):
                update(file, [], encoder)
            self.assertEqual(DenseSearch(file, encoder).search('one', 1)[0]['body'], 'one new')

    def test_known_association_is_not_membership(self):
        knowledge = json.loads(Path(__file__).with_name('relations.example.json').read_text())
        title = knowledge['entities'][0]['title']
        related = document('id', 2, 'Channel', 'channel', title, '', None, None, 'game_adult', 'indexed')
        lexical = lambda q: [dict(related, match_kind='exact')] if q == title else []

        class Dense:
            docs = []
            calls = []
            def search(self, q, limit):
                self.calls.append(q)
                return []

        dense = Dense()
        search = HybridSearch(lexical, dense, knowledge)
        result = search.search('十二神器')['hits'][0]
        self.assertEqual(result['match_kind'], 'related_not_member')
        self.assertIn('moegirl', result['evidence'])
        self.assertEqual(search.search('死館')['hits'][0]['entity_id'], 'bangumi:178431')
        self.assertEqual(search.search('十二神器', safe=True)['hits'], [])
        self.assertEqual(dense.calls[:2], ['十二神器', '死館'])


if __name__ == '__main__':
    unittest.main()
