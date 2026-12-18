//! Newsroom: article extraction via an AGL agent.
//!
//! The frontend points this endpoint at a headline's URL; a
//! [`agl`](https://github.com/…) `Agent::factory()` agent with one
//! `fetch` tool reads the page and returns **only the article text**
//! (no nav, ads, or other asides). The reply is cached in SQLite
//! (`newsroom` table, one-day TTL) so re-opening an article costs nothing.
//!
//! The agent loop is async, so it runs on a private tokio runtime on this
//! (already synchronous, per-connection) thread. The fetch tool itself is
//! blocking, and a blocking call inside the agent's runtime would panic —
//! so each fetch hops to a child thread that owns its own blocking client.

use std::sync::Mutex;
use std::time::UNIX_EPOCH;

use agl::agent::{Agent, Factory};
use rusqlite::{params, Connection};
use serde_json::{json, Value};

use crate::net;

/// Extracted articles are stable; a day is plenty.
const TTL_MS: u128 = 24 * 3_600 * 1000;
/// Cap the HTML the fetch tool hands the model — a full page of markup is
/// mostly noise, and the article prose always fits well under this.
const MAX_HTML: usize = 300_000;

const SYSTEM_PROMPT: &str = "\
You are a news-article extractor. You are given one article URL, with its \
headline for context. Your whole job: fetch the page, read it, and deliver \
six things in exactly one final tool call:

1. summary — a tweet-sized (~280 characters) markdown summary: who, what, \
why, plus the one or two numbers that matter. No preamble.
2. text — the full article body: the newsworthy prose, from the lead to \
the last paragraph, in the article's own words — never summarized, \
rewritten, or translated. Drop everything that is not the article: \
navigation, menus, symbol tickers, ads, \"read more\" links, newsletter \
prompts, comment sections, share counts, author bios, related-story \
lists, cookie notices. Keep the article's paragraphs in order, \
separated by a blank line. Plain text only — no markdown.
3. republican — ONE sentence, with no label and no prefix: the article \
through a Republican's eyes, phrased in first-person-singular \
protagonist-narrator (central) inner-monologue voice — the narrator \
thinking their own thought, as in: I keep telling myself this dip is the \
entry, but my basis says otherwise.
4. democrat — ONE sentence, same rules and same voice, through a \
Democrat's eyes.
5. positive_factors — a comma-separated list of events that benefit the \
stock (tailwinds), each summarized in as few words as possible. Empty \
when there is no article.
6. negative_factors — a comma-separated list of events that impact the \
stock (headwinds), each summarized in as few words as possible. Empty \
when there is no article.

Deliver all six in exactly one submit_article call; the tool call is your \
answer, so never reply with prose. If the page carries no article prose \
(a JavaScript shell, a login/paywall stub, a 404), submit empty strings \
for summary, the takes and the factors, and text \"NO ARTICLE — <one \
short reason>\".";

#[derive(Default)]
pub struct Cache {
    conn: Mutex<Option<Connection>>,
}

impl Cache {
    pub fn new() -> Cache {
        Cache::default()
    }

    fn with_db<T>(&self, f: impl FnOnce(&Connection) -> Option<T>) -> Option<T> {
        let mut guard = self.conn.lock().unwrap();
        if guard.is_none() {
            *guard = open().ok();
        }
        f(guard.as_ref()?)
    }

    /// A cached article for `url`, if one is younger than the TTL.
    /// (title, summary, text, republican, democrat, positive, negative)
    pub fn get(
        &self,
        url: &str,
    ) -> Option<(String, String, String, String, String, String, String)> {
        let cutoff = now_ms().saturating_sub(TTL_MS) as i64;
        self.with_db(|c| {
            c.query_row(
                "SELECT title, summary, text, republican, democrat, positive, negative \
                 FROM newsroom WHERE url = ?1 AND fetched_ms >= ?2",
                params![url, cutoff],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, String>(6)?,
                    ))
                },
            )
            .ok()
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn put(
        &self,
        url: &str,
        title: &str,
        summary: &str,
        text: &str,
        republican: &str,
        democrat: &str,
        positive: &str,
        negative: &str,
    ) {
        let _ = self.with_db(|c| {
            c.execute(
                "INSERT INTO newsroom (url, title, summary, text, republican, democrat, positive, negative, fetched_ms) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT(url) DO UPDATE SET
                   title = excluded.title,
                   summary = excluded.summary,
                   text = excluded.text,
                   republican = excluded.republican,
                   democrat = excluded.democrat,
                   positive = excluded.positive,
                   negative = excluded.negative,
                   fetched_ms = excluded.fetched_ms",
                params![
                    url, title, summary, text, republican, democrat, positive, negative,
                    now_ms() as i64
                ],
            )
            .ok()
        });
    }
}

