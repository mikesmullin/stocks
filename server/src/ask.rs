//! Follow-up questions in the newsroom: an AGL agent whose primary tool is
//! the operator's web-researcher (an MCP stdio server at
//! `/workspace/web-researcher/mcp.mjs` exposing one `search` tool — query →
//! cited Markdown report).
//!
//! The agent is grounded in what the reader is looking at: its system
//! prompt is a template filled with the live context — the date, the
//! symbol's name and price, the open article as markdown, the symbol's
//! other headlines, and the info pane's metadata — all pulled from the
//! server's own caches (newsroom / news / metadata / hub). The client
//! sends only `{ question, history, symbol, article_url }`.
//!
//! The agent loop is async (private tokio runtime, as in newsroom); the
//! web_search handler is blocking (it spawns `bun` and waits for the
//! research), so it hops to a child thread that owns the MCP conversation.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use agl::agent::{Agent, Factory};
use rusqlite::{params, Connection};
use serde_json::{json, Value};

/// The background template. `{...}` placeholders are filled from the
/// server's caches; the tool/answer guidance follows it.
const TEMPLATE: &str = "\
You are my online research assistant.

We operate an online stock newsroom.

We are researching a question for our reader.

You have a researcher tool which uses Google search to find more information, 
which can often be useful a supplemental to the article.

Your answer should utilize markdown formatting,
and include APA-style citations.

## Background

It's {datetime} and {company} ({symbol}) is trading at ${quote} ({chg}).

{article}

There are more headlines in the aside:

{headlines}

There is also some general information visible:

{info}

{filings}
";

const ANSWER_GUIDE: &str = "\
## How to answer

You have one tool: web_search — agentic web research that searches the web, \
reads the most promising sources, and returns one cited Markdown report. \
Use it whenever the question needs current information, a fact you are not \
certain of, or anything beyond the context above. Phrase the query as a \
natural-language question; one well-phrased question beats several narrow \
ones.

Answer in tight prose — a few sentences to a short paragraph, light markdown \
(**bold**, short lists) is fine. When web_search gave you a numbered \
Sources list, cite with markdown footnotes: [^n] inline and [^n]: source at \
the end. Never invent facts; \
if research comes up empty or fails, say so plainly.";

/// The web-researcher MCP server. Override with `STOCK_RESEARCHER`.
fn researcher_path() -> String {
    std::env::var("STOCK_RESEARCHER")
        .ok()
        .filter(|p| !p.trim().is_empty())
        .unwrap_or_else(|| "/workspace/web-researcher/mcp.mjs".to_string())
}

/// One agent per follow-up thread. agl's `retain_history` keeps the
/// conversation on the agent instance, so the same agent must serve every
/// question in a thread; the thread is keyed by the open article's url, so
/// a refresh (same url) lands back on the same agent. The lock is held
/// across the run — the newsroom is a single reader, so questions
/// serialize naturally.
pub struct Sessions {
    map: Mutex<HashMap<String, Agent>>,
    /// the conversation itself, in sqlite, so a refresh re-renders it
    pub turns: TurnCache,
}

impl Sessions {
    pub fn new() -> Sessions {
        Sessions {
            map: Mutex::new(HashMap::new()),
            turns: TurnCache::new(),
        }
    }

    /// Forget a thread's agent — the next question starts a fresh context
    /// window — and drop one cached turn.
    pub fn drop_turn(&self, url: &str, idx: usize) {
        self.map.lock().unwrap().remove(url);
        self.turns.remove_turn(url, idx);
    }
}

/// The follow-up conversation per article url, sqlite-cached with the
/// article's own lifetime (a day) so a refresh re-renders the thread.
pub struct TurnCache {
    conn: Mutex<Option<Connection>>,
}

/// Same lifetime as the article cache.
const TTL_MS: u128 = 24 * 3_600 * 1000;

impl TurnCache {
    pub fn new() -> TurnCache {
        TurnCache {
            conn: Mutex::new(None),
        }
    }

    fn with_db<T>(&self, f: impl FnOnce(&Connection) -> Option<T>) -> Option<T> {
        let mut guard = self.conn.lock().unwrap();
        if guard.is_none() {
            *guard = open().ok();
        }
        f(guard.as_ref()?)
    }

