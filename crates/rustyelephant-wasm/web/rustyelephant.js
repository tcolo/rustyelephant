// rustyelephant in WebAssembly: a database with one session.
//
//   const db = await RustyElephant.open(fetch("rustyelephant.wasm"));
//   db.query("select 1 as one").results[0].rows   // [["1"]]
//
// query() blocks until the statement is done, so a page should call it in a
// worker (worker.js).

import { Wasi } from "./wasi.js";

export class RustyElephant {
  /**
   * source: the module as a Response (or a promise of one), bytes or a
   * WebAssembly.Module. directory: the name of a data directory in the
   * module's own files (wasi.nodes), such as "/data"; without one nothing
   * is written. files: the files that another instance left (its
   * wasi.nodes).
   */
  static async open(source, { directory = "", files, log } = {}) {
    source = await source;
    if (typeof Response !== "undefined" && source instanceof Response) {
      if (!source.ok) throw new Error(`could not load ${source.url}: ${source.status}`);
      source = await source.arrayBuffer();
    }
    const module = source instanceof WebAssembly.Module ? source : await WebAssembly.compile(source);
    const db = new RustyElephant();
    db.wasi = new Wasi({ log, files });
    const instance = await WebAssembly.instantiate(module, db.wasi.imports);
    db.wasi.start(instance);
    db.exports = instance.exports;
    const { error } = db.#call("re_open", directory);
    if (error) throw Object.assign(new Error(error.message), error);
    return db;
  }

  /**
   * Run statements as psql -c does: {results, notices, error, status}, as
   * re_query() in src/lib.rs has it. maxRows: how many rows of each result
   * to return; rowCount says how many there are. Values are texts or null.
   */
  query(sql, { maxRows = 0 } = {}) {
    return this.#call("re_query", sql, maxRows);
  }

  /** Write a checkpoint, if there is a data directory, and close it */
  close() {
    const { error } = this.#call("re_close");
    if (error) throw Object.assign(new Error(error.message), error);
  }

  #call(name, text, ...more) {
    if (this.crash) throw new Error("the database has crashed before", { cause: this.crash });
    const e = this.exports;
    try {
      const args = [];
      if (text !== undefined) {
        const b = new TextEncoder().encode(text);
        const ptr = e.re_alloc(b.length);
        new Uint8Array(e.memory.buffer, ptr, b.length).set(b);
        args.push(ptr, b.length);
      }
      const len = e[name](...args, ...more) >>> 0;
      return JSON.parse(new TextDecoder().decode(new Uint8Array(e.memory.buffer, e.re_answer() >>> 0, len)));
    } catch (error) {
      // a panic: what the module's memory holds can't be relied on
      this.crash = error;
      throw error;
    }
  }
}