fn open() -> rusqlite::Result<Connection> {
    if let Some(parent) = std::path::Path::new(crate::candles::DB_PATH).parent() {
        std::fs::create_dir_all(parent).ok();
    }
    let conn = Connection::open(crate::candles::DB_PATH)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS newsroom (
            url        TEXT PRIMARY KEY,
            title      TEXT NOT NULL DEFAULT '',
            summary    TEXT NOT NULL DEFAULT '',
            text       TEXT NOT NULL,
            republican TEXT NOT NULL DEFAULT '',
            democrat   TEXT NOT NULL DEFAULT '',
            positive   TEXT NOT NULL DEFAULT '',
            negative   TEXT NOT NULL DEFAULT '',
            fetched_ms INTEGER NOT NULL
        )",
    )?;
    // older databases: add columns as they appear (no-ops once present)
    for col in ["summary", "republican", "democrat", "positive", "negative"] {
        let _ = conn.execute(
            &format!("ALTER TABLE newsroom ADD COLUMN {col} TEXT NOT NULL DEFAULT ''"),
            [],
        );
    }
    Ok(conn)
}

fn now_ms() -> u128 {
    UNIX_EPOCH.elapsed().unwrap_or_default().as_millis()
}

pub fn handle(cache: &Cache, url: &str, title: &str) -> Value {
    let url = url.trim().to_string();
    if !valid_url(&url) {
        return json!({ "ok": false, "error": "not an http(s) url" });
    }
    if let Some((title, summary, text, republican, democrat, positive, negative)) =
        cache.get(&url)
    {
        return json!({
            "ok": true, "url": url, "title": title, "summary": summary,
            "text": text, "republican": republican, "democrat": democrat,
            "positive_factors": positive, "negative_factors": negative, "cached": true,
        });
    }
    match extract(&url, title) {
        Ok((summary, text, republican, democrat, positive, negative)) => {
            cache.put(
                &url, title, &summary, &text, &republican, &democrat, &positive, &negative,
            );
            json!({
                "ok": true, "url": url, "title": title, "summary": summary,
                "text": text, "republican": republican, "democrat": democrat,
                "positive_factors": positive, "negative_factors": negative, "cached": false,
            })
        }
        Err(e) => json!({ "ok": false, "url": url, "error": e }),
    }
}

/// Build the extractor agent and run it. Two tools: `fetch` reads the
/// page, `submit_article` delivers the result as structured output (the
/// run ends on that call), so the answer arrives typed instead of as
/// free prose. Returns (summary, text, republican, democrat, positive, negative).
fn extract(url: &str, title: &str) -> Result<(String, String, String, String, String, String), String> {
    let mut agent = Agent::factory(Factory {
        model: Some("default".into()),
        system_prompt: Some(SYSTEM_PROMPT.into()),
        max_turns: Some(6),
        ca_file: ca_file(),
        ..Default::default()
    })
    .map_err(|e| format!("agent: {e}"))?;

    agent
        .tool(
            "fetch",
            "Fetch a web page over HTTP(S) and return its raw HTML as text.",
            json!({
                "url": {
                    "type": "string",
                    "description": "The page URL to fetch (http or https).",
                }
            }),
            vec!["url".to_string()],
            fetch_tool,
        )
        .map_err(|e| format!("tool: {e}"))?;

    // the submit handler parks its arguments here; run() ends on the call,
    // so the sink is the channel for the structured answer
    let sink = std::sync::Arc::new(std::sync::Mutex::new(None::<Value>));
    let sink_tool = std::sync::Arc::clone(&sink);
    agent
        .tool(
            "submit_article",
            "Deliver the extraction result. Call exactly once, as the last action.",
            json!({
                "summary": {
                    "type": "string",
                    "description": "A tweet-sized (~280 characters) markdown summary of the article: who/what/why plus the one or two numbers that matter. Empty when there is no article.",
                },
                "text": {
                    "type": "string",
                    "description": "The full article body — plain text, paragraphs separated by blank lines — or \"NO ARTICLE — <reason>\".",
                },
                "republican": {
                    "type": "string",
                    "description": "One sentence, no label or prefix, in first-person-singular protagonist-narrator inner-monologue voice: the news through a Republican's eyes. Empty when there is no article.",
                },
                "democrat": {
                    "type": "string",
                    "description": "One sentence, no label or prefix, in first-person-singular protagonist-narrator inner-monologue voice: the news through a Democrat's eyes. Empty when there is no article.",
                },
                "positive_factors": {
                    "type": "string",
                    "description": "Comma-separated list of events that benefit the stock (tailwinds), each summarized in as few words as possible. Empty when there is no article.",
                },
                "negative_factors": {
                    "type": "string",
                    "description": "Comma-separated list of events that impact the stock (headwinds), each summarized in as few words as possible. Empty when there is no article.",
                },
            }),
            vec![
                "summary".to_string(),
                "text".to_string(),
                "republican".to_string(),
                "democrat".to_string(),
                "positive_factors".to_string(),
                "negative_factors".to_string(),
            ],
            move |args: &Value| {
                *sink_tool.lock().unwrap() = Some(args.clone());
                Ok("recorded".to_string())
            },
        )
        .map_err(|e| format!("tool: {e}"))?;

    let mut prompt = format!("<url>{url}</url>");
    if !title.is_empty() {
        prompt.push_str(&format!("\n<headline>{title}</headline>"));
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("runtime: {e}"))?;
    let prose = rt.block_on(agent.run(&prompt)).map_err(|e| format!("run: {e}"));
    match prose {
        Ok(p) => {
            let submitted = sink.lock().unwrap().take();
            match submitted {
                Some(v) => {
                    let field = |k: &str| {
                        v.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string()
                    };
                    Ok((
                        field("summary"),
                        field("text"),
                        field("republican"),
                        field("democrat"),
                        field("positive_factors"),
                        field("negative_factors"),
                    ))
                }
                // the model answered in prose instead of the tool: keep it
                None => Ok((
                    String::new(),
                    p,
                    String::new(),
                    String::new(),
                    String::new(),
                    String::new(),
                )),
            }
        }
        Err(e) => Err(e),
    }
}

