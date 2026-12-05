// Records a page in headless Edge as it plays, frame by frame, with the time of each frame.
// Usage: bun record.mjs <url> <out dir> <seconds> [css width] [css height] [scale] [gpu|soft]
import { spawn } from "node:child_process";
import { mkdirSync, rmSync, writeFileSync } from "node:fs";

const [url, out, seconds = "24", width = "1200", height = "675", scale = "0.8", mode = "gpu"] = process.argv.slice(2);
const port = 9300 + Math.floor(Math.random() * 400);
const profile = `${import.meta.dir}/edgeprofile-${port}`;
// Any Chromium works: set CLIP_BROWSER to its path. The default is Edge on Windows.
const edge = process.env.CLIP_BROWSER ?? "C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe";
const graphics =
  mode === "gpu"
    ? ["--use-angle=d3d11", "--enable-gpu", "--ignore-gpu-blocklist", "--enable-gpu-rasterization"]
    : ["--enable-unsafe-swiftshader", "--use-angle=swiftshader", "--ignore-gpu-blocklist"];
const child = spawn(
  edge,
  [
    "--headless=new",
    `--remote-debugging-port=${port}`,
    `--user-data-dir=${profile}`,
    ...graphics,
    "--hide-scrollbars",
    "--no-first-run",
    "--disable-background-timer-throttling",
    "--disable-renderer-backgrounding",
    `--window-size=${width},${height}`,
    "about:blank",
  ],
  { stdio: "ignore" },
);

const sleep = (ms) => new Promise((done) => setTimeout(done, ms));
async function target() {
  for (let attempt = 0; attempt < 60; attempt += 1) {
    try {
      const pages = await (await fetch(`http://127.0.0.1:${port}/json/list`)).json();
      const page = pages.find((p) => p.type === "page");
      if (page) return page.webSocketDebuggerUrl;
    } catch {}
    await sleep(250);
  }
  throw new Error("the browser did not open a debugging port");
}

rmSync(out, { recursive: true, force: true });
mkdirSync(out, { recursive: true });

try {
  const socket = new WebSocket(await target());
  await new Promise((open, fail) => {
    socket.onopen = open;
    socket.onerror = fail;
  });
  let id = 0;
  const waiting = new Map();
  const frames = [];
  const said = [];
  const send = (method, params = {}) =>
    new Promise((done) => {
      id += 1;
      waiting.set(id, done);
      socket.send(JSON.stringify({ id, method, params }));
    });
  socket.onmessage = (message) => {
    const data = JSON.parse(message.data);
    if (data.id && waiting.has(data.id)) {
      waiting.get(data.id)(data.result ?? data.error);
      waiting.delete(data.id);
    } else if (data.method === "Page.screencastFrame") {
      const n = frames.length;
      frames.push(data.params.metadata.timestamp);
      writeFileSync(`${out}/f${String(n).padStart(5, "0")}.png`, Buffer.from(data.params.data, "base64"));
      send("Page.screencastFrameAck", { sessionId: data.params.sessionId });
    } else if (data.method === "Page.screencastVisibilityChanged") {
      said.push(`visibility: ${JSON.stringify(data.params)}`);
    } else if (data.method === "Runtime.exceptionThrown") {
      said.push(`EXCEPTION ${data.params.exceptionDetails.text} ${data.params.exceptionDetails.exception?.description ?? ""}`);
    }
  };

  await send("Runtime.enable");
  await send("Page.enable");
  await send("Emulation.setDeviceMetricsOverride", { width: +width, height: +height, deviceScaleFactor: +scale, mobile: false });
  await send("Page.navigate", { url });
  // The screencast sometimes does not start when asked right after a navigation: it is asked
  // again until frames arrive.
  for (let attempt = 0; attempt < 6 && frames.length === 0; attempt += 1) {
    await send("Page.startScreencast", { format: "png", everyNthFrame: 1 });
    await sleep(700);
    if (frames.length === 0) await send("Page.stopScreencast");
  }
  await sleep(+seconds * 1000);
  await send("Page.stopScreencast");
  const gl = await send("Runtime.evaluate", {
    expression: `(() => { const c = document.createElement("canvas").getContext("webgl2"); const e = c && c.getExtension("WEBGL_debug_renderer_info"); return e ? c.getParameter(e.UNMASKED_RENDERER_WEBGL) : "unknown"; })()`,
    returnByValue: true,
  });
  writeFileSync(`${out}/times.json`, JSON.stringify(frames));
  const span = frames.length > 1 ? frames[frames.length - 1] - frames[0] : 0;
  console.log(`${frames.length} frames over ${span.toFixed(1)} s (${(frames.length / Math.max(span, 0.001)).toFixed(1)} fps), renderer: ${gl?.result?.value}`);
  for (const line of said.slice(0, 10)) console.log(line.slice(0, 300));
  socket.close();
} finally {
  child.kill();
  await sleep(300);
  try {
    rmSync(profile, { recursive: true, force: true });
  } catch {}
}
