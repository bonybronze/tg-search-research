//! 点击 / 停留行为信号（“网站推荐式”排序反馈）。
//!
//! # 为什么需要它
//!
//! BM25 + 字段加权只能回答「文本有多相关」，回答不了「用户到底点不点、看了多久」。
//! 网站搜索的推荐排序通常会把**匿名行为**作为一路信号：同一个查询下被反复点击、
//! 停留时间长的结果，下一次应该更靠前；冷启动内容不扣分，只等奖励。
//!
//! # 边界（不改既定路线）
//!
//! - **不是 LTR**：没有模型、没有特征训练、没有梯度下降，只是把可解释的统计量
//!   线性加进精排，权重见 [`BEHAVIOR_WEIGHT`]。
//! - **不存个人信息**：只保留聚合计数（曝光/点击/停留毫秒），不存 IP、uid、
//!   原始事件日志；`sid` 仅在内存里用于 60 秒内防重与限流，不落盘。
//! - **不碰原文**：键就是 `(channel, msg_id)`，和索引/回表用同一套标识。
//!
//! # 统计口径
//!
//! 每个计数器带 `last_ts`，读写时按 **30 天半衰期** 做指数衰减（和新奇度的时间
//! 衰减同一个思路：老点击会慢慢失效，新点击更有意义）。不存原始事件流，因此
//! 板端 SD 卡写放大可控，内存/落盘都是 O(被点过的文档数)。
//!
//! 平滑 CTR 用 Beta(3, 97) 先验（先验 CTR=3%）：
//!
//! ```text
//! ctr = (clicks + 3 * 0.03) / (impressions + 3)
//! ```
//!
//! 这样「1 次曝光 1 次点击」不会直接飙到 100%，必须有多次曝光才逐步建立置信度。
//! 综合行为分（0..1）：
//!
//! ```text
//! behavior = 0.45 * lift(ctr_doc)
//!          + 0.20 * clamp(avg_dwell_s / 12, 0, 1)
//!          + 0.20 * clamp(ln(1+clicks) / ln(11), 0, 1)
//!          + 0.15 * lift(ctr_channel)
//!
//! lift(ctr) = clamp((ctr - 0.03) / 0.30, 0, 1)
//! ```
//!
//! `ctr_doc` 的计数是 **查询-文档对（65%）+ 文档全局（35%）** 的混合：同一个
//! 查询下的点击更相关，但全局口碑也能帮到还没人搜过的新查询。

use std::collections::HashMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// 行为信号在最终精排分里的权重上限（behavior ∈ 0..1）。
///
/// 1.2：与文件名精确命中（4.0）仍保持清晰分层，但足以让被持续点击、
/// 停留更久的优质结果在相关候选中明显上浮。
pub const BEHAVIOR_WEIGHT: f64 = 1.2;

/// 个性化 PageRank（Query ↔ Doc ↔ Channel 三部图）在精排里的权重上限（∈ 0..1）。
pub const PAGERANK_WEIGHT: f64 = 0.9;

/// PageRank 阻尼因子（与 Google PageRank 标准一致）。
const PR_DAMPING: f64 = 0.85;
/// PageRank 幂迭代步数（小稀疏图 18 步已充分收敛）。
const PR_ITERS: usize = 18;
/// 停留时长在边权里的折算系数。
const PR_DWELL_ALPHA: f64 = 0.35;

/// 计数器时间衰减半衰期（天）。
const HALF_LIFE_DAYS: f64 = 30.0;
/// CTR 平滑先验。
const PRIOR_CTR: f64 = 0.03;
/// Beta 先验强度：`(clicks + ALPHA*PRIOR) / (imp + ALPHA)`。
const CTR_ALPHA: f64 = 3.0;
/// 平均点击前停留达到这个秒数即视为“认真看了”。
const DWELL_FULL_SECS: f64 = 12.0;
/// 点击次数归一化上限。
const CLICK_FULL: f64 = 10.0;
/// 单个事件里停留/点击时间的上限（防止客户端伪造超大值）。
const MAX_DWELL_MS: f64 = 120_000.0;
const MAX_STAY_MS: f64 = 3_600_000.0;

const MAX_DOCS: usize = 30_000;
const MAX_QDOCS: usize = 60_000;
const MAX_CHANS: usize = 2_000;
const MAX_QUERIES: usize = 10_000;

/// 聚合计数器。字段都是 f64，因为衰减后会变成小数。
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct Counter {
    #[serde(default)]
    pub imp: f64,
    #[serde(default)]
    pub clk: f64,
    #[serde(default)]
    pub dwell_ms: f64,
    #[serde(default)]
    pub last_ts: i64,
}

impl Counter {
    fn decayed(&self, now: i64) -> Self {
        let w = decay_factor(self.last_ts, now);
        Self {
            imp: self.imp * w,
            clk: self.clk * w,
            dwell_ms: self.dwell_ms * w,
            last_ts: now,
        }
    }

    /// 先按时间衰减旧值，再加新事件（避免陈旧计数一直累加）。
    fn touch(&mut self, now: i64) {
        if self.last_ts > 0 {
            let w = decay_factor(self.last_ts, now);
            self.imp *= w;
            self.clk *= w;
            self.dwell_ms *= w;
        }
        self.last_ts = now;
    }
}

/// 查询级统计：搜索次数（给“热门搜索”推荐用）+ 停留满意率（“存留率”）。
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct QueryCounter {
    #[serde(default)]
    pub searches: f64,
    #[serde(default)]
    pub stays: f64,
    /// 停留 ≥5s 或有点击的会话数。
    #[serde(default)]
    pub satisfied: f64,
    #[serde(default)]
    pub stay_ms: f64,
    #[serde(default)]
    pub last_ts: i64,
}

impl QueryCounter {
    fn decayed(&self, now: i64) -> Self {
        let w = decay_factor(self.last_ts, now);
        Self {
            searches: self.searches * w,
            stays: self.stays * w,
            satisfied: self.satisfied * w,
            stay_ms: self.stay_ms * w,
            last_ts: now,
        }
    }

    fn touch(&mut self, now: i64) {
        if self.last_ts > 0 {
            let w = decay_factor(self.last_ts, now);
            self.searches *= w;
            self.stays *= w;
            self.satisfied *= w;
            self.stay_ms *= w;
        }
        self.last_ts = now;
    }
}

fn decay_factor(last_ts: i64, now: i64) -> f64 {
    if last_ts <= 0 || now <= last_ts {
        return 1.0;
    }
    let days = (now - last_ts) as f64 / 86_400.0;
    0.5f64.powf(days / HALF_LIFE_DAYS)
}

