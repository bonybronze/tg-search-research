//! Bounded query expansion. E5 similarities are related terms, NOT translations.
use super::{Fields, Hit};
use lilyco_search::{normalize, query_plan, MatchMode};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use tantivy::collector::TopDocs;
use tantivy::query::{BooleanQuery, Occur, Query, TermQuery};
use tantivy::schema::IndexRecordOption;
use tantivy::{DocAddress, Searcher, Term};

#[derive(Default, Deserialize)]
struct Graph {
    model: String,
    neighbors: HashMap<String, Vec<(String, f32)>>,
    variants: Vec<Vec<String>>,
}

/// Slim metadata from Bangumi Archive, never a Telegram message or file.
#[derive(Default, Deserialize)]
struct Catalog {
    subjects: Vec<Subject>,
    topics: HashMap<String, Vec<i64>>,
}

#[derive(Deserialize)]
pub struct Subject {
    pub id: i64,
    title: String,
    original: String,
    adult: bool,
    medium: u8,
}

impl Subject {
    pub fn category(&self) -> &'static str {
        match (self.medium, self.adult) {
            (4, true) => "game_adult",
            (2, true) => "video_adult",
            (_, true) => "adult",
            (4, false) => "game",
            (2, false) => "video",
            _ => "ebook",
        }
    }

    pub fn hit(&self) -> Hit {
        let link = format!("https://bgm.tv/subject/{}", self.id);
        Hit {
            channel: "catalog:bangumi".into(),
            channel_title: "Bangumi 作品目录".into(),
            msg_id: self.id,
            title: self.title.clone(),
            body: format!("{} · 原名：{}", self.title, self.original),
            category: self.category().into(),
            mime_class: "other".into(),
            link_app: link.clone(),
            link,
            score: 1.0,
            match_kind: "catalog",
            source: "catalog",
            ..Hit::default()
        }
    }
}

#[derive(Deserialize)]
pub struct Post {
    pub username: String,
    pub title: String,
    pub id: i64,
    pub text: String,
    pub date: i64,
    #[serde(skip)]
    pub normalized: String,
    #[serde(skip)]
    pub compact: String,
}

impl Post {
    pub fn hit(&self, score: f64, kind: &'static str) -> Hit {
        let link = format!("https://t.me/{}/{}", self.username, self.id);
        Hit {
            channel: format!("public:{}", self.username.to_lowercase()),
            channel_title: self.title.clone(),
            channel_username: self.username.clone(),
            msg_id: self.id,
            title: self.text.chars().take(60).collect(),
            body: self.text.chars().take(500).collect(),
            date: Some(self.date),
            category: "other".into(),
            mime_class: "other".into(),
            link_app: link.clone(),
            link,
            score,
            match_kind: kind,
            source: "public",
            ..Default::default()
        }
    }
}

#[derive(Default)]
pub struct Hybrid {
    aliases: HashMap<String, Vec<String>>,
    pinyin: HashMap<String, Vec<String>>,
    vocab: Vec<String>,
    graph: Graph,
    title_pairs: HashMap<String, Option<(String, bool)>>,
    topics: HashMap<String, Vec<i64>>,
    subjects: HashMap<i64, Subject>,
    titles: HashMap<String, Vec<i64>>,
    pub posts: Vec<Post>,
}

fn load<T: Default + serde::de::DeserializeOwned>(path: &Path) -> T {
    match std::fs::read(path)
        .map_err(anyhow::Error::from)
        .and_then(|data| Ok(serde_json::from_slice(&data)?))
    {
        Ok(data) => data,
        Err(err) => {
            eprintln!("tgsearch: optional {} unavailable: {err}", path.display());
            T::default()
        }
    }
}

