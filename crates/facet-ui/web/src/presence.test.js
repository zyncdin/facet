import { expect, test } from "bun:test";
import { createPresence, doing, reconcile, take } from "./presence.js";

const NOW = 1_000_000;
const live = { now: NOW, live: true, open: () => true };
/** An event of the past, with the transactions that are still open. */
const past = (...open) => ({ now: NOW, live: false, open: (tx) => open.includes(tx) });

const mounted = (agent, tx, files, tokens, at = NOW) => ({
  kind: "TX_MOUNTED",
  tx_id: tx,
  agent_id: agent,
  timestamp_ms: at,
  files,
  tokens,
  summary: `Agent \`${agent}\` mounted slice \`checkout\``,
});
const of = (kind, tx, more = {}) => ({ kind, tx_id: tx, timestamp_ms: NOW, ...more });
const played = (plays) => plays.map((p) => p.play);

test("a mount puts the agent on the files of its slice and counts what was sent", () => {
  const state = createPresence();

  const plays = take(state, mounted("claude", "tx1", ["src/a.ts", "src/b.ts"], { whole_files: 900, slice: 100, response: 150 }), live);

  const agent = state.agents.get("claude");
  expect([...agent.tx.get("tx1").files]).toEqual(["src/a.ts", "src/b.ts"]);
  expect(doing(agent)).toBe("reading checkout");
  // The whole response is what was sent, not the slice alone.
  expect(state.ledger).toEqual({ whole: 900, sent: 150, mounts: 1 });
  expect([agent.whole, agent.sent]).toEqual([900, 150]);
  expect(plays).toEqual([{ play: "say", by: "claude", text: "is reading a.ts and 1 more", at: NOW }]);
});

test("a mount whose response was not measured counts the slice", () => {
  const state = createPresence();
  take(state, mounted("claude", "tx1", ["src/a.ts"], { whole_files: 900, slice: 100 }), live);
  expect(state.ledger.sent).toBe(100);
});

test("a mount of the past is counted, and stands only if its transaction is still open", () => {
  const state = createPresence();
  const tokens = { whole_files: 500, slice: 50, response: 60 };

  const closed = take(state, mounted("claude", "gone", ["src/a.ts"], tokens, NOW - 60000), past("held"));
  const open = take(state, mounted("codex", "held", ["src/b.ts"], tokens, NOW - 60000), past("held"));

  expect(state.ledger).toEqual({ whole: 1000, sent: 120, mounts: 2 });
  expect(state.agents.get("claude").tx.size).toBe(0);
  expect(state.agents.get("codex").tx.has("held")).toBe(true);
  // Nothing is played for what nobody was there to see.
  expect([closed, open]).toEqual([[], []]);
});

test("staged files are the ones being edited, the rest of the slice is only read", () => {
  const state = createPresence();
  take(state, mounted("claude", "tx1", ["src/a.ts", "src/b.ts", "src/c.ts"], null), live);

  const plays = take(state, of("TX_STAGED", "tx1", { agent_id: "claude", files: ["src/b.ts", "src/new.ts"] }), live);

  const tx = state.agents.get("claude").tx.get("tx1");
  expect([...tx.edits]).toEqual(["src/b.ts", "src/new.ts"]);
  // A file the transaction creates joins what it holds.
  expect(tx.files.has("src/new.ts")).toBe(true);
  expect(doing(state.agents.get("claude"))).toBe("editing 2 files");
  expect(played(plays)).toEqual(["climb", "say"]);
  expect(plays[0]).toEqual({ play: "climb", files: ["src/b.ts", "src/new.ts"], by: "claude" });
});

test("a check shows for as long as it runs, and a failed one leaves trouble behind", () => {
  const state = createPresence();
  take(state, mounted("claude", "tx1", ["src/a.ts"], null), live);
  const agent = state.agents.get("claude");
  const check = (kind, more) => of(kind, "tx1", { agent_id: "claude", files: ["src/a.ts"], ...more });

  const started = take(state, check("CHECK_STARTED", { check: { kind: "compiler" } }), live);
  expect(doing(agent)).toBe("compiling 1 file");
  expect(started[0]).toEqual({ play: "scan", tx: "tx1", files: ["src/a.ts"], by: "claude" });

  const failed = take(state, check("CHECK_FINISHED", { check: { kind: "compiler", outcome: "failed" } }), live);
  expect(doing(agent)).toBe("reading checkout");
  expect(failed).toEqual([
    { play: "warm", files: ["src/a.ts"], by: "trouble", amount: 0.8 },
    { play: "say", by: "claude", text: "was stopped by the compiler", at: NOW },
  ]);

  take(state, check("CHECK_STARTED", { check: { kind: "tests" } }), live);
  expect(doing(agent)).toBe("running tests");
  const passed = take(state, check("CHECK_FINISHED", { check: { kind: "tests", outcome: "passed" } }), live);
  expect(passed).toEqual([{ play: "say", by: "claude", text: "passed its tests", at: NOW }]);
  // A check that did not run to a verdict is not announced.
  const none = take(state, check("CHECK_FINISHED", { check: { kind: "tests", outcome: "not_run" } }), live);
  expect(none).toEqual([]);
});