/// 落盘结构。故意和运行期状态分开：防重/限流的临时表不持久化。
#[derive(Debug, Default, Serialize, Deserialize)]
struct Data {
    #[serde(default)]
    docs: HashMap<String, Counter>,
    #[serde(default)]
    qdocs: HashMap<String, Counter>,
    #[serde(default)]
    chans: HashMap<String, Counter>,
    #[serde(default)]
    queries: HashMap<String, QueryCounter>,
    /// 零命中查询需求池（`norm_q -> (count, last_ts)`），供后续补抓/补词表。
    #[serde(default)]
    zero_hits: HashMap<String, (f64, i64)>,
    /// 匿名去重日活（`YYYY-MM-DD` UTC+8 -> 去重哈希 token `"t:<12hex>"` / `"w:<12hex>"`，不落盘明文 ID）。
    #[serde(default)]
    dau: std::collections::BTreeMap<String, Vec<String>>,
}

/// 个性化 PageRank 缓存（点击发生后立即失效，保证下次查询立刻生效）。
#[derive(Debug, Default)]
struct PrCache {
    /// 全局图计算时间戳（仅用于 5 分钟自动衰减刷新）。
    computed_at: i64,
    /// 全局 Doc PageRank（已归一化到 0..1）。
    global_doc: HashMap<String, f64>,
    /// 全局 Channel PageRank（已归一化到 0..1）。
    global_chan: HashMap<String, f64>,
    /// 图节点数与边数（供 `/api/insights` 展示）。
    nodes: usize,
    edges: usize,
    /// 最近查询的个性化 PageRank 结果（`norm_q -> (doc_scores, related_queries)`）。
    per_query: HashMap<String, (HashMap<String, f64>, Vec<String>)>,
}

/// 行为统计表（进程内 + 周期快照）。所有入口都在 `Mutex` 下访问。
#[derive(Debug, Default)]
pub struct Behavior {
    data: Data,
    dirty: bool,
    /// `(sid, kind, q, doc) -> 上次计数时间`，只做短窗防重，不落盘。
    recent: HashMap<String, i64>,
    /// `sid -> (窗口起点, 窗口内事件数)`，简单防刷，不落盘。
    rate: HashMap<String, (i64, u32)>,
    /// PageRank 图缓存（不落盘）。
    pr: std::cell::RefCell<PrCache>,
}

impl Behavior {
    /// 从快照加载；文件不存在或损坏都退回空表（不阻止服务启动）。
    pub fn load(path: &Path) -> Self {
        let Ok(bytes) = std::fs::read(path) else {
            return Self::default();
        };
        match serde_json::from_slice::<Data>(&bytes) {
            Ok(data) => {
                let b = Self {
                    data,
                    dirty: false,
                    ..Self::default()
                };
                eprintln!(
                    "tgsearch: 行为库已加载（{} 文档 / {} 查询）",
                    b.data.docs.len(),
                    b.data.queries.len()
                );
                b
            }
            Err(e) => {
                eprintln!("tgsearch: 行为库 {} 解析失败，忽略: {e}", path.display());
                Self::default()
            }
        }
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// 原子写快照（tmp + rename）。由后台线程每 10 秒调一次。
    pub fn flush(&mut self, path: &Path) -> std::io::Result<()> {
        if !self.dirty {
            return Ok(());
        }
        self.evict();
        let bytes = serde_json::to_vec(&self.data)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, &bytes)?;
        std::fs::rename(&tmp, path)?;
        self.dirty = false;
        Ok(())
    }

    fn evict(&mut self) {
        evict_counter(&mut self.data.docs, MAX_DOCS);
        evict_counter(&mut self.data.qdocs, MAX_QDOCS);
        evict_counter(&mut self.data.chans, MAX_CHANS);
        evict_query(&mut self.data.queries, MAX_QUERIES);
        let now = self.recent.values().copied().max().unwrap_or_default();
        // 只留下最近 2 分钟内的防重记录
        self.recent.retain(|_, t| now - *t <= 120);
        if self.rate.len() > 20_000 {
            self.rate.retain(|_, (t, _)| now - *t <= 60);
        }
    }

    fn allow_rate(&mut self, sid: &str, now: i64) -> bool {
        if sid.is_empty() {
            return true;
        }
        const WINDOW: i64 = 60;
        const LIMIT: u32 = 240;
        let e = self.rate.entry(sid.to_string()).or_insert((now, 0));
        if now - e.0 >= WINDOW {
            *e = (now, 0);
        }
        if e.1 >= LIMIT {
            return false;
        }
        e.1 += 1;
        true
    }

    fn allow_event(&mut self, sid: &str, key: &str, now: i64, ttl: i64) -> bool {
        if self.recent.len() > 50_000 {
            self.recent.retain(|_, t| now - *t <= 120);
        }
        let k = format!("{sid}|{key}");
        if let Some(&t) = self.recent.get(&k) {
            if now - t < ttl {
                return false;
            }
        }
        self.recent.insert(k, now);
        true
    }

    /// 记录一次结果曝光（网页在结果真正渲染后上报）。同一会话/查询/文档 60 秒内只计一次。
    pub fn record_impression(
        &mut self,
        q: &str,
        sid: &str,
        items: &[(String, i64)],
        now: i64,
    ) -> bool {
        if !self.allow_rate(sid, now) {
            return false;
        }
        let qn = norm_q(q);
        if qn.is_empty() || items.is_empty() {
            return false;
        }
        let mut any = false;
        for (cid, mid) in items.iter().take(50) {
            if *mid <= 0 || cid.is_empty() {
                continue;
            }
            let dk = doc_key(cid, *mid);
            if !self.allow_event(sid, &format!("i|{qn}|{dk}"), now, 60) {
                continue;
            }
            let d = self.data.docs.entry(dk).or_default();
            d.touch(now);
            d.imp += 1.0;

            let qk = qdoc_key(&qn, cid, *mid);
            let qd = self.data.qdocs.entry(qk).or_default();
            qd.touch(now);
            qd.imp += 1.0;

            let ch = self.data.chans.entry(cid.clone()).or_default();
            ch.touch(now);
            ch.imp += 1.0;
            any = true;
        }
        if any {
            self.record_dau(sid, now);
            self.dirty = true;
        }
        any
    }