impl Hybrid {
    pub fn load(root: &Path) -> Self {
        let mut graph: Graph = load(&root.join("semantic.json"));
        let catalog: Catalog = load(&root.join("catalog.json"));
        // Ambiguous title pairs should not expand automatically (remakes, homonyms, etc.).
        let mut title_pairs = HashMap::new();
        let mut titles = HashMap::<String, Vec<i64>>::new();
        let subjects = catalog
            .subjects
            .into_iter()
            .map(|subject| (subject.id, subject))
            .collect::<HashMap<_, _>>();
        for subject in subjects.values() {
            let a = &subject.title;
            let b = &subject.original;
            for (title, translated) in [(a, b), (b, a)] {
                let key = normalize(title);
                titles.entry(key.clone()).or_default().push(subject.id);
                let pair = (translated.clone(), subject.adult);
                title_pairs
                    .entry(key)
                    .and_modify(|v: &mut Option<(String, bool)>| {
                        if v.as_ref() != Some(&pair) {
                            *v = None;
                        }
                    })
                    .or_insert(Some(pair));
            }
        }
        for ids in titles.values_mut() {
            ids.sort_unstable();
            ids.dedup();
        }
        let mut posts: Vec<Post> = load(&root.join("public_posts.json"));
        posts.truncate(10000);
        posts.retain_mut(|p| {
            p.normalized = p.text.to_lowercase();
            p.compact = normalize(&p.text);
            !p.normalized.is_empty()
                && p.id > 0
                && (4..=32).contains(&p.username.len())
                && p.username
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        });
        let mut aliases = HashMap::<String, Vec<String>>::new();
        let mut add_alias_text = |text: &str| {
            for line in text
                .lines()
                .filter(|s| !s.starts_with('#') && !s.trim().is_empty())
            {
                let group: Vec<String> = line
                    .split('|')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                if group.len() < 2 {
                    continue;
                }
                for term in &group {
                    aliases
                        .entry(normalize(term))
                        .or_default()
                        .extend(group.iter().cloned());
                }
            }
        };
        add_alias_text(include_str!("../../bot/aliases.txt"));
        // 运行时外置别称表覆盖（`<root>/aliases.txt`），新增俗称无需重编译。
        let ext_aliases = root.join("aliases.txt");
        if let Ok(ext_text) = std::fs::read_to_string(&ext_aliases) {
            add_alias_text(&ext_text);
            eprintln!("tgsearch: 已叠加外置别称表 {}", ext_aliases.display());
        }
        for group in graph.variants.drain(..) {
            for term in &group {
                aliases
                    .entry(normalize(term))
                    .or_default()
                    .extend(group.iter().cloned());
            }
        }
        let pinyin: HashMap<String, Vec<String>> = load(&root.join("pinyin_index.json"));
        if !pinyin.is_empty() {
            eprintln!("tgsearch: 已加载拼音索引 {} 键", pinyin.len());
        }
        let vocab: Vec<String> = load(&root.join("corpus_vocab.json"));
        if !vocab.is_empty() {
            eprintln!("tgsearch: 已加载语料专名词表 {} 词", vocab.len());
        }
        Self {
            title_pairs,
            topics: catalog.topics,
            subjects,
            titles,
            graph,
            aliases,
            pinyin,
            vocab,
            posts,
        }
    }

    pub fn status(&self) -> serde_json::Value {
        serde_json::json!({"model": self.graph.model, "e5_keys": self.graph.neighbors.len(),
            "alias_keys":self.aliases.len(), "pinyin_keys": self.pinyin.len(), "vocab_keys": self.vocab.len(), "public_posts":self.posts.len(),
            "catalog_subjects": self.subjects.len(), "catalog_title_keys": self.title_pairs.len(), "catalog_topics": self.topics.len(),
            "public_feeds": self.posts.iter().map(|p| &p.username).collect::<HashSet<_>>().len()})
    }

    /// The topic lookup follows known aliases, never E5 neighbours: related
    /// collections can overlap, but they are not interchangeable.
    fn topic(&self, query: &str) -> &[i64] {
        let key = normalize(query);
        self.topics
            .get(&key)
            .or_else(|| {
                self.aliases
                    .get(&key)?
                    .iter()
                    .find_map(|alias| self.topics.get(&normalize(alias)))
            })
            .map_or(&[], Vec::as_slice)
    }

    pub fn catalog_matches(&self, query: &str) -> Vec<&Subject> {
        let key = normalize(query);
        self.titles
            .get(&key)
            .into_iter()
            .flatten()
            .chain(self.topic(query))
            .filter_map(|mid| self.subjects.get(mid))
            .take(12)
            .collect()
    }

