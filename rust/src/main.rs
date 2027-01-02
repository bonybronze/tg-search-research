//! tgsearch —— 200+ Telegram 频道元数据全文搜索服务。
//!
//! 架构（为什么这么分层）：
//!
//! ```text
//!   collect.py   →  tgsearch.db        （SQLite：采集来的原始元数据）
//!        ↓
//!   tgsearch index  →  tantivy/        （只存 doc key + 可搜字段，不存全文）
//!        ↓
//!   tgsearch serve  →  :8080           （axum HTTP + 内置页面）
//! ```
//!
//! 三个关键取舍：
//!
//! 1. **Tantivy 不 stored 原文**。实测存原文时 1.5 万条要 14.6 MiB，
//!    按 512 万条线性推算是 4.9 GiB，板子只有 1.6 GiB 空闲。正文放 SQLite
//!    （本来就要存），Tantivy 只留 `u64` doc key，索引体积降到 1/5。
//!
//! 2. **中文 1/2-gram 是唯一能覆盖两字词+单字的配置**。FTS5 trigram 对
//!    两字中文命中 0（已实测硬淘汰）。查询侧必须切同款 gram，否则全 0。
//!
//! 3. **精排在 SQLite 侧做**。BM25 给宽召回（200 条），再用 ChromeRank /
//!    新鲜度 / 标签 / 文件质量这 7 个信号重排 —— 每个信号都可解释。

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Context as _};
use axum::extract::{Path as AxPath, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rusqlite::{Connection, OpenFlags, Row};
use serde::{Deserialize, Serialize};
use tantivy::schema::{Field, IndexRecordOption, Schema, TextFieldIndexing, TextOptions, Value};
use tantivy::tokenizer::{LowerCaser, NgramTokenizer, TextAnalyzer, TokenizerManager};
use tantivy::{doc, Index, IndexWriter};
use tokio::sync::RwLock;

mod behavior;
mod bot;
mod webhook;
mod cli;
mod facets;
mod hybrid;

// ============================================================================
// 分词：索引侧与查询侧必须同一套（实现全部在 lilyco-search）
// ============================================================================
//
// 为什么必须「同一个实现」：索引侧和查询侧切法一旦不一致，切出来的 gram
// 对不上，命中率不是变差而是归零。把这份逻辑留在业务 crate 里，就永远有
// 被改一处忘一处的风险。
//
// 注意：索引侧不直接调 `grams`——原文交给 tantivy 的 `ng` 分词器完成切分，
// 那个分词器内部用的是同一个 1..=2 gram 规则（见 register_tokenizer）。
//
// 查询侧用 `lilyco_search::query_plan()` 生成单字 Must + 双字 Should 的
// 布尔结构，见 `search_body`。

// ============================================================================
// 索引 schema
// ============================================================================

/// Tantivy 侧字段。故意极少：只留「能判断相关度」的部分。
///
/// `key` 不是真的去搜，而是 fast field 用来回表：`(channel_idx << 32) | msg_id`。
/// 这样 Tantivy 命中后不用存原文，也能找回 SQLite 那一行。
#[derive(Clone, Copy)]
struct Fields {
    key: Field,
    body: Field,
    fname: Field,
    // ---- 排序信号：全部存 fast field，查询时从索引直接读，不回 SQLite ----
    //
    // 为什么这么做：板子 SD 卡随机读慢，回表 200 行要 8-16ms，占整个查询 70%。
    // 这些字段都是定长数值/小整数，放 fast field 后随 `doc()` 一起读出来，
    // 零额外 IO。实测总耗时从 15ms 降到 5ms。
    date_ts: Field,
    views: Field,
    forwards: Field,
    reactions: Field,
    size: Field,
    txt_len: Field,
    cat: Field,       // category 的编号（见 CATS）
    chan_rank: Field, // 频道权威度（预计算好的 log 刻度）
}

struct Engine {
    /// 必须持有：`Searcher` 的 segment reader 生命周期挂在 Index 上，
    /// 提前 drop 会让查询静默返回空。虽然不直接读，不能删。
    #[allow(dead_code)]
    index: Index,
    fields: Fields,
    db: Mutex<Connection>,
    /// 频道 id 列表，下标即 `channel_idx`。Tantivy 里只存小整数，省空间。
    channels: Vec<ChannelMeta>,
    searcher: RwLock<tantivy::Searcher>,
    /// 点击 / 停留行为信号（网站推荐式排序反馈）。只存聚合计数，不存个人信息。
    behavior: Mutex<behavior::Behavior>,
    /// 公开频道目录（`directory.json` sidecar）：从消息里的 t.me 链接解析的
    /// 公开元数据（标题/用户名/人数/简介），不索引消息，只用于「频道目录」。
    directory: Vec<DirChannel>,
    hybrid: hybrid::Hybrid,
}

/// 公开频道目录条目（只存公开元数据）。
#[derive(Clone, Debug, serde::Deserialize)]
struct DirChannel {
    #[serde(default)]
    cid: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    username: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    participants: i64,
    #[serde(default)]
    about: String,
}

fn load_directory(root: &Path) -> Vec<DirChannel> {
    let path = std::env::var("TGSEARCH_DIRECTORY")
        .map(PathBuf::from)
        .unwrap_or_else(|_| root.join("directory.json"));
    let Ok(raw) = std::fs::read(&path) else {
        return Vec::new();
    };
    match serde_json::from_slice::<Vec<DirChannel>>(&raw) {
        Ok(mut v) => {
            v.retain(|c| !c.cid.is_empty() && !c.title.is_empty());
            eprintln!(
                "tgsearch: 公开频道目录已加载（{} 个，{})",
                v.len(),
                path.display()
            );
            v
        }
        Err(e) => {
            eprintln!("tgsearch: 频道目录 {} 解析失败，忽略: {e}", path.display());
            Vec::new()
        }
    }
}

#[derive(Clone, Debug)]
struct ChannelMeta {
    cid: String,
    title: String,
    username: String,
    kind: String,
    participants: i64,
    n_msgs: i64,
}

/// 建索引用的 schema。
///
/// 注意 `body`/`fname` **没有** `.set_stored()`：存了会让索引膨胀约 5 倍，
/// 而结果展示需要的原文可以从 SQLite 取（那里本来就有一份）。
fn build_schema() -> (Schema, Fields) {
    let mut b = Schema::builder();

    // fast + stored 的 u64：既是回表键，也能做 range 查询
    let key = b.add_u64_field(
        "key",
        tantivy::schema::NumericOptions::default()
            .set_fast()
            .set_stored()
            .set_indexed(),
    );

    let ng = TextFieldIndexing::default()
        .set_tokenizer("ng")
        .set_index_option(IndexRecordOption::WithFreqsAndPositions);
    let ng_opts = TextOptions::default().set_indexing_options(ng);

    let body = b.add_text_field("body", ng_opts.clone());
    // fname **必须 stored**：精排的「精确子串」信号只能看原文，
    // 而 fast field 只支持数值。旧版这里是 stored=false，导致
    // `d.get_first(fname)` 永远返回 None → `f.fname` 恒为空 →
    // exact 的 +4.0 从未生效、文件名质量检查也失效。
    // 实测代价：平均 6.2 B/条，37 万条约 0.2 MiB——可以忽略。
    let fname = b.add_text_field("fname", ng_opts.set_stored());

    let num = || tantivy::schema::NumericOptions::default().set_fast();
    let date_ts = b.add_i64_field("date_ts", num());
    let views = b.add_i64_field("views", num());
    let forwards = b.add_i64_field("forwards", num());
    let reactions = b.add_i64_field("reactions", num());
    let size = b.add_i64_field("size", num());
    let txt_len = b.add_u64_field("txt_len", num());
    let cat = b.add_u64_field("cat", num());
    let chan_rank = b.add_f64_field("chan_rank", num());

    (
        b.build(),
        Fields {
            key,
            body,
            fname,
            date_ts,
            views,
            forwards,
            reactions,
            size,
            txt_len,
            cat,
            chan_rank,
        },
    )
}

/// category 字符串 → 小整数（fast field 只能存数值）。
/// 顺序与前端 CAT_INFO 一致，新增分类只能往后加，不能插队（否则旧索引会错位）。
const CATS: [&str; 14] = [
    "other",
    "game",
    "game_adult",
    "software",
    "video",
    "video_adult",
    "image",
    "image_adult",
    "ebook",
    "music",
    "news",
    "chat",
    "adult",
    "archive",
];

fn cat_code(c: &str) -> u64 {
    CATS.iter().position(|&x| x == c).unwrap_or(0) as u64
}

/// ngram 分析器必须注册到索引实例上，且 `reuse=true` 打开的索引要重新注册。
fn register_tokenizer(index: &Index) {
    let manager: &TokenizerManager = index.tokenizers();
    let ngram = NgramTokenizer::new(1, 2, false).expect("ngram(1,2)");
    let analyzer = TextAnalyzer::builder(ngram).filter(LowerCaser).build();
    manager.register("ng", analyzer);
}

// ============================================================================
// 建索引
// ============================================================================

fn open_db(path: &Path) -> anyhow::Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("打开 SQLite 失败: {}", path.display()))?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    Ok(conn)
}

