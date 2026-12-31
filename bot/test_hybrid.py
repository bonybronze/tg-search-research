"""No credentials, network or production DB required."""
import json
import unittest
import sys
from pathlib import Path

import numpy as np

sys.path.insert(0, str(Path(__file__).resolve().parent))
from build_catalog import compile_catalog
from build_semantic import neighbours
from public_posts import parse


class HybridTests(unittest.TestCase):
    def test_neighbours_keep_versions_distinct(self):
        terms = ['alpha1', 'beta1', 'beta2', 'alpha1 pro', 'noise']
        vectors = np.array([[1, 0], [1, 0], [1, 0], [1, 0], [0, 1]], dtype=np.float32)
        pairs = {(a, b) for a, b, _ in neighbours(terms, vectors, .94)}
        self.assertIn(('alpha1', 'beta1'), pairs)
        self.assertIn(('beta1', 'alpha1'), pairs)
        self.assertNotIn(('alpha1', 'alpha1 pro'), pairs)
        self.assertFalse(any('beta2' in pair or 'noise' in pair for pair in pairs))

    def test_catalog_uses_only_cited_small_topics(self):
        def item(mid, count):
            return json.dumps(dict(id=mid, type=4, name=f'テスト {mid}', name_cn=f'测试作品 {mid}',
                                   nsfw=False, tags=[{'name':'主题示例', 'count':count}]))
        data = compile_catalog([item(1, 5), item(2, 12), item(3, 1)])
        self.assertEqual(data['topics']['主题示例'], [2, 1])
        self.assertEqual(len(data['subjects']), 2)

    def test_preview_binds_source_and_strips_markup(self):
        sample = '''<div class="tgme_widget_message" data-post="DemoFeed/42">
          <time datetime="2026-01-01T00:00:00+00:00"></time>
          <div class="tgme_widget_message_text">中文<br/><b>test</b></div></div>'''
        self.assertEqual(list(parse(sample, 'different')), [])
        self.assertEqual(list(parse(sample.replace('42', '0'), 'DemoFeed')), [])
        post, = parse(sample, 'demofeed')
        self.assertEqual(post['text'], '中文\ntest')
        self.assertEqual(post['id'], 42)


if __name__ == '__main__':
    unittest.main()