    /// 轻量编辑距离模糊匹配（处理常见拼写错误/单字错字，如 `eurphoria`→`euphoria`、`死官`→`死馆`、`十二神气`→`十二神器`）。
    fn fuzzy_alias_matches(&self, qkey: &str, limit: usize) -> Vec<String> {
        let qchars: Vec<char> = qkey.chars().collect();
        let qlen = qchars.len();
        let max_dist = if qlen <= 3 {
            1
        } else if qlen <= 7 {
            1
        } else {
            2
        };
        let mut best: Vec<(usize, String)> = Vec::new();
        for k in self.aliases.keys() {
            let klen = k.chars().count();
            if klen < 2 || klen > 20 || k == qkey {
                continue;
            }
            if klen.abs_diff(qlen) > max_dist {
                continue;
            }
            let d = levenshtein(&qchars, k);
            if d > 0 && d <= max_dist {
                best.push((d, k.clone()));
            }
        }
        best.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        best.into_iter().take(limit).map(|(_, k)| k).collect()
    }

    pub fn expand(&self, query: &str) -> Vec<Phrase> {
        let mut phrases = Vec::new();
        let mut seen = HashSet::new();
        let mut add = |text: &str, kind, weight, subject, catalog_adult| {
            let key = normalize(text);
            if !key.is_empty() && seen.insert(key.clone()) {
                phrases.push(Phrase {
                    text: text.to_lowercase(),
                    key,
                    kind,
                    weight,
                    subject,
                    catalog_adult,
                });
                true
            } else {
                false
            }
        };
        add(query, "exact", 1.0, None, false);
        // 通用番号 / 编号格式归一化（如 fc2-5008686 <-> fc2 5008686 <-> fc25008686）
        for v in expand_code_variants(query) {
            add(&v, "alias", 0.92, None, false);
        }
        let key = normalize(query);
        let mut seeds = vec![query.trim().to_lowercase()];
        let mut exact_alias_hit = false;
        if let Some(group) = self.aliases.get(&key) {
            exact_alias_hit = true;
            for term in group.iter().take(12) {
                add(term, "alias", 0.85, None, false);
                seeds.push(term.to_lowercase());
            }
        }
        if let Some(Some((title, adult))) = self.title_pairs.get(&key) {
            exact_alias_hit = true;
            add(title, "alias", 0.85, None, *adult);
        }
        // 全量拼音 → 中文标题展开（仅对纯 ASCII 小写字母 4..=32 触发，支持轻微错字 edit distance <= 1）
        if !self.pinyin.is_empty()
            && (4..=32).contains(&key.len())
            && key.bytes().all(|b| b.is_ascii_lowercase())
        {
            if let Some(cn_list) = self.pinyin.get(&key) {
                exact_alias_hit = true;
                for cn in cn_list.iter().take(3) {
                    add(cn, "pinyin", 0.9, None, false);
                    seeds.push(cn.to_lowercase());
                    if let Some(group) = self.aliases.get(&normalize(cn)) {
                        for term in group.iter().take(6) {
                            add(term, "alias", 0.82, None, false);
                        }
                    }
                }
            } else if key.len() >= 6 {
                let q_chars: Vec<char> = key.chars().collect();
                let mut best: Vec<(usize, &String)> = Vec::new();
                for pk in self.pinyin.keys() {
                    if pk.len().abs_diff(key.len()) > 2 {
                        continue;
                    }
                    let d = levenshtein(&q_chars, pk);
                    if d <= 2 && pk.as_bytes().first() == key.as_bytes().first() {
                        best.push((d, pk));
                    } else if d == 1 {
                        // 首字母误敲（如 naoyouj -> laoyouji）也允许
                        best.push((d, pk));
                    }
                }
                best.sort_by_key(|(d, pk)| (*d, pk.as_str()));
                for (_, pk) in best.into_iter().take(2) {
                    if let Some(cn_list) = self.pinyin.get(pk) {
                        exact_alias_hit = true;
                        for cn in cn_list.iter().take(2) {
                            add(cn, "pinyin_fuzzy", 0.72, None, false);
                            seeds.push(cn.to_lowercase());
                        }
                    }
                }
            }
        }
        // 错别字 / 谐音模糊兜底：仅当精确别称和精确标题均未命中时触发，零额外热点开销。
        if !exact_alias_hit && key.chars().count() >= 2 && key.chars().count() <= 20 {
            let fuzzy_hits = self.fuzzy_alias_matches(&key, 2);
            for fkey in fuzzy_hits {
                if let Some(group) = self.aliases.get(&fkey) {
                    for term in group.iter().take(6) {
                        add(term, "fuzzy", 0.65, None, false);
                        seeds.push(term.to_lowercase());
                    }
                }
            }
            // 对 5..=16 字纯汉字长标题，额外在 Bangumi 目录标题里做编辑距离 <= 2 模糊匹配
            // （如 `勇士大战魔王娘` -> `勇者大战魔物娘`）。
            let qlen = key.chars().count();
            if qlen >= 5
                && qlen <= 16
                && key.chars().all(|c| ('\u{4e00}'..='\u{9fff}').contains(&c))
                && !self.titles.is_empty()
            {
                let q_chars: Vec<char> = key.chars().collect();
                let max_d = if qlen >= 6 { 2 } else { 1 };
                let mut best: Vec<(usize, String)> = Vec::new();
                for tkey in self.titles.keys() {
                    let tlen = tkey.chars().count();
                    if tlen.abs_diff(qlen) > 1
                        || !tkey.chars().all(|c| ('\u{4e00}'..='\u{9fff}').contains(&c))
                    {
                        continue;
                    }
                    let d = levenshtein(&q_chars, tkey);
                    if d > 0 && d <= max_d {
                        best.push((d, tkey.clone()));
                    }
                }
                best.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
                for (_, tkey) in best.into_iter().take(2) {
                    add(&tkey, "fuzzy", 0.78, None, false);
                    seeds.push(tkey);
                }
            }
            // 非 ACG 博主名 / 频道名 / 标签 / 专名通用模糊容错（来自语料自建词表 corpus_vocab.json）
            if !self.vocab.is_empty() && (4..=24).contains(&qlen) {
                let q_low = query.trim().to_lowercase();
                let q_chars: Vec<char> = q_low.chars().collect();
                let max_d = if qlen >= 7 { 2 } else { 1 };
                let mut best: Vec<(usize, &String)> = Vec::new();
                for vk in &self.vocab {
                    let vlen = vk.chars().count();
                    if vlen.abs_diff(qlen) > max_d || vk == &q_low {
                        continue;
                    }
                    // 对 ASCII/数字混合名，要求首字符或核心前缀相近，避免跨词误撞
                    if q_low.is_ascii()
                        && vk.is_ascii()
                        && vk.as_bytes().first() != q_low.as_bytes().first()
                    {
                        continue;
                    }
                    let d = levenshtein(&q_chars, vk);
                    if d > 0 && d <= max_d {
                        best.push((d, vk));
                    }
                }
                best.sort_by_key(|(d, vk)| (*d, vk.as_str()));
                for (_, vk) in best.into_iter().take(2) {
                    add(vk, "fuzzy", 0.74, None, false);
                    seeds.push(vk.clone());
                }
            }
        }
        for subject in self
            .topic(query)
            .iter()
            .filter_map(|id| self.subjects.get(id))
            .take(12)
        {
            for title in [&subject.title, &subject.original] {
                add(title, "topic", 0.72, Some(subject.id), subject.adult);
            }
        }
        // Symmetric lookup for translations, but do not follow model edges recursively.
        let mut neighbors: Vec<_> = seeds
            .iter()
            .filter_map(|key| self.graph.neighbors.get(key))
            .flatten()
            .filter(|(_, score)| (0.94..=1.0).contains(score))
            .collect();
        neighbors.sort_by(|a, b| b.1.total_cmp(&a.1));
        let mut added = 0;
        for (term, sim) in neighbors {
            added += usize::from(add(term, "semantic", *sim as f64 * 0.55, None, false));
            if added == 3 {
                break;
            }
        }
        phrases
    }
}