    /// 记录一次点击。`dwell_ms` 是「结果展示 → 点击」的毫秒数；`pos` 只用于边界校验。
    #[allow(clippy::too_many_arguments)]
    pub fn record_click(
        &mut self,
        q: &str,
        sid: &str,
        cid: &str,
        mid: i64,
        pos: u32,
        dwell_ms: u64,
        now: i64,
    ) -> bool {
        if !self.allow_rate(sid, now) || mid <= 0 || cid.is_empty() {
            return false;
        }
        if pos > 1_000 {
            return false;
        }
        let qn = norm_q(q);
        if qn.is_empty() {
            return false;
        }
        let dk = doc_key(cid, mid);
        // 同一会话 2 秒内重复点击只算一次（双击/重定向回退）
        if !self.allow_event(sid, &format!("c|{qn}|{dk}"), now, 2) {
            return false;
        }
        let dwell = (dwell_ms as f64).clamp(0.0, MAX_DWELL_MS);

        let d = self.data.docs.entry(dk).or_default();
        d.touch(now);
        d.clk += 1.0;
        d.dwell_ms += dwell;

        let qk = qdoc_key(&qn, cid, mid);
        let qd = self.data.qdocs.entry(qk).or_default();
        qd.touch(now);
        qd.clk += 1.0;
        qd.dwell_ms += dwell;

        let ch = self.data.chans.entry(cid.to_string()).or_default();
        ch.touch(now);
        ch.clk += 1.0;
        ch.dwell_ms += dwell;

        self.record_dau(sid, now);
        self.dirty = true;
        // 任何新点击立即失效 PageRank 缓存，让下一次搜索立刻重排。
        self.invalidate_pagerank();
        true
    }

    /// 记录一次页面停留（“存留率”口径：停留 ≥5 秒或有点击视为满意）。
    pub fn record_stay(&mut self, q: &str, sid: &str, ms: u64, clicked: bool, now: i64) -> bool {
        if !self.allow_rate(sid, now) {
            return false;
        }
        let qn = norm_q(q);
        if qn.is_empty() {
            return false;
        }
        if !self.allow_event(sid, &format!("s|{qn}"), now, 3) {
            return false;
        }
        let ms = (ms as f64).clamp(0.0, MAX_STAY_MS);
        let qt = self.data.queries.entry(qn).or_default();
        qt.touch(now);
        qt.stays += 1.0;
        qt.stay_ms += ms;
        if clicked || ms >= 5_000.0 {
            qt.satisfied += 1.0;
        }
        self.record_dau(sid, now);
        self.dirty = true;
        true
    }

    /// 记录查询热度（用于 `/api/suggest` 的「热门搜索」推荐）。
    pub fn record_query(&mut self, q: &str, now: i64) {
        let qn = norm_q(q);
        if !is_valid_query_term(&qn) {
            return;
        }
        let qt = self.data.queries.entry(qn).or_default();
        qt.touch(now);
        qt.searches += 1.0;
        self.dirty = true;
    }

    /// 记录匿名去重 DAU（仅存哈希截断值 `"t:<12hex>"` / `"w:<12hex>"`，保留最近 60 天）。
    fn record_dau(&mut self, sid: &str, now: i64) {
        let Some(tok) = anon_user_token(sid) else {
            return;
        };
        let day = utc8_date(now);
        let entry = self.data.dau.entry(day).or_default();
        if entry.len() >= 20_000 {
            return;
        }
        if let Err(pos) = entry.binary_search(&tok) {
            entry.insert(pos, tok);
            self.dirty = true;
        }
        while self.data.dau.len() > 60 {
            if let Some(oldest) = self.data.dau.keys().next().cloned() {
                self.data.dau.remove(&oldest);
            } else {
                break;
            }
        }
    }

    /// 输出匿名 DAU / WAU / MAU 统计（UTC+8 自然日口径）。
    pub fn dau_summary(&self, now: i64) -> serde_json::Value {
        use std::collections::HashSet;
        let today = utc8_date(now);
        let today_set = self.data.dau.get(&today);
        let dau_today = today_set.map(|v| v.len()).unwrap_or(0);
        let dau_today_tg = today_set
            .map(|v| v.iter().filter(|s| s.starts_with("t:")).count())
            .unwrap_or(0);
        let dau_today_web = dau_today.saturating_sub(dau_today_tg);

        let cut_7 = utc8_date(now - 6 * 86_400);
        let cut_30 = utc8_date(now - 29 * 86_400);
        let mut wau: HashSet<&str> = HashSet::new();
        let mut mau: HashSet<&str> = HashSet::new();
        let mut wau_tg: HashSet<&str> = HashSet::new();
        let mut wau_web: HashSet<&str> = HashSet::new();
        for (d, users) in &self.data.dau {
            if d.as_str() >= cut_30.as_str() && d.as_str() <= today.as_str() {
                for u in users {
                    mau.insert(u.as_str());
                }
            }
            if d.as_str() >= cut_7.as_str() && d.as_str() <= today.as_str() {
                for u in users {
                    wau.insert(u.as_str());
                    if u.starts_with("t:") {
                        wau_tg.insert(u.as_str());
                    } else {
                        wau_web.insert(u.as_str());
                    }
                }
            }
        }

        let mut daily: Vec<serde_json::Value> = self
            .data
            .dau
            .iter()
            .rev()
            .take(14)
            .map(|(d, users)| {
                let tg = users.iter().filter(|s| s.starts_with("t:")).count();
                serde_json::json!({
                    "date": d,
                    "total": users.len(),
                    "tg": tg,
                    "web": users.len().saturating_sub(tg),
                })
            })
            .collect();
        daily.reverse();

        serde_json::json!({
            "timezone": "UTC+8",
            "today": today,
            "dau_today": dau_today,
            "dau_today_tg": dau_today_tg,
            "dau_today_web": dau_today_web,
            "wau_7d": wau.len(),
            "wau_7d_tg": wau_tg.len(),
            "wau_7d_web": wau_web.len(),
            "mau_30d": mau.len(),
            "daily": daily,
        })
    }

    /// 记录一次零命中查询（需求捕捉，供后续补充频道与别称表）。
    pub fn record_zero_hit(&mut self, q: &str, now: i64) {
        let qn = norm_q(q);
        if !is_valid_query_term(&qn) {
            return;
        }
        if self.data.zero_hits.len() > 500 && !self.data.zero_hits.contains_key(&qn) {
            let mut items: Vec<(i64, String)> = self
                .data
                .zero_hits
                .iter()
                .map(|(k, (_, t))| (*t, k.clone()))
                .collect();
            items.sort_by_key(|(t, _)| *t);
            for (_, k) in items.into_iter().take(50) {
                self.data.zero_hits.remove(&k);
            }
        }
        let e = self.data.zero_hits.entry(qn).or_insert((0.0, now));
        if e.1 > 0 && now > e.1 {
            e.0 *= decay_factor(e.1, now);
        }
        e.0 += 1.0;
        e.1 = now;
        self.dirty = true;
    }

