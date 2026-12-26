// The part of WASI (wasi_snapshot_preview1) that rustyelephant uses, with
// files that are kept in memory. For browsers and for Node.js.

const EBADF = 8, EEXIST = 20, EINVAL = 28, EIO = 29, EISDIR = 31, ENOENT = 44, ENOTDIR = 54;
const DIRECTORY = 3, REGULAR = 4, CHARACTER = 2;
const text = new TextDecoder(), bytes = new TextEncoder();

class File {
  type = REGULAR;
  size = 0;
  mtime = Date.now();
  data = new Uint8Array(0);

  resize(size) {
    if (size > this.data.length) {
      const grown = new Uint8Array(Math.max(size, this.data.length * 2, 4096));
      grown.set(this.data.subarray(0, this.size));
      this.data = grown;
    } else if (size < this.size) {
      this.data.fill(0, size, this.size);
    }
    this.size = size;
  }

  write(at, b) {
    if (at + b.length > this.size) this.resize(at + b.length);
    this.data.set(b, at);
    this.mtime = Date.now();
  }
}

class Directory {
  type = DIRECTORY;
  size = 0;
  mtime = Date.now();
}

export class Exit extends Error {
  constructor(code) {
    super(`the module ended with code ${code}`);
    this.code = code;
  }
}

/** Block this thread: a worker, or Node.js */
function sleep(ms) {
  if (typeof SharedArrayBuffer !== "undefined") {
    try {
      Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms);
      return;
    } catch {
      // not allowed on a page's main thread
    }
  }
  const end = performance.now() + ms;
  while (performance.now() < end);
}

export class Wasi {
  /** log(line): what the module writes to stdout and stderr */
  constructor({ log = console.error, files } = {}) {
    this.nodes = files ?? new Map([["", new Directory()], ["tmp", new Directory()]]);
    const out = () => ({ node: { type: CHARACTER, size: 0, mtime: 0 }, log, rest: "", decoder: new TextDecoder() });
    this.fds = new Map([[0, { node: { type: CHARACTER, size: 0, mtime: 0 } }], [1, out()], [2, out()], [3, { node: this.nodes.get(""), path: "" }]]);
    const calls = {};
    for (const name of ["random_get", "environ_get", "environ_sizes_get", "args_get", "args_sizes_get", "clock_time_get", "clock_res_get", "fd_close", "fd_fdstat_get", "fd_fdstat_set_flags", "fd_filestat_get", "fd_filestat_set_size", "fd_prestat_get", "fd_prestat_dir_name", "fd_read", "fd_readdir", "fd_seek", "fd_tell", "fd_sync", "fd_datasync", "fd_write", "path_create_directory", "path_filestat_get", "path_open", "path_remove_directory", "path_rename", "path_unlink_file", "poll_oneoff", "sched_yield", "proc_exit"]) {
      calls[name] = (...a) => {
        try {
          return this[name](...a) ?? 0;
        } catch (e) {
          if (typeof e === "number") return e;
          if (e instanceof RangeError) return EIO; // no memory for a file
          throw e;
        }
      };
    }
    this.imports = { wasi_snapshot_preview1: calls };
  }

  start(instance) {
    this.memory = instance.exports.memory;
    // (older versions of Rust make modules without it)
    instance.exports._initialize?.();
  }

  // the memory's buffer is another one after the module has grown it
  get view() {
    return new DataView(this.memory.buffer);
  }
  bytes(ptr, len) {
    return new Uint8Array(this.memory.buffer, ptr, len);
  }

  fd(fd) {
    const f = this.fds.get(fd);
    if (!f) throw EBADF;
    return f;
  }
  file(fd) {
    const f = this.fd(fd);
    if (f.node.type === DIRECTORY) throw EISDIR;
    if (f.node.type !== REGULAR) throw EINVAL;
    return f;
  }
  path(fd, ptr, len) {
    const dir = this.fd(fd);
    if (dir.node.type !== DIRECTORY) throw ENOTDIR;
    const parts = [];
    for (const p of `${dir.path}/${text.decode(this.bytes(ptr, len))}`.split("/")) {
      if (p === "..") parts.pop();
      else if (p !== "" && p !== ".") parts.push(p);
    }
    return parts.join("/");
  }
  node(path) {
    const n = this.nodes.get(path);
    if (!n) throw ENOENT;
    return n;
  }
  /** a new entry needs a directory to be in */
  parent(path) {
    if (this.node(path.slice(0, Math.max(path.lastIndexOf("/"), 0))).type !== DIRECTORY) throw ENOTDIR;
  }
  children(path) {
    const prefix = path === "" ? "" : `${path}/`;
    return [...this.nodes].filter(([p]) => p !== "" && p.startsWith(prefix) && !p.slice(prefix.length).includes("/")).map(([p, n]) => [p.slice(prefix.length), n]);
  }
  iovs(ptr, n) {
    const v = this.view;
    return Array.from({ length: n }, (_, i) => this.bytes(v.getUint32(ptr + 8 * i, true), v.getUint32(ptr + 8 * i + 4, true)));
  }