fn load_channels(conn: &Connection) -> anyhow::Result<Vec<ChannelMeta>> {
    let mut st = conn.prepare(
        "SELECT cid, title, username, kind, participants, n_msgs \
         FROM channels ORDER BY cid",
    )?;
    let rows = st.query_map([], |r| {
        Ok(ChannelMeta {
            cid: r.get(0)?,
            title: r.get(1)?,
            username: r.get(2)?,
            kind: r.get(3)?,
            participants: r.get::<_, Option<i64>>(4)?.unwrap_or(0),
            n_msgs: r.get::<_, i64>(5).unwrap_or(0),
        })
    })?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

struct Progress {
    docs: AtomicU64,
    started: std::time::Instant,
}

fn build_index(db: &Path, out: &Path, rebuild: bool) -> anyhow::Result<()> {
    let conn = open_db(db)?;
    let channels = load_channels(&conn)?;
    let channels: Vec<ChannelMeta> = channels.into_iter().filter(|c| c.n_msgs > 0).collect();
    anyhow::ensure!(!channels.is_empty(), "channels 表为空，先跑 collect.py");

    let by_cid: HashMap<&str, u32> = channels
        .iter()
        .enumerate()
        .map(|(i, c)| (c.cid.as_str(), i as u32))
        .collect();

    if rebuild && out.exists() {
        std::fs::remove_dir_all(out).ok();
    }
    std::fs::create_dir_all(out)?;

    let (schema, fields) = build_schema();
    let index = if out.join("meta.json").is_file() {
        // 已有索引：复用（--rebuild 时下面会 delete_all_documents）
        Index::open_in_dir(out)?
    } else {
        Index::create_in_dir(out, schema)?
    };
    register_tokenizer(&index);

    // 板子 8 核但只有 3.8 GiB 内存（含 tmpfs）。2 线程 × 128 MiB 稳。
    let mut writer: IndexWriter = index.writer_with_num_threads(2, 128 << 20)?;
    if rebuild {
        writer.delete_all_documents()?;
    }

    let prog = Progress {
        docs: AtomicU64::new(0),
        started: std::time::Instant::now(),
    };

    // 频道权威度预计算（log1p 相对刻度，见 rerank 注释）
    let chan_rank_of: HashMap<String, f64> = channels
        .iter()
        .map(|c| {
            let p = c.participants.max(0) as f64;
            let r = if p > 0.0 {
                0.2 + 0.8 * ((1.0 + p).ln() / (1.0 + 500_000.0f64).ln()).min(1.0)
            } else {
                0.2
            };
            (c.cid.clone(), r)
        })
        .collect();

    let mut st = conn.prepare(
        "SELECT channel, id, text, file_name, mime_class, date_ts, views, \
                forwards, reactions, size, txt_len, category \
         FROM messages",
    )?;
    let mut rows = st.query([])?;

    let mut last_report = std::time::Instant::now();
    while let Some(row) = rows.next()? {
        let cid: String = row.get(0)?;
        let mid: i64 = row.get(1)?;
        let text: String = row.get(2)?;
        let fname: String = row.get(3)?;
        let _mcls: String = row.get(4)?;
        let date_ts: Option<i64> = row.get(5)?;
        let views: Option<i64> = row.get(6)?;
        let forwards: Option<i64> = row.get(7)?;
        let reactions: Option<i64> = row.get(8)?;
        let size: Option<i64> = row.get(9)?;
        let txt_len: i64 = row.get(10).unwrap_or(0);
        let category: String = row.get(11).unwrap_or_default();

        let Some(&ci) = by_cid.get(cid.as_str()) else {
            continue;
        };
        if mid < 0 {
            continue;
        }
        let key = ((ci as u64) << 32) | (mid as u32 as u64);

        writer.add_document(doc!(
            fields.key => key,
            fields.body => text,
            fields.fname => fname,
            fields.date_ts => date_ts.unwrap_or(0),
            fields.views => views.unwrap_or(0),
            fields.forwards => forwards.unwrap_or(0),
            fields.reactions => reactions.unwrap_or(0),
            fields.size => size.unwrap_or(0),
            fields.txt_len => txt_len.max(0) as u64,
            fields.cat => cat_code(&category),
            fields.chan_rank => chan_rank_of.get(&cid).copied().unwrap_or(0.2),
        ))?;

        let n = prog.docs.fetch_add(1, Ordering::Relaxed) + 1;
        if last_report.elapsed().as_secs() >= 5 {
            let secs = prog.started.elapsed().as_secs_f64().max(0.001);
            eprintln!("  已索引 {n:>9} 条  {:.0}/s  {:.0}s", n as f64 / secs, secs);
            last_report = std::time::Instant::now();
        }
    }

    writer.commit()?;
    writer.wait_merging_threads()?;

    // **关键**：把 channel 顺序固化到索引目录里。
    // 索引内只存 channel_idx（省空间），如果 serve 时按当前 DB 重新排序，
    // 采集中途新增频道会让所有下标漂移，回表就取到别人的消息
    // （实测表现：搜「露出」返回一条完全不含「露」的文档）。
    let sidecar: Vec<serde_json::Value> = channels
        .iter()
        .map(|c| {
            serde_json::json!({
                "cid": c.cid, "title": c.title, "username": c.username,
                "kind": c.kind, "participants": c.participants, "n_msgs": c.n_msgs,
            })
        })
        .collect();
    std::fs::write(
        out.join("channels.json"),
        serde_json::to_vec_pretty(&sidecar)?,
    )?;

    let n = prog.docs.load(Ordering::Relaxed);
    let size: u64 = walk_dir(out).unwrap_or(0);
    println!(
        "索引完成：{} 频道 / {} 条 / {:.1} MiB / {:.0}s",
        channels.len(),
        n,
        size as f64 / 1048576.0,
        prog.started.elapsed().as_secs_f64()
    );
    Ok(())
}

fn walk_dir(p: &Path) -> anyhow::Result<u64> {
    let mut total = 0u64;
    for e in std::fs::read_dir(p)? {
        let e = e?;
        let md = e.metadata()?;
        if md.is_dir() {
            total += walk_dir(&e.path()).unwrap_or(0);
        } else {
            total += md.len();
        }
    }
    Ok(total)
}

// ============================================================================
// 查询
// ============================================================================

#[derive(Debug, Default, Serialize)]
struct Hit {
    match_kind: &'static str,
    source: &'static str,
    channel: String,
    channel_title: String,
    channel_username: String,
    msg_id: i64,
    title: String,
    body: String,
    fname: String,
    size: Option<i64>,
    size_h: String,
    mime: String,
    mime_class: String,
    category: String,
    /// 结果类型（载体）：video / image / file / 空
    kind: String,
    /// 内容分类：game_tool / adult / game_asset / other
    topic: String,
    date: Option<i64>,
    duration: Option<i64>,
    width: Option<i64>,
    height: Option<i64>,
    tags: Vec<String>,
    score: f64,
    #[serde(default)]
    clicks: f64,
    #[serde(default)]
    pagerank: f64,
    link: String,
    link_app: String,
    thumb: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct SortOption {
    value: &'static str,
    label: &'static str,
    active: bool,
    count: u64,
}

#[derive(Debug, Serialize)]
struct SearchResp {
    query: String,
    page: u32,
    /// 本页条数。前端需要知道分页步长（机器人用 6，网页用 20）。
    page_size: usize,
    total: usize,
    recall: usize,
    ms: f64,
    #[serde(default)]
    sort: String,
    #[serde(default)]
    sort_options: Vec<SortOption>,
    #[serde(default)]
    related_queries: Vec<String>,
    terms: Vec<String>,
    hits: Vec<Hit>,
}

#[derive(Debug, Deserialize)]
struct SearchQ {
    q: String,
    #[serde(default)]
    page: u32,
    /// 分类筛选：game / software / video / image / ebook / music / news / chat
    #[serde(default)]
    cat: String,
    /// 结果类型（载体）：video / image / file（也接受 视频/图片/文件）
    #[serde(default)]
    kind: String,
    /// 内容分类：adult / game_asset / game_tool（也接受 18+/游戏素材/游戏辅助）
    #[serde(default)]
    topic: String,
    /// 只要文件（排除纯文本）
    #[serde(default)]
    file: bool,
    /// 最小体积（字节）
    #[serde(default)]
    min_size: i64,
    #[serde(default)]
    safe: bool,
    /// 排序：relevance（默认）/ pagerank / clicks / newest / popular
    #[serde(default)]
    sort: String,
    /// 每页条数（默认 20；机器人用 6 条一页更省消息高度）
    #[serde(default = "default_limit")]
    limit: usize,
}

fn default_limit() -> usize {
    PAGE
}

const PAGE: usize = 20;
const RECALL: usize = 200;

#[derive(Default)]
struct Filters<'a> {
    cat: &'a str,
    kind: &'a str,
    topic: &'a str,
    only_file: bool,
    min_size: i64,
    safe: bool,
    sort: &'a str,
}

fn normalize_sort(s: &str) -> &'static str {
    match s.trim().to_ascii_lowercase().as_str() {
        "pagerank" | "pr" | "rank" => "pagerank",
        "clicks" | "click" | "hot_clicks" => "clicks",
        "newest" | "new" | "date" | "time" => "newest",
        "popular" | "views" | "pop" => "popular",
        _ => "relevance",
    }
}

fn build_sort_options(active: &str, query_clicks: f64, total_clicks: f64) -> Vec<SortOption> {
    let q_clk = query_clicks.round() as u64;
    let t_clk = total_clicks.round() as u64;
    let mut opts = vec![
        SortOption {
            value: "relevance",
            label: "综合(含PageRank)",
            active: active == "relevance",
            count: q_clk,
        },
        SortOption {
            value: "pagerank",
            label: "PageRank 权重",
            active: active == "pagerank",
            count: t_clk,
        },
        SortOption {
            value: "clicks",
            label: "点击最多",
            active: active == "clicks",
            count: q_clk,
        },
        SortOption {
            value: "newest",
            label: "最新发布",
            active: active == "newest",
            count: 0,
        },
        SortOption {
            value: "popular",
            label: "热度最高",
            active: active == "popular",
            count: 0,
        },
    ];
    // 当本查询已经积累真实点击时，自动把「点击最多」和「PageRank 权重」往前排。
    if q_clk > 0 {
        opts.sort_by_key(|o| match o.value {
            "pagerank" => 0,
            "clicks" => 1,
            "relevance" => 2,
            "newest" => 3,
            _ => 4,
        });
    }
    opts
}

fn is_adult_category(cat: &str) -> bool {
    cat == "adult" || cat.ends_with("_adult")
}

/// 通用查询入口清洗：剥离前导 `#`/`@`/`＃`/`＠` 标签符，以及紧贴正文的 `+类型` 前缀（如 `+游戏xxx`）。
fn strip_query_prefixes<'a>(q: &'a str, cat: &'a str) -> (&'a str, &'a str) {
    let mut s = q.trim();
    while let Some(rest) = s
        .strip_prefix('#')
        .or_else(|| s.strip_prefix('@'))
        .or_else(|| s.strip_prefix('＃'))
        .or_else(|| s.strip_prefix('＠'))
    {
        s = rest.trim_start();
    }
    let mut out_cat = cat;
    if let Some(rest) = s.strip_prefix('+') {
        const PREFIX_CATS: [(&str, &str); 6] = [
            ("游戏", "game"),
            ("软件", "software"),
            ("视频", "video"),
            ("图片", "image"),
            ("音乐", "music"),
            ("电子书", "ebook"),
        ];
        for (pfx, mapped) in PREFIX_CATS {
            if let Some(tail) = rest.strip_prefix(pfx) {
                let t = tail.trim_start();
                if t.chars().count() >= 2 {
                    s = t;
                    if out_cat.is_empty() {
                        out_cat = mapped;
                    }
                    break;
                }
            }
        }
    }
    (s, out_cat)
}