    /// The cached turns for `url`, if younger than the TTL.
    pub fn get(&self, url: &str) -> Option<Vec<(String, String, i64)>> {
        let cutoff = now_ms().saturating_sub(TTL_MS) as i64;
        self.with_db(|c| {
            c.query_row(
                "SELECT turns, fetched_ms FROM asklog WHERE url = ?1 AND fetched_ms >= ?2",
                params![url, cutoff],
                |r| {
                    let text: String = r.get(0)?;
                    Ok(text)
                },
            )
            .ok()
        })
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|v| {
            v.as_array().map(|arr| {
                arr.iter()
                    .filter_map(|t| {
                        Some((
                            t.get("q")?.as_str()?.to_string(),
                            t.get("a")?.as_str()?.to_string(),
                            t.get("t").and_then(Value::as_i64).unwrap_or(0),
                        ))
                    })
                    .collect()
            })
        })
    }

    /// Append one turn, refreshing the row's timestamp.
    pub fn append(&self, url: &str, q: &str, a: &str) {
        let _ = self.with_db(|c| {
            let existing: Vec<(String, String, i64)> = c
                .query_row(
                    "SELECT turns FROM asklog WHERE url = ?1",
                    params![url],
                    |r| Ok(r.get::<_, String>(0)?),
                )
                .ok()
                .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                .and_then(|v| {
                    v.as_array().map(|arr| {
                        arr.iter()
                            .filter_map(|t| {
                                Some((
                                    t.get("q")?.as_str()?.to_string(),
                                    t.get("a")?.as_str()?.to_string(),
                                    t.get("t").and_then(Value::as_i64).unwrap_or(0),
                                ))
                            })
                            .collect()
                    })
                })
                .unwrap_or_default();
            let mut turns: Vec<Value> = existing
                .into_iter()
                .map(|(q, a, t)| json!({ "q": q, "a": a, "t": t }))
                .collect();
            turns.push(json!({ "q": q, "a": a, "t": now_secs() }));
            c.execute(
                "INSERT INTO asklog (url, turns, fetched_ms) VALUES (?1, ?2, ?3)
                 ON CONFLICT(url) DO UPDATE SET
                   turns = excluded.turns,
                   fetched_ms = excluded.fetched_ms",
                params![url, json!(turns).to_string(), now_ms() as i64],
            )
            .ok()
        });
    }

    /// Drop the turn at `idx`, refreshing the row; the row goes when the
    /// thread empties.
    pub fn remove_turn(&self, url: &str, idx: usize) {
        let _ = self.with_db(|c| {
            let turns: Vec<Value> = c
                .query_row(
                    "SELECT turns FROM asklog WHERE url = ?1",
                    params![url],
                    |r| Ok(r.get::<_, String>(0)?),
                )
                .ok()
                .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                .and_then(|v| v.as_array().cloned())
                .unwrap_or_default();
            if idx >= turns.len() {
                return None;
            }
            let mut turns = turns;
            turns.remove(idx);
            if turns.is_empty() {
                c.execute("DELETE FROM asklog WHERE url = ?1", params![url])
                    .ok()?;
            } else {
                c.execute(
                    "UPDATE asklog SET turns = ?2 WHERE url = ?1",
                    params![url, json!(turns).to_string()],
                )
                .ok()?;
            }
            Some(())
        });
    }

    /// (url, question count) for every cached thread within the TTL —
    /// the headline rail's "you asked here" indicator.
    pub fn counts(&self) -> Vec<(String, usize)> {
        let cutoff = now_ms().saturating_sub(TTL_MS) as i64;
        self.with_db(|c| {
            let mut stmt = c
                .prepare("SELECT url, turns FROM asklog WHERE fetched_ms >= ?1")
                .ok()?;
            let rows = stmt
                .query_map(params![cutoff], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .ok()?;
            let mut out = Vec::new();
            for row in rows.flatten() {
                let n = serde_json::from_str::<Value>(&row.1)
                    .ok()
                    .and_then(|v| v.as_array().map(|a| a.len()))
                    .unwrap_or(0);
                if n > 0 {
                    out.push((row.0, n));
                }
            }
            Some(out)
        })
        .unwrap_or_default()
    }
}

fn open() -> rusqlite::Result<Connection> {
    if let Some(parent) = std::path::Path::new(crate::candles::DB_PATH).parent() {
        std::fs::create_dir_all(parent).ok();
    }
    let conn = Connection::open(crate::candles::DB_PATH)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS asklog (
            url        TEXT PRIMARY KEY,
            turns      TEXT NOT NULL,
            fetched_ms INTEGER NOT NULL
        )",
    )?;
    Ok(conn)
}