  random_get(ptr, len) {
    // (getRandomValues() gives at most 64 kB at once)
    for (let at = 0; at < len; at += 65536) {
      const b = new Uint8Array(Math.min(65536, len - at));
      crypto.getRandomValues(b);
      this.bytes(ptr + at, b.length).set(b);
    }
  }
  environ_get() {}
  environ_sizes_get(count, size) {
    this.view.setUint32(count, 0, true);
    this.view.setUint32(size, 0, true);
  }
  args_get() {}
  args_sizes_get(count, size) {
    this.environ_sizes_get(count, size);
  }
  now(clock) {
    return BigInt(Math.round((clock === 0 ? performance.timeOrigin + performance.now() : performance.now()) * 1000)) * 1000n;
  }
  clock_time_get(clock, _precision, ptr) {
    this.view.setBigUint64(ptr, this.now(clock), true);
  }
  clock_res_get(_clock, ptr) {
    this.view.setBigUint64(ptr, 1000n, true);
  }
  sched_yield() {}
  proc_exit(code) {
    throw new Exit(code);
  }

  /** only sleeping: the engine waits for nothing else */
  poll_oneoff(subs, events, n, count) {
    const v = this.view;
    let wait = Infinity;
    for (let i = 0; i < n; i++) {
      const s = subs + 48 * i;
      if (v.getUint8(s + 8) !== 0) throw EINVAL;
      const time = v.getBigUint64(s + 24, true), absolute = v.getUint16(s + 40, true) & 1;
      wait = Math.min(wait, Number(absolute ? time - this.now(v.getUint32(s + 16, true)) : time) / 1e6);
    }
    if (wait > 0) sleep(wait);
    for (let i = 0; i < n; i++) {
      const e = events + 32 * i;
      this.bytes(e, 32).fill(0);
      v.setBigUint64(e, v.getBigUint64(subs + 48 * i, true), true);
    }
    v.setUint32(count, n, true);
  }

