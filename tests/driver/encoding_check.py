#!/usr/bin/env python3
"""Character encodings: every conversion that there is, for every character of
Unicode and for bytes at random; the client's encoding in all kinds of
messages (queries, parameters, rows, errors, notices, names of columns,
NOTIFY, COPY), in text and in binary; and the settings that a server tells
its client of.

usage: encoding_check.py PORT_POSTGRES PORT_RUSTYELEPHANT [SEED]
"""
import random
import socket
import struct
import sys

ports = [int(p) for p in sys.argv[1:3]]
rnd = random.Random(int(sys.argv[3]) if len(sys.argv) > 3 else 1)
bad = 0


class Client:
    def __init__(self, port, **params):
        self.port = port
        self.s = socket.create_connection(("127.0.0.1", port))
        p = b"".join(k.encode() + b"\0" + v.encode() + b"\0" for k, v in {"user": "postgres", "database": "postgres", "client_encoding": "UTF8", **params}.items()) + b"\0"
        self.s.sendall(struct.pack("!II", len(p) + 8, 196608) + p)
        self.buf = b""
        self.start = self.until(b"Z")

    def message(self):
        while len(self.buf) < 5 or len(self.buf) < 1 + struct.unpack("!I", self.buf[1:5])[0]:
            d = self.s.recv(1 << 16)
            if not d:
                raise EOFError(f"port {self.port}: the connection was closed")
            self.buf += d
        n = 1 + struct.unpack("!I", self.buf[1:5])[0]
        m, self.buf = self.buf[:n], self.buf[n:]
        return m[:1], m[5:]

    def until(self, *kinds):
        out = []
        while True:
            m = self.message()
            out.append(m)
            if m[0] in kinds:
                return out

    def send(self, *messages):
        self.s.sendall(b"".join(k + struct.pack("!I", len(b) + 4) + b for k, b in messages))

    def query(self, q, *until):
        self.send((b"Q", q + b"\0"))
        return self.until(*(until or [b"Z"]))

    def extended(self, q, params=(), formats=(), result=0, name=b""):
        bind = b"\0" + name + b"\0" + struct.pack("!H", len(formats)) + b"".join(struct.pack("!H", f) for f in formats) + struct.pack("!H", len(params))
        bind += b"".join(struct.pack("!I", len(p)) + p for p in params) + struct.pack("!HH", 1, result)
        self.send((b"P", name + b"\0" + q + b"\0\0\0"), (b"D", b"S" + name + b"\0"), (b"B", bind), (b"E", b"\0\0\0\0\0"), (b"S", b""))
        return self.until(b"Z")


def told(m):
    """What matters of a message: no positions in the source, no oids"""
    k, b = m
    if k in b"EN":
        f = {x[:1]: x[1:] for x in b.split(b"\0") if x}
        return k, tuple(sorted((a, f[a]) for a in f if a in b"SCMD"))
    if k == b"T":
        out, rest = [], b[2:]
        while rest:
            i = rest.index(b"\0")
            out.append(rest[:i])
            rest = rest[i + 19:]
        return k, tuple(out)
    if k == b"A":
        return k, b[4:]
    if k in b"tK":
        return k, b""
    return k, b


def same(what, a, b):
    global bad
    # (the settings come in no order)
    a, b = [sorted([told(m) for m in x if m[0] == b"S"]) + [told(m) for m in x if m[0] != b"S"] for x in (a, b)]
    if a != b:
        bad += 1
        if bad <= 20:
            x = next(((x, y) for x, y in zip(a, b) if x != y), (a[-1], b[-1]))
            print(f"DIFF {what}\n  PostgreSQL     {str(x[0])[:600]}\n  rustyelephant  {str(x[1])[:600]}")


def both(what, f):
    same(what, *[f(c) for c in clients])


clients = [Client(p) for p in ports]