test("a commit ends the transaction, warms its files and is counted", () => {
  const state = createPresence();
  take(state, mounted("claude", "tx1", ["src/a.ts"], null), live);

  const plays = take(state, of("TX_COMMITTED", "tx1", { agent_id: "claude", files: ["src/a.ts"] }), live);

  expect(state.agents.get("claude").tx.size).toBe(0);
  expect(state.owners.has("tx1")).toBe(false);
  expect(state.commits).toEqual([NOW]);
  expect(plays).toEqual([
    { play: "warm", files: ["src/a.ts"], by: "claude", amount: 1 },
    { play: "wave", files: ["src/a.ts"], by: "claude", reach: 0.2 },
    { play: "note", by: "claude", text: "committed 1 file" },
    { play: "refresh" },
    { play: "say", by: "claude", text: "committed a.ts", at: NOW },
  ]);
});

test("a commit of the past is still warm by as much as its age leaves", () => {
  const state = createPresence();
  // One half-life ago.
  const plays = take(state, of("TX_COMMITTED", "old", { agent_id: "claude", files: ["src/a.ts"], timestamp_ms: NOW - 30000 }), past());

  expect(plays).toEqual([{ play: "warm", files: ["src/a.ts"], by: "claude", amount: 0.5 }, { play: "refresh" }]);
  expect(state.commits).toEqual([NOW - 30000]);
});

test("a conflict is between what the agent holds and what was changed under it", () => {
  const state = createPresence();
  take(state, mounted("codex", "tx2", ["src/a.ts", "src/b.ts"], null), live);

  const plays = take(state, of("SSI_CONFLICT", "tx2", { agent_id: "codex", files: ["src/b.ts"] }), live);

  expect(plays).toEqual([
    { play: "clash", mine: ["src/a.ts", "src/b.ts"], theirs: ["src/b.ts"] },
    { play: "say", by: "codex", text: "ran into a conflict and has to rebase", at: NOW },
  ]);
  // The transaction stays open: the agent is asked to rebase, not thrown out.
  expect(state.agents.get("codex").tx.has("tx2")).toBe(true);
  expect(take(state, of("SSI_CONFLICT", "tx2", { agent_id: "codex", files: ["src/b.ts"] }), past("tx2"))).toEqual([]);
});

test("an edit by a person warms the files in no agent's name", () => {
  const state = createPresence();
  const plays = take(state, of("EXTERNAL_HUMAN_EDIT", "human-1", { files: ["README.md"] }), live);

  expect(plays).toEqual([
    { play: "warm", files: ["README.md"], by: "person", amount: 1 },
    { play: "wave", files: ["README.md"], by: "person", reach: 0.08 },
    { play: "say", by: null, text: "A person edited README.md", at: NOW },
    { play: "refresh" },
  ]);
  expect(state.agents.size).toBe(0);
});

test("an abort lets the slice go, and an event of an unknown transaction changes nothing", () => {
  const state = createPresence();
  take(state, mounted("claude", "tx1", ["src/a.ts"], null), live);

  expect(take(state, of("TX_STAGED", "nobody", { files: ["src/a.ts"] }), live)).toEqual([]);
  expect(take(state, of("CHECK_STARTED", "nobody", { check: { kind: "tests" } }), live)).toEqual([]);
  const plays = take(state, of("TX_ABORTED", "tx1"), live);

  expect(plays).toEqual([{ play: "note", by: "claude", text: "let its slice go" }]);
  expect(doing(state.agents.get("claude"))).toBe("");
});

test("what the server no longer lists is let go, unless it was mounted a moment ago", () => {
  const state = createPresence();
  take(state, mounted("claude", "old", ["src/a.ts"], null), { ...live, now: NOW - 60000 });
  take(state, mounted("codex", "fresh", ["src/b.ts"], null), live);

  reconcile(state, new Set(), NOW + 1000);

  expect(state.owners.has("old")).toBe(false);
  expect(state.agents.get("claude").tx.size).toBe(0);
  // The list may be older than a mount of a second ago.
  expect(state.owners.has("fresh")).toBe(true);
  reconcile(state, new Set(["fresh"]), NOW + 60000);
  expect(state.owners.has("fresh")).toBe(true);
});

test("an undo is shown where it took the change back, in nobody's name", () => {
  const state = createPresence();

  const plays = take(state, of("TX_UNDONE", "tx1", { files: ["src/a.ts", "src/b.ts"] }), live);

  expect(plays).toEqual([
    { play: "warm", files: ["src/a.ts", "src/b.ts"], by: "person", amount: 1 },
    { play: "wave", files: ["src/a.ts", "src/b.ts"], by: "person", reach: 0.12 },
    { play: "say", by: null, text: "A commit was undone in a.ts and 1 more", at: NOW },
    { play: "refresh" },
  ]);
  // One of the past leaves its warmth and plays nothing.
  expect(played(take(createPresence(), of("TX_UNDONE", "tx1", { files: ["src/a.ts"] }), past()))).toEqual(["warm", "refresh"]);
});

test("a policy stops an agent where it tried, and a conflict where the code changed", () => {
  const state = createPresence();
  take(state, mounted("claude", "tx1", ["src/a.ts", "db/policy.sql"], null), live);

  const stopped = take(state, of("POLICY_BLOCKED", "tx1", { agent_id: "claude", files: ["db/policy.sql"] }), live);

  expect(stopped).toEqual([
    { play: "block", files: ["db/policy.sql"] },
    { play: "say", by: "claude", text: "was stopped by policy at policy.sql", at: NOW },
  ]);
});