fn now_ms() -> u128 {
    UNIX_EPOCH.elapsed().unwrap_or_default().as_millis()
}

fn now_secs() -> i64 {
    UNIX_EPOCH.elapsed().unwrap_or_default().as_secs() as i64
}

/// The cached thread for one article, for the client to re-render.
pub fn asklog(sessions: &Sessions, url: &str) -> Value {
    let turns = sessions.turns.get(url).unwrap_or_default();
    json!({
        "ok": true,
        "turns": turns
            .iter()
            .map(|(q, a, t)| json!({ "q": q, "a": a, "t": t }))
            .collect::<Vec<_>>(),
    })
}

/// Question counts per article url, for the headline rail's indicator.
pub fn counts(sessions: &Sessions) -> Value {
    json!({
        "ok": true,
        "counts": sessions
            .turns
            .counts()
            .into_iter()
            .map(|(url, n)| json!({ "url": url, "n": n }))
            .collect::<Vec<_>>(),
    })
}

pub fn handle(
    req: &rustex1_devserver::Request,
    sessions: &Arc<Sessions>,
    hub: &Arc<crate::quotes::Hub>,
    news: &Arc<crate::news::Cache>,
    meta: &Arc<crate::metadata::Cache>,
    room: &Arc<crate::newsroom::Cache>,
    filings: &Arc<crate::filings::Cache>,
) -> Value {
    let Some(body) = req.json() else {
        return json!({ "ok": false, "error": "expected a JSON body" });
    };
    let question = body
        .get("question")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if question.is_empty() {
        return json!({ "ok": false, "error": "empty question" });
    }
    let symbol = body
        .get("symbol")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let article_url = body
        .get("article_url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    // the thread is keyed by the open article: a refresh (same url) lands
    // back on the same retained-history agent and the same cached turns
    let session = if article_url.is_empty() { "default" } else { &article_url };

    let mut map = sessions.map.lock().unwrap();
    if !map.contains_key(session) {
        let system = build_system_prompt(hub, news, meta, room, filings, &symbol, &article_url);
        match build_agent(&system) {
            Ok(agent) => {
                map.insert(session.to_string(), agent);
            }
            Err(e) => return json!({ "ok": false, "error": e }),
        }
    }
    let agent = map.get(session).unwrap();
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => return json!({ "ok": false, "error": format!("runtime: {e}") }),
    };
    match rt.block_on(agent.run(&question)) {
        Ok(text) => {
            if !article_url.is_empty() {
                sessions.turns.append(&article_url, &question, &text);
            }
            json!({ "ok": true, "answer": text })
        }
        Err(e) => json!({ "ok": false, "error": format!("run: {e}") }),
    }
}

/// Remove one cached turn and reset the thread's context window.
pub fn handle_del(sessions: &Sessions, url: &str, idx: usize) -> Value {
    if url.is_empty() {
        return json!({ "ok": false, "error": "no url" });
    }
    sessions.drop_turn(url, idx);
    json!({ "ok": true })
}

/// The agent for a thread: retain_history so each question appends to the
/// conversation, grounded by the filled background template.
fn build_agent(system: &str) -> Result<Agent, String> {
    let mut agent = Agent::factory(Factory {
        model: Some("default".into()),
        system_prompt: Some(system.to_string()),
        max_turns: Some(8),
        retain_history: Some(true),
        ca_file: crate::newsroom::ca_file(),
        ..Default::default()
    })
    .map_err(|e| format!("agent: {e}"))?;

    agent
        .tool(
            "web_search",
            "Run agentic web research: searches the web, reads the most \
             promising sources, and returns one cited Markdown report \
             (inline [n] citations plus a Sources list). Use for any \
             question needing up-to-date or external information.",
            json!({
                "query": {
                    "type": "string",
                    "description": "The research question in plain English, \
                     phrased as a natural-language question.",
                }
            }),
            vec!["query".to_string()],
            web_search_tool,
        )
        .map_err(|e| format!("tool: {e}"))?;
    Ok(agent)
}

