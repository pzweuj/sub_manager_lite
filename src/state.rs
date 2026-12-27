use std::sync::{Arc, Mutex};

use reqwest::Client;
use rusqlite::Connection;

use crate::ratelimit::RateLimiter;

#[derive(Clone)]
pub struct AppState {
    pub db: Arc<Mutex<Connection>>,
    pub api_token: String,
    pub base_currency: String,
    pub limiter: Arc<RateLimiter>,
    pub http: Client,
}

// 单连接只需一个阻塞任务。先异步排队，避免多个工作线程同时等待同一把锁。
static DB_SLOT: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

impl AppState {
    pub async fn run_db<T, F>(&self, job: F) -> Result<T, String>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> rusqlite::Result<T> + Send + 'static,
    {
        let db = self.db.clone();
        let slot = DB_SLOT.acquire().await.map_err(|e| e.to_string())?;
        tokio::task::spawn_blocking(move || {
            let _slot = slot;
            let mut conn = db.lock().map_err(|e| e.to_string())?;
            job(&mut conn).map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| e.to_string())?
    }

    pub async fn respond<F>(&self, job: F) -> axum::response::Response
    where
        F: FnOnce(&mut Connection) -> rusqlite::Result<axum::response::Response> + Send + 'static,
    {
        match self.run_db(job).await {
            Ok(response) => response,
            Err(e) => crate::error::internal_error_with_log("数据库请求失败", e),
        }
    }
}