#[derive(Debug)]
pub struct Phrase {
    pub text: String,
    pub key: String,
    pub kind: &'static str,
    weight: f64,
    subject: Option<i64>,
    pub catalog_adult: bool,
}

/// Independent quotas avoid a common translation displacing all literal matches.
pub fn recall(
    searcher: &Searcher,
    fields: Fields,
    phrases: &[Phrase],
) -> tantivy::Result<Vec<(f32, DocAddress)>> {
    let mut found = HashMap::<DocAddress, f32>::new();
    let any_field = |s: &String| -> Box<dyn Query> {
        Box::new(BooleanQuery::new(
            [fields.body, fields.fname]
                .into_iter()
                .map(|field| {
                    let term = Term::from_field_text(field, s);
                    (
                        Occur::Should,
                        Box::new(TermQuery::new(term, IndexRecordOption::WithFreqs))
                            as Box<dyn Query>,
                    )
                })
                .collect(),
        ))
    };
    let mut collect =
        |clauses: Vec<(Occur, Box<dyn Query>)>, limit, weight| -> tantivy::Result<()> {
            let hits = searcher.search(&BooleanQuery::new(clauses), &TopDocs::with_limit(limit))?;
            let max = hits.first().map_or(1.0, |x| x.0.max(f32::EPSILON));
            for (score, addr) in hits {
                let score = score / max * weight;
                let old = found.entry(addr).or_default();
                *old = old.max(score);
            }
            Ok(())
        };
    for (i, phrase) in phrases.iter().enumerate() {
        let mut plan = query_plan(
            &phrase.text,
            if i == 0 {
                MatchMode::Relaxed
            } else {
                MatchMode::Strict
            },
        );
        // The older analyzer drops kana, Hangul and Cyrillic. The deployed
        // NgramTokenizer indexes Unicode, so recover such queries without a rebuild.
        for ch in phrase.key.chars().filter(|ch| {
            ch.is_alphabetic() && !ch.is_ascii() && !('\u{3400}'..='\u{9fff}').contains(ch)
        }) {
            let gram = ch.to_string();
            if !plan.must.contains(&gram) {
                plan.must.push(gram);
            }
        }
        if plan.is_empty() {
            continue;
        }
        let weight = phrase.weight as f32;
        // Raw adjacent pairs (including spaces/punctuation) give exact phrases an
        // independent quota. Loose matches for common letters otherwise bury rare
        // expressions such as “GeForce NOW” before the full-text evidence check.
        if i == 0 && phrase.text.chars().count() >= 3 {
            let chars: Vec<_> = phrase.text.chars().collect();
            let pairs = lilyco_search::uniq(chars.windows(2).map(|w| w.iter().collect()).collect());
            let literal = pairs.iter().map(|s| (Occur::Must, any_field(s))).collect();
            collect(literal, 40, weight)?;
        }
        let mut clauses: Vec<_> = plan
            .must
            .iter()
            .map(|s| (Occur::Must, any_field(s)))
            .collect();
        if !plan.should.is_empty() {
            let bigrams = plan
                .should
                .iter()
                .map(|s| (Occur::Should, any_field(s)))
                .collect();
            clauses.push((Occur::Must, Box::new(BooleanQuery::new(bigrams))));
        }
        let limit = if i == 0 { super::RECALL } else { 24 };
        collect(clauses, limit, weight)?;
    }
    let mut top: Vec<_> = found.into_iter().map(|(a, s)| (s, a)).collect();
    top.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    Ok(top)
}