/// Fill the background template from the server's caches, then append the
/// answer guidance.
fn build_system_prompt(
    hub: &Arc<crate::quotes::Hub>,
    news: &Arc<crate::news::Cache>,
    meta: &Arc<crate::metadata::Cache>,
    room: &Arc<crate::newsroom::Cache>,
    filings: &Arc<crate::filings::Cache>,
    symbol: &str,
    article_url: &str,
) -> String {
    let (price, company, chg) = quote_of(hub, symbol);
    let article = if article_url.starts_with("https://www.sec.gov/Archives/") {
        filing_line(filings, symbol, article_url)
    } else {
        format!(
            "The user is looking at a news article.\n\n{}",
            article_md(room, news, symbol, article_url)
        )
    };
    let headlines = headlines_md(news, symbol);
    let info = info_md(meta, symbol);

    TEMPLATE
        .replace("{datetime}", &full_datetime())
        .replace("{company}", if company.is_empty() { symbol } else { &company })
        .replace("{symbol}", symbol)
        .replace("{quote}", &price)
        .replace("{chg}", &chg)
        .replace("{article}", &article)
        .replace("{headlines}", &headlines)
        .replace("{info}", &info)
        .replace("{filings}", &filings_md(filings, symbol))
        .trim_end()
        .to_string()
        + "\n\n"
        + ANSWER_GUIDE
}

/// The one-line context for an embedded EDGAR document: which form the
/// reader is looking at, linked.
/// Defensive cap on the inlined filing: a full document can exceed the
/// model's context window, so keep roughly the first 900K tokens.
const FILING_TOKEN_BUDGET: usize = 900_000;
/// Rough chars-per-token for EDGAR HTML, turning the budget above into a
/// byte slice.
const CHARS_PER_TOKEN: usize = 4;