    /// 单条结果的行为分 ∈ [0, 1]。冷启动（无曝光/点击）恒为 0。
    pub fn score(&self, q: &str, cid: &str, mid: i64, now: i64) -> f64 {
        let qn = norm_q(q);
        let d = self
            .data
            .docs
            .get(&doc_key(cid, mid))
            .map(|c| c.decayed(now))
            .unwrap_or_default();
        let qd = self
            .data
            .qdocs
            .get(&qdoc_key(&qn, cid, mid))
            .map(|c| c.decayed(now))
            .unwrap_or_default();
        let ch = self
            .data
            .chans
            .get(cid)
            .map(|c| c.decayed(now))
            .unwrap_or_default();

        // 查询-文档对 65% + 文档全局 35%
        let (imp, clk, dwell_ms) = blend(qd, d, 0.65);
        let ctr_doc = smoothed_ctr(clk, imp);
        let ctr_ch = smoothed_ctr(ch.clk, ch.imp);
        let lift = |c: f64| ((c - PRIOR_CTR) / 0.30).clamp(0.0, 1.0);
        let dwell_s = if clk > 0.0 {
            dwell_ms / clk / 1000.0
        } else {
            0.0
        };
        let dwell_n = (dwell_s / DWELL_FULL_SECS).clamp(0.0, 1.0);
        let click_n = if clk > 0.0 {
            ((1.0 + clk).ln() / (1.0 + CLICK_FULL).ln()).clamp(0.0, 1.0)
        } else {
            0.0
        };
        (0.45 * lift(ctr_doc) + 0.20 * dwell_n + 0.20 * click_n + 0.15 * lift(ctr_ch))
            .clamp(0.0, 1.0)
    }

    /// 失效 PageRank 缓存（新点击写入后立刻调用）。
    fn invalidate_pagerank(&self) {
        let mut cache = self.pr.borrow_mut();
        cache.computed_at = 0;
        cache.global_doc.clear();
        cache.global_chan.clear();
        cache.nodes = 0;
        cache.edges = 0;
        cache.per_query.clear();
    }

    /// 构建三部图（Query ↔ Doc ↔ Channel）的衰减边表。
    ///
    /// 返回 `(nodes, adj, q_idx, d_idx, c_idx)`；节点索引：
    /// - `0..nq`：Query
    /// - `nq..nq+nd`：Doc (`channel|msg_id`)
    /// - `nq+nd..nq+nd+nc`：Channel (`channel`)
    fn build_graph(
        &self,
        now: i64,
    ) -> (
        Vec<String>,
        Vec<Vec<(usize, f64)>>,
        HashMap<String, usize>,
        HashMap<String, usize>,
        HashMap<String, usize>,
    ) {
        let mut q_idx: HashMap<String, usize> = HashMap::new();
        let mut d_idx: HashMap<String, usize> = HashMap::new();
        let mut c_idx: HashMap<String, usize> = HashMap::new();
        let mut edges_raw: Vec<(String, String, f64)> = Vec::new();
        let mut doc_best_chan: HashMap<String, (String, f64)> = HashMap::new();

        for (qk, c) in &self.data.qdocs {
            let dec = c.decayed(now);
            if dec.clk <= 1e-6 {
                continue;
            }
            // key 格式为 "{qn}|{cid}|{mid}"
            let mut parts = qk.rsplitn(3, '|');
            let Some(mid) = parts.next() else { continue };
            let Some(cid) = parts.next() else { continue };
            let Some(qn) = parts.next() else { continue };
            if qn.is_empty() || cid.is_empty() || mid.is_empty() {
                continue;
            }
            let dwell_s = (dec.dwell_ms / dec.clk / 1000.0).clamp(0.0, 120.0);
            let w = dec.clk + PR_DWELL_ALPHA * (1.0 + dwell_s).ln();
            let dk = format!("{cid}|{mid}");
            let q_node = format!("q:{qn}");
            let d_node = format!("d:{dk}");
            let c_node = format!("c:{cid}");
            q_idx.entry(qn.to_string()).or_insert(0);
            d_idx.entry(dk.clone()).or_insert(0);
            c_idx.entry(cid.to_string()).or_insert(0);
            edges_raw.push((q_node, d_node.clone(), w));
            let entry = doc_best_chan.entry(dk).or_insert((cid.to_string(), 0.0));
            entry.1 += w;
            let _ = c_node;
        }

        // 也吸收仅记录在 docs 里的全局点击（确保老数据/直接点击也进图）
        for (dk, c) in &self.data.docs {
            let dec = c.decayed(now);
            if dec.clk <= 1e-6 {
                continue;
            }
            let Some((cid, _)) = dk.split_once('|') else {
                continue;
            };
            if !doc_best_chan.contains_key(dk) {
                let dwell_s = (dec.dwell_ms / dec.clk / 1000.0).clamp(0.0, 120.0);
                let w = dec.clk + PR_DWELL_ALPHA * (1.0 + dwell_s).ln();
                d_idx.entry(dk.clone()).or_insert(0);
                c_idx.entry(cid.to_string()).or_insert(0);
                doc_best_chan.insert(dk.clone(), (cid.to_string(), w));
            }
        }

        let mut nodes: Vec<String> = Vec::with_capacity(q_idx.len() + d_idx.len() + c_idx.len());
        let mut q_keys: Vec<String> = q_idx.keys().cloned().collect();
        q_keys.sort();
        for (i, k) in q_keys.into_iter().enumerate() {
            q_idx.insert(k.clone(), i);
            nodes.push(format!("q:{k}"));
        }
        let d_base = nodes.len();
        let mut d_keys: Vec<String> = d_idx.keys().cloned().collect();
        d_keys.sort();
        for (i, k) in d_keys.into_iter().enumerate() {
            d_idx.insert(k.clone(), d_base + i);
            nodes.push(format!("d:{k}"));
        }
        let c_base = nodes.len();
        let mut c_keys: Vec<String> = c_idx.keys().cloned().collect();
        c_keys.sort();
        for (i, k) in c_keys.into_iter().enumerate() {
            c_idx.insert(k.clone(), c_base + i);
            nodes.push(format!("c:{k}"));
        }

        let n = nodes.len();
        let mut adj: Vec<Vec<(usize, f64)>> = vec![Vec::new(); n];

        // Query ↔ Doc 双向边（共点可自然产生 Query→Doc→Query 语义传播）
        for (qn, dn, w) in edges_raw {
            let qi = q_idx[qn.strip_prefix("q:").unwrap()];
            let di = d_idx[dn.strip_prefix("d:").unwrap()];
            adj[qi].push((di, w));
            adj[di].push((qi, w * 0.6));
        }

        // Doc ↔ Channel 双向权威传播边（sqrt 抑制超大频道通吃）
        for (dk, (cid, w)) in doc_best_chan {
            if let (Some(&di), Some(&ci)) = (d_idx.get(&dk), c_idx.get(&cid)) {
                let cw = w.sqrt().max(0.1) * 0.5;
                adj[di].push((ci, cw));
                adj[ci].push((di, cw));
            }
        }

        (nodes, adj, q_idx, d_idx, c_idx)
    }

