import { expect, test, type Browser, type BrowserContext, type Frame, type Page } from "@playwright/test";

// The browser half of TASK.md §8: the real wasm page, framed as the cabinet frames it, joining a
// live room over a real WebSocket relay that carries the production document codec. Two clients
// type a Cyrillic caption, converge, survive a reconnect, and a viewer cannot write; a narrow
// viewport keeps the canvas interactive. Each project runs the same file in Chromium, Firefox and
// WebKit. Without the `StructuralDelta::Text` arm the typed text never leaves the author's replica
// and the relay dump stays at "abc" — the first convergence assertion fails.

const ROOM = process.env.PC_E2E_ROOM || "e2e";
const BASE = process.env.PC_E2E_BASE || "http://127.0.0.1:8788";
const MARKER = `Привет-${Math.random().toString(36).slice(2, 8)}`;

type Layer = { name?: string; text?: string | null };
type Doc = { version?: number; layers?: Layer[]; error?: string };

function texts(doc: Doc | null | undefined): string[] {
  return (doc?.layers ?? []).map((layer) => layer.text).filter((text): text is string => typeof text === "string");
}

async function waitApp(page: Page): Promise<Frame> {
  await page.waitForFunction(() => (window as any).__pc?.ready === true, null, { timeout: 180_000 });
  const frame = page.frames().find((candidate) => candidate.url().includes("/index.html"));
  if (!frame) throw new Error("the PhotoCraft frame did not attach");
  await frame.waitForSelector("#photocraft_canvas", { state: "attached", timeout: 60_000 });
  return frame;
}

async function waitOnline(page: Page): Promise<void> {
  await expect.poll(() => page.evaluate(() => (window as any).__pc?.online === true), { timeout: 240_000 }).toBe(true);
}

async function open(context: BrowserContext, author: string, role: "owner" | "viewer"): Promise<Page> {
  const page = await context.newPage();
  page.on("pageerror", (error) => console.error(`page error (${author}): ${error.message}`));
  page.on("console", (message) => {
    const text = message.text();
    if (message.type() === "error" || /photocraft|wgpu|webgl|adapter|panic/i.test(text)) {
      console.log(`console (${author}) ${message.type()}: ${text.slice(0, 400)}`);
    }
  });
  await page.goto(`/harness.html?room=${encodeURIComponent(ROOM)}&author=${encodeURIComponent(author)}&role=${role}`);
  await waitOnline(page);
  return page;
}

/// Select the Type tool and click the canvas, then type Cyrillic through the events a browser and
/// an input method deliver. winit's web backend reads committed characters from `keydown`'s
/// `key`, so the keydowns carry the text; the composition events are dispatched around them so the
/// editor sees the same shape an IME produces and must not misbehave.
async function typeCyrillic(page: Page, frame: Frame, text: string): Promise<void> {
  const box = await frame.locator("#photocraft_canvas").boundingBox();
  if (!box) throw new Error("the canvas has no box");
  await frame.evaluate(() => {
    const canvas = document.getElementById("photocraft_canvas") as HTMLCanvasElement;
    canvas.focus();
    for (const kind of ["keydown", "keyup"]) {
      canvas.dispatchEvent(new KeyboardEvent(kind, { key: "t", code: "KeyT", bubbles: true, cancelable: true }));
    }
  });
  await page.mouse.click(box.x + box.width / 2, box.y + box.height / 2);
  await page.waitForTimeout(400);
  await frame.evaluate((value) => {
    const canvas = document.getElementById("photocraft_canvas") as HTMLCanvasElement;
    canvas.focus();
    canvas.dispatchEvent(new CompositionEvent("compositionstart", { data: "", bubbles: true }));
    canvas.dispatchEvent(new CompositionEvent("compositionupdate", { data: value, bubbles: true }));
    for (const character of value) {
      canvas.dispatchEvent(new KeyboardEvent("keydown", { key: character, bubbles: true, cancelable: true }));
      canvas.dispatchEvent(new KeyboardEvent("keyup", { key: character, bubbles: true }));
    }
    canvas.dispatchEvent(new CompositionEvent("compositionend", { data: value, bubbles: true }));
  }, text);
  await page.waitForTimeout(400);
  // Leave the Type tool so the editing session closes before the commit is asked for.
  await frame.evaluate(() => {
    const canvas = document.getElementById("photocraft_canvas") as HTMLCanvasElement;
    for (const kind of ["keydown", "keyup"]) {
      canvas.dispatchEvent(new KeyboardEvent(kind, { key: "v", code: "KeyV", bubbles: true, cancelable: true }));
    }
  });
}

async function relayDump(page: Page): Promise<Doc> {
  const response = await page.request.get(`${BASE}/api/dump`);
  return (await response.json()) as Doc;
}

