#!/usr/bin/env bash
# Build the wasm page and the native relay, then run the three-engine acceptance.
#
#   apps/photocraft-web/e2e/run.sh                  # Chromium, Firefox, WebKit
#   apps/photocraft-web/e2e/run.sh --project=firefox
#
# Run it where the target dir lives (the `agents` host), not on the small local machine.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "$here/../../.." && pwd)"

export PC_RELAY_BIN="${PC_RELAY_BIN:-$root/target/debug/examples/collab_e2e_room}"
# Build under target/ so a re-sync of the source (`rsync --delete`, which keeps target/) does not
# throw the wasm output away between the build and the test run.
export PC_E2E_DIST="${PC_E2E_DIST:-$root/target/e2e-web}"

echo "==> building the relay example"
cargo build --manifest-path "$root/Cargo.toml" -p photocraft-io --example collab_e2e_room

echo "==> building the wasm page with the collab feature"
# `index.e2e.html` sets `data-cargo-features="heif,collab"`: the app's own index.html pins
# `heif`, and trunk uses the asset's feature list over the CLI flag.
( cd "$root/apps/photocraft-web" && trunk build index.e2e.html --release --dist "$PC_E2E_DIST" )

cd "$here"
if [ ! -d node_modules ]; then
  echo "==> installing Playwright"
  npm install
fi
# Firefox and WebKit are usually not cached; Chromium usually is. Idempotent. The command exits
# non-zero when a host is missing a browser's system libraries even though the binary downloaded;
# the per-engine run below decides whether the browser can actually start.
npx playwright install chromium firefox webkit || echo "playwright install reported missing host dependencies; continuing"

echo "==> running the acceptance"
# One engine per invocation: each Playwright run starts its own relay (fresh room), so a layer a
# previous engine minted cannot collide with the next engine's client-side layer id.
#
# Engine notes on a headless Linux build host:
# - Chromium gets a software WebGL2 context (SwiftShader) out of the box.
# - Headless Firefox refuses WebGL2 (`AllowWebgl2:false`), so it runs windowed under Xvfb with
#   Mesa's llvmpipe (`gfx.webrender.software` is in playwright.config.ts).
# - WebKit needs the system libraries in `npx playwright install-deps`; without root, the host
#   must already have them (or supply a user-prefix copy, see README).
run_engine() {
  case "$1" in
    firefox) LIBGL_ALWAYS_SOFTWARE=1 xvfb-run -a -s "-screen 0 1280x720x24" npx playwright test --project=firefox ;;
    webkit) PLAYWRIGHT_SKIP_VALIDATE_HOST_REQUIREMENTS=1 npx playwright test --project=webkit ;;
    *) npx playwright test --project="$1" ;;
  esac
}

if [ "$#" -gt 0 ]; then
  npx playwright test "$@"
else
  for engine in chromium firefox webkit; do
    echo "--- $engine"
    run_engine "$engine"
  done
fi