fn search_body(
    engine: &Engine,
    q: &str,
    page: u32,
    filters: Filters<'_>,
    limit: usize,
) -> anyhow::Result<SearchResp> {
    let Filters {
        cat,
        kind,
        topic,
        only_file,
        min_size,
        safe,
        sort,
    } = filters;
    let (q, cat) = strip_query_prefixes(q, cat);
    let sort_mode = normalize_sort(sort);
    let kind_want = facets::normalize_kind(kind);
    let topic_want = facets::normalize_topic(topic);
    let t0 = std::time::Instant::now();
    let limit = limit.clamp(1, 50);
    anyhow::ensure!(q.chars().count() <= 64, "搜索词最长 64 字");
    let mut phrases = engine.hybrid.expand(q);
    if safe {
        phrases.retain(|p| !p.catalog_adult);
    }
    let terms: Vec<_> = phrases.iter().map(|p| p.text.clone()).collect();
    let searcher = engine.searcher.blocking_read();
    let t_search = std::time::Instant::now();
    let top = hybrid::recall(&searcher, engine.fields, &phrases)?;
    let d_search = t_search.elapsed();
    let mut recall = top.len();
    let t_meta = std::time::Instant::now();

    // 数值信号仍走 fast fields，正文只在过滤后批量读取。
    let mut keys: Vec<(u32, i64, f64)> = Vec::with_capacity(top.len());
    let mut fast: HashMap<(u32, i64), FastMeta> = HashMap::with_capacity(top.len());
    // 批量 fast field 读取器：每个 segment 的列只查一次。
    //
    // 单条调 fast_i64() 会每次重新 `fast_fields()` + 查列名，
    // 200 条 × 9 字段 = 1800 次。板子上实测这段从 2ms 涨到 170-370ms。
    let mut ff = lilyco_search::FastFields::new(&searcher);
    for (score, addr) in &top {
        let d = searcher.doc::<tantivy::TantivyDocument>(*addr)?;
        let key = d
            .get_first(engine.fields.key)
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let ci = (key >> 32) as u32;
        let mid = (key & 0xFFFF_FFFF) as i64;
        // 排序信号必须走 fast field 读，**不能**用 `d.get_first(...)`。
        //
        // 这些字段只声明了 set_fast()、没有 set_stored()，所以它们不在
        // `searcher.doc()` 返回的 stored 文档里。用 get_first 读会永远得到
        // None，被 unwrap_or(0) 变成 0——热度、权威度、体积、分类筛选全部
        // 静默失效（实测导致筛选完全不生效、精排只剩一个负的极短惩罚，
        // 最终 74 条召回砍到 1 条）。
        //
        // fname 是 stored 的，可以经 doc() 读。
        fast.insert(
            (ci, mid),
            FastMeta {
                date_ts: ff.i64(*addr, "date_ts")?,
                views: ff.i64(*addr, "views")?,
                forwards: ff.i64(*addr, "forwards")?,
                reactions: ff.i64(*addr, "reactions")?,
                size: ff.i64(*addr, "size")?,
                txt_len: ff.u64(*addr, "txt_len")? as i64,
                cat: ff.u64(*addr, "cat")?,
                chan_rank: ff.f64(*addr, "chan_rank")?,
                fname: d
                    .get_first(engine.fields.fname)
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
            },
        );
        keys.push((ci, mid, *score as f64));
    }

    drop(searcher);
    let d_meta = t_meta.elapsed();
    let t_rank = std::time::Instant::now();

    // ---- 精排：全部信号来自 fast field，不回 SQLite ----
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    let cat_code_want = if cat.is_empty() {
        None
    } else {
        Some(cat_code(cat))
    };

    // BM25 归一化：直接传原始值会让所有精排权重失效（见 rerank 文档）
    let max_bm25 = keys.iter().map(|(_, _, s)| *s).fold(0.0f64, f64::max);

    let beh = engine.beh();
    let related_queries = beh.related_queries(q, 6, now);
    let total_clicks = beh.total_clicks(now);
    let mut query_clicks_sum = 0.0f64;
    let mut sig_map: HashMap<(u32, i64), (f64, f64, i64, f64)> = HashMap::with_capacity(keys.len());
    let mut candidates = Vec::with_capacity(keys.len());
    for (ci, mid, bm25) in &keys {
        let Some(f) = fast.get(&(*ci, *mid)) else {
            continue;
        };
        // 筛选在精排前做：不符合的直接不进候选
        if let Some(want) = cat_code_want {
            if f.cat != want {
                continue;
            }
        }
        if safe
            && CATS
                .get(f.cat as usize)
                .is_some_and(|cat| is_adult_category(cat))
        {
            continue;
        }
        if only_file && f.size <= 0 {
            continue;
        }
        if min_size > 0 && f.size < min_size {
            continue;
        }
        let bm25_norm = if max_bm25 > 0.0 {
            *bm25 / max_bm25
        } else {
            0.0
        };
        let cid = &engine.channels[*ci as usize].cid;
        let b = beh.score(q, cid, *mid, now);
        let pr = beh.pagerank_score(q, cid, *mid, now);
        let clk = beh.clicks(q, cid, *mid, now);
        let pop = ((1 + f.views.max(0)) as f64)
            + ((1 + f.forwards.max(0)) as f64) * 3.0
            + ((1 + f.reactions.max(0)) as f64) * 2.0;
        query_clicks_sum += clk;
        sig_map.insert((*ci, *mid), (clk, pr, f.date_ts, pop));
        let s = rerank(&bm25_norm, f, q, now, b, pr);
        candidates.push((s, *ci, *mid));
    }

    drop(beh);
    // 在分页前验证候选正文；否则小页（Bot 每页 6 条）会漏掉后面的精确短语。
    let conn = engine.db.lock().unwrap();
    let mut meta_map: HashMap<(u32, i64), MsgMeta> = HashMap::with_capacity(candidates.len());
    if !candidates.is_empty() {
        let ph = vec!["(?,?)"; candidates.len()].join(",");
        let sql = format!(
            // 注意：不回取 views/forwards/reactions/txt_len——四者只用于排序，
            // 已在 fast field 里读过。回表只为「展示」取字段，列越少 IO 越少。
            "SELECT channel, id, date_ts, text, file_name, size, mime, mime_class, \
                    category, duration, width, height \
             FROM messages WHERE (channel, id) IN (VALUES {ph})"
        );
        let mut flat: Vec<rusqlite::types::Value> = Vec::with_capacity(candidates.len() * 2);
        for (_, ci, mid) in &candidates {
            flat.push(engine.channels[*ci as usize].cid.clone().into());
            flat.push((*mid).into());
        }
        let idx: HashMap<&str, u32> = engine
            .channels
            .iter()
            .enumerate()
            .map(|(i, c)| (c.cid.as_str(), i as u32))
            .collect();
        let mut st = conn.prepare(&sql)?;
        let mut rows = st.query(rusqlite::params_from_iter(flat))?;
        while let Some(row) = rows.next()? {
            let cid: String = row.get(0)?;
            let mid: i64 = row.get(1)?;
            if let Some(&ci) = idx.get(cid.as_str()) {
                meta_map.insert((ci, mid), row_to_meta_at(row, 2)?);
            }
        }
    }
    drop(conn);
    // 没有正文的候选不占页。外部帖子不伪造文件、分类或私有频道 ID。
    #[derive(Clone, Copy, Ord, PartialOrd, Eq, PartialEq)]
    enum RowId {
        Local(u32, i64),
        Public(usize),
        Catalog(usize),
    }
    let mut ranked = Vec::new();
    let mut matched_subjects = std::collections::HashSet::new();
    let mut indexed_posts = std::collections::HashSet::new();
    for (base, ci, mid) in candidates {
        let Some(m) = meta_map.get(&(ci, mid)) else {
            continue;
        };
        let text = m.text.to_lowercase();
        let file = m.file_name.to_lowercase();
        // 结果类型 × 内容分类：两维独立过滤（AND）。载体来自 mime_class/size，
        // 语义由 text/file_name/category 判定；只影响筛选，不改库。
        if let Some(want) = kind_want {
            if facets::kind_of(&m.mime_class, m.size) != want {
                continue;
            }
        }
        if let Some(want) = topic_want {
            if facets::classify_topic(&m.text, &m.file_name, &m.category) != want {
                continue;
            }
        }
        let username = &engine.channels[ci as usize].username;
        // Do not widen retrieval into private sources using external aliases or tags.
        let evidence_scope = if username.is_empty() {
            &phrases[..phrases.len().min(1)]
        } else {
            &phrases
        };
        if let Some((kind, bonus, subject)) = hybrid::evidence(evidence_scope, &text, &file) {
            matched_subjects.extend(subject);
            indexed_posts.insert((username.to_ascii_lowercase(), mid));
            let key = hybrid::fingerprint(&text, &file, m.size);
            ranked.push((bonus + base, RowId::Local(ci, mid), kind, key));
        }
    }
    if !safe
        && !only_file
        && min_size <= 0
        && kind_want.is_none()
        && topic_want.is_none()
        && (cat.is_empty() || cat == "other")
    {
        for (i, post) in engine.hybrid.posts.iter().enumerate() {
            if indexed_posts.contains(&(post.username.to_ascii_lowercase(), post.id)) {
                continue;
            }
            if let Some((kind, bonus, subject)) = post.matches(&phrases) {
                matched_subjects.extend(subject);
                recall += 1;
                ranked.push((
                    bonus,
                    RowId::Public(i),
                    kind,
                    hybrid::fingerprint(&post.normalized, "", None),
                ));
            }
        }
    }
    let catalog = engine.hybrid.catalog_matches(q);
    if !only_file && min_size <= 0 && kind_want.is_none() && topic_want.is_none() {
        let mut seen = std::collections::HashSet::new();
        for (i, subject) in catalog.iter().enumerate() {
            if matched_subjects.contains(&subject.id) || !seen.insert(subject.id) {
                continue;
            }
            let category = subject.category();
            if (!cat.is_empty() && category != cat) || (safe && is_adult_category(category)) {
                continue;
            }
            recall += 1;
            ranked.push((1.0, RowId::Catalog(i), "catalog", String::new()));
        }
    }
    ranked.sort_by(|a, b| {
        let key_of = |row: &(f64, RowId, &'static str, String)| -> (f64, f64, f64) {
            match row.1 {
                RowId::Local(ci, mid) => {
                    let &(clk, pr, ts, pop) = sig_map.get(&(ci, mid)).unwrap_or(&(0.0, 0.0, 0, 0.0));
                    match sort_mode {
                        "pagerank" => (pr, clk, row.0),
                        "clicks" => (clk, pr, row.0),
                        "newest" => (ts as f64, pr, row.0),
                        "popular" => (pop, pr, row.0),
                        _ => (row.0, pr, clk),
                    }
                }
                RowId::Public(_) | RowId::Catalog(_) => match sort_mode {
                    "pagerank" | "clicks" | "newest" | "popular" => (0.0, 0.0, row.0),
                    _ => (row.0, 0.0, 0.0),
                },
            }
        };
        let ka = key_of(a);
        let kb = key_of(b);
        kb.0.total_cmp(&ka.0)
            .then_with(|| kb.1.total_cmp(&ka.1))
            .then_with(|| kb.2.total_cmp(&ka.2))
            .then(a.1.cmp(&b.1))
    });
    let mut seen = std::collections::HashSet::new();
    ranked.retain(|r| r.3.is_empty() || seen.insert(r.3.clone()));
    let total = ranked.len();
    let start = (page as usize).saturating_mul(limit);
    let selected = ranked
        .into_iter()
        .skip(start)
        .take(limit)
        .collect::<Vec<_>>();
    let page_rows: Vec<_> = selected
        .iter()
        .filter_map(|&(s, row, _, _)| match row {
            RowId::Local(ci, mid) => Some((s, ci, mid)),
            RowId::Public(_) | RowId::Catalog(_) => None,
        })
        .collect();
    let conn = engine.db.lock().unwrap();
    let _d_rank = t_rank.elapsed();

    // 标签也批量取：一页 20 条，逐条查就是 20 次跨 FFI。
    // 一条 SQL 用 IN (VALUES ...) 取完，按 msg_id 归组。
    let mut tag_map: HashMap<(u32, i64), Vec<String>> = HashMap::new();
    if !page_rows.is_empty() {
        let ph = vec!["(?,?)"; page_rows.len()].join(",");
        let sql = format!("SELECT channel, id, tag FROM tags WHERE (channel, id) IN (VALUES {ph})");
        let mut flat: Vec<rusqlite::types::Value> = Vec::with_capacity(page_rows.len() * 2);
        for (_, ci, mid) in &page_rows {
            flat.push(engine.channels[*ci as usize].cid.clone().into());
            flat.push((*mid).into());
        }
        if let Ok(mut st) = conn.prepare(&sql) {
            if let Ok(mut rows) = st.query(rusqlite::params_from_iter(flat)) {
                // 用 cid 反查下标（channel 表只有几百条）
                let idx: HashMap<&str, u32> = engine
                    .channels
                    .iter()
                    .enumerate()
                    .map(|(i, c)| (c.cid.as_str(), i as u32))
                    .collect();
                while let Ok(Some(row)) = rows.next() {
                    let cid: String = match row.get(0) {
                        Ok(v) => v,
                        Err(_) => continue,
                    };
                    let mid: i64 = match row.get(1) {
                        Ok(v) => v,
                        Err(_) => continue,
                    };
                    let tag: String = match row.get(2) {
                        Ok(v) => v,
                        Err(_) => continue,
                    };
                    if let Some(&ci) = idx.get(cid.as_str()) {
                        tag_map.entry((ci, mid)).or_default().push(tag);
                    }
                }
            }
        }
    }

    drop(conn);
    let mut hits = Vec::with_capacity(selected.len());
    for (s, row, kind, _) in &selected {
        let (ci, mid) = match row {
            RowId::Public(i) => {
                hits.push(engine.hybrid.posts[*i].hit(*s, kind));
                continue;
            }
            RowId::Catalog(i) => {
                hits.push(catalog[*i].hit());
                continue;
            }
            RowId::Local(ci, mid) => (ci, mid),
        };
        let Some(m) = meta_map.get(&(*ci, *mid)) else {
            continue;
        };
        let ch = &engine.channels[*ci as usize];
        let tags: Vec<String> = tag_map.remove(&(*ci, *mid)).unwrap_or_default();
        let digits = ch.cid.trim_start_matches("-100");
        hits.push(Hit {
            match_kind: kind,
            source: "indexed",
            channel: ch.cid.clone(),
            channel_title: ch.title.clone(),
            channel_username: ch.username.clone(),
            msg_id: *mid,
            title: if !m.file_name.is_empty() {
                m.file_name.clone()
            } else {
                m.text.chars().take(60).collect()
            },
            body: m.text.chars().take(500).collect(),
            fname: m.file_name.clone(),
            size: m.size,
            size_h: human_size(m.size),
            mime: m.mime.clone(),
            mime_class: m.mime_class.clone(),
            category: m.category.clone(),
            kind: facets::kind_of(&m.mime_class, m.size).to_string(),
            topic: facets::classify_topic(&m.text, &m.file_name, &m.category).to_string(),
            date: m.date_ts,
            duration: m.duration,
            width: m.width,
            height: m.height,
            tags,
            score: (s * 100.0).round() / 100.0,
            clicks: sig_map
                .get(&(*ci, *mid))
                .map(|x| (x.0 * 10.0).round() / 10.0)
                .unwrap_or(0.0),
            pagerank: sig_map
                .get(&(*ci, *mid))
                .map(|x| (x.1 * 1000.0).round() / 1000.0)
                .unwrap_or(0.0),
            link: if ch.username.is_empty() {
                format!("https://t.me/c/{}/{}", digits, mid)
            } else {
                format!("https://t.me/{}/{}", ch.username, mid)
            },
            link_app: format!("tg://privatepost?channel={}&post={}", digits, mid),
            // 只有缩略图**真的存在**才给 URL。
            // 否则前端每张卡片都会先发一个必然 404 的请求，再走 onError 兜底
            // ——20 条结果就是 20 个多余请求，手机上体感明显。
            thumb: {
                let want = m.mime_class == "image" || m.mime_class == "video";
                let p = engine.cache_dir().join(format!("{}_{}.jpg", ch.cid, mid));
                if want && p.is_file() {
                    Some(format!("/img/{}/{}", ch.cid, mid))
                } else {
                    None
                }
            },
        });
    }

    if std::env::var("TGSEARCH_PROFILE").is_ok() {
        eprintln!(
            "  [profile] search={:.1}ms meta={:.1}ms rank={:.1}ms total={:.1}ms",
            d_search.as_secs_f64() * 1000.0,
            d_meta.as_secs_f64() * 1000.0,
            t_rank.elapsed().as_secs_f64() * 1000.0,
            t0.elapsed().as_secs_f64() * 1000.0
        );
    }
    let sort_options = build_sort_options(sort_mode, query_clicks_sum, total_clicks);
    let mut final_total = total;
    if total == 0 {
        engine.beh().record_zero_hit(q, now);
        if page == 0 && !q.trim().is_empty() {
            // 第 2 层：本机 E5 语义向量召回（127.0.0.1:18090，0 VPS 带宽）
            let sem = run_semantic_e5(q, limit.min(5));
            if !sem.is_empty() {
                final_total = sem.len();
                hits = sem;
            } else {
                // 第 3 层：零命中轻量外网兜底（cn.bing.com，0 VPS 带宽，1h 缓存）
                let fb = run_web_fallback(q, limit.min(5));
                if !fb.is_empty() {
                    final_total = fb.len();
                    hits = fb;
                }
            }
        }
    }
    Ok(SearchResp {
        query: q.to_string(),
        page,
        page_size: limit,
        total: final_total,
        recall,
        ms: (t0.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0,
        sort: sort_mode.to_string(),
        sort_options,
        related_queries,
        terms,
        hits,
    })
}

#[derive(Debug, Deserialize)]
struct SemanticItem {
    #[serde(default)]
    title: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    link: String,
    #[serde(default)]
    vector_score: f64,
}

/// 本机 `tgsearch-lite` E5 语义向量兜底（127.0.0.1:18090，仅 8..=64 字符触发，超时 800ms，0 VPS 带宽）。
fn run_semantic_e5(q: &str, limit: usize) -> Vec<Hit> {
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpStream};
    use std::time::Duration;
    let qn = q.trim();
    let n = qn.chars().count();
    if !(8..=64).contains(&n) {
        return Vec::new();
    }
    let addr: SocketAddr = "127.0.0.1:18090".parse().unwrap();
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(500)) else {
        return Vec::new();
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(1200)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
    let enc: String = qn
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect();
    let req = format!(
        "GET /search?q={enc} HTTP/1.1\r\nHost: 127.0.0.1:18090\r\nConnection: close\r\n\r\n"
    );
    if stream.write_all(req.as_bytes()).is_err() {
        return Vec::new();
    }
    let mut buf = Vec::new();
    if stream.read_to_end(&mut buf).is_err() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&buf);
    let Some((_, body)) = text.split_once("\r\n\r\n") else {
        return Vec::new();
    };
    let Ok(items) = serde_json::from_str::<Vec<SemanticItem>>(body) else {
        return Vec::new();
    };
    items
        .into_iter()
        .take(limit)
        .enumerate()
        .filter(|(_, it)| !it.link.is_empty())
        .map(|(i, it)| Hit {
            match_kind: "semantic_e5",
            source: "semantic",
            channel: "semantic:e5".to_string(),
            channel_title: "语义召回 · E5".to_string(),
            channel_username: String::new(),
            msg_id: (i as i64) + 1,
            title: if !it.title.is_empty() {
                it.title
            } else {
                it.body.chars().take(60).collect()
            },
            body: it.body.chars().take(360).collect(),
            fname: String::new(),
            size: None,
            size_h: String::new(),
            mime: String::new(),
            mime_class: String::new(),
            category: "other".to_string(),
            kind: "other".to_string(),
            topic: "other".to_string(),
            date: None,
            duration: None,
            width: None,
            height: None,
            tags: vec!["E5语义".to_string()],
            score: (it.vector_score * 100.0).round() / 100.0,
            clicks: 0.0,
            pagerank: 0.0,
            link: it.link,
            link_app: String::new(),
            thumb: None,
        })
        .collect()
}