# ---------------------------------------------------------------- functions
names = [n for n in """SQL_ASCII EUC_JP EUC_CN EUC_KR EUC_TW EUC_JIS_2004 UTF8 LATIN1 LATIN2 LATIN3 LATIN4 LATIN5 LATIN6 LATIN7 LATIN8 LATIN9 LATIN10 WIN1256 WIN1258 WIN866 WIN874 KOI8R WIN1251 WIN1252
ISO_8859_5 ISO_8859_6 ISO_8859_7 ISO_8859_8 WIN1250 WIN1253 WIN1254 WIN1255 WIN1257 KOI8U SJIS BIG5 GBK UHC GB18030 JOHAB SHIFT_JIS_2004""".split()]
both("a function that says if it can be converted", lambda c: c.query(b"""
create or replace function pg_temp.conv(b bytea, f name, t name) returns text language plpgsql as $$ begin return convert(b, f, t)::text; exception when others then return sqlerrm; end $$;
create or replace function pg_temp.len(b bytea, f name) returns text language plpgsql as $$ begin return length(b, f)::text; exception when others then return sqlerrm; end $$"""))
count = 0
for e in names:
    # all of Unicode, in blocks: a block with a character that cannot be
    # converted is looked at one by one
    both(f"UTF8 to {e}", lambda c: c.query(f"""select md5(string_agg(pg_temp.conv(convert_to(chr(i), 'UTF8'), 'UTF8', '{e}'), ',' order by i)), count(*) from
        (select i from generate_series(1, 65535) i where i not between 55296 and 57343 union all select generate_series(65536, 1114111, 1 + (random() * 0)::int) where '{e}' in ('GB18030', 'EUC_JIS_2004', 'SHIFT_JIS_2004') union all select 65536 + 97 * generate_series(0, 1000)) x""".encode()))
    both(f"{e} to UTF8, two bytes", lambda c: c.query(f"select md5(string_agg(pg_temp.conv(set_byte(set_byte('\\x0000', 0, i >> 8), 1, i & 255), '{e}', 'UTF8'), ',' order by i)) from generate_series(0, 65535) i".encode()))
    count += 2
    for _ in range(3):
        seed = rnd.randrange(1 << 30)
        b = [bytes(rnd.choice([rnd.randrange(256), rnd.randrange(0xa1, 256), 0x8e, 0x8f, rnd.randrange(0x30, 0x3a), 0x41]) for _ in range(rnd.randint(1, 6))) for _ in range(400)]
        values = ",".join(f"('\\x{x.hex()}'::bytea)" for x in b)
        to = rnd.choice(names)
        both(f"random bytes, {e} to UTF8 and {to}", lambda c: c.query(f"select b, pg_temp.conv(b, '{e}', 'UTF8'), pg_temp.conv(b, '{e}', '{to}'), pg_temp.len(b, '{e}') from (values {values}) v(b)".encode()))
        count += 1
both("which conversions there are", lambda c: c.query(("select " + ", ".join(f"pg_temp.conv('abc', '{a}', '{b}')" for a in names for b in names[::3])).encode()))
pairs = [(a, b) for l in (["KOI8R", "WIN1251", "WIN866", "ISO_8859_5"], ["LATIN2", "WIN1250"], ["EUC_JP", "SJIS"], ["EUC_TW", "BIG5"], ["EUC_JIS_2004", "SHIFT_JIS_2004"]) for a in l for b in l if a != b]
two = "select set_byte(set_byte('\\x0000', 0, i >> 8), 1, i & 255) b from generate_series(33024, 65535) i"
more = {"EUC_JP": "select '\\x8f' || set_byte(set_byte('\\x0000', 0, i), 1, j) from generate_series(161, 254) i, generate_series(161, 254) j",
        "EUC_TW": "select '\\x8e' || set_byte(set_byte(set_byte('\\x000000', 0, k), 1, i), 2, j) from generate_series(161, 167) k, generate_series(161, 254) i, generate_series(161, 254) j"}
more["EUC_JIS_2004"] = more["EUC_JP"]
for a, b in pairs:
    both(f"all of {a} to {b}", lambda c: c.query(f"select count(*), md5(string_agg(pg_temp.conv(b, '{a}', '{b}'), ',' order by b)) from ({two}{' union all ' + more[a] if a in more else ''}) x".encode()))
    count += 1

# ------------------------------------------------------------- the protocol
samples = {"UTF8": "äж€か", "LATIN1": "äöñ", "LATIN9": "ä€", "WIN1251": "жд", "EUC_JP": "かな漢字", "SJIS": "かな漢字表", "BIG5": "漢字功", "GB18030": "ä漢😀", "GBK": "漢字", "UHC": "한글", "EUC_JIS_2004": "か゚", "WIN1252": "ä€", "SQL_ASCII": "ä"}
python = {"UTF8": "utf8", "LATIN1": "latin1", "LATIN9": "iso8859-15", "WIN1251": "cp1251", "EUC_JP": "euc_jp", "SJIS": "cp932", "BIG5": "big5", "GB18030": "gb18030", "GBK": "gbk", "UHC": "cp949", "EUC_JIS_2004": "euc_jis_2004", "WIN1252": "cp1252", "SQL_ASCII": "utf8"}
for c in clients:
    c.query(b"drop table if exists enc_t; create table enc_t (a int, t text)")
