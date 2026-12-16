# stock — agent notes

Implementation details, data-source research, and the traps that shaped the
frontend. The README is the sales pitch; this file is how it works.

## Dev loop

```
edit app/**.rs ─► cargo (wasm32) ─► wasm-bindgen ─► web/pkg/*
      │                                   │
      │            /__m_hmr (websocket)   ▼
      │◄──────────────────────────  m-js hot client → __M_BOOT__(t)
      │                                   │
      ▼                                   ▼
 dev server (static + SSE + poller)   new wasm instance, state kept
      │
      │  GET /api/quotes?symbols=AAPL,SPCX   (text/event-stream, 1 Hz)
      ▼
 Yahoo v7 batch (cookie+crumb)  ─fail─►  v8 chart per symbol (no auth)
      │                                   │
      └──────────► Hub cache ◄────────────┘
                   (union of all subscribers, 1 request/cycle)

      │  GET /api/candles?symbol=AAPL      (JSON, ~65 daily OHLC bars)
      ▼
 Yahoo v8 chart ?range=3mo&interval=1d ─► 10-min cache ─► SVG in the browser
```

## Run it

```bash
./dev.sh                 # builds wasm + server, watches sources, serves :3030
./dev.sh 4000            # other port
./dev.sh --rebuild       # force a fresh wasm build
STOCK_POLL_MS=2000 ./dev.sh        # slower upstream poll (default 1000, floor 1000)
STOCK_DEMO_FALLBACK=1 ./dev.sh     # labelled demo candles during outages (off by default)
```

The watchlist starts with one practice ticker (SPCX) on first run; the list
persists in `localStorage` (`stock.watchlist`) afterwards. `+` adds a ticker
(Enter submits), `×` on a row removes it, clicking a row charts it. JSON
views of both feeds: `/api/quotes.json?symbols=AAPL,SPCX` and
`/api/candles?symbol=AAPL`.

## Vendor dependencies

- `vendor/rustex1` — the wasm frontend kit + devserver (git submodule
  tracking `mikesmullin/rustex1`, branch `main`).
- [m-js](https://github.com/mikesmullin/m-js) — the rendering library,
  loaded at runtime from its Pages CDN
  (`https://mikesmullin.github.io/m-js/dist/m.min.js`).
- `tools/` — the wasm-bindgen CLI that links the wasm build
  (`dev.sh` installs it if missing).

The server binds `127.0.0.1` by default (`rustex1.json` `host`; the
devserver's built-in default is loopback too). `vendor/rustex1` is a git
submodule tracking `git@github.com:mikesmullin/rustex1.git` branch `main`
— clone with `--recurse-submodules`, and pull updates with
`git submodule update --remote vendor/rustex1`.

## Where the data comes from

Researched Dec 2026 (web research + live probes from this machine):

| source | key | freshness | verdict |
|---|---|---|---|
| **Yahoo `v7/finance/quote`** | cookie+crumb | near-real-time (Nasdaq RT) | **primary quotes** — one batched request for the whole watchlist; crumb auto-refreshed on 401/403 |
| **api.nasdaq.com** (unofficial) | none | real-time US equities + daily history | **candles primary, quotes fallback** — `/api/quote/{sym}/info` and `/historical`; Akamai front needs browser-like headers (`UA`, `Accept`, `Accept-Language`, `Referer`) |
| **Yahoo `v8/finance/chart/{sym}`** | none | near-real-time / history | **quotes + candles fallback** — `?range=3mo&interval=1d` returns ~65 daily OHLC bars, zero nulls in the probe; what `yfinance` drives |
| TradingView scanner API | none | snapshot | screener-shaped, prefix-hungry; wrong tool for a 1 Hz feed |
| Stooq CSV | free key + CAPTCHA since ~Mar 2026 | daily EOD | the un-keyed 200 is a JavaScript proof-of-work page, not CSV — dead for scripts |
| Twelve Data / FMP / Alpha Vantage | key | real-time / EOD / 25 req·day⁻¹ | Twelve Data (800 credits·day⁻¹, 5 000 bars/call) is the best keyed fallback; the others can't feed anything live |

Both Yahoo routes are unofficial (the reverse-engineered feeds the public
scrapers drive) — personal, low-volume use only. Live probe at build time:
`regularMarketTime` matched the wall clock to the second, and the chart
endpoint returned 65 daily bars in one request.

The poller fetches the **union of all subscribers' symbols once per cycle**
(yahoo batch first, chart fallback on non-throttle failures, nasdaq as the
last host), so while at least one tab is connected, at most one upstream
request per second fans out to all N tabs instead of one request per tab. Candle requests go
to nasdaq first and yahoo second, each behind its own 30 s cooldown after a
failure. Unpriced symbols come back as `state:"unknown"`; a cache older than
5 s is flagged `state:"stale"` and dimmed rather than blanked.

Candle history is cached in **SQLite** (`tmp/stock.db`, table `candles`:
symbol → payload + fetch timestamp) with a **one-week expiry**: inside the
week a request is served from the cache and only delta-refreshed when the
newest bar is older than today — a small recent window (10 bars) fetched from
the first non-cooled source and merged over the cached bars (same timestamp =
delta wins, so the live session's bar revises). Past a week, or on a cold
database, the full ~70-bar history is fetched. Measured: cold 1.7 s
(websocket session), warm 17 ms (pure SQLite), delta 0.55 s. An upstream
outage still serves real bars instead of demo ones; the seeded demo walk only
appears on a cold database when `STOCK_DEMO_FALLBACK=1` is set — by default
such a chart stays empty with the error line. The chart
title carries the company's full name (from the quote feed via
`chart::remember_name`), with the ticker as the native tooltip on the
watchlist symbol and as the title's fallback until a name is known.

Every outbound HTTP request — nasdaq, yahoo, TradingView symbol-search, the
logo CDN, and the TradingView websocket handshake — carries the User-Agent of
the operator's Zen browser, hardcoded in `server/src/net.rs` (captured by
pointing Zen at a local listener and reading the header it emitted):
`Mozilla/5.0 (X11; Linux x86_64; rv:151.0) Gecko/20100101 Firefox/151.0`.
every module's client builder references `net::USER_AGENT`; nothing else sets a UA.

The candle **source chain** is tradingview → nasdaq → yahoo, each behind its
own 30 s per-source cooldown, because nasdaq and yahoo have each 429'd this
box at various points. TradingView has no REST endpoint for history: the
chart page streams bars over an unauthenticated websocket
(`wss://data.tradingview.com/socket.io/websocket`, length-prefixed `~m~`
frames, `~h~` heartbeats echoed back), so `tvcandles.rs` speaks that protocol
directly — symbol-search for the `EXCHANGE:TICKER` id, then
set_auth_token / chart_create_session / resolve_symbol / create_series, and
reads the bars off `timescale_update` until `series_completed`. The request
must carry its own `Sec-WebSocket-Key` and friends: tungstenite 0.30 sends
the request exactly as given.

Bare tickers resolve through the same symbol-search, so `EXCHANGE:TICKER` is
always available by hand (`?symbols=NYSE:GOLD`) and the ordinary case is the
primary US listing. A few tickers name both a listed stock and a
TradingView continuous feed, and search ranks the US venue first: `GOLD`
came back as NYSE:GOLD (`Gold.com, Inc.`) rather than the metal, and
`SILVER` as a cross-listing. `logos::ALIASES` settles those — `GOLD` →
`TVC:GOLD`, `SILVER` → `TVC:SILVER`, `XAUUSD`/`XAGUSD`/`XPTUSD`/`XPDUSD` →
`OANDA:…`, `USOIL`/`UKOIL` → `TVC:…`, `BTCUSD`/`ETHUSD` → `CRYPTO:…`. One
table, consulted by the quote feed, candles, metadata and news, so the
quote, the chart and the info pane cannot disagree about what a symbol is.

**Closed markets are not a broken feed.** The quote socket labels every
symbol with its own `current_session`; only crypto trades 24/7 — US
equities stop printing outside 04:00–20:00 ET, and metals/oil shut from
Friday 17:00 ET until Sunday 18:00 ET. On a weekend, `SILVER` and `GOLD`
hold Friday's last print and `BTCUSD` keeps ticking, which is exactly what
the source has. The board makes that legible rather than looking dead: each
row carries its own session (`data-session`, and a closed price is
slightly dimmed) and its tooltip ends with when the last print landed
(`out_of_session · close 43.82 · prev close 43.11 · last print 2d ago`).
The quotes head's sun/moon follows the charted symbol's session.

Symbol **logos** work the same way: `/api/logo?symbol=X` (a raw route, not
JSON) resolves the TradingView `logo.logoid` slug via symbol-search — which
403s unless an Origin of *.tradingview.com is sent, so the browser can't do
it directly — fetches the svg artwork, and serves the **bytes** from SQLite
(`logos` table: symbol → blob, `immutable` max-age for a year; unresolved
symbols get a blank 16×16 svg cached briefly so the `<img>` stays invisible
instead of broken). The client only points `<img src>` at the endpoint, once
per symbol, and the browser's HTTP cache takes it from there.

### Throttling is part of the design

Every upstream HTTP request and websocket handshake in the process goes
through `net::send` / `net::connect_ws`, which share one budget: at most
one upstream request per second, process-wide (`net::pace`; bursts
serialise, routine waits stay silent, pile-ups that hold a request back
more than ~1.5 s are logged). The poll loop's own cadence is floored at the same second
(`STOCK_POLL_MS` minimum 1000), and it issues nothing with zero
subscribers — so while N≥1 tabs are connected the server fetches at most
once per second and every tab reads the same hub cache over SSE. Scope:
internet-facing HTTP(S) and WS handshakes count; local SQLite,
server→client SSE, frames on an already-open socket, and the loopback
model gateway do not.

Yahoo throttles by IP once a keyless endpoint is hammered — this box hit that
wall mid-development (429s on both routes). The server therefore:

- backs the poll interval up ×2 per failing cycle (cap 30 s), reset on
  success; SSE keeps pushing the cache at 1 Hz either way;
- skips the per-symbol chart fallback when the batch error looks like a
  throttle (same IP, same wall);
- rate-limits candle fetches: 30 s cooldown after any failure, 10-minute
  cache per symbol;
- and, as a last resort, serves **labelled demo candles** — a seeded random
  walk, `demo: true` in the payload, an amber note on the chart, never
  cached, so real data wins the moment upstream answers.
  Off by default — `STOCK_DEMO_FALLBACK=1` opts in; otherwise an outage
  leaves the chart empty with the error line.

## The newsroom

The `/news` route (topbar news tab) replaces the candlestick panel with the
article view: a rail of the symbol's headlines on the right, the article on
the left, extracted by an agent rather than a scraper:

```
GET /api/newsroom?url=…&title=…
      │
      ▼
 agl Agent::factory(model: "default")      ← ~/.config/agl/config.yaml
   + agent.tool("fetch", …)                ← blocking reqwest, on its own thread
   + agent.tool("submit_article", …)       ← the answer: { summary, text }
   + agent.end_turn_after("submit_article")  so run() ends on the call
   + agent.run("<url>…<headline>…")        ← on a private tokio runtime
      │  system prompt: fetch the page, read it, deliver a tweet-sized
      │  markdown summary plus the full body in one submit_article call
      ▼
 submit_article{ summary, text } — text "NO ARTICLE — …" when the page
 carries no prose
      │
      ▼
 SQLite `newsroom` table (url, title, summary, text), one-day TTL
      │
      ▼
 client: summary as markdown above the prose; prose split on blank
 lines into <p> at a 650px measure (natural wrap, no <br>)
```

Both panels stay in the DOM and swap via a `hide` class, so the painted
chart SVG survives a newsroom visit and coming back costs no refetch. A
newsroom visited with no article open lazily opens its first headline —
the trigger is the card's class flipping off `hide` (a one-shot
MutationObserver) plus the sidebar's own render, which covers deep-link
boots that land before the headlines arrive. The
fetch tool refuses loopback/private addresses, and the agent's HTTP client
is handed the home CA bundle (`/etc/ssl/certs/dad-proxy_family_CA.pem`,
overridable with `STOCK_AGL_CA`) because the local model gateway serves a
private-CA certificate that webpki roots do not cover.

## The frontend pattern (and the traps that shaped it)

Per `M-JS.md`: m-js owns structure, direct DOM writes own fast values. The
watchlist store holds only the ticker list, the selected symbol, the add-form
state and the connection status — **quote values never enter a store**, so a
1 Hz feed never schedules a single m-js redraw. `sse.rs` writes the price
(and the company name) as text and `data-dir`/`data-state` as attributes on
cached row handles, one tick per SSE frame, guarded by
`lifecycle::am_current()` so a superseded wasm instance stops painting.
The chart is the same idea at click frequency: `chart.rs` fetches
`/api/candles` and writes one `innerHTML` (a whole `<svg>`), never a redraw.
The hover crosshair is the same handshake at mouse frequency: dashed h/v
lines (the vertical one snapped to the nearest candle), y/x axis value
labels and an O/H/L/C readout, all direct-DOM attribute/text writes on
cached SVG node handles — m-js never sees them.

**SHIFT+drag** on the chart measures a move: a rectangle anchored at the
press point follows the cursor (blue when the end price is above the anchor,
red when below), the two axes mark the start/end values with a highlight
between them, and a tooltip reads out the price delta + percent change, the
bars/days the span covers, and its volume. You can hold SHIFT+LMB through
the whole drag, or shift+click and release — the rectangle then follows
the cursor until the next LMB settles it; a settled rectangle is cleared
by the next LMB, and ESC cancels an in-progress measurement.

The view is the route: `/` and `/news` render the same shell and the cards
swap on an `isNews()` route method, so `document.location` is the single
source of truth — tab clicks push history entries, back/forward pop them,
and a headline click (`store::open_news`) navigates to `/news` before the
article fetch. `/storybook` is the component demo — no topbar tab for it;
reach it by typing the URL.

Colour language:

- **watchlist columns**: `Symbol | Last | Chg | Chg%` — Last is the price,
  Chg the dollar change on the day, Chg% its percentage. Chg and Chg% take
  the day's sign (green up, red down, muted at zero); Last stays white so
  the tick flash reads against it.
- **price cell**: not day-coloured. Painted as one `<span>` per character
  (`flash.rs::PriceFlash`, reused by the storybook demo): digits identical
  to the *previous quote* stay white, digits that moved take the colour of
  the move — green up, red down — and revert to white next tick. Only
  changed characters are written, so a tick costs a couple of writes.
- **candles**: green body when close ≥ open, red otherwise; dashed line at
  the last close; price gridlines right, date labels below.

The traps (all hit for real during the build):

- A literal placeholder inside a direct-write cell (`<span
  class="q-price">—</span>`) **reappears next to the live value after every
  redraw** — m-js owns the vdom's idea of each template text node and
  re-inserts it. Hence the handshake: direct-write cells render *empty* and
  the writer owns them completely (the name cell is rewritten every tick so
  it self-heals). The chart title hit the same trap (`SPCX—`) and was fixed
  the same way.
- `Node::host_bound` values are **JS expressions** — a literal symbol needs
  quotes (`:sym="'AAPL'"`), and a boolean passed as `="false"` arrives as
  the *string* `"false"` (truthy). Use `host_bound` with `false`.
- A `RefCell<HashMap<..>>` cache that **inserts a clone and hands back the
  original** silently discards every mutation (the flash state reset each
  tick until this bit). Mutate through `entry().or_default()`.
- Demo-candle generator bugs worth naming: normalise a PRNG to [0,1) *before*
  scaling (an unmasked xorshift produced 1e26 "prices"), and keep timestamp
  units consistent with the real source (seconds, not milliseconds).