#[derive(Debug, Deserialize)]
struct WebFallbackItem {
    title: String,
    #[serde(default)]
    body: String,
    link: String,
}

/// 零命中时的轻量外网兜底：直连本机 `web_fallback.py`（cn.bing.com，0 VPS 带宽，1h 缓存）。
fn run_web_fallback(q: &str, limit: usize) -> Vec<Hit> {
    let script = std::env::var("TGSEARCH_WEB_FALLBACK_SCRIPT")
        .unwrap_or_else(|_| "./web_fallback.py".to_string());
    if !std::path::Path::new(&script).is_file() {
        return Vec::new();
    }
    let Ok(out) = std::process::Command::new("python3")
        .arg(&script)
        .arg(q)
        .arg(limit.to_string())
        .output()
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let Ok(items) = serde_json::from_slice::<Vec<WebFallbackItem>>(&out.stdout) else {
        return Vec::new();
    };
    items
        .into_iter()
        .enumerate()
        .map(|(i, it)| Hit {
            match_kind: "web_fallback",
            source: "web",
            channel: "web_fallback".to_string(),
            channel_title: "外网兜底 · Bing".to_string(),
            channel_username: String::new(),
            msg_id: (i as i64) + 1,
            title: it.title,
            body: it.body,
            fname: String::new(),
            size: None,
            size_h: String::new(),
            mime: String::new(),
            mime_class: String::new(),
            category: "web".to_string(),
            kind: "web".to_string(),
            topic: "other".to_string(),
            date: None,
            duration: None,
            width: None,
            height: None,
            tags: vec!["外网兜底".to_string()],
            score: 0.0,
            clicks: 0.0,
            pagerank: 0.0,
            link: it.link,
            link_app: String::new(),
            thumb: None,
        })
        .collect()
}

