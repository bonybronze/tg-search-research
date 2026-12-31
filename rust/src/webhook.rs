//! Telegram HTTPS terminates at the existing tunnel. Bind loopback only.
use crate::bot::{Bot, BotConfig, Update};
use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
    Router,
};
use rusqlite::Connection;
use std::sync::{Arc, Mutex};

struct Worker {
    bot: Bot,
    db: Connection,
}
#[derive(Clone)]
struct App {
    worker: Arc<Mutex<Worker>>,
    secret: Arc<str>,
}
impl Worker {
    fn process(&mut self, u: Update) -> anyhow::Result<StatusCode> {
        let id = u.update_id;
        if id <= 0 {
            return Ok(StatusCode::BAD_REQUEST);
        }
        if self
            .db
            .prepare("SELECT 1 FROM delivered WHERE id=?")?
            .exists([id])?
        {
            return Ok(StatusCode::OK);
        }
        let start = std::time::Instant::now();
        if let Err(e) = self.bot.handle_update(u) {
            // Permanent API rejections cannot be repaired by redelivery. Do not log payloads.
            if !e.starts_with("Bot API 400:") && !e.starts_with("Bot API 403:") {
                eprintln!("webhook: retryable failure");
                return Ok(StatusCode::SERVICE_UNAVAILABLE);
            }
            eprintln!("webhook: permanent rejection");
        }
        self.db.execute(
            "INSERT OR IGNORE INTO delivered VALUES (?,unixepoch())",
            [id],
        )?;
        if id % 128 == 0 {
            self.db
                .execute("DELETE FROM delivered WHERE ts < unixepoch()-604800", [])?;
        }
        eprintln!("webhook: acknowledged ms={}", start.elapsed().as_millis());
        Ok(StatusCode::OK)
    }
}
async fn receive(State(app): State<App>, headers: HeaderMap, body: Bytes) -> StatusCode {
    let Some(key) = headers.get("x-telegram-bot-api-secret-token") else {
        return StatusCode::FORBIDDEN;
    };
    if key.as_bytes() != app.secret.as_bytes() {
        return StatusCode::FORBIDDEN;
    }
    let Ok(update) = serde_json::from_slice::<Update>(&body) else {
        return StatusCode::BAD_REQUEST;
    };
    tokio::task::spawn_blocking(move || {
        let Ok(mut worker) = app.worker.lock() else {
            return StatusCode::SERVICE_UNAVAILABLE;
        };
        worker.process(update).unwrap_or_else(|_| {
            eprintln!("webhook: receipt store failure");
            StatusCode::SERVICE_UNAVAILABLE
        })
    })
    .await
    .unwrap_or(StatusCode::SERVICE_UNAVAILABLE)
}
pub fn run() -> anyhow::Result<()> {
    let secret = std::env::var("TGSEARCH_WEBHOOK_SECRET")?;
    anyhow::ensure!(
        secret.len() >= 32
            && secret.len() <= 256
            && secret
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "invalid webhook secret"
    );
    let cfg = BotConfig::from_env().map_err(anyhow::Error::msg)?;
    let db = Connection::open(std::path::Path::new(&cfg.data_dir).join("receipts.sqlite"))?;
    db.execute_batch("CREATE TABLE IF NOT EXISTS delivered(id INTEGER PRIMARY KEY,ts INTEGER NOT NULL);CREATE INDEX IF NOT EXISTS delivered_ts ON delivered(ts);")?;
    let bot = Bot::new(cfg).map_err(anyhow::Error::msg)?;
    let app = App {
        worker: Arc::new(Mutex::new(Worker { bot, db })),
        secret: secret.into(),
    };
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?
        .block_on(async move {
            let router = Router::new()
                .route("/telegram/updates", post(receive))
                .route("/ready", get(|| async { "ready" }))
                .layer(DefaultBodyLimit::max(1024 * 1024))
                .with_state(app);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:18091").await?;
            axum::serve(listener, router).await
        })?;
    Ok(())
}