/// Ask the client to commit its own replica (the relay has no sink, so the lane encodes the
/// replica's document through the format codec) and read the decoded text back. Retries while the
/// lane is busy, as a user pressing Save during a sync would wait.
async function commitUntil(page: Page, predicate: (doc: Doc) => boolean, label: string, timeout = 90_000): Promise<Doc> {
  const deadline = Date.now() + timeout;
  let last: Doc | null = null;
  while (Date.now() < deadline) {
    await page.evaluate(() => {
      const pc = (window as any).__pc;
      pc.decoded = null;
      pc.decodeError = null;
      pc.failed = null;
      pc.commit("c-" + Math.random().toString(36).slice(2));
    });
    try {
      await expect.poll(() => page.evaluate(() => (window as any).__pc?.decoded ?? null), { timeout: 8_000 }).not.toBeNull();
    } catch {
      // The lane was busy; try again.
    }
    last = await page.evaluate(() => (window as any).__pc?.decoded ?? null);
    if (last && !last.error && predicate(last)) return last;
    await page.waitForTimeout(400);
  }
  throw new Error(`${label}: commit did not decode to the expected text; last=${JSON.stringify(last)}`);
}

test.describe.configure({ mode: "serial" });

test("a Cyrillic text layer converges across clients and survives a reconnect", async ({ context, browserName }) => {
  const tag = `${browserName}`;
  const alice = await open(context, `alice-${tag}-${Date.now()}`, "owner");
  const bob = await open(context, `bob-${tag}-${Date.now()}`, "owner");

  const aliceFrame = await waitApp(alice);
  await typeCyrillic(alice, aliceFrame, MARKER);

  // The edit reached the relay (author → server).
  await expect
    .poll(async () => texts(await relayDump(alice)).some((text) => text.includes(MARKER)), { timeout: 90_000 })
    .toBe(true);

  // The author's own replica holds it.
  const aliceDoc = await commitUntil(alice, (doc) => texts(doc).some((text) => text.includes(MARKER)), "alice commit");
  expect(texts(aliceDoc).some((text) => text.includes(MARKER))).toBe(true);

  // The other client applied the delivery and reads the same layer (server → other client).
  const bobDoc = await commitUntil(bob, (doc) => texts(doc).some((text) => text.includes(MARKER)), "bob commit");
  expect(texts(bobDoc).some((text) => text.includes(MARKER))).toBe(true);

  // A reconnect opens the base file and replays the journal: the caption is still there.
  await alice.close();
  const carol = await open(context, `carol-${tag}-${Date.now()}`, "owner");
  const carolDoc = await commitUntil(carol, (doc) => texts(doc).some((text) => text.includes(MARKER)), "carol reconnect");
  expect(texts(carolDoc).some((text) => text.includes(MARKER))).toBe(true);

  await carol.close();
  await bob.close();
});

test("a viewer is granted the viewer role and cannot commit", async ({ context, browserName }) => {
  const viewer = await open(context, `viewer-${browserName}-${Date.now()}`, "viewer");
  await expect
    .poll(
      async () => {
        const state = await viewer.evaluate(() => (window as any).__pc?.state ?? null);
        // The host-bridge names the flag `self` (host_bridge.rs `Peer::to_value`).
        const own = state?.participants?.find((peer: { self?: boolean }) => peer.self);
        return String(own?.role ?? "");
      },
      { timeout: 60_000 },
    )
    .toBe("viewer");
  const before = await relayDump(viewer);
  await viewer.evaluate(() => {
    const pc = (window as any).__pc;
    pc.failed = null;
    pc.commit("viewer-commit-" + Math.random().toString(36).slice(2));
  });
  await expect.poll(() => viewer.evaluate(() => (window as any).__pc?.failed ?? null), { timeout: 30_000 }).not.toBeNull();
  const after = await relayDump(viewer);
  expect(after.version).toBe(before.version);
  await viewer.close();
});

test("a narrow touch viewport keeps the canvas full and the room live", async ({ browser, browserName }, testInfo) => {
  const mobile: Browser = browser;
  const context = await mobile.newContext({ viewport: { width: 390, height: 844 }, hasTouch: true });
  const page = await context.newPage();
  await page.goto(`/harness.html?room=${encodeURIComponent(ROOM)}&author=${encodeURIComponent(`mobile-${browserName}-${Date.now()}`)}&role=owner`);
  await waitOnline(page);
  const frame = await waitApp(page);

  // The canvas fills the viewport: no fixed desktop size, no horizontal overflow.
  const box = await frame.locator("#photocraft_canvas").boundingBox();
  expect(box).not.toBeNull();
  expect(box!.width).toBeGreaterThanOrEqual(389);
  expect(box!.height).toBeGreaterThanOrEqual(843);
  const layout = await page.evaluate(() => ({ scrollWidth: document.documentElement.scrollWidth, innerWidth: window.innerWidth }));
  expect(layout.scrollWidth).toBeLessThanOrEqual(layout.innerWidth + 1);

  // A touch on the canvas is delivered and does not drop the session.
  await page.touchscreen.tap(195, 420);
  await page.waitForTimeout(600);
  expect(await page.evaluate(() => (window as any).__pc?.online === true)).toBe(true);

  await page.screenshot({ path: testInfo.outputPath(`mobile-${browserName}.png`) });
  await context.close();
});