fn filing_line(filings: &Arc<crate::filings::Cache>, symbol: &str, url: &str) -> String {
    let form = filings
        .cached(symbol)
        .and_then(|v| v.get("filings").and_then(Value::as_array).cloned())
        .and_then(|arr| {
            arr.iter()
                .find(|f| f.get("url").and_then(Value::as_str) == Some(url))
                .and_then(|f| f.get("form").and_then(Value::as_str).map(String::from))
        })
        .unwrap_or_else(|| "filing".to_string());
    let mut out = format!(
        "The user is viewing the company's [{form}]({url}) filing.\n\nincluded inline below are the contents of that filing:\n"
    );
    // the document verbatim, every line indented so markdown reads it as a
    // code block — saves the agent a researcher fetch
    if let Ok((_, bytes)) = crate::filings::doc(url) {
        let text = String::from_utf8_lossy(&bytes);
        // cut at a line boundary so the slice stays whole lines
        let mut end = text.len().min(FILING_TOKEN_BUDGET * CHARS_PER_TOKEN);
        if end < text.len() {
            if let Some(nl) = text[..end].rfind('\n') {
                end = nl;
            }
        }
        for line in text[..end].lines() {
            out.push_str("    ");
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// The symbol's most recent SEC filings as a markdown link list, or empty
/// when the cache has none for the symbol.
fn filings_md(filings: &Arc<crate::filings::Cache>, symbol: &str) -> String {
    let Some(v) = filings.cached(symbol) else {
        return String::new();
    };
    let Some(arr) = v.get("filings").and_then(Value::as_array) else {
        return String::new();
    };
    let mut out = String::new();
    for f in arr {
        let form = f.get("form").and_then(Value::as_str).unwrap_or("");
        let url = f.get("url").and_then(Value::as_str).unwrap_or("");
        if form.is_empty() || url.is_empty() {
            continue;
        }
        out.push_str(&format!("- [{form}]({url})\n"));
    }
    if out.is_empty() {
        return String::new();
    }
    format!("The company's most recent SEC filings are:\n\n{}", out.trim_end())
}

/// The symbol's live price, company name and day change% from the hub.
fn quote_of(hub: &Arc<crate::quotes::Hub>, symbol: &str) -> (String, String, String) {
    if symbol.is_empty() {
        return (String::new(), String::new(), String::new());
    }
    let Ok(v) = serde_json::from_str::<Value>(&hub.snapshot(&[symbol.to_string()])) else {
        return (String::new(), String::new(), String::new());
    };
    let q = v.pointer(&format!("/quotes/{symbol}"));
    let price = q
        .and_then(|q| q.get("price"))
        .and_then(Value::as_f64)
        .filter(|p| *p > 0.0)
        .map(|p| format!("{p:.2}"))
        .unwrap_or_default();
    let company = q
        .and_then(|q| q.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let chg = q
        .and_then(|q| q.get("changePct"))
        .and_then(Value::as_f64)
        .map(|c| format!("{c:+.2}%"))
        .unwrap_or_default();
    (price, company, chg)
}

/// The open article as markdown: headline, byline, summary, body, source.
fn article_md(
    room: &Arc<crate::newsroom::Cache>,
    news: &Arc<crate::news::Cache>,
    symbol: &str,
    article_url: &str,
) -> String {
    if article_url.is_empty() {
        return "_No article is open._".to_string();
    }
    let Some((title, summary, text, _, _, _, _)) = room.get(article_url) else {
        return "_The open article is not in the cache._".to_string();
    };
    // the byline rides on the matching headline in the news feed
    let byline = news
        .cached(symbol, crate::news::TTL_MS)
        .and_then(|v| {
            v.get("headlines")?.as_array()?.iter().find_map(|h| {
                (h.get("link")?.as_str()? == article_url).then(|| {
                    let source = h.get("source").and_then(Value::as_str).unwrap_or("");
                    let epoch = h.get("publishedEpoch").and_then(Value::as_i64).unwrap_or(0);
                    let when = if epoch > 0 { ago(epoch) } else { String::new() };
                    match (source.is_empty(), when.is_empty()) {
                        (false, false) => format!("{source} · {when}"),
                        (false, true) => source.to_string(),
                        _ => String::new(),
                    }
                })
            })
        })
        .unwrap_or_default();

    let mut out = format!("# {title}\n");
    if !byline.is_empty() {
        out.push_str(&format!("\n*{byline}*\n"));
    }
    if !summary.trim().is_empty() {
        out.push_str(&format!("\n{}\n", summary.trim()));
    }
    if !text.trim().is_empty() {
        out.push_str(&format!("\n{}\n", text.trim()));
    }
    if let Some(origin) = news
        .cached(symbol, crate::news::TTL_MS)
        .and_then(|v| {
            v.get("headlines")?.as_array()?.iter().find_map(|h| {
                (h.get("link")?.as_str()? == article_url)
                    .then(|| h.get("origin").and_then(Value::as_str).unwrap_or("").to_string())
            })
        })
        .filter(|o| !o.is_empty())
    {
        out.push_str(&format!("\nSource: {origin}\n"));
    }
    out
}

/// The symbol's other headlines as markdown bullets.
fn headlines_md(news: &Arc<crate::news::Cache>, symbol: &str) -> String {
    let Some(v) = news.cached(symbol, crate::news::TTL_MS) else {
        return "_No headlines._".to_string();
    };
    let Some(arr) = v.get("headlines").and_then(Value::as_array) else {
        return "_No headlines._".to_string();
    };
    let mut out = String::new();
    for h in arr {
        let title = h.get("title").and_then(Value::as_str).unwrap_or("");
        if title.is_empty() {
            continue;
        }
        out.push_str(&format!("- {title}\n"));
    }
    if out.is_empty() {
        "_No headlines._".to_string()
    } else {
        out.trim_end().to_string()
    }
}

/// The info pane's metadata as markdown: the business summary, then each
/// group's label/value rows.
fn info_md(meta: &Arc<crate::metadata::Cache>, symbol: &str) -> String {
    let Some(v) = meta.cached(symbol, crate::metadata::TTL_MS) else {
        return "_No metadata._".to_string();
    };
    let mut out = String::new();
    if let Some(desc) = v.get("description").and_then(Value::as_str) {
        if !desc.trim().is_empty() {
            out.push_str(&format!("{}\n", desc.trim()));
        }
    }
    if let Some(groups) = v.get("groups").and_then(Value::as_array) {
        for g in groups {
            let title = g.get("title").and_then(Value::as_str).unwrap_or("");
            if !title.is_empty() {
                out.push_str(&format!("\n**{title}**\n"));
            }
            if let Some(rows) = g.get("rows").and_then(Value::as_array) {
                for r in rows {
                    let k = r.get(0).and_then(Value::as_str).unwrap_or("");
                    let val = r.get(1).and_then(Value::as_str).unwrap_or("");
                    if !k.is_empty() && !val.is_empty() {
                        out.push_str(&format!("- {k}: {val}\n"));
                    }
                }
            }
        }
    }
    if out.trim().is_empty() {
        "_No metadata._".to_string()
    } else {
        out.trim_end().to_string()
    }
}

/// The agent's web_search tool: hand the query to the web-researcher MCP
/// server on a child thread (the MCP conversation blocks for the length of
/// the research, and a blocking call on the agent's runtime thread would
/// panic).
fn web_search_tool(args: &Value) -> Result<String, String> {
    let query = args
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if query.is_empty() {
        return Err("web_search: empty query".into());
    }
    let child = std::thread::spawn(move || mcp_search(&query));
    child
        .join()
        .map_err(|_| "web_search: worker thread panicked".to_string())?
}

/// One MCP stdio conversation with the researcher: initialize, then a
/// single `tools/call` of its `search` tool. Returns the report text.
fn mcp_search(query: &str) -> Result<String, String> {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let mut child = Command::new("bun")
        .arg(researcher_path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("web_search: spawn bun: {e}"))?;
    let mut stdin = child.stdin.take().ok_or("web_search: no stdin")?;
    let mut reader =
        std::io::BufReader::new(child.stdout.take().ok_or("web_search: no stdout")?);

    let init = json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "stock", "version": "0.1.0" },
        }
    });
    writeln!(stdin, "{init}").map_err(|e| format!("web_search: write: {e}"))?;
    stdin.flush().ok();
    read_response(&mut reader, 1)?;

    stdin
        .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
        .ok();
    stdin.flush().ok();

    let call = json!({
        "jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": { "name": "search", "arguments": { "query": query } }
    });
    writeln!(stdin, "{call}").map_err(|e| format!("web_search: write: {e}"))?;
    stdin.flush().ok();
    let resp = read_response(&mut reader, 2)?;

    let _ = child.kill();
    let _ = child.wait();

    if let Some(msg) = resp.pointer("/error/message").and_then(Value::as_str) {
        return Err(format!("web_search: {msg}"));
    }
    let text = resp
        .pointer("/result/content/0/text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if text.is_empty() {
        return Err("web_search: the researcher returned no report".into());
    }
    Ok(text.to_string())
}

