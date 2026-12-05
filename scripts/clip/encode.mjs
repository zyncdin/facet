// Turns a recorded take into an animated WebP.
// Usage: bun encode.mjs <take dir> <out.webp> <from s> <to s> [speed] [fps] [width] [quality]
import sharp from "sharp";
import { readFileSync, statSync } from "node:fs";

const [dir, out, from = "0", to = "999", speed = "1", fps = "12.5", width = "800", quality = "62"] = process.argv.slice(2);
const times = JSON.parse(readFileSync(`${dir}/times.json`, "utf8")).map((t, _, all) => t - all[0]);
const step = (1 / +fps) * +speed;
const picks = [];
for (let t = +from; t <= Math.min(+to, times[times.length - 1]); t += step) {
  // The frame that was on screen at `t`: the last one taken at or before it.
  let n = picks.length > 0 ? picks[picks.length - 1] : 0;
  while (n + 1 < times.length && times[n + 1] <= t) n += 1;
  picks.push(n);
}
const first = await sharp(`${dir}/f${String(picks[0]).padStart(5, "0")}.png`).metadata();
const height = Math.round((first.height / first.width) * +width);
const frames = await Promise.all(
  picks.map((n) => sharp(`${dir}/f${String(n).padStart(5, "0")}.png`).resize(+width, height, { kernel: "lanczos3" }).png().toBuffer()),
);
const delay = Math.round(1000 / +fps);
await sharp(frames, { join: { animated: true } })
  .webp({ quality: +quality, effort: 5, loop: 0, delay: frames.map(() => delay), smartSubsample: true })
  .toFile(out);
const seconds = (frames.length * delay) / 1000;
console.log(`${frames.length} frames, ${+width}x${height}, ${seconds.toFixed(1)} s, ${(statSync(out).size / 1e6).toFixed(2)} MB -> ${out}`);