    /// 稀疏幂迭代求解 PageRank。`seed` 为空时按节点活跃度先验 `prior` 加权传送（避免 1 次点击的孤立小岛反超高频权威频道）。
    fn power_iterate(
        adj: &[Vec<(usize, f64)>],
        seed: Option<usize>,
        prior: Option<&[f64]>,
    ) -> Vec<f64> {
        let n = adj.len();
        if n == 0 {
            return Vec::new();
        }
        let out_sum: Vec<f64> = adj
            .iter()
            .map(|es| es.iter().map(|(_, w)| *w).sum())
            .collect();
        let default_prior = 1.0 / n as f64;
        let prior_sum: f64 = prior.map(|p| p.iter().sum()).unwrap_or(0.0);
        let mut rank = vec![0.0; n];
        match seed {
            Some(s) if s < n => rank[s] = 1.0,
            _ if prior_sum > 0.0 => {
                let p = prior.unwrap();
                for i in 0..n {
                    rank[i] = p[i] / prior_sum;
                }
            }
            _ => rank.fill(default_prior),
        }
        let mut next = vec![0.0; n];
        for _ in 0..PR_ITERS {
            next.fill(0.0);
            let mut dangling = 0.0;
            for u in 0..n {
                let r = rank[u];
                if r <= 0.0 {
                    continue;
                }
                let s = out_sum[u];
                if s <= 0.0 {
                    dangling += r;
                    continue;
                }
                let mass = PR_DAMPING * r / s;
                for &(v, w) in &adj[u] {
                    next[v] += mass * w;
                }
            }
            let teleport = 1.0 - PR_DAMPING + PR_DAMPING * dangling;
            match seed {
                Some(s) if s < n => next[s] += teleport,
                _ if prior_sum > 0.0 => {
                    let p = prior.unwrap();
                    for i in 0..n {
                        next[i] += teleport * (p[i] / prior_sum);
                    }
                }
                _ => {
                    let share = teleport / n as f64;
                    for x in &mut next {
                        *x += share;
                    }
                }
            }
            std::mem::swap(&mut rank, &mut next);
        }
        rank
    }

    fn ensure_global_pr(&self, now: i64) {
        {
            let cache = self.pr.borrow();
            if cache.computed_at > 0 && (now - cache.computed_at).abs() < 300 {
                return;
            }
        }
        let (_nodes, adj, _q_idx, d_idx, c_idx) = self.build_graph(now);
        let n = adj.len();
        let edges: usize = adj.iter().map(|v| v.len()).sum();
        // 节点活跃度先验：按入边总权重的 log1p 分配全局随机游走传送概率
        let prior: Vec<f64> = adj
            .iter()
            .map(|es| {
                let s: f64 = es.iter().map(|(_, w)| *w).sum();
                (1.0 + s).ln().max(0.05)
            })
            .collect();
        let rank = Self::power_iterate(&adj, None, Some(&prior));

        let mut gdoc: HashMap<String, f64> = HashMap::new();
        let mut max_d = 0.0f64;
        for (dk, &di) in &d_idx {
            max_d = max_d.max(rank[di]);
            gdoc.insert(dk.clone(), rank[di]);
        }
        if max_d > 0.0 {
            for v in gdoc.values_mut() {
                *v /= max_d;
            }
        }

        let mut gchan: HashMap<String, f64> = HashMap::new();
        let mut max_c = 0.0f64;
        for (ck, &ci) in &c_idx {
            max_c = max_c.max(rank[ci]);
            gchan.insert(ck.clone(), rank[ci]);
        }
        if max_c > 0.0 {
            for v in gchan.values_mut() {
                *v /= max_c;
            }
        }

        let mut cache = self.pr.borrow_mut();
        cache.computed_at = now;
        cache.global_doc = gdoc;
        cache.global_chan = gchan;
        cache.nodes = n;
        cache.edges = edges;
        cache.per_query.clear();
    }

    fn ensure_query_pr(&self, qn: &str, now: i64) {
        self.ensure_global_pr(now);
        if qn.is_empty() {
            return;
        }
        if self.pr.borrow().per_query.contains_key(qn) {
            return;
        }
        let (_nodes, adj, q_idx, d_idx, _c_idx) = self.build_graph(now);
        let Some(&qi) = q_idx.get(qn) else {
            let mut cache = self.pr.borrow_mut();
            if cache.per_query.len() > 256 {
                cache.per_query.clear();
            }
            cache.per_query.insert(qn.to_string(), (HashMap::new(), Vec::new()));
            return;
        };

        let rank = Self::power_iterate(&adj, Some(qi), None);
        let mut dscores: HashMap<String, f64> = HashMap::new();
        let mut max_d = 0.0f64;
        for (dk, &di) in &d_idx {
            let r = rank[di];
            if r > 1e-6 {
                max_d = max_d.max(r);
                dscores.insert(dk.clone(), r);
            }
        }
        if max_d > 0.0 {
            for v in dscores.values_mut() {
                *v /= max_d;
            }
        }

        // 通过共点游走质量挖掘相关查询（Query → Doc → Query）
        let mut related: Vec<(f64, String)> = q_idx
            .iter()
            .filter(|(other, &idx)| other.as_str() != qn && rank[idx] > 1e-4)
            .map(|(other, &idx)| (rank[idx], other.clone()))
            .collect();
        related.sort_by(|a, b| {
            b.0.partial_cmp(&a.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.1.cmp(&b.1))
        });
        let related_queries: Vec<String> = related.into_iter().take(8).map(|(_, s)| s).collect();

        let mut cache = self.pr.borrow_mut();
        if cache.per_query.len() > 256 {
            cache.per_query.clear();
        }
        cache
            .per_query
            .insert(qn.to_string(), (dscores, related_queries));
    }

