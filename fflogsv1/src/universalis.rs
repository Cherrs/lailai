//! universalis.app 请求队列 + 缓存
//!
//! universalis.app 有频率限制，这里把所有请求放入一个全局队列，
//! 由单个消费者以 [RATE_LIMIT]（25 req/s）的速率依次发出，
//! 命中缓存的请求直接返回，不会占用请求配额。

use std::collections::HashMap;
use std::time::{Duration, Instant};

use once_cell::sync::Lazy;
use parking_lot::Mutex;
use reqwest::Client;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{MissedTickBehavior, interval};

use crate::FFError;

/// universalis.app 每秒最大请求数
pub const RATE_LIMIT: u64 = 25;
/// 缓存有效期
const CACHE_TTL: Duration = Duration::from_secs(10 * 60);

static CLIENT: Lazy<Client> = Lazy::new(Client::new);
static CACHE: Lazy<Mutex<HashMap<String, (Instant, Value)>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));
static QUEUE: Lazy<mpsc::UnboundedSender<Job>> = Lazy::new(|| {
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(worker(rx));
    tx
});

/// 请求 universalis.app，优先读取缓存，未命中时进入队列，由消费者以 [RATE_LIMIT] 速率发出
pub async fn universalis_get<T: DeserializeOwned>(url: &str) -> Result<T, FFError> {
    if let Some(value) = cache_lookup(url) {
        return Ok(serde_json::from_value(value)?);
    }
    let (reply, wait) = oneshot::channel();
    QUEUE
        .send(Job {
            url: url.to_string(),
            reply,
        })
        .map_err(|_| queue_error("universalis 请求队列已关闭"))?;
    let value = wait.await.map_err(|_| queue_error("universalis 请求被取消"))?;
    Ok(serde_json::from_value(value)?)
}

struct Job {
    url: String,
    reply: oneshot::Sender<Result<Value, FFError>>,
}

async fn worker(mut rx: mpsc::UnboundedReceiver<Job>) {
    // 1000 / 25 = 40ms，即 25 req/s
    let mut ticker = interval(Duration::from_millis(1000 / RATE_LIMIT));
    // 单次请求超过 40ms 时，后续 tick 顺延，保证整体不超速
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    while let Some(job) = rx.recv().await {
        ticker.tick().await;
        let result = fetch(&job.url).await;
        let _ = job.reply.send(result);
    }
}

async fn fetch(url: &str) -> Result<Value, FFError> {
    // 取出后再查一次缓存，队列中排在前面的相同请求可能已经写入了缓存
    if let Some(value) = cache_lookup(url) {
        return Ok(value);
    }
    let value = CLIENT.get(url).send().await?.json::<Value>().await?;
    CACHE
        .lock()
        .insert(url.to_string(), (Instant::now() + CACHE_TTL, value.clone()));
    Ok(value)
}

fn cache_lookup(url: &str) -> Option<Value> {
    CACHE
        .lock()
        .get(url)
        .filter(|(expire, _)| *expire > Instant::now())
        .map(|(_, value)| value.clone())
}

fn queue_error(message: &str) -> FFError {
    FFError::Unknown(Box::new(std::io::Error::new(
        std::io::ErrorKind::Other,
        message,
    )))
}
