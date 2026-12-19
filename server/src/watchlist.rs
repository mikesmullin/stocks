//! Global watchlist persisted in SQLite (`tmp/stock.db`).
//!
//! One ordered list shared by every client: `GET /api/watchlist` reads it,
//! `POST /api/watchlist` replaces it. The `initialized` flag distinguishes a
//! fresh database (let a client migrate its old localStorage list, or seed
//! the default) from a list the user deliberately emptied. A migration POST
//! is one-shot: once initialized, later migration attempts return the
//! existing list untouched.

use std::sync::Mutex;

use rusqlite::{params, Connection};
use serde_json::{json, Value};

pub struct Watchlist {
    conn: Mutex<Option<Connection>>,
}

impl Watchlist {
    pub fn new() -> Watchlist {
        Watchlist {
            conn: Mutex::new(None),
        }
    }

    fn with_db<T>(
        &self,
        f: impl FnOnce(&mut Connection) -> rusqlite::Result<T>,
    ) -> Option<rusqlite::Result<T>> {
        let mut guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            *guard = open().ok();
        }
        let conn = guard.as_mut()?;
        Some(f(conn))
    }

    pub fn get(&self) -> Value {
        match self.with_db(|conn| {
            let initialized: i64 = conn.query_row(
                "SELECT initialized FROM watchlist_state WHERE id = 1",
                [],
                |r| r.get(0),
            )?;
            let tickers = load_list(conn)?;
            Ok((initialized != 0, tickers))
        }) {
            Some(Ok((initialized, tickers))) => json!({
                "ok": true,
                "initialized": initialized,
                "tickers": tickers,
            }),
            Some(Err(e)) => json!({ "ok": false, "error": format!("watchlist db: {e}") }),
            None => json!({ "ok": false, "error": "watchlist db unavailable" }),
        }
    }

    pub fn put(&self, body: &Value) -> Value {
        let Some(list) = body.get("tickers").and_then(Value::as_array) else {
            return json!({ "ok": false, "error": "expected {\"tickers\": [\"AAPL\", …]}" });
        };
        let mut syms: Vec<String> = Vec::new();
        for item in list {
            let Some(raw) = item.as_str() else { continue };
            let sym = raw.trim().to_uppercase();
            if !valid_sym(&sym) || syms.contains(&sym) {
                continue;
            }
            syms.push(sym);
            if syms.len() >= 128 {
                break;
            }
        }
        let migrate = body
            .get("migrate")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        match self.with_db(|conn| {
            let initialized: i64 = conn.query_row(
                "SELECT initialized FROM watchlist_state WHERE id = 1",
                [],
                |r| r.get(0),
            )?;
            if migrate && initialized != 0 {
                // one-time migration: an already-initialized board wins
                return Ok((load_list(conn)?, false));
            }
            let tx = conn.transaction()?;
            tx.execute("DELETE FROM watchlist", [])?;
            {
                let mut stmt =
                    tx.prepare("INSERT INTO watchlist (sym, pos) VALUES (?1, ?2)")?;
                for (i, sym) in syms.iter().enumerate() {
                    stmt.execute(params![sym, i as i64])?;
                }
            }
            tx.execute(
                "INSERT INTO watchlist_state (id, initialized) VALUES (1, 1) \
                 ON CONFLICT(id) DO UPDATE SET initialized = 1",
                [],
            )?;
            tx.commit()?;
            Ok((syms.clone(), true))
        }) {
            Some(Ok((tickers, applied))) => json!({
                "ok": true,
                "tickers": tickers,
                "applied": applied,
            }),
            Some(Err(e)) => json!({ "ok": false, "error": format!("watchlist db: {e}") }),
            None => json!({ "ok": false, "error": "watchlist db unavailable" }),
        }
    }
}

fn valid_sym(s: &str) -> bool {
    !s.is_empty()
        && s.chars().count() <= 32
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '^' | '=' | ':'))
}

fn load_list(conn: &Connection) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare("SELECT sym FROM watchlist ORDER BY pos ASC")?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    rows.collect()
}

fn open() -> rusqlite::Result<Connection> {
    if let Some(parent) = std::path::Path::new(crate::candles::DB_PATH).parent() {
        std::fs::create_dir_all(parent).ok();
    }
    let conn = Connection::open(crate::candles::DB_PATH)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS watchlist (
            sym TEXT PRIMARY KEY,
            pos INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS watchlist_state (
            id          INTEGER PRIMARY KEY CHECK (id = 1),
            initialized INTEGER NOT NULL DEFAULT 0
        );
        INSERT OR IGNORE INTO watchlist_state (id, initialized) VALUES (1, 0);",
    )?;
    Ok(conn)
}
