// Runs the database off the page's main thread.
// in:  {sql, maxRows}    out: {ready} | {answer, ms} | {crash}

import { RustyElephant } from "./rustyelephant.js";

const lines = [];
const opened = RustyElephant.open(fetch(new URL("rustyelephant.wasm", import.meta.url)), { log: (l) => lines.push(l) });
opened.then(
  () => postMessage({ ready: true }),
  (e) => postMessage({ crash: String(e.message ?? e) }),
);

onmessage = async ({ data: { sql, maxRows } }) => {
  const db = await opened;
  const start = performance.now();
  try {
    const answer = db.query(sql, { maxRows });
    postMessage({ answer, ms: performance.now() - start });
  } catch (e) {
    postMessage({ crash: [String(e.message ?? e), ...lines.slice(-3)].join("\n") });
  }
};