    /// 文档个性化 PageRank 分数 ∈ [0, 1]（同查询游走 70% + 全局 Doc 20% + 全局 Channel 10%）。
    pub fn pagerank_score(&self, q: &str, cid: &str, mid: i64, now: i64) -> f64 {
        let qn = norm_q(q);
        self.ensure_query_pr(&qn, now);
        let dk = doc_key(cid, mid);
        let cache = self.pr.borrow();
        let gdoc = cache.global_doc.get(&dk).copied().unwrap_or(0.0);
        let gchan = cache.global_chan.get(cid).copied().unwrap_or(0.0);
        let qdoc = cache
            .per_query
            .get(&qn)
            .and_then(|(m, _)| m.get(&dk).copied())
            .unwrap_or(0.0);
        if qdoc > 0.0 {
            (0.70 * qdoc + 0.20 * gdoc + 0.10 * gchan).clamp(0.0, 1.0)
        } else {
            (0.65 * gdoc + 0.35 * gchan).clamp(0.0, 1.0)
        }
    }

    /// 共点 PageRank 发现的相关查询词。
    pub fn related_queries(&self, q: &str, limit: usize, now: i64) -> Vec<String> {
        let qn = norm_q(q);
        self.ensure_query_pr(&qn, now);
        self.pr
            .borrow()
            .per_query
            .get(&qn)
            .map(|(_, v)| v.iter().take(limit.clamp(1, 12)).cloned().collect())
            .unwrap_or_default()
    }

    /// 返回衰减后的点击次数（同查询优先，附带全局口碑 0.25 权重用于排序）。
    pub fn clicks(&self, q: &str, cid: &str, mid: i64, now: i64) -> f64 {
        let qn = norm_q(q);
        let qd = self
            .data
            .qdocs
            .get(&qdoc_key(&qn, cid, mid))
            .map(|c| c.decayed(now).clk)
            .unwrap_or(0.0);
        let d = self
            .data
            .docs
            .get(&doc_key(cid, mid))
            .map(|c| c.decayed(now).clk)
            .unwrap_or(0.0);
        if qd > 0.0 {
            qd + 0.25 * (d - qd).max(0.0)
        } else {
            d * 0.25
        }
    }

    /// 当前全库总衰减点击数（用于动态调整排序选项）。
    pub fn total_clicks(&self, now: i64) -> f64 {
        self.data.docs.values().map(|c| c.decayed(now).clk).sum()
    }

    /// 热门搜索词：按近 30 天衰减后的搜索次数排序。
    pub fn suggest(&self, limit: usize, now: i64) -> Vec<String> {
        let mut v: Vec<(f64, String)> = self
            .data
            .queries
            .iter()
            .map(|(q, c)| (c.decayed(now).searches, q.clone()))
            .filter(|(s, q)| *s > 0.0 && q.chars().count() <= 16 && is_valid_query_term(q))
            .collect();
        v.sort_by(|a, b| {
            b.0.partial_cmp(&a.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.1.cmp(&b.1))
        });
        v.into_iter()
            .take(limit.clamp(1, 20))
            .map(|(_, q)| q)
            .collect()
    }

    /// 看板数据：总曝光/点击/CTR/平均停留、停留满意率、热门查询、点击前列文档。
    pub fn summary(&self, now: i64) -> serde_json::Value {
        let mut imp = 0.0;
        let mut clk = 0.0;
        let mut dwell = 0.0;
        let mut clicked_docs: Vec<(f64, String, f64, f64)> = Vec::new();
        for (k, c) in &self.data.docs {
            let d = c.decayed(now);
            imp += d.imp;
            clk += d.clk;
            dwell += d.dwell_ms;
            if d.clk > 0.0 {
                clicked_docs.push((d.clk, k.clone(), d.imp, d.dwell_ms));
            }
        }
        let mut stays = 0.0;
        let mut satisfied = 0.0;
        let mut stay_ms = 0.0;
        let mut query_count = 0usize;
        let mut top_queries: Vec<(f64, String)> = Vec::new();
        for (q, c) in &self.data.queries {
            let d = c.decayed(now);
            stays += d.stays;
            satisfied += d.satisfied;
            stay_ms += d.stay_ms;
            if d.searches > 0.0 {
                query_count += 1;
                top_queries.push((d.searches, q.clone()));
            }
        }
        top_queries.sort_by(|a, b| {
            b.0.partial_cmp(&a.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.1.cmp(&b.1))
        });
        let top_queries: Vec<serde_json::Value> = top_queries
            .into_iter()
            .take(10)
            .map(|(s, q)| serde_json::json!({"q": q, "searches": round1(s)}))
            .collect();

        clicked_docs.sort_by(|a, b| {
            b.0.partial_cmp(&a.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.1.cmp(&b.1))
        });
        let top_clicked: Vec<serde_json::Value> = clicked_docs
            .into_iter()
            .take(10)
            .map(|(c, doc, i, ms)| {
                serde_json::json!({
                    "doc": doc,
                    "clicks": round1(c),
                    "impressions": round1(i),
                    "ctr": round3(if i > 0.0 { c / i } else { 0.0 }),
                    "avg_dwell_s": round1(if c > 0.0 { ms / c / 1000.0 } else { 0.0 }),
                })
            })
            .collect();

        self.ensure_global_pr(now);
        let (pr_nodes, pr_edges, pr_top) = {
            let cache = self.pr.borrow();
            let mut v: Vec<(f64, String)> = cache
                .global_doc
                .iter()
                .map(|(k, &s)| (s, k.clone()))
                .collect();
            v.sort_by(|a, b| {
                b.0.partial_cmp(&a.0)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.1.cmp(&b.1))
            });
            let top: Vec<serde_json::Value> = v
                .into_iter()
                .take(10)
                .map(|(s, doc)| serde_json::json!({"doc": doc, "pagerank": round3(s)}))
                .collect();
            (cache.nodes, cache.edges, top)
        };

        let mut zero_hits: Vec<(f64, String)> = self
            .data
            .zero_hits
            .iter()
            .map(|(q, (cnt, ts))| (cnt * decay_factor(*ts, now), q.clone()))
            .filter(|(c, _)| *c > 0.05)
            .collect();
        zero_hits.sort_by(|a, b| {
            b.0.partial_cmp(&a.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.1.cmp(&b.1))
        });
        let zero_hit_queries: Vec<serde_json::Value> = zero_hits
            .into_iter()
            .take(20)
            .map(|(c, q)| serde_json::json!({"q": q, "count": round1(c)}))
            .collect();

        serde_json::json!({
            "impressions": round1(imp),
            "clicks": round1(clk),
            "ctr": round3(if imp > 0.0 { clk / imp } else { 0.0 }),
            "avg_dwell_ms": round1(if clk > 0.0 { dwell / clk } else { 0.0 }),
            "queries": query_count,
            "stays": round1(stays),
            "retention": round3(if stays > 0.0 { satisfied / stays } else { 0.0 }),
            "avg_stay_ms": round1(if stays > 0.0 { stay_ms / stays } else { 0.0 }),
            "top_queries": top_queries,
            "top_clicked": top_clicked,
            "zero_hit_queries": zero_hit_queries,
            "half_life_days": HALF_LIFE_DAYS,
            "weight": BEHAVIOR_WEIGHT,
            "pagerank_weight": PAGERANK_WEIGHT,
            "dau": self.dau_summary(now),
            "pagerank": {
                "damping": PR_DAMPING,
                "iterations": PR_ITERS,
                "nodes": pr_nodes,
                "edges": pr_edges,
                "top_docs": pr_top,
            },
        })
    }
}