  fd_prestat_get(fd, ptr) {
    if (fd !== 3) throw EBADF;
    this.view.setUint32(ptr, 0, true);
    this.view.setUint32(ptr + 4, 1, true);
  }
  fd_prestat_dir_name(fd, ptr) {
    if (fd !== 3) throw EBADF;
    this.bytes(ptr, 1)[0] = 47; // "/"
  }
  fd_close(fd) {
    this.fd(fd);
    this.fds.delete(fd);
  }
  fd_fdstat_get(fd, ptr) {
    const f = this.fd(fd), v = this.view;
    this.bytes(ptr, 24).fill(0);
    v.setUint8(ptr, f.node.type);
    v.setUint16(ptr + 2, f.append ? 1 : 0, true);
    v.setBigUint64(ptr + 8, 0x1fffffffn, true);
    v.setBigUint64(ptr + 16, 0x1fffffffn, true);
  }
  fd_fdstat_set_flags(fd, flags) {
    this.fd(fd).append = (flags & 1) !== 0;
  }
  stat(node, ptr) {
    const v = this.view, time = BigInt(node.mtime) * 1000000n;
    this.bytes(ptr, 64).fill(0);
    v.setUint8(ptr + 16, node.type);
    v.setBigUint64(ptr + 24, 1n, true);
    v.setBigUint64(ptr + 32, BigInt(node.size), true);
    for (const at of [40, 48, 56]) v.setBigUint64(ptr + at, time, true);
  }
  fd_filestat_get(fd, ptr) {
    this.stat(this.fd(fd).node, ptr);
  }
  fd_filestat_set_size(fd, size) {
    this.file(fd).node.resize(Number(size));
  }
  fd_sync(fd) {
    this.fd(fd);
  }
  fd_datasync(fd) {
    this.fd(fd);
  }
  fd_read(fd, iovs, n, count) {
    let done = 0;
    if (fd !== 0) {
      const f = this.file(fd);
      for (const b of this.iovs(iovs, n)) {
        const part = f.node.data.subarray(f.at, Math.max(f.at, Math.min(f.node.size, f.at + b.length)));
        b.set(part);
        f.at += part.length;
        done += part.length;
        if (part.length < b.length) break;
      }
    }
    this.view.setUint32(count, done, true);
  }
  fd_write(fd, iovs, n, count) {
    const f = this.fd(fd);
    if (!f.log) this.file(fd);
    let done = 0;
    for (const b of this.iovs(iovs, n)) {
      if (f.log) {
        const lines = (f.rest + f.decoder.decode(b, { stream: true })).split("\n");
        f.rest = lines.pop();
        lines.forEach((l) => f.log(l));
      } else {
        if (f.append) f.at = f.node.size;
        f.node.write(f.at, b);
        f.at += b.length;
      }
      done += b.length;
    }
    this.view.setUint32(count, done, true);
  }
  fd_seek(fd, offset, whence, ptr) {
    const f = this.file(fd);
    const at = [0, f.at, f.node.size][whence] + Number(offset);
    if (!(at >= 0)) throw EINVAL;
    f.at = at;
    this.view.setBigUint64(ptr, BigInt(at), true);
  }
  fd_tell(fd, ptr) {
    this.view.setBigUint64(ptr, BigInt(this.file(fd).at), true);
  }
  fd_readdir(fd, ptr, len, cookie, used) {
    const dir = this.fd(fd);
    if (dir.node.type !== DIRECTORY) throw ENOTDIR;
    // what was there at the start: entries may be removed on the way
    if (cookie === 0n || !dir.list) dir.list = this.children(dir.path);
    let done = 0;
    for (let i = Number(cookie); i < dir.list.length && done < len; i++) {
      const [name, node] = dir.list[i];
      const n = bytes.encode(name), entry = new Uint8Array(24 + n.length), v = new DataView(entry.buffer);
      v.setBigUint64(0, BigInt(i + 1), true);
      v.setBigUint64(8, BigInt(i + 1), true);
      v.setUint32(16, n.length, true);
      v.setUint8(20, node.type);
      entry.set(n, 24);
      const part = entry.subarray(0, len - done);
      this.bytes(ptr + done, part.length).set(part);
      done += part.length;
    }
    this.view.setUint32(used, done, true);
  }

  path_open(dir, _dirflags, ptr, len, oflags, _rights, _inheriting, fdflags, result) {
    const path = this.path(dir, ptr, len);
    const create = oflags & 1, directory = oflags & 2, exclusive = oflags & 4, truncate = oflags & 8;
    let node = this.nodes.get(path);
    if (node && create && exclusive) throw EEXIST;
    if (!node) {
      if (!create) throw ENOENT;
      this.parent(path);
      node = new File();
      this.nodes.set(path, node);
    }
    if (directory && node.type !== DIRECTORY) throw ENOTDIR;
    if (truncate && node.type === REGULAR) node.resize(0);
    let fd = 4;
    while (this.fds.has(fd)) fd++;
    this.fds.set(fd, { node, path, at: 0, append: (fdflags & 1) !== 0 });
    this.view.setUint32(result, fd, true);
  }
  path_create_directory(dir, ptr, len) {
    const path = this.path(dir, ptr, len);
    if (this.nodes.has(path)) throw EEXIST;
    this.parent(path);
    this.nodes.set(path, new Directory());
  }
  path_filestat_get(dir, _flags, ptr, len, result) {
    this.stat(this.node(this.path(dir, ptr, len)), result);
  }
  path_unlink_file(dir, ptr, len) {
    const path = this.path(dir, ptr, len);
    if (this.node(path).type === DIRECTORY) throw EISDIR;
    this.nodes.delete(path);
  }
  path_remove_directory(dir, ptr, len) {
    const path = this.path(dir, ptr, len);
    if (this.node(path).type !== DIRECTORY) throw ENOTDIR;
    if (this.children(path).length > 0) throw 55; // ENOTEMPTY
    this.nodes.delete(path);
  }
  path_rename(from, ptr, len, to, ptr2, len2) {
    const a = this.path(from, ptr, len), b = this.path(to, ptr2, len2), node = this.node(a);
    if (a === b) return;
    this.parent(b);
    const old = this.nodes.get(b);
    if (old && old.type !== node.type) throw old.type === DIRECTORY ? EISDIR : ENOTDIR;
    for (const [p, n] of [...this.nodes]) {
      if (p === a || p.startsWith(`${a}/`)) {
        this.nodes.delete(p);
        this.nodes.set(b + p.slice(a.length), n);
      }
    }
  }
}
