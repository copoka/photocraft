# PhotoCraft browser acceptance

TASK.md §8 (criterion 8 of `docs/collab/acceptance.md`): Cyrillic text, Firefox and Safari, and a
narrow mobile layout, exercised in a real browser against the real wasm page.

## What runs

- `serve.mjs` starts `photocraft-io`'s `collab_e2e_room` example — a `RelayHost` with the
  production `FormatCodec`, so structural deltas (a text edit is a `StructuralDelta::Text`) and a
  join from the relay's document travel exactly as behind the cabinet's `TlsFront` — and serves
  the trunk `dist/web` output at `http://127.0.0.1:8788`.
- `harness.html` is the cabinet's parent page: it frames `/index.html?host=parent&room=…&author=…
  &relay=…&role=…`, opens `room.pcraft` through the shared `craft::web_host` contract when the app
  says it is ready, and records the app's `photocraft:session-state` / `presence` / `committed` /
  `failed` messages. The test reads those through `window.__pc`.
- `tests/acceptance.spec.ts` runs in Chromium, Firefox and WebKit:
  1. two owner clients join the room and see two participants;
  2. one types a Cyrillic caption through the Type tool (composition events around the characters
     a browser and an input method deliver; winit's web backend reads committed characters from
     `keydown`'s `key`);
  3. the caption reaches the relay and the other client's replica;
  4. a reconnected client replays the journal and reads the same layer;
  5. a viewer's edit is refused and never reaches the relay;
  6. a 390×844 touch viewport keeps the canvas full and the room live.

Each replica is read by asking it to commit (the relay has no sink, so the owner lane encodes the
*replica's* document through the format codec) and decoding the bytes with the native relay. That
is why a silent text drop — the bug this closes — fails the test: the relay dump and both
replicas stay at the base caption.

## Run

```sh
apps/photocraft-web/e2e/run.sh
```

or, on the build host, one engine: `apps/photocraft-web/e2e/run.sh --project=firefox`.

The harness is test tooling, not part of the app crate: it is not in the workspace and ships in
neither the native nor the wasm binary.

## Host notes (headless Linux build host)

- **Chromium** gets software WebGL2 (SwiftShader) out of the box.
- **Firefox**: headless Firefox refuses WebGL2 (`AllowWebgl2:false`). `run.sh` runs it windowed
  under `xvfb-run` with `LIBGL_ALWAYS_SOFTWARE=1`; `playwright.config.ts` sets
  `gfx.webrender.software` and the WebGL2 prefs.
- **WebKit** needs the libraries `npx playwright install-deps` installs. On a host without sudo
  (the situation on `agents`), fetch and extract them into the Playwright cache, e.g.
  `apt-get download libavif16 libevent-2.1-7t64 libgstreamer-plugins-bad1.0-0 libgav1-1 libyuv0`
  and `dpkg-deb -x` each into `minibrowser-{gtk,wpe}/sys/lib`, then run with
  `PLAYWRIGHT_SKIP_VALIDATE_HOST_REQUIREMENTS=1`. These are host inputs, not app requirements.

## Recorded result (2026-12-13, `collab/integration`)

Three tests per engine on the real wasm page and relay: **Chromium 3/3, Firefox 3/3, WebKit 3/3**.
The convergence test types a Cyrillic caption, sees it on the relay and both replicas, and reads it
again from a reconnect; the viewer test sees the granted `viewer` role and a refused commit; the
mobile test keeps the canvas full at 390×844 with touch. The test suite found four real defects,
all fixed in the same pass: the missing `StructuralDelta::Text`, the browser delivery decoded with
`NoCodec`, the lane's `submit` returning on a non-empty queue, and `std::time::Instant` panicking on
wasm32.
