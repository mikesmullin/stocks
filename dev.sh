#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"

# stock — rustex1 dev loop: one command builds the wasm frontend, starts the
# server (which serves web/, the kit assets, /api/quotes SSE, and the HMR
# websocket), and recompiles + hot-swaps on every save under app/ or server/.

if ! rustup target list --installed | grep -q wasm32-unknown-unknown; then
  echo "stock: adding the wasm32-unknown-unknown target"
  rustup target add wasm32-unknown-unknown
fi

V="$(grep -o 'wasm-bindgen = "=[0-9.]*"' vendor/rustex1/kit/Cargo.toml | grep -o '[0-9.]*' | head -1)"
V="${V:-0.2.129}"

have_cli() {
  ls tools/*/wasm-bindgen >/dev/null 2>&1 \
    || ls vendor/rustex1/tools/*/wasm-bindgen >/dev/null 2>&1 \
    || command -v wasm-bindgen >/dev/null 2>&1
}

if ! have_cli; then
  case "$(uname -s)" in
    Darwin) ARCH="$(uname -m)-apple-darwin" ;;
    *)      ARCH="$(uname -m)-unknown-linux-musl" ;;
  esac
  echo "stock: installing wasm-bindgen ${V} (${ARCH}) into tools/"
  mkdir -p tools
  curl -fsSL "https://github.com/wasm-bindgen/wasm-bindgen/releases/download/${V}/wasm-bindgen-${V}-${ARCH}.tar.gz" \
    | tar xz -C tools/
fi

BUILD="${STOCK_BUILD:-}"
if [[ -z "$BUILD" ]]; then
  BUILD=cargo
  command -v blaze >/dev/null 2>&1 && BUILD=blaze
fi
$BUILD build -q -p stock-server || {
  # blaze chokes on build scripts that query rustc target features (e.g.
  # cpufeatures, pulled in by tungstenite's sha1) — fall back to cargo
  if [[ "$BUILD" == blaze ]]; then
    echo "stock: blaze failed; falling back to cargo"
    cargo build -q -p stock-server
  else
    exit 1
  fi
}

exec ./target/debug/stock-server "$@"