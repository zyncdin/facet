// Who is at work in the repository and on what, worked out from Facet's events. Nothing
// here draws: the scene is told what to play, and asks this for what stands.

/** Seconds a touched building takes to lose half its warmth. */
export const HEAT_HALF_LIFE = 30;

export function createPresence() {
  return {
    /** agent id -> { id, order, tx: Map(tx_id -> { files, edits, checking, target, since }), whole, sent } */
    agents: new Map(),
    /** tx_id -> agent id */
    owners: new Map(),
    /** Tokens of the whole files mounts drew from, and of what was sent for them. */
    ledger: { whole: 0, sent: 0, mounts: 0 },
    /** When each commit happened, in milliseconds. */
    commits: [],
  };
}

const short = (path) => path.split("/").pop();
export const listed = (files) =>
  files.length === 0 ? "nothing" : files.length === 1 ? short(files[0]) : `${short(files[0])} and ${files.length - 1} more`;
export const plural = (n, word) => `${n} ${word}${n === 1 ? "" : "s"}`;

function agentOf(state, id) {
  if (!state.agents.has(id)) {
    state.agents.set(id, { id, order: state.agents.size, tx: new Map(), whole: 0, sent: 0 });
  }
  return state.agents.get(id);
}

/** Closes a transaction and returns the agent that held it, if it was known. */
export function end(state, txId) {
  const owner = state.agents.get(state.owners.get(txId));
  owner?.tx.delete(txId);
  state.owners.delete(txId);
  return owner;
}

/**
 * Takes one event into `state` and returns what the scene should play for it.
 *
 * `when.now` is the time, `when.live` whether the event happened while someone was watching,
 * and `when.open(txId)` whether a transaction of the past is still open. An event of the
 * past changes what stands (who holds what, what is warm, what was saved) and plays nothing.
 *
 * What is returned, in order: `{ play, ... }` with `play` one of
 * `climb`, `scan`, `wave`, `warm`, `clash`, `block`, `say`, `note`, `refresh`. In them `by` is an
 * agent id, `"person"` or `"trouble"`.
 */
export function take(state, event, when) {
  const { now, live } = when;
  const files = event.files ?? [];
  const age = Math.max((now - event.timestamp_ms) / 1000, 0);
  const warmth = Math.pow(0.5, age / HEAT_HALF_LIFE);
  const agent = event.agent_id ? agentOf(state, event.agent_id) : state.agents.get(state.owners.get(event.tx_id));
  const plays = [];
  let said = "";

  switch (event.kind) {
    case "TX_MOUNTED": {
      if (!agent) break;
      const tokens = event.tokens;
      if (tokens) {
        // What was sent is the whole response where the server has said how large it was.
        const sent = tokens.response ?? tokens.slice;
        state.ledger.whole += tokens.whole_files;
        state.ledger.sent += sent;
        state.ledger.mounts += 1;
        agent.whole += tokens.whole_files;
        agent.sent += sent;
      }
      // A slice of the past that has been let go since leaves nothing standing.
      if (!live && !when.open(event.tx_id)) break;
      const target = /mounted slice `(.*)`$/.exec(event.summary ?? "")?.[1] ?? "";
      agent.tx.set(event.tx_id, { files: new Set(files), edits: new Set(), checking: null, target, since: now });
      state.owners.set(event.tx_id, agent.id);
      said = `is reading ${listed(files)}`;
      break;
    }
    case "TX_STAGED": {
      const tx = agent?.tx.get(event.tx_id);
      if (!tx) break;
      for (const path of files) {
        tx.files.add(path);
        tx.edits.add(path);
      }
      said = `staged edits to ${listed(files)}`;
      if (live) plays.push({ play: "climb", files, by: agent.id });
      break;
    }
    case "CHECK_STARTED": {
      const tx = agent?.tx.get(event.tx_id);
      if (!tx) break;
      tx.checking = event.check?.kind ?? "compiler";
      said = tx.checking === "tests" ? `is running the tests for ${listed(files)}` : `is compiling ${listed(files)}`;
      if (live) plays.push({ play: "scan", tx: event.tx_id, files, by: agent.id });
      break;
    }
    case "CHECK_FINISHED": {
      const tx = agent?.tx.get(event.tx_id);
      if (tx) tx.checking = null;
      const tests = event.check?.kind === "tests";
      if (event.check?.outcome === "failed") {
        if (live) plays.push({ play: "warm", files, by: "trouble", amount: 0.8 });
        said = tests ? "has failing tests" : "was stopped by the compiler";
      } else if (event.check?.outcome === "passed") {
        said = tests ? "passed its tests" : "compiled cleanly";
      }
      break;
    }
    case "TX_COMMITTED": {
      state.commits.push(event.timestamp_ms);
      const owner = end(state, event.tx_id) ?? agent;
      const by = owner?.id ?? "person";
      plays.push({ play: "warm", files, by, amount: warmth });
      if (live) plays.push({ play: "wave", files, by, reach: 0.2 });
      if (live && owner) plays.push({ play: "note", by: owner.id, text: `committed ${plural(files.length, "file")}` });
      said = `committed ${listed(files)}`;
      plays.push({ play: "refresh" });
      break;
    }
    case "TX_ABORTED": {
      const owner = end(state, event.tx_id);
      if (live && owner) plays.push({ play: "note", by: owner.id, text: "let its slice go" });
      break;
    }
    case "TX_UNDONE":
      // Nobody's light: a commit was taken back, and the files it had changed show where.
      plays.push({ play: "warm", files, by: "person", amount: warmth });
      if (live) plays.push({ play: "wave", files, by: "person", reach: 0.12 });
      if (live) plays.push({ play: "say", by: null, text: `A commit was undone in ${listed(files)}`, at: event.timestamp_ms });
      plays.push({ play: "refresh" });
      break;
    case "TX_REBASED":
      said = "rebased onto newer code";
      break;
    case "SSI_CONFLICT": {
      // What this agent holds on one side, what was changed under it on the other.
      const mine = [...(agent?.tx.get(event.tx_id)?.files ?? files)];
      if (live) plays.push({ play: "clash", mine, theirs: files });
      said = "ran into a conflict and has to rebase";
      break;
    }
    case "POLICY_BLOCKED":
      // The edit never happened: the file it was aimed at shows that it was refused.
      if (live) plays.push({ play: "block", files });
      said = files.length > 0 ? `was stopped by policy at ${listed(files)}` : "was stopped by policy";
      break;
    case "EXTERNAL_HUMAN_EDIT":
      plays.push({ play: "warm", files, by: "person", amount: warmth });
      if (live) plays.push({ play: "wave", files, by: "person", reach: 0.08 });
      if (live) plays.push({ play: "say", by: null, text: `A person edited ${listed(files)}`, at: event.timestamp_ms });
      plays.push({ play: "refresh" });
      break;
    default:
      break;
  }

  if (live && said && agent) plays.push({ play: "say", by: agent.id, text: said, at: event.timestamp_ms });
  return plays;
}

/**
 * Lets go of every transaction the server no longer lists. One that ended while nobody
 * watched leaves no event; one mounted a moment ago may be newer than the list, and stays.
 */
export function reconcile(state, open, now) {
  for (const [txId, agentId] of [...state.owners]) {
    const since = state.agents.get(agentId)?.tx.get(txId)?.since ?? 0;
    if (!open.has(txId) && now - since > 4000) end(state, txId);
  }
}

/** What an agent is doing, in the words of the roster; "" for one that holds nothing. */
export function doing(agent) {
  const held = [...agent.tx.values()];
  if (held.length === 0) return "";
  const checking = held.find((tx) => tx.checking);
  if (checking) return checking.checking === "tests" ? "running tests" : `compiling ${plural(checking.files.size, "file")}`;
  const edits = new Set(held.flatMap((tx) => [...tx.edits]));
  if (edits.size > 0) return `editing ${plural(edits.size, "file")}`;
  const files = new Set(held.flatMap((tx) => [...tx.files]));
  return `reading ${held[0].target || plural(files.size, "file")}`;
}