/// The agent's fetch tool: blocking HTTP, off the agent's runtime thread.
fn fetch_tool(args: &Value) -> Result<String, String> {
    let url = args
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if !valid_url(&url) {
        return Err("fetch: not an http(s) url".into());
    }
    let child = std::thread::spawn(move || {
        let client = net::client();
        let resp = net::send(client.get(&url)).map_err(|e| format!("fetch {url}: {e}"))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(format!("fetch {url}: HTTP {status}"));
        }
        let bytes = resp
            .bytes()
            .map_err(|e| format!("fetch {url}: {e}"))?;
        let mut html = String::from_utf8_lossy(&bytes).into_owned();
        if html.len() > MAX_HTML {
            html.truncate(MAX_HTML);
            html.push_str("\n…[page truncated]");
        }
        Ok(html)
    });
    child
        .join()
        .map_err(|_| "fetch: worker thread panicked".to_string())?
}

/// The local model endpoint (aigw on :1234) serves a certificate from the
/// home private CA; the agl client trusts webpki roots only, so hand it the
/// CA bundle. `STOCK_AGL_CA` overrides the search.
pub(crate) fn ca_file() -> Option<String> {
    if let Ok(p) = std::env::var("STOCK_AGL_CA") {
        if !p.trim().is_empty() {
            return Some(p);
        }
    }
    for p in [
        "/etc/ssl/certs/dad-proxy_family_CA.pem",
        "/workspace/aigw/tmp/certs/ca.pem",
    ] {
        if std::path::Path::new(p).exists() {
            return Some(p.to_string());
        }
    }
    None
}

/// http(s) only, with a public-looking host — the server fetches whatever
/// URL it is given, so loopback/private literals are refused (the feed only
/// ever yields public news pages).
fn valid_url(s: &str) -> bool {
    let rest = if let Some(r) = s.strip_prefix("https://") {
        r
    } else if let Some(r) = s.strip_prefix("http://") {
        r
    } else {
        return false;
    };
    let host = rest
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .rsplit('@')
        .next()
        .unwrap_or("");
    if host.is_empty() || !host.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '_' )) {
        return false;
    }
    let host = host.to_ascii_lowercase();
    if host == "localhost" || host.ends_with(".local") {
        return false;
    }
    let ip = host.trim_end_matches('.').trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = ip.parse::<std::net::IpAddr>() {
        let blocked = match ip {
            std::net::IpAddr::V4(v4) => {
                v4.is_loopback() || v4.is_private() || v4.is_link_local() || v4.is_unspecified()
            }
            std::net::IpAddr::V6(v6) => {
                v6.is_loopback()
                    || v6.is_unique_local()
                    || v6.is_unicast_link_local()
                    || v6.is_unspecified()
            }
        };
        return !blocked;
    }
    // hostname literals that look private even without resolution
    for prefix in ["127.", "10.", "192.168.", "169.254.", "0."] {
        if host.starts_with(prefix) {
            return false;
        }
    }
    if host.starts_with("172.") {
        // 172.16.0.0/12 — check the second octet
        if let Some(second) = host.split('.').nth(1).and_then(|s| s.parse::<u32>().ok()) {
            if (16..=31).contains(&second) {
                return false;
            }
        }
    }
    true
}