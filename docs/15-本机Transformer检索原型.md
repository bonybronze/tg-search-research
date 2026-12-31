# 本机 Transformer 检索原型

[预研取舍和来源](14-在线语义检索预研.md)。这里的“持续学习”指增量更新索引，不是从点击或网页自动训练模型参数，也不是全网实时搜索。

## 运行（不改正式服务）

在已有模型生成环境安装 `faiss-cpu==1.16.1`。沿用 [模型下载说明](13-跨语言检索.md)中的 E5 ONNX 和 tokenizer。`TGSEARCH_DB`、`TGSEARCH_INDEX`、`TGSEARCH_DATA` 指向本机只读文本快照和侧车。不要使用线上 HTTP 作为检查器，以免测试查询算进正式行为统计。

```bash
python -I bot/semantic_pilot.py --model "$MODEL" --tokenizer "$TOKENIZER" --dense-db "$VECTORS" build --db "$TGSEARCH_DB" --public-posts "$TGSEARCH_DATA/public_posts.json"
```

```bash
python -I bot/semantic_pilot.py --model "$MODEL" --tokenizer "$TOKENIZER" --dense-db "$VECTORS" query --tgsearch rust/target/release/tgsearch 十二神器 死馆 死館 '死に逝く君、館に芽吹く憎悪'
```

不传查询参数时，每行读一条查询并逐行输出 JSON，可复用同一模型进程。`vector_ms` 包括分词、ONNX 推理和 Faiss 搜索；`elapsed_ms` 还包含词法 CLI，不包括启动时装载模型。`--safe` 排除已知成人分类、成人关系和未分级的额外公开预览，但不等同于可靠的全文内容审核。

**持续增长：** 先以允许清单运行 `public_posts.py` 刷新公开预览，再跑同一 `build` 命令。根据公开原帖 ID、正文和模型签名复用向量；新增或变更才编码，退出采样或删除来源会从当前快照移除，失败保留旧快照。运行中的查询进程在重启时重读快照。当前原型仅取公开广播来源的分类型样本（默认每类 230 条）及公开预览，不是全库；未接入常驻调度。

**关系和来源：** `relations.example.json` 用 Bangumi 条目标识《死馆》，引用用户核对过的萌娘百科相关关系；不导入百科正文。`related_not_member` 和 `verified_alias` 只来自审核过的记录，`vector` 只代表文本相关候选。新主题关系要独立校验来源与许可，不从向量分数自动生成。正式 Bot 已接入这套别名和相关关系；未改动公网搜索页。普通查询在词法无结果、未选分类且非安全模式时，才经 Radxa 的 `127.0.0.1:18089` 向开发机的回环模型请求最多五条标记为待核验的向量候选。模型不在线时在 450 ms 内回落，别名和已核验关系照常工作。部署使用 Bot 专属 `20-hybrid-search.conf`，不替换共享 `tgsearch`；回滚时移走该 drop-in，再 `daemon-reload` 并重启 `tgsearch-bot.service`。模型和转发的用户单元是 `tgsearch-dense-local.service` 与 `tgsearch-dense-tunnel.service`。

## 2026-12-17 本机实测

- 「死馆／死館／日文原名」命中同样三条 Telegram 原帖；「十二神器」在原有 4 条直接相关原帖之后再给这三条，全部带「相关、非成员」证据。
- 自然语言 `How to sign a gift with a short note when sending it`：词法 0 条，原型前 5 内召回 Telegram 的 **Signed Gifts** 公告。通行密钥和聊天富文本等未见过的问句仍有主题噪声，不能据此声称普遍准确。
- 2,382 条样本文档；重跑同样的构建时重新编码 0 条、复用 2,382 条。9 条试验查询的向量段中位数约 5 ms；带词法子进程的实际查询耗时更长，冷查询样例最高约 542 ms（不含模型启动）。