/// Require real phrase evidence before pagination. A pair of adjacent words may
/// be separated by a short modifier, not by arbitrary paragraphs of text.
pub fn evidence(
    phrases: &[Phrase],
    body: &str,
    file: &str,
) -> Option<(&'static str, f64, Option<i64>)> {
    evidence_in(phrases, body, file, &normalize(body), &normalize(file))
}

impl Post {
    pub fn matches(&self, phrases: &[Phrase]) -> Option<(&'static str, f64, Option<i64>)> {
        evidence_in(phrases, &self.normalized, "", &self.compact, "")
    }
}

fn evidence_in(
    phrases: &[Phrase],
    body: &str,
    file: &str,
    compact_body: &str,
    compact_file: &str,
) -> Option<(&'static str, f64, Option<i64>)> {
    for p in phrases {
        let hit = if p.key.is_ascii() {
            // "ost" must not match "post" or "host".
            let literal = p.text.as_str();
            [body, file].iter().any(|s| {
                s.match_indices(literal).any(|(at, _)| {
                    !s[..at]
                        .chars()
                        .next_back()
                        .is_some_and(|ch| ch.is_ascii_alphanumeric())
                        && !s[at + literal.len()..]
                            .chars()
                            .next()
                            .is_some_and(|ch| ch.is_ascii_alphanumeric())
                })
            })
        } else {
            compact_body.contains(&p.key) || compact_file.contains(&p.key)
        };
        if hit {
            return Some((
                p.kind,
                match p.kind {
                    "exact" => 30.0,
                    "alias" | "pinyin" => 20.0,
                    "pinyin_fuzzy" => 15.0,
                    "topic" => 12.0,
                    _ => 10.0 * p.weight,
                },
                p.subject,
            ));
        }
    }
    let original = phrases.first()?;
    let mut words = original.text.split_whitespace();
    if words.clone().nth(1).is_some() && words.all(|w| body.contains(w) || file.contains(w)) {
        return Some(("words", 4.0, None));
    }
    let q = &original.key;
    if (4..=16).contains(&q.chars().count())
        && q.chars().all(|c| ('\u{3400}'..='\u{9fff}').contains(&c))
    {
        for (at, _) in q.char_indices().skip(2).take(q.chars().count() - 3) {
            let (a, b) = q.split_at(at);
            for text in [body, file] {
                if text.match_indices(a).any(|(pos, _)| {
                    let rest = &text[pos + a.len()..];
                    rest.char_indices()
                        .take(5)
                        .any(|(offset, _)| rest[offset..].starts_with(b))
                }) {
                    return Some(("near", 3.0, None));
                }
            }
        }
    }
    None
}