fn norm_q(q: &str) -> String {
    lilyco_search::normalize(q.trim())
        .chars()
        .take(64)
        .collect()
}

/// 通用查询词有效性过滤：拒绝斜杠命令（如 `/help`）、纯数字/纯符号与超长/过短噪音。
fn is_valid_query_term(qn: &str) -> bool {
    let n = qn.chars().count();
    if !(2..=32).contains(&n) {
        return false;
    }
    if qn.starts_with('/') {
        return false;
    }
    qn.chars().any(|c| c.is_ascii_alphabetic() || ('\u{4e00}'..='\u{9fff}').contains(&c))
}

/// 将 `sid` 单向哈希为 `"t:<12hex>"`（TG Bot）或 `"w:<12hex>"`（Web），不落盘明文 ID。
fn anon_user_token(sid: &str) -> Option<String> {
    let s = sid.trim();
    if s.is_empty() || s.len() > 128 {
        return None;
    }
    let (prefix, raw) = if let Some(rest) = s.strip_prefix("tg:") {
        if rest.is_empty() {
            return None;
        }
        ("t", rest)
    } else {
        ("w", s)
    };
    let mut h: u64 = 0xcbf29ce484222325;
    for b in b"tgsearch-dau-v1\0"
        .iter()
        .chain(prefix.as_bytes())
        .chain(raw.as_bytes())
    {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    Some(format!("{prefix}:{h:012x}"))
}

/// 将 Unix 秒转为 UTC+8 日期字符串 `YYYY-MM-DD`。
fn utc8_date(ts: i64) -> String {
    let days = (ts + 8 * 3600).div_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

fn doc_key(cid: &str, mid: i64) -> String {
    format!("{cid}|{mid}")
}

fn qdoc_key(qn: &str, cid: &str, mid: i64) -> String {
    format!("{qn}|{cid}|{mid}")
}

fn smoothed_ctr(clk: f64, imp: f64) -> f64 {
    (clk + CTR_ALPHA * PRIOR_CTR) / (imp + CTR_ALPHA)
}

fn blend(qd: Counter, d: Counter, w: f64) -> (f64, f64, f64) {
    if qd.imp <= 0.0 && qd.clk <= 0.0 {
        (d.imp, d.clk, d.dwell_ms)
    } else {
        (
            w * qd.imp + (1.0 - w) * d.imp,
            w * qd.clk + (1.0 - w) * d.clk,
            w * qd.dwell_ms + (1.0 - w) * d.dwell_ms,
        )
    }
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}
fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

fn evict_counter(m: &mut HashMap<String, Counter>, max: usize) {
    if m.len() <= max {
        return;
    }
    let mut items: Vec<(i64, String)> = m.iter().map(|(k, v)| (v.last_ts, k.clone())).collect();
    items.sort_by_key(|(t, _)| *t);
    let remove = m.len() - max * 9 / 10;
    for (_, k) in items.into_iter().take(remove) {
        m.remove(&k);
    }
}

fn evict_query(m: &mut HashMap<String, QueryCounter>, max: usize) {
    if m.len() <= max {
        return;
    }
    let mut items: Vec<(i64, String)> = m.iter().map(|(k, v)| (v.last_ts, k.clone())).collect();
    items.sort_by_key(|(t, _)| *t);
    let remove = m.len() - max * 9 / 10;
    for (_, k) in items.into_iter().take(remove) {
        m.remove(&k);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cold_start_is_zero() {
        let b = Behavior::default();
        assert_eq!(b.score("游戏", "-1001", 42, 1_700_000_000), 0.0);
    }

    #[test]
    fn click_and_dwell_raise_score() {
        let mut b = Behavior::default();
        let now = 1_700_000_000;
        assert!(b.record_impression("游戏", "s1", &[("-1001".to_string(), 42)], now));
        let before = b.score("游戏", "-1001", 42, now);
        assert_eq!(before, 0.0, "只有曝光没有点击不加分");
        assert!(b.record_click("游戏", "s1", "-1001", 42, 0, 15_000, now));
        let after = b.score("游戏", "-1001", 42, now);
        assert!(after > 0.5, "15s 停留的点击应显著加分，实际 {after}");
        assert!(after <= 1.0);
    }

    #[test]
    fn smoothing_prevents_single_click_from_maxing() {
        let mut b = Behavior::default();
        let now = 1_700_000_000;
        b.record_impression("游戏", "s1", &[("-1001".into(), 42)], now);
        b.record_click("游戏", "s1", "-1001", 42, 0, 30_000, now);
        let one = b.score("游戏", "-1001", 42, now);
        assert!(one < 0.9, "单次点击不应到满分，实际 {one}");
        // 多次曝光 + 多次点击后置信度上升
        for i in 0..10 {
            let sid = format!("s{i}");
            b.record_impression("游戏", &sid, &[("-1001".into(), 42)], now + i + 1);
        }
        for i in 2..10 {
            let sid = format!("s{i}");
            b.record_click("游戏", &sid, "-1001", 42, 0, 30_000, now + i + 1);
        }
        let many = b.score("游戏", "-1001", 42, now + 20);
        assert!(many > one, "更多点击应提高置信度：{one} -> {many}");
    }

    #[test]
    fn dedupe_same_session_impression_and_click() {
        let mut b = Behavior::default();
        let now = 1_700_000_000;
        let items = vec![("-1001".to_string(), 42)];
        assert!(b.record_impression("游戏", "s1", &items, now));
        assert!(!b.record_impression("游戏", "s1", &items, now + 5));
        assert!(b.record_click("游戏", "s1", "-1001", 42, 0, 1000, now));
        assert!(!b.record_click("游戏", "s1", "-1001", 42, 0, 1000, now + 1));
        assert_eq!(b.data.docs["-1001|42"].imp, 1.0);
        assert_eq!(b.data.docs["-1001|42"].clk, 1.0);
    }

    #[test]
    fn decay_halves_after_half_life() {
        let mut b = Behavior::default();
        let now = 1_700_000_000;
        b.record_impression("游戏", "s1", &[("-1001".into(), 42)], now);
        b.record_click("游戏", "s1", "-1001", 42, 0, 12_000, now);
        let s0 = b.score("游戏", "-1001", 42, now);
        let s1 = b.score("游戏", "-1001", 42, now + 30 * 86_400);
        let s2 = b.score("游戏", "-1001", 42, now + 365 * 86_400);
        assert!(s1 > 0.0 && s1 < s0);
        assert!(s2 < s1);
        assert!((decay_factor(now, now + 30 * 86_400) - 0.5).abs() < 1e-9);
    }

    #[test]
    fn query_doc_pair_weights_same_query_higher() {
        let mut b = Behavior::default();
        let now = 1_700_000_000;
        for _ in 0..3 {
            b.record_impression("游戏", "s1", &[("-1001".into(), 42)], now);
            b.data.docs.get_mut("-1001|42").unwrap().imp += 2.0;
        }
        b.record_click("游戏", "s1", "-1001", 42, 0, 10_000, now);
        let same = b.score("游戏", "-1001", 42, now);
        let other = b.score("电影", "-1001", 42, now);
        assert!(same > other, "同查询命中行为应更强：{same} vs {other}");
        assert!(other > 0.0, "全局口碑仍给新查询一点加成");
    }

    #[test]
    fn stay_retention_and_suggest() {
        let mut b = Behavior::default();
        let now = 1_700_000_000;
        b.record_query("游戏", now);
        b.record_query("游戏", now + 1);
        b.record_query("电影", now + 2);
        let s = b.suggest(10, now);
        assert_eq!(s[0], "游戏");
        assert!(b.record_stay("游戏", "s1", 8_000, false, now));
        assert!(b.record_stay("电影", "s2", 1_000, false, now));
        let sum = b.summary(now);
        assert_eq!(sum["stays"], 2.0);
        assert_eq!(sum["retention"], 0.5);
    }

    #[test]
    fn persistence_roundtrip() {
        let mut b = Behavior::default();
        let now = 1_700_000_000;
        b.record_impression("游戏", "s1", &[("-1001".into(), 42)], now);
        b.record_click("游戏", "s1", "-1001", 42, 0, 9_000, now);
        b.record_query("游戏", now);
        let p = std::env::temp_dir().join(format!(
            "tgsearch-behavior-test-{}-{}.json",
            std::process::id(),
            now
        ));
        b.flush(&p).unwrap();
        let b2 = Behavior::load(&p);
        let _ = std::fs::remove_file(&p);
        assert_eq!(b2.data.docs.len(), 1);
        assert_eq!(b2.data.queries.len(), 1);
        let s1 = b.score("游戏", "-1001", 42, now);
        let s2 = b2.score("游戏", "-1001", 42, now);
        assert!((s1 - s2).abs() < 1e-9);
        assert_eq!(b2.suggest(5, now), vec!["游戏".to_string()]);
    }

    #[test]
    fn oversized_dwell_is_clamped() {
        let mut b = Behavior::default();
        let now = 1_700_000_000;
        b.record_click("游戏", "s1", "-1001", 42, 0, 10_000_000, now);
        assert_eq!(b.data.docs["-1001|42"].dwell_ms, MAX_DWELL_MS);
    }

    #[test]
    fn pagerank_boosts_clicked_doc_and_invalidates_cache() {
        let mut b = Behavior::default();
        let now = 1_700_000_000;
        assert_eq!(b.pagerank_score("十二神器", "-1001", 1, now), 0.0);
        // 点击文档 1 多次
        for i in 0..4 {
            b.record_click("十二神器", &format!("u{i}"), "-1001", 1, 0, 12_000, now + i);
        }
        // 点击文档 2 一一次
        b.record_click("十二神器", "u9", "-1002", 2, 1, 2_000, now + 10);
        let p1 = b.pagerank_score("十二神器", "-1001", 1, now + 20);
        let p2 = b.pagerank_score("十二神器", "-1002", 2, now + 20);
        assert!(p1 > p2, "高频点击文档 PageRank 应更高: {p1} vs {p2}");

        // 反超测试：连续点击文档 2 后缓存应立即失效并完成反超
        for i in 0..10 {
            b.record_click("十二神器", &format!("x{i}"), "-1002", 2, 1, 20_000, now + 30 + i);
        }
        let p1_after = b.pagerank_score("十二神器", "-1001", 1, now + 50);
        let p2_after = b.pagerank_score("十二神器", "-1002", 2, now + 50);
        assert!(p2_after > p1_after, "新增点击后缓存应失效并反超: {p2_after} vs {p1_after}");
    }

    #[test]
    fn pagerank_propagates_channel_authority_and_coclick_queries() {
        let mut b = Behavior::default();
        let now = 1_700_000_000;
        // 查询 A 与 查询 B 共同点击了文档 (-1001, 100)
        for i in 0..5 {
            b.record_click("十二神器", &format!("a{i}"), "-1001", 100, 0, 15_000, now + i);
            b.record_click("终之空", &format!("b{i}"), "-1001", 100, 0, 15_000, now + i);
        }
        // 文档 (-1001, 200) 仅被轻点，但与权威文档同频道；(-1009, 300) 在无关频道
        b.record_click("其它词", "c1", "-1009", 300, 0, 5_000, now + 10);
        let related = b.related_queries("十二神器", 5, now + 20);
        assert!(related.contains(&"终之空".to_string()), "共点图应挖掘出相关查询: {related:?}");

        // 对比两个冷启动（均未直接点击）的文档：权威频道 (-1001) 传播分应高于低活跃频道 (-1009)
        let same_chan_pr = b.pagerank_score("新词", "-1001", 200, now + 20);
        let other_chan_pr = b.pagerank_score("新词", "-1009", 999, now + 20);
        assert!(
            same_chan_pr > other_chan_pr,
            "权威频道下的冷启动文档应获得更高渠道传播分: {same_chan_pr} vs {other_chan_pr}"
        );
    }

    #[test]
    fn clicks_and_summary_expose_pagerank() {
        let mut b = Behavior::default();
        let now = 1_700_000_000;
        b.record_click("妹调", "s1", "-1001", 7, 0, 10_000, now);
        b.record_click("妹调", "s2", "-1001", 7, 0, 10_000, now + 1);
        assert!((b.clicks("妹调", "-1001", 7, now + 2) - 2.0).abs() < 0.01);
        assert!(b.total_clicks(now + 2) > 1.9);
        let s = b.summary(now + 2);
        assert!(s["pagerank"]["nodes"].as_u64().unwrap_or(0) >= 3);
        assert!(s["pagerank"]["edges"].as_u64().unwrap_or(0) >= 2);
        assert!(!s["pagerank"]["top_docs"].as_array().unwrap().is_empty());
    }
}
