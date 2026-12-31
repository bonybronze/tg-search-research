# Telegram Webhook 运行说明

`tgsearch webhook` 与 `tgsearch bot` 二选一。前者启动时调用 getMe 核实身份，但不会主动调用 getUpdates、setWebhook 或重设已有命令菜单。需要已有的 HTTPS 入口将且仅将 `POST /telegram/updates` 转发到 `127.0.0.1:18091`，原样保留 `X-Telegram-Bot-Api-Secret-Token`，禁用缓存和交互式验证码。`/ready` 仅供本机检查，不代表下游搜索或 Telegram 发信可用。

## 部署参数

- `TGSEARCH_BOT_TOKEN` 和 `TGSEARCH_WEBHOOK_SECRET` 从受限环境文件读取，不能写在 URL 路径、命令行、仓库或日志里。后者使用 32 字节随机数的十六进制字符串，注册 setWebhook 时传同一个 `secret_token`。
- `TGSEARCH_BOT_DATA` 为可写私有目录，用于存放 SQLite 回执、提交与举报。回执只保存 update_id 和时间，不存聊天内容。
- `TGSEARCH_BOT_API` 指向现有 SSH 转发中的搜索 API；`TGSEARCH_BOT_DENSE_PORT` 指向同一隧道单独转发的回环编码器端口。两者都不得对公网监听。
- 沿用单线程顺序处理。注册时指定 `max_connections=1`，允许 message、inline_query、callback_query、chosen_inline_result，保留待处理更新。

## 切换和回滚

先运行 `node rust/tests/webhook.mjs /path/to/tgsearch`（隔离开发机、18091 空闲），验证两次进程生命周期内仅发送一次模拟回复。上线前从公网验证无密钥返回 403、携带正确密钥但 JSON 损坏返回 400，确认不是边缘拦截页。再检查搜索接口、语义回环、主站路由。停止旧轮询后再注册 Webhook，用 getWebhookInfo 检查 URL、pending_update_count、last_error_date。用户私聊测试时应依次看到 private_text received、sendMessage accepted 和 webhook acknowledged；最后确认用户客户端实际收到回复。

成功处理后记录 update_id；重复投递直接返回 200。临时处理失败返回 503；明确的 Telegram 400/403 不无限重发。写入回执与外部发信并非原子操作，崩溃或传输超时仍可能导致重复回复。切换前已由长轮询确认的历史消息不会自动重放。

回滚时先 deleteWebhook（drop_pending_updates=false），确认 URL 为空后重新启用轮询，再移除 Webhook 路由。共享隧道配置有后续变更时不要覆盖，手工合并。