/// Do not collapse distinct files or unrelated media carrying the same short caption.
pub fn fingerprint(text: &str, file: &str, size: Option<i64>) -> String {
    if !file.is_empty() && size.unwrap_or(0) > 0 {
        return format!("file:{size:?}:{file}");
    }
    if text.chars().count() < 24 {
        return String::new();
    }
    format!("text:{file}:{}", normalize(text))
}

/// Compact char-level Levenshtein distance for typo fallback on small alias tables.
/// 通用番号 / 编号格式归一化：`fc2-5008686` <-> `fc2 5008686` <-> `fc25008686`（无硬编码词表）。
fn expand_code_variants(query: &str) -> Vec<String> {
    let raw = query.trim().to_lowercase();
    let bytes = raw.as_bytes();
    if !(5..=16).contains(&bytes.len()) || !bytes.is_ascii() {
        return Vec::new();
    }
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
        i += 1;
    }
    if !(2..=8).contains(&i) {
        return Vec::new();
    }
    // 允许前缀自带 1-2 位数字（如 fc2）
    let mut j = i;
    while j < bytes.len() && j - i < 2 && bytes[j].is_ascii_digit() {
        j += 1;
    }
    let sep_start = j;
    let has_sep = sep_start < bytes.len() && matches!(bytes[sep_start], b'-' | b'_' | b' ');
    let (prefix, digits) = if has_sep {
        (&raw[..sep_start], &raw[sep_start + 1..])
    } else {
        // 无分隔符时：纯字母前缀 + 尾部连续数字（如 abp123 / ssni456）
        (&raw[..i], &raw[i..])
    };
    if digits.len() < 3 || digits.len() > 8 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(3);
    for cand in [
        format!("{prefix}-{digits}"),
        format!("{prefix} {digits}"),
        format!("{prefix}{digits}"),
    ] {
        if cand != raw && !out.contains(&cand) {
            out.push(cand);
        }
    }
    out
}