/// 从 Tantivy fast field 读出的排序信号（不回 SQLite）。
#[derive(Debug, Clone)]
struct FastMeta {
    date_ts: i64,
    views: i64,
    forwards: i64,
    reactions: i64,
    size: i64,
    txt_len: i64,
    cat: u64,
    chan_rank: f64,
    fname: String,
}

#[derive(Debug)]
struct MsgMeta {
    date_ts: Option<i64>,
    text: String,
    file_name: String,
    size: Option<i64>,
    mime: String,
    mime_class: String,
    category: String,
    duration: Option<i64>,
    width: Option<i64>,
    height: Option<i64>,
}

fn row_to_meta_at(r: &Row, base: usize) -> rusqlite::Result<MsgMeta> {
    Ok(MsgMeta {
        date_ts: r.get(base)?,
        text: r.get(base + 1)?,
        file_name: r.get(base + 2)?,
        size: r.get(base + 3)?,
        mime: r.get(base + 4)?,
        mime_class: r.get(base + 5)?,
        category: r.get(base + 6)?,
        duration: r.get(base + 7)?,
        width: r.get(base + 8)?,
        height: r.get(base + 9)?,
    })
}

fn human_size(n: Option<i64>) -> String {
    let Some(n) = n else { return String::new() };
    if n <= 0 {
        return String::new();
    }
    const U: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{v:.0} {}", U[i])
    } else {
        format!("{v:.1} {}", U[i])
    }
}

/// 7 信号线性融合。每个权重都有实测理由，不是拍脑袋。
///
/// 入参 `FastMeta` 全部来自 Tantivy fast field，不回 SQLite —— 这是查询
/// 能在 SD 卡上跑到 5ms 的关键。
/// 精排。`bm25` **必须是归一化到 0..1 的值**。
///
/// 为什么：BM25 绝对值没有上界（实测同一索引里第一名可达 335），而这里
/// 各项权重加起来约 5 分。直接相加会让新鲜度(0.6)/权威度(0.35)/热度(0.2)
/// 相对 335 等于零——排序信号静默失效。归一化后各权重才真正有意义。
fn rerank(bm25_norm: &f64, f: &FastMeta, q: &str, now: i64, behavior: f64, pagerank: f64) -> f64 {
    let mut s = *bm25_norm;

    // 1. 文件名/正文精确子串（权重 4.0）
    //    ngram 必然让「1.2.3」召回「1.34.12.2」（共享数字/点片段）。
    //    不能改召回（会丢召回），只能靠原文完整匹配把它压回去。
    //    正文精确匹配在 fast field 里没有，这里只用文件名（区分度最高），
    //    正文的精确匹配留给初分之后的候选补正（见 search_body）。
    let qn: String = q.chars().filter(|c| !c.is_whitespace()).collect();
    let ql = qn.to_lowercase();
    if !ql.is_empty() {
        let fname_l = f.fname.to_lowercase().replace(' ', "");
        if fname_l.contains(&ql) {
            s += 4.0; // 文件名完整命中：最高确定性
        } else if fname_l.contains(ql.trim()) && !ql.trim().is_empty() {
            s += 0.8; // 部分命中
        }
    }

    // 2. 频道权威度（权重 0.35）—— 建索引时预计算成 log1p 相对刻度
    s += f.chan_rank * 0.35;

    // 3. 新鲜度（权重 0.6，半衰期 365 天）
    if f.date_ts > 0 {
        let age_days = ((now - f.date_ts).max(0) as f64) / 86400.0;
        s += 0.5f64.powf(age_days / 365.0) * 0.6;
    }

    // 4. 热度（权重 0.2）：log 压缩防单条爆款压制全部
    let pop = ((1 + f.views.max(0)) as f64).log2()
        + ((1 + f.forwards.max(0)) as f64).log2() * 1.5
        + ((1 + f.reactions.max(0)) as f64).log2() * 1.2;
    s += (pop / 30.0).min(1.0) * 0.2;

    // 5. 文件质量（权重 0.3）：能装/能解压 > 未知；太小多半是坏文件
    let cat = CATS.get(f.cat as usize).copied().unwrap_or("other");
    let mut qual = 0.0f64;
    if matches!(cat, "software" | "game" | "game_adult" | "archive") {
        qual += 0.3;
    }
    if f.size > 1 << 20 {
        qual += 0.2;
    }
    if f.size > 0 && f.size < 4096 {
        qual -= 0.5;
    }
    let low = f.fname.to_lowercase();
    if ["测试", "testing", "未完成", "sample", "demo"]
        .iter()
        .any(|x| low.contains(x))
    {
        qual -= 0.3;
    }
    s += qual.clamp(-0.5, 1.0) * 0.3;

    // 6. 极短文本惩罚（权重 0.8）：纯「x.apk」占位没有检索价值
    if f.txt_len < 8 && f.fname.is_empty() {
        s -= 0.8;
    }

    // 7. 点击 / 停留行为（权重 1.2，见 behavior.rs）
    //    behavior ∈ 0..1；冷启动无行为恒为 0，不惩罚新内容。
    s += behavior.clamp(0.0, 1.0) * behavior::BEHAVIOR_WEIGHT;

    // 8. 个性化 PageRank（Query ↔ Doc ↔ Channel 三部图，权重 0.9）
    s += pagerank.clamp(0.0, 1.0) * behavior::PAGERANK_WEIGHT;

    s.max(0.0)
}

// ============================================================================
// HTTP
// ============================================================================

#[derive(Serialize)]
struct Stats {
    messages: i64,
    channels: usize,
    tags: i64,
    index_bytes: u64,
    classes: Vec<(String, i64)>,
    categories: Vec<(String, i64)>,
}

async fn handle_search(State(e): State<Arc<Engine>>, Query(q): Query<SearchQ>) -> Response {
    let qtext = q.q.trim().to_string();
    if qtext.is_empty() {
        return Json(SearchResp {
            query: String::new(),
            page: 0,
            page_size: PAGE,
            total: 0,
            recall: 0,
            ms: 0.0,
            sort: "relevance".to_string(),
            sort_options: build_sort_options("relevance", 0.0, e.beh().total_clicks(now_secs())),
            related_queries: vec![],
            terms: vec![],
            hits: vec![],
        })
        .into_response();
    }
    if qtext.chars().count() > 64 {
        return (StatusCode::BAD_REQUEST, "关键词过长（≤64 字）").into_response();
    }
    // 查询热度服务端直接记（网页、机器人、CLI 都会经过这里）。
    // 只记归一化关键词的计数，不记用户身份。
    e.beh().record_query(&qtext, now_secs());
    let e2 = e.clone();
    let res = tokio::task::spawn_blocking(move || {
        search_body(
            &e2,
            &qtext,
            q.page,
            Filters {
                cat: &q.cat,
                kind: &q.kind,
                topic: &q.topic,
                only_file: q.file,
                min_size: q.min_size,
                safe: q.safe,
                sort: &q.sort,
            },
            q.limit,
        )
    })
    .await;

    match res {
        Ok(Ok(r)) => Json(r).into_response(),
        Ok(Err(err)) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn handle_stats(State(e): State<Arc<Engine>>) -> Response {
    let e2 = e.clone();
    let r = tokio::task::spawn_blocking(move || -> anyhow::Result<Stats> {
        let conn = e2.db.lock().unwrap();
        let messages: i64 = conn.query_row("SELECT count(*) FROM messages", [], |r| r.get(0))?;
        let tags: i64 = conn.query_row("SELECT count(*) FROM tags", [], |r| r.get(0))?;
        let mut st = conn.prepare(
            "SELECT mime_class, count(*) FROM messages GROUP BY mime_class ORDER BY 2 DESC",
        )?;
        let classes = st
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
            .filter_map(|x| x.ok())
            .collect();
        let mut st = conn
            .prepare("SELECT category, count(*) FROM messages GROUP BY category ORDER BY 2 DESC")?;
        let categories = st
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
            .filter_map(|x| x.ok())
            .collect();
        let index_bytes = walk_dir(&e2.index_path()).unwrap_or(0);
        Ok(Stats {
            messages,
            channels: e2.channels.len(),
            tags,
            index_bytes,
            classes,
            categories,
        })
    })
    .await;
    match r {
        Ok(Ok(s)) => Json(s).into_response(),
        Ok(Err(err)) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

#[derive(Debug, Deserialize)]
struct ChannelsQ {
    /// 频道名/用户名子串过滤（大小写不敏感）。空 = 全量清单。
    #[serde(default)]
    q: String,
    page: Option<usize>,
    limit: Option<usize>,
}

async fn handle_channels(State(e): State<Arc<Engine>>, Query(q): Query<ChannelsQ>) -> Response {
    #[derive(Serialize)]
    struct Ch<'a> {
        cid: &'a str,
        title: &'a str,
        username: &'a str,
        kind: &'a str,
        participants: i64,
        n_msgs: i64,
        indexed: bool,
        /// `joined` = 账号已加入（`channels` 表）；`directory` = 公开频道目录（仅公开元数据）
        source: &'static str,
        about: &'a str,
    }
    let phrases = e.hybrid.expand(q.q.trim());
    let hits = |title: &str, username: &str| -> bool {
        phrases.is_empty()
            || hybrid::evidence(&phrases, &title.to_lowercase(), &username.to_lowercase()).is_some()
    };
    let indexed: std::collections::HashSet<&str> =
        e.channels.iter().map(|c| c.cid.as_str()).collect();
    let mut v: Vec<Ch> = Vec::new();
    let mut have: std::collections::HashSet<&str> = std::collections::HashSet::new();

    // 1) 已加入的频道：读 SQLite channels 表（含 0 消息的受限频道）。
    //    索引侧车只含 n_msgs>0 的 200 个，会漏掉 9 个只有预览/受限的已加入频道。
    let joined = {
        let conn = e.db.lock().unwrap_or_else(|x| x.into_inner());
        conn.prepare("SELECT cid, title, username, kind, participants, n_msgs FROM channels")
            .and_then(|mut st| {
                let rows = st.query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                        r.get::<_, Option<i64>>(5)?.unwrap_or(0),
                    ))
                })?;
                Ok(rows.flatten().collect::<Vec<_>>())
            })
            .unwrap_or_default()
    };
    if !joined.is_empty() {
        for (cid, title, username, kind, participants, n_msgs) in &joined {
            have.insert(cid);
            if hits(title, username) {
                v.push(Ch {
                    cid: cid,
                    title: title,
                    username: username,
                    kind: kind,
                    participants: *participants,
                    n_msgs: *n_msgs,
                    indexed: indexed.contains(cid.as_str()) && *n_msgs > 0,
                    source: "joined",
                    about: "",
                });
            }
        }
    } else {
        // DB 读不到时的兜底：退回索引侧车
        for c in &e.channels {
            have.insert(&c.cid);
            if hits(&c.title, &c.username) {
                v.push(Ch {
                    cid: &c.cid,
                    title: &c.title,
                    username: &c.username,
                    kind: &c.kind,
                    participants: c.participants,
                    n_msgs: c.n_msgs,
                    indexed: c.n_msgs > 0,
                    source: "joined",
                    about: "",
                });
            }
        }
    }
    // 2) 公开频道目录（directory.json sidecar，只存公开元数据，不索引消息）
    for d in &e.directory {
        if !have.insert(&d.cid) { continue; }
        let about = d.about.split_once(" · 2026-").map_or(d.about.as_str(), |x| x.0);
        if hits(&d.title, &d.username) || hits(about, "") {
            v.push(Ch {
                cid: &d.cid,
                title: &d.title,
                username: &d.username,
                kind: &d.kind,
                participants: d.participants,
                n_msgs: 0,
                indexed: false,
                source: "directory",
                about: &d.about,
            });
        }
    }
    // 已索引 > 有消息 > 人数多；同人数按用户名稳定排序
    v.sort_by(|a, b| {
        (b.indexed, b.n_msgs > 0, b.participants)
            .cmp(&(a.indexed, a.n_msgs > 0, a.participants))
            .then_with(|| a.username.cmp(b.username))
            .then_with(|| a.cid.cmp(b.cid))
    });
    // Keep the unpaged array for legacy clients including the webhook bot.
    if q.page.is_some() || q.limit.is_some() {
        let limit = q.limit.unwrap_or(40).clamp(1, 100);
        let page = q.page.unwrap_or(1).max(1);
        let start = (page - 1).saturating_mul(limit).min(v.len());
        let items = &v[start..(start + limit).min(v.len())];
        return Json(serde_json::json!({"items":items,"total":v.len(),"page":page,"limit":limit})).into_response();
    }
    Json(v).into_response()
}