for e, text in samples.items():
    w = text.encode(python[e])
    both(f"{e}: set", lambda c: c.query(b"set client_encoding to '" + e.encode() + b"'"))
    both(f"{e}: query", lambda c: c.query(b"select '" + w + b"' as \"" + w + b"\", convert_to('" + w + b"', 'UTF8'), array['" + w + b"', 'x'], row('" + w + b"', 1), length('" + w + b"')"))
    both(f"{e}: more than the client knows", lambda c: c.query(b"select chr(12354) || chr(228), chr(1078); select 1"))
    both(f"{e}: error", lambda c: c.query(b"select \"" + w + b"\""))
    both(f"{e}: error with what it does not know", lambda c: c.query(b"do $$ begin raise exception '% and %', chr(1078), chr(228); end $$"))
    both(f"{e}: notice", lambda c: c.query(b"do $$ begin raise notice '" + w + b"'; end $$"))
    both(f"{e}: notify", lambda c: c.query(b"listen \"" + w + b"\"; notify \"" + w + b"\", '" + w + b"'; unlisten *"))
    both(f"{e}: wrong bytes", lambda c: c.query(b"select '\xff\xff\x81'"))
    both(f"{e}: then", lambda c: c.query(b"select 1"))
    for r in (0, 1):
        both(f"{e}: parameters, result {r}", lambda c: c.extended(b"select $1::text, $2::varchar, $3::bytea, $4::text[], $5::jsonb, 7, array_to_tsvector(array[$1])", [w, w, b"\xe4\xff", "{" .encode() + w + b",b}", b'{"' + w + b'": 1}'], [0, 1, 1, 0, 0], r))
    both(f"{e}: a name of a statement", lambda c: c.extended(b"select '" + w + b"'", name=b"s" + w))
    both(f"{e}: wrong parameter", lambda c: c.extended(b"select $1::text", [b"\xff\xff\x81"], [0]))
    # (here the error comes after the BindComplete)
    both(f"{e}: wrong parameter, binary", lambda c: [m for m in c.extended(b"select $1::text", [b"\xff\xff\x81"], [1]) if m[0] in b"EZ"])
    both(f"{e}: wrong Parse", lambda c: c.extended(b"select '\xff\xff\x81'"))
    both(f"{e}: row that cannot be sent", lambda c: c.extended(b"select case when i = 3 then chr(12354) || chr(1078) || chr(228) else i::text end from generate_series(1, 5) i"))

    def copy(c, option=b""):
        out = c.query(b"copy enc_t from stdin" + option, b"G", b"Z")
        if out[-1][0] == b"G":
            data = b"1\t" + w + b"\n2\t" + w + b"x\n"
            cut = rnd.randrange(len(data))
            c.send((b"d", data[:cut]), (b"d", data[cut:]), (b"c", b""))
            out += c.until(b"Z")
        return out + c.query(b"copy enc_t to stdout" + option) + c.query(b"select a, convert_to(t, 'UTF8') from enc_t; truncate enc_t")
    both(f"{e}: COPY", copy)
    both(f"{e}: COPY with the encoding as an option", lambda c: copy(c, b" (encoding '" + e.encode() + b"', format csv, delimiter E'\\t')"))

    def copy_wrong(c):
        c.query(b"copy enc_t from stdin", b"G", b"Z")
        c.send((b"d", b"1\tab\n2\t\xff\xff\x81\n3\tc\n"), (b"c", b""))
        return c.until(b"Z")
    if e != "SQL_ASCII":  # (PostgreSQL stores what it is given)
        both(f"{e}: COPY of wrong bytes", copy_wrong)

# ------------------------------------------------------- what clients are told
for q in ["set client_encoding = 'latin1'", "begin; set local client_encoding = 'sjis'", "rollback", "set datestyle = 'german'; select now() is null", "set timezone = 'Asia/Tokyo'", "set timezone = 'Asia/Tokyo'", "set search_path = a, b",
          "set application_name = 'x'", "set intervalstyle = 'iso_8601'", "set default_transaction_read_only = on", "set default_transaction_read_only = off", "begin; set application_name = 'y'; rollback", "set standard_conforming_strings = on",
          "select set_config('client_encoding', 'utf8', false)", "reset all", "set session authorization default", "do $$ begin set datestyle = 'sql'; end $$", "discard all", "set nonsense = 1", "set names 'win1252'; select nothing"]:
    both(q, lambda c: c.query(q.encode()))
both("extended", lambda c: c.extended(b"set timezone = 'UTC'"))
told_first = []
for p in ports:
    c = Client(p, client_encoding="latin-1", DateStyle="german", application_name="ö")
    told_first.append([m for m in c.start if m[0] == b"S" and not m[1].startswith((b"server_version", b"application_name"))])
same("at the start", *[sorted(x) for x in told_first])
for c in clients:
    c.query(b"drop table enc_t")
print(f"{count} groups of conversions and the messages of {len(samples)} encodings:", "ok" if not bad else f"{bad} differences")
sys.exit(bad > 0)