fn levenshtein(a: &[char], b_str: &str) -> usize {
    let b: Vec<char> = b_str.chars().collect();
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0usize; b.len() + 1];
    for (i, &ca) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let cost = if ca == cb { 0 } else { 1 };
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifies_evidence_instead_of_counting_scattered_characters() {
        let engine = Hybrid::default();
        let phrases = engine.expand("十二神器");
        assert!(evidence(&phrases, "十二月报道，近来有人在出售取暖神器", "").is_none());
        assert_eq!(
            evidence(&phrases, "传说中的十二大神器", "").unwrap().0,
            "near"
        );
        assert_eq!(
            evidence(&phrases, "传说中的十二神器", "").unwrap().0,
            "exact"
        );
        assert!(evidence(&engine.expand("OST"), "new post and hosts", "").is_none());
        assert_eq!(
            evidence(&engine.expand("OST"), "new ost", "").unwrap().0,
            "exact"
        );
    }

    #[test]
    fn scope_keeps_topic_members_distinct_from_aliases_and_model_matches() {
        let mut engine = Hybrid::default();
        engine.aliases.insert(
            normalize("十二神器"),
            vec!["twelve sacred treasures".into()],
        );
        engine.aliases.insert(
            normalize("twelve sacred treasures"),
            vec!["十二神器".into()],
        );
        engine
            .graph
            .neighbors
            .insert("十二神器".into(), vec![("十二魔器".into(), 0.96)]);
        engine.topics.insert("十二神器".into(), vec![38]);
        engine.subjects.insert(
            38,
            Subject {
                id: 38,
                title: "示例作品".into(),
                original: "サンプル".into(),
                adult: false,
                medium: 4,
            },
        );
        let phrases = engine.expand("Twelve Sacred Treasures");
        assert_eq!(evidence(&phrases, "十二神器", "").unwrap().0, "alias");
        assert_eq!(evidence(&phrases, "十二魔器", "").unwrap().0, "semantic");
        assert_eq!(evidence(&phrases, "サンプル", "").unwrap().2, Some(38));
        assert!(engine.catalog_matches("十二魔器").is_empty());
        assert_eq!(
            engine.catalog_matches("Twelve Sacred Treasures")[0]
                .hit()
                .link,
            "https://bgm.tv/subject/38"
        );
    }

    #[test]
    fn fuzzy_alias_expansion_handles_typos() {
        let h = Hybrid {
            aliases: HashMap::from([
                ("euphoria".into(), vec!["虚拟终点".into(), "euphoria".into()]),
                ("死馆".into(), vec!["死馆".into(), "死館".into()]),
                ("十二神器".into(), vec!["十二神器".into(), "12神器".into()]),
            ]),
            ..Default::default()
        };
        let p_eng = h.expand("eurphoria");
        assert!(p_eng.iter().any(|p| p.text == "虚拟终点" && p.kind == "fuzzy"), "typo eurphoria should fuzzy-match: {p_eng:?}");
        let p_zh = h.expand("死官");
        assert!(p_zh.iter().any(|p| p.text == "死馆" && p.kind == "fuzzy"), "typo 死官 should fuzzy-match: {p_zh:?}");
        let p_12 = h.expand("十二神气");
        assert!(p_12.iter().any(|p| p.text == "十二神器" && p.kind == "fuzzy"), "typo 十二神气 should fuzzy-match: {p_12:?}");
    }

    #[test]
    fn kana_only_has_lexical_recall() {
        let (schema, fields) = crate::build_schema();
        let index = tantivy::Index::create_in_ram(schema);
        crate::register_tokenizer(&index);
        let mut writer = index.writer(15_000_000).unwrap();
        writer
            .add_document(tantivy::doc!(fields.body => "ビジュアルノベル", fields.fname => ""))
            .unwrap();
        writer.commit().unwrap();
        let searcher = index.reader().unwrap().searcher();
        let phrases = Hybrid::default().expand("ノベル");
        assert_eq!(recall(&searcher, fields, &phrases).unwrap().len(), 1);
    }

    #[test]
    fn dedup_does_not_hide_different_file_versions() {
        let text = "the same fairly long caption with different file versions";
        assert_ne!(
            fingerprint(text, "file.zip", Some(10)),
            fingerprint(text, "file.zip", Some(11))
        );
        assert_eq!(
            fingerprint(text, "file.zip", Some(10)),
            fingerprint("new caption", "file.zip", Some(10))
        );
    }
}
