import { defineConfig, devices } from "@playwright/test";

// One room per run, three engines. The server (`serve.mjs`) starts the native relay and serves the
// trunk build; every project runs the same acceptance against it.
export default defineConfig({
  testDir: "./tests",
  // Four wasm pages boot one after another (each parses an ~80 MB module): give the scenario room.
  timeout: 600_000,
  expect: { timeout: 30_000 },
  fullyParallel: false,
  workers: 1,
  retries: 0,
  reporter: [["list"]],
  use: {
    baseURL: "http://127.0.0.1:8788",
    headless: true,
    ignoreHTTPSErrors: true,
    trace: "retain-on-failure",
    screenshot: "only-on-failure",
  },
  projects: [
    { name: "chromium", use: { ...devices["Desktop Chrome"] } },
    {
      name: "firefox",
      use: {
        ...devices["Desktop Firefox"],
        // Headless Firefox refuses WebGL2 on this host; under Xvfb (see e2e/run.sh) a windowed
        // browser gets a software GL context instead.
        headless: false,
        firefoxUserPrefs: {
          "webgl.force-enabled": true,
          "webgl.enable-webgl2": true,
          "webgl.disabled": false,
          "webgl.disable-fail-if-major-performance-caveat": true,
          "webgl.out-of-process": false,
          "gfx.webrender.software": true,
          "layers.acceleration.force-enabled": true,
        },
      },
    },
    { name: "webkit", use: { ...devices["Desktop Safari"] } },
  ],
  webServer: {
    command: "node serve.mjs",
    url: "http://127.0.0.1:8788/api/relay-url",
    reuseExistingServer: false,
    timeout: 180_000,
    stdout: "pipe",
    stderr: "pipe",
  },
});