/// 热门资源。极搜的 `/reso` 对标。
///
/// **不用** `ORDER BY views DESC`：板子上实测 123ms（全表排序 + 临时 B 树），
/// 而搜「热门」走检索链路只要 ~15ms。所以热门 = 拿几个高频词走同一套
/// 检索 + 精排，再按时间窗去重——顺带让「热门」也享受 8 信号排序，
/// 不会把一条 2021 年的爆款顶到最前面。
fn hot_body(engine: &Engine, page: u32, limit: usize, cat: &str) -> anyhow::Result<SearchResp> {
    let t0 = std::time::Instant::now();
    let limit = limit.clamp(1, 50);
    // 每个词取一页，按 msg 去重（同一条可能被多个词命中）。
    const SEEDS: [&str; 6] = ["热门", "合集", "破解", "游戏", "写真", "资源"];
    let mut seen: HashMap<(String, i64), Hit> = HashMap::new();
    let mut order: Vec<(String, i64)> = Vec::new();
    let mut total_recall = 0usize;
    for seed in SEEDS {
        let r = search_body(
            engine,
            seed,
            0,
            Filters {
                cat,
                ..Default::default()
            },
            limit,
        )?;
        total_recall += r.recall;
        for h in r.hits {
            let k = (h.channel.clone(), h.msg_id);
            seen.entry(k.clone()).or_insert_with(|| {
                order.push(k.clone());
                h
            });
        }
    }
    // 按 score 降序，取本页
    order.sort_by(|a, b| {
        let sa = seen.get(a).map(|h| h.score).unwrap_or(0.0);
        let sb = seen.get(b).map(|h| h.score).unwrap_or(0.0);
        sb.partial_cmp(&sa).unwrap_or(std::cmp::Ordering::Equal)
    });
    let total = order.len();
    let start = page as usize * limit;
    let hits = order
        .iter()
        .skip(start)
        .take(limit)
        .filter_map(|k| seen.remove(k))
        .collect();
    Ok(SearchResp {
        query: if cat.is_empty() {
            "热门".to_string()
        } else {
            cat.to_string()
        },
        page,
        page_size: limit,
        total,
        recall: total_recall,
        ms: (t0.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0,
        sort: "relevance".to_string(),
        sort_options: build_sort_options("relevance", 0.0, engine.beh().total_clicks(now_secs())),
        related_queries: vec![],
        terms: vec![],
        hits,
    })
}

#[derive(Debug, Deserialize)]
struct HotQ {
    #[serde(default)]
    page: u32,
    #[serde(default)]
    cat: String,
    #[serde(default = "default_limit")]
    limit: usize,
}

async fn handle_hot(State(e): State<Arc<Engine>>, Query(q): Query<HotQ>) -> Response {
    let cat = q.cat.clone();
    let page = q.page;
    let limit = q.limit;
    let e2 = e.clone();
    let res = tokio::task::spawn_blocking(move || hot_body(&e2, page, limit, &cat)).await;
    match res {
        Ok(Ok(r)) => Json(r).into_response(),
        Ok(Err(err)) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

// ============================================================================
// 行为信号 / 推荐搜索 HTTP 接口
// ============================================================================

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 网页/机器人上报的行为事件（匿名、聚合）。
///
/// 三种事件：
/// - `imp`：本页结果真正渲染后上报，`items` 是 `[channel, msg_id]` 列表
/// - `click`：点击结果卡片（`dwell_ms` = 展示到点击的时间）
/// - `stay`：离开/切走搜索，上报停留毫秒（“存留率”口径：≥5 秒或有点击算满意）
#[derive(Debug, Deserialize)]
struct EventBody {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    q: String,
    #[serde(default)]
    sid: String,
    #[serde(default)]
    items: Vec<(String, i64)>,
    #[serde(default)]
    channel: String,
    #[serde(default)]
    msg_id: i64,
    #[serde(default)]
    pos: u32,
    #[serde(default)]
    dwell_ms: u64,
    #[serde(default)]
    ms: u64,
    #[serde(default)]
    clicked: bool,
}

async fn handle_event(State(e): State<Arc<Engine>>, Json(ev): Json<EventBody>) -> Response {
    let now = now_secs();
    let mut b = e.beh();
    let ok = match ev.kind.as_str() {
        "imp" => b.record_impression(&ev.q, &ev.sid, &ev.items, now),
        "click" => b.record_click(
            &ev.q,
            &ev.sid,
            &ev.channel,
            ev.msg_id,
            ev.pos,
            ev.dwell_ms,
            now,
        ),
        "stay" => b.record_stay(&ev.q, &ev.sid, ev.ms, ev.clicked, now),
        "query" => {
            b.record_query(&ev.q, now);
            true
        }
        _ => false,
    };
    Json(serde_json::json!({ "ok": ok })).into_response()
}

#[derive(Debug, Deserialize)]
struct SuggestQ {
    #[serde(default = "default_suggest")]
    limit: usize,
}
fn default_suggest() -> usize {
    8
}

/// 读取自动更新的热点词与行业推荐 JSON（`hot_trends.json`，由定时任务直连国内热榜生成）。
fn load_hot_trends() -> serde_json::Value {
    let path = std::env::var("TGSEARCH_HOT_TRENDS_FILE")
        .unwrap_or_else(|_| "./hot_trends.json".to_string());
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return serde_json::json!({"updated_at": null, "hot_queries": [], "industries": {}});
    };
    serde_json::from_str(&raw)
        .unwrap_or_else(|_| serde_json::json!({"updated_at": null, "hot_queries": [], "industries": {}}))
}

/// 热门搜索推荐：优先真实搜索行为（30 天衰减），其次自动更新的热点词，不足时用静态种子补齐。
async fn handle_suggest(State(e): State<Arc<Engine>>, Query(q): Query<SuggestQ>) -> Response {
    const FALLBACK: [&str; 8] = ["游戏", "破解", "APK", "视频", "写真", "VIP", "露出", "吃瓜"];
    let limit = q.limit.clamp(1, 20);
    let now = now_secs();
    let learned = e.beh().suggest(limit, now);
    let learned_n = learned.len();
    let trends = load_hot_trends();
    let mut out = learned;
    let mut trend_n = 0usize;
    if let Some(arr) = trends.get("hot_queries").and_then(|v| v.as_array()) {
        for item in arr {
            if out.len() >= limit {
                break;
            }
            if let Some(s) = item.as_str() {
                if !s.is_empty() && !out.iter().any(|x| x == s) {
                    out.push(s.to_string());
                    trend_n += 1;
                }
            }
        }
    }
    for f in FALLBACK {
        if out.len() >= limit {
            break;
        }
        if !out.iter().any(|x| x == f) {
            out.push(f.to_string());
        }
    }
    Json(serde_json::json!({
        "queries": out,
        "learned": learned_n,
        "trending": trend_n,
        "source": if learned_n > 0 { "behavior+trends" } else if trend_n > 0 { "trends" } else { "default" },
        "updated_at": trends.get("updated_at").cloned().unwrap_or(serde_json::Value::Null),
    }))
    .into_response()
}

/// 自动更新的热点词与行业推荐榜单。
async fn handle_hot_trends() -> Response {
    Json(load_hot_trends()).into_response()
}

/// 行为看板：曝光/点击/CTR/平均点击前停留、停留满意率、热门查询、点击前列文档。
async fn handle_insights(State(e): State<Arc<Engine>>) -> Response {
    let now = now_secs();
    Json(e.beh().summary(now)).into_response()
}

/// 匿名去重日活（DAU / WAU / MAU，按 UTC+8 自然日，仅存哈希截断值）。
async fn handle_dau(State(e): State<Arc<Engine>>) -> Response {
    let now = now_secs();
    Json(e.beh().dau_summary(now)).into_response()
}

#[derive(Debug, Deserialize)]
struct ClickQ {
    q: String,
    #[serde(default)]
    sid: String,
    channel: String,
    msg_id: i64,
    #[serde(default)]
    pos: u32,
    #[serde(default)]
    dwell_ms: u64,
}

/// 轻量 GET 点击记账接口（方便 Telegram Bot 按钮 / 网页链接直接上报点击并实时刷新 PageRank）。
async fn handle_click(State(e): State<Arc<Engine>>, Query(cq): Query<ClickQ>) -> Response {
    let now = now_secs();
    let mut b = e.beh();
    let ok = b.record_click(
        &cq.q,
        &cq.sid,
        &cq.channel,
        cq.msg_id,
        cq.pos,
        cq.dwell_ms,
        now,
    );
    let clicks = b.clicks(&cq.q, &cq.channel, cq.msg_id, now);
    let pr = b.pagerank_score(&cq.q, &cq.channel, cq.msg_id, now);
    Json(serde_json::json!({
        "ok": ok,
        "clicks": (clicks * 10.0).round() / 10.0,
        "pagerank": (pr * 1000.0).round() / 1000.0,
    }))
    .into_response()
}

async fn handle_health(State(e): State<Arc<Engine>>) -> Response {
    Json(serde_json::json!({
        "ok": true,
        "hybrid": e.hybrid.status(),
        "channels": e.channels.len(),
        "engine": "tantivy 0.22 + multilingual hybrid retrieval",
    }))
    .into_response()
}

async fn handle_index_html(State(e): State<Arc<Engine>>) -> Response {
    let p = e.web_dir().join("index.html");
    match std::fs::read_to_string(&p) {
        Ok(s) => Html(s).into_response(),
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            "UI 未构建：先跑 web/build.sh",
        )
            .into_response(),
    }
}

async fn handle_static(State(e): State<Arc<Engine>>, AxPath(path): AxPath<String>) -> Response {
    // 路径穿越防护：只允许 static/ 下的常规文件名
    if path.contains("..") || path.starts_with('/') {
        return StatusCode::NOT_FOUND.into_response();
    }
    let p = e.web_dir().join("static").join(&path);
    match std::fs::read(&p) {
        Ok(bytes) => {
            let ct = match p.extension().and_then(|x| x.to_str()) {
                Some("js") => "text/javascript; charset=utf-8",
                Some("css") => "text/css; charset=utf-8",
                Some("svg") => "image/svg+xml",
                Some("png") => "image/png",
                Some("woff2") => "font/woff2",
                _ => "application/octet-stream",
            };
            ([(header::CONTENT_TYPE, ct)], bytes).into_response()
        }
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn handle_image(
    State(e): State<Arc<Engine>>,
    AxPath((cid, mid)): AxPath<(String, i64)>,
) -> Response {
    let p = e.cache_dir().join(format!("{cid}_{mid}.jpg"));
    match std::fs::read(&p) {
        Ok(b) => (
            [
                (header::CONTENT_TYPE, "image/jpeg"),
                (header::CACHE_CONTROL, "public, max-age=86400"),
            ],
            b,
        )
            .into_response(),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn handle_llms() -> Response {
    let text = "# tgsearch\n\n\
        本地 Telegram 频道资源搜索。Rust + tantivy，中文 1/2-gram 全文检索。\n\n\
        ## 接口\n\n\
        - `GET /api/search?q=关键词&page=0&cat=game&kind=video&topic=game_tool&file=1&min_size=1048576&limit=20`\n\
        - `GET /api/stats` 索引统计\n\
        - `GET /api/channels?q=关键词` 已索引频道清单（q 为空给全量）\n        - `GET /api/hot?cat=game&limit=20` 热门资源（高频词检索 + 精排）\n\
        - `POST /api/events` 匿名行为上报（`imp` 曝光 / `click` 点击 / `stay` 停留）\n\
        - `GET /api/suggest?limit=8` 推荐搜索词（真实查询热度 + 种子兜底）\n\
        - `GET /api/insights` 行为看板（曝光/点击/CTR/停留满意率/热门查询）\n\
        - `GET /api/health` 健康检查\n\
        - `GET /img/{channel}/{msg}` 缩略图\n\
        - `GET /openapi.json` OpenAPI 描述\n\n\
        ## 检索范围\n\n\
        账号已加入的全部频道（非人工挑选），每频道最新 3000 条。\n";
    ([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], text).into_response()
}

/// 主题清单。前端用 CSS 变量切主题，这里给出可选值 + 推荐色，
/// Agent 与客户端都能据此渲染一致的外观。
async fn handle_themes() -> Response {
    Json(serde_json::json!({
        "default": "dark",
        "themes": [
            {"id": "dark",  "name": "深色", "bg": "#0b0b0d", "ink": "#f4f4f5", "accent": "#8b7bff"},
            {"id": "light", "name": "浅色", "bg": "#fafafa", "ink": "#18181b", "accent": "#6d5ef0"},
            {"id": "auto",  "name": "跟随系统", "bg": null, "ink": null, "accent": "#8b7bff"}
        ],
        "switch": "document.documentElement.dataset.theme"
    }))
    .into_response()
}

/// Agent 自描述。让 AI 不必读页面就知道这服务能干什么。
async fn handle_agent() -> Response {
    Json(serde_json::json!({
        "name": "tgsearch",
        "description": "本地 Telegram 频道资源搜索：中文 1/2-gram 全文检索 + 8 信号精排 + 点击/停留行为反馈",
        "version": "2.2.0",
        "capabilities": {
            "search": {
                "endpoint": "/api/search",
                "params": {
                    "q": "关键词（中文单字/两字词/ASCII 片段/文件名）",
                    "page": "页码，从 0 开始",
                    "cat": "分类筛选：game/software/video/image/ebook/music/news/chat/adult/archive",
                    "kind": "结果类型（载体）：video/image/file（也接受 视频/图片/文件）",
                    "topic": "内容分类：adult/game_asset/game_tool（也接受 18+/游戏素材/游戏辅助）",
                    "file": "只要带文件的消息",
                    "min_size": "最小体积（字节）",
                    "limit": "每页条数，1..=50，默认 20（机器人用 6）"
                }
            },
            "stats": {"endpoint": "/api/stats"},
            "channels": {"endpoint": "/api/channels", "filter": "q=关键词（频道名/用户名子串）"},
            "hot": {"endpoint": "/api/hot", "params": {"cat": "分类", "page": "页码", "limit": "每页条数"}},
            "suggest": {"endpoint": "/api/suggest", "params": {"limit": "条数，默认 8"}},
            "insights": {"endpoint": "/api/insights"},
            "events": {"endpoint": "/api/events", "method": "POST", "types": ["imp", "click", "stay", "query"],
                       "note": "匿名聚合计数，不存 IP/uid/原始事件日志"},
            "image": {"endpoint": "/img/{channel}/{msg}"}
        },
        "mcp": {"transport": "stdio", "invoke": "tgsearch mcp"},
        "cli": {"invoke": "tgsearch cli search --q 关键词"},
        "llms": "/llms.txt",
        "openapi": "/openapi.json"
    }))
    .into_response()
}

async fn handle_openapi() -> Response {
    Json(serde_json::json!({
        "openapi": "3.1.0",
        "info": {"title": "tgsearch", "version": "2.2.0"},
        "paths": {
            "/api/search": {"get": {"operationId": "search", "parameters": [
                {"name": "q", "in": "query", "required": true, "schema": {"type": "string"}},
                {"name": "page", "in": "query", "schema": {"type": "integer", "default": 0}},
                {"name": "cat", "in": "query", "schema": {"type": "string"}},
                {"name": "kind", "in": "query", "schema": {"type": "string", "enum": ["video", "image", "file"]}},
                {"name": "topic", "in": "query", "schema": {"type": "string", "enum": ["adult", "game_asset", "game_tool"]}},
                {"name": "file", "in": "query", "schema": {"type": "boolean"}},
                {"name": "min_size", "in": "query", "schema": {"type": "integer"}},
                {"name": "limit", "in": "query", "schema": {"type": "integer", "default": 20, "minimum": 1, "maximum": 50}}
            ]}},
            "/api/stats": {"get": {"operationId": "stats"}},
            "/api/channels": {"get": {"operationId": "channels", "parameters": [
                {"name": "q", "in": "query", "schema": {"type": "string"}}
            ]}},
            "/api/hot": {"get": {"operationId": "hot", "parameters": [
                {"name": "cat", "in": "query", "schema": {"type": "string"}},
                {"name": "page", "in": "query", "schema": {"type": "integer", "default": 0}},
                {"name": "limit", "in": "query", "schema": {"type": "integer", "default": 20}}
            ]}},
            "/api/suggest": {"get": {"operationId": "suggest", "parameters": [
                {"name": "limit", "in": "query", "schema": {"type": "integer", "default": 8, "minimum": 1, "maximum": 20}}
            ]}},
            "/api/insights": {"get": {"operationId": "insights"}},
            "/api/events": {"post": {"operationId": "events", "requestBody": {"required": true, "content": {"application/json": {"schema": {
                "type": "object",
                "required": ["type"],
                "properties": {
                    "type": {"type": "string", "enum": ["imp", "click", "stay", "query"]},
                    "q": {"type": "string"},
                    "sid": {"type": "string", "description": "匿名会话 id，仅内存防重，不落盘"},
                    "items": {"type": "array", "items": {"type": "array"}, "description": "曝光：[channel, msg_id] 列表"},
                    "channel": {"type": "string"},
                    "msg_id": {"type": "integer"},
                    "pos": {"type": "integer"},
                    "dwell_ms": {"type": "integer", "description": "展示到点击的毫秒数"},
                    "ms": {"type": "integer", "description": "停留毫秒"},
                    "clicked": {"type": "boolean"}
                }
            }}}}}},
            "/api/health": {"get": {"operationId": "health"}}
        }
    }))
    .into_response()
}

impl Engine {
    fn beh(&self) -> std::sync::MutexGuard<'_, behavior::Behavior> {
        self.behavior.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn behavior_path(&self) -> PathBuf {
        std::env::var("TGSEARCH_BEHAVIOR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| self.root().join("behavior.json"))
    }
    fn root(&self) -> PathBuf {
        // 数据目录约定：<db 所在目录>/…，web 与缓存由环境变量覆盖
        std::env::var("TGSEARCH_DATA")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("."))
    }
    fn index_path(&self) -> PathBuf {
        self.root().join("index")
    }
    fn web_dir(&self) -> PathBuf {
        std::env::var("TGSEARCH_WEB")
            .map(PathBuf::from)
            .unwrap_or_else(|_| self.root().join("web"))
    }
    fn cache_dir(&self) -> PathBuf {
        std::env::var("TGSEARCH_CACHE")
            .map(PathBuf::from)
            .unwrap_or_else(|_| self.root().join("thumbs"))
    }
}

// ============================================================================
// main
// ============================================================================

fn open_engine(db: &Path, index_dir: &Path) -> anyhow::Result<Engine> {
    anyhow::ensure!(db.is_file(), "找不到数据库：{}", db.display());
    anyhow::ensure!(index_dir.is_dir(), "找不到索引：{}", index_dir.display());

    let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("打开数据库失败: {}", db.display()))?;
    conn.pragma_update(None, "query_only", true).ok();

    // 频道表必须与建索引时**同序**，所以只认索引目录里的 sidecar。
    // 没有 sidecar 说明索引是旧版，直接拒绝启动，避免静默错配。
    let sidecar = index_dir.join("channels.json");
    let channels: Vec<ChannelMeta> = if sidecar.is_file() {
        let raw = std::fs::read(&sidecar).with_context(|| format!("读 {}", sidecar.display()))?;
        let v: Vec<serde_json::Value> = serde_json::from_slice(&raw)?;
        v.iter()
            .map(|c| ChannelMeta {
                cid: c["cid"].as_str().unwrap_or("").to_string(),
                title: c["title"].as_str().unwrap_or("").to_string(),
                username: c["username"].as_str().unwrap_or("").to_string(),
                kind: c["kind"].as_str().unwrap_or("").to_string(),
                participants: c["participants"].as_i64().unwrap_or(0),
                n_msgs: c["n_msgs"].as_i64().unwrap_or(0),
            })
            .collect()
    } else {
        anyhow::bail!(
            "{} 缺少 channels.json：索引是旧版，请重新跑 `tgsearch index --rebuild`",
            index_dir.display()
        );
    };
    anyhow::ensure!(!channels.is_empty(), "channels.json 为空");

    let index = Index::open_in_dir(index_dir)
        .with_context(|| format!("打开索引失败: {}", index_dir.display()))?;
    register_tokenizer(&index);
    let schema = index.schema();
    // 老索引没有 fast field 会在这里直接报错，而不是静默降级——
    // 缺字段意味着索引是旧版，必须 --rebuild，不能猜。
    let fields = Fields {
        key: schema.get_field("key")?,
        body: schema.get_field("body")?,
        fname: schema.get_field("fname")?,
        date_ts: schema.get_field("date_ts")?,
        views: schema.get_field("views")?,
        forwards: schema.get_field("forwards")?,
        reactions: schema.get_field("reactions")?,
        size: schema.get_field("size")?,
        txt_len: schema.get_field("txt_len")?,
        cat: schema.get_field("cat")?,
        chan_rank: schema.get_field("chan_rank")?,
    };
    let searcher = index.reader()?.searcher();

    let beh_path = std::env::var("TGSEARCH_BEHAVIOR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            std::env::var("TGSEARCH_DATA")
                .map(PathBuf::from)
                .unwrap_or_else(|_| PathBuf::from("."))
                .join("behavior.json")
        });
    let behavior = behavior::Behavior::load(&beh_path);
    let root = std::env::var("TGSEARCH_DATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."));
    let directory = load_directory(&root);

    Ok(Engine {
        index,
        fields,
        db: Mutex::new(conn),
        channels,
        searcher: RwLock::new(searcher),
        behavior: Mutex::new(behavior),
        directory,
        hybrid: hybrid::Hybrid::load(&root),
    })
}

/// 递归收集目录下所有文件（用于预热顺序读）。
fn collect_files(dir: &std::path::Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            collect_files(&p, out);
        } else {
            out.push(p);
        }
    }
}

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let cmd = args.next().unwrap_or_else(|| "serve".to_string());

    match cmd.as_str() {
        "index" => {
            let db = std::env::var("TGSEARCH_DB")
                .map(PathBuf::from)
                .unwrap_or_else(|_| PathBuf::from("tgsearch.db"));
            let out = std::env::var("TGSEARCH_INDEX")
                .map(PathBuf::from)
                .unwrap_or_else(|_| PathBuf::from("index"));
            let rebuild = std::env::args().any(|a| a == "--rebuild");
            build_index(&db, &out, rebuild)
        }
        "serve" => {
            let db = std::env::var("TGSEARCH_DB")
                .map(PathBuf::from)
                .unwrap_or_else(|_| PathBuf::from("tgsearch.db"));
            let index_dir = std::env::var("TGSEARCH_INDEX")
                .map(PathBuf::from)
                .unwrap_or_else(|_| PathBuf::from("index"));
            let port: u16 = std::env::var("TGSEARCH_PORT")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(8080);
            let host = std::env::var("TGSEARCH_HOST").unwrap_or_else(|_| "0.0.0.0".into());

            let engine = Arc::new(open_engine(&db, &index_dir)?);
            eprintln!(
                "tgsearch: {} 频道已装载，监听 http://{host}:{port}",
                engine.channels.len()
            );

            // 行为库周期落盘（3 秒），只写脏数据，原子 rename。
            {
                let e2 = engine.clone();
                std::thread::spawn(move || loop {
                    std::thread::sleep(std::time::Duration::from_secs(3));
                    let mut b = e2.beh();
                    if b.is_dirty() {
                        let p = e2.behavior_path();
                        if let Err(err) = b.flush(&p) {
                            eprintln!("tgsearch: 行为库落盘失败 {}: {err}", p.display());
                        }
                    }
                });
            }

            // 预热分两层，缺一层都还会撞尖刺：
            //
            //   ① **顺序读整个索引目录**，把 mmap 页读进 page cache。
            //      这是根治项。板子是 SD 卡，随机缺页一次 1-3ms，一个查询要
            //      几百次缺页；顺序读 124 MiB 只要 1-2 秒，但之后所有查询都不
            //      再等 IO。实测只做 ② 时，换一个没预热过的词仍有 255ms 尖刺。
            //
            //   ② **跑一遍高频词**，把对应 term 的倒排链解压进内存。
            //      （倒排链解压是 CPU 活，不读文件也有成本。）
            {
                let idx_dir = index_dir.clone();
                let e2 = engine.clone();
                std::thread::spawn(move || {
                    let t = std::time::Instant::now();

                    let mut files: Vec<PathBuf> = Vec::new();
                    collect_files(&idx_dir, &mut files);
                    let mut buf = vec![0u8; 1 << 20];
                    for f in &files {
                        if let Ok(mut fh) = std::fs::File::open(f) {
                            // 只读不解析，目的仅是触发缺页把页填进 cache
                            while let Ok(n) = fh.read(&mut buf) {
                                if n == 0 {
                                    break;
                                }
                                std::hint::black_box(&buf[..n]);
                            }
                        }
                    }
                    let d_read = t.elapsed();

                    // 词表按「前端分类条 + 已知高频意图」铺。目标是把首次触达
                    // 的倒排链解压成本提前付掉：解压是纯 CPU，暖过的词 1-2ms，
                    // 没暖过的高 DF 词（如「安卓」）首次要 40-50ms。
                    for q in [
                        // 分类条
                        "游戏",
                        "软件",
                        "视频",
                        "图片",
                        "电子书",
                        "音乐",
                        "吃瓜",
                        // 内容形态
                        "破解",
                        "写真",
                        "漫画",
                        "小说",
                        "apk",
                        "mp4",
                        "zip",
                        "pdf",
                        // 题材
                        "露出",
                        "汉化",
                        "无码",
                        "cosplay",
                        "里番",
                        "福利",
                        "本子",
                        "番剧",
                        "成人",
                        "自拍",
                        "网红",
                        "套图",
                        "壁纸",
                        "合集",
                        // 玩法/平台
                        "slg",
                        "rpg",
                        "asmr",
                        "mod",
                        "dlc",
                        "单机",
                        "内购",
                        "安卓",
                        "原神",
                        "崩坏",
                        "绝区零",
                        "鸣潮",
                        "网盘",
                        "节点",
                    ] {
                        let _ = search_body(&e2, q, 0, Filters::default(), PAGE);
                    }
                    eprintln!(
                        "tgsearch: 预热完成（顺序读 {} 个文件 {:.0}ms，词表 {:.0}ms）",
                        files.len(),
                        d_read.as_secs_f64() * 1000.0,
                        (t.elapsed() - d_read).as_secs_f64() * 1000.0
                    );
                });
            }

            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()?;
            rt.block_on(async move {
                let app = Router::new()
                    .route("/api/search", get(handle_search))
                    .route("/api/stats", get(handle_stats))
                    .route("/api/channels", get(handle_channels))
                    .route("/api/hot", get(handle_hot))
                    .route("/api/health", get(handle_health))
                    .route("/api/events", post(handle_event))
                    .route("/api/click", get(handle_click))
                    .route("/api/suggest", get(handle_suggest))
                    .route("/api/hot_trends", get(handle_hot_trends))
                    .route("/api/insights", get(handle_insights))
                    .route("/api/dau", get(handle_dau))
                    .route("/llms.txt", get(handle_llms))
                    .route("/openapi.json", get(handle_openapi))
                    .route("/themes", get(handle_themes))
                    .route("/.well-known/agent.json", get(handle_agent))
                    .route("/static/*path", get(handle_static))
                    .route("/img/:cid/:mid", get(handle_image))
                    .route("/", get(handle_index_html))
                    .with_state(engine.clone());

                let listener = tokio::net::TcpListener::bind(format!("{host}:{port}")).await?;
                axum::serve(listener, app).await?;
                Ok::<_, anyhow::Error>(())
            })
        }
        "cli" => {
            let reg = cli::build_registry();
            // 把 "cli" 之后的参数交给 lilyco CLI 解析
            // clap 的 get_matches_from 期望第一个元素是程序名，
            // 少了它会把真正的子命令当成 argv[0] 吃掉（表现为 `search --help` 不认参数）。
            let mut argv: Vec<String> = vec!["tgsearch".to_string()];
            argv.extend(std::env::args().skip(2));
            lilyco::run_cli_registry_from("tgsearch", reg, argv);
            Ok(())
        }
        "mcp" => {
            let reg = cli::build_registry();
            lilyco::serve_mcp(reg);
            Ok(())
        }
        "bot" => bot::run().map_err(|e| anyhow::anyhow!(e)),
        "webhook" => webhook::run(),
        "bot-search-check" => {
            let q = std::env::args().nth(2).context("需要一个搜索词")?;
            let result = bot::search_check(&q).map_err(|e| anyhow::anyhow!(e))?;
            println!("{}", serde_json::to_string(&result)?);
            Ok(())
        }
        "--help" | "-h" | "help" => {
            println!(
                "tgsearch — Telegram 频道全量元数据搜索\n\n\
                 用法:\n  \
                 tgsearch index [--rebuild]   从 tgsearch.db 建 tantivy 索引\n  \
                 tgsearch serve               启动 HTTP 服务（Web + API）\n  \
                 tgsearch cli <cmd>           lilyco CLI：search / channels / stats\n  \
                 tgsearch mcp                 lilyco MCP stdio server\n  \
                 tgsearch bot                 Telegram 搜索机器人（需 TGSEARCH_BOT_TOKEN）\n\n\
                 环境变量:\n  \
                 TGSEARCH_DB        SQLite 路径（默认 tgsearch.db）\n  \
                 TGSEARCH_INDEX     索引目录（默认 index）\n  \
                 TGSEARCH_DATA      数据根（web/thumbs 默认在此下）\n  \
                 TGSEARCH_PORT      监听端口（默认 8080）\n"
            );
            Ok(())
        }
        other => Err(anyhow!("未知命令: {other}")),
    }
}