/// Read stdout lines until the JSON-RPC response for `id` arrives, skipping
/// notifications and other ids. A closed stdout ends the conversation.
fn read_response(
    reader: &mut std::io::BufReader<std::process::ChildStdout>,
    id: i64,
) -> Result<Value, String> {
    use std::io::BufRead;
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader
            .read_line(&mut line)
            .map_err(|e| format!("web_search: read: {e}"))?;
        if n == 0 {
            return Err("web_search: the researcher closed the connection".into());
        }
        let Ok(v) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        if v.get("id").and_then(Value::as_i64) == Some(id) {
            return Ok(v);
        }
    }
}

/// "just now" / "12m" / "3h" / "2d", then an absolute date past a week —
/// the byline's published-at, in the same voice as the board.
fn ago(epoch: i64) -> String {
    let now = UNIX_EPOCH.elapsed().unwrap_or_default().as_secs() as i64;
    let d = now - epoch;
    if d < 60 {
        "just now".to_string()
    } else if d < 3600 {
        format!("{}m", d / 60)
    } else if d < 86_400 {
        format!("{}h", d / 3600)
    } else if d < 7 * 86_400 {
        format!("{}d", d / 86_400)
    } else {
        let (y, m, day) = civil_from_days(epoch / 86_400);
        const M: [&str; 12] = [
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
        ];
        format!("{} {day} {y}", M[(m as usize).saturating_sub(1).min(11)])
    }
}

/// Hinnant's civil → days-since-epoch inverse (days → y/m/d).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 10 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// A readable UTC datetime for the template's `{datetime}`.
fn full_datetime() -> String {
    let secs = UNIX_EPOCH.elapsed().unwrap_or_default().as_secs() as i64;
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    // 1970-01-01 was a Thursday
    const DOW: [&str; 7] = [
        "Thursday", "Friday", "Saturday", "Sunday", "Monday", "Tuesday", "Wednesday",
    ];
    const M: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    format!(
        "{}, {} {} {} {:02}:{:02} UTC",
        DOW[days.rem_euclid(7) as usize],
        M[(m as usize).saturating_sub(1).min(11)],
        d,
        y,
        tod / 3600,
        (tod % 3600) / 60
    )
}