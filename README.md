# 📈 stock

A live stock watchlist: candlestick charts, 1 Hz quotes and an
agent-read newsroom in a single browser tab.

Watching a portfolio on free data sources means fighting stale snapshots and
rate limits: paid quote APIs gate real-time prices, keyless endpoints throttle
the moment you poll them, and every open tab re-downloads the same board.
`stock` collapses that into one server-side pipeline that feeds every tab the
same live picture: the chart follows whichever quote you pick, moves are
measured right on the chart, and a headline opens with its article already
read.

Everything runs on keyless sources (Yahoo, Nasdaq, TradingView) behind a
single poller that fetches the union of all subscribers' symbols: while at
least one tab is connected, the server makes at most one upstream request
per second and fans the result out to all N tabs over SSE instead of one
request per tab. Candle history is cached in SQLite and delta-refreshed; the newsroom hands
each headline to an agent that returns the article text. The frontend is Rust
compiled to WebAssembly with hot reload: edit a source file and the running
page swaps in the new build with state kept. No API keys, no accounts, no bill.

![Charts view: candlestick chart with volume, live quote sidebar and symbol info](images/chart.png)

![Newsroom view: the article with its headline rail beside the quote sidebar](images/newsroom.png)

## Quick Start

```bash
./dev.sh                 # builds wasm + server, watches sources, serves :3030
./dev.sh 4000            # other port
./dev.sh --rebuild       # force a fresh wasm build
```

Then open <http://127.0.0.1:3030/>. The watchlist starts with one practice
ticker (SPCX).