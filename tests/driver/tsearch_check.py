#!/usr/bin/env python3
"""Text search against PostgreSQL: random texts, words of all languages with a
stemmer, queries in every syntax, ranks, headlines, dictionaries of all
templates, and tables that change under GIN and GiST indexes on tsvector and
tsquery columns and expressions.

PostgreSQL has to know the letters of UTF-8, so its database is called u8 and
made with

  create database u8 template template0 encoding 'UTF8'
    locale_provider builtin builtin_locale 'C.UTF-8';

With `race` instead: sessions that change texts while others compare, in one
snapshot, what the indexes find with what is there.

usage: tsearch_check.py PORT_POSTGRESQL PORT_RUSTYELEPHANT SEED [STATEMENTS]
       tsearch_check.py race PORT_RUSTYELEPHANT SEED [SECONDS]"""
import glob
import os
import random
import re
import subprocess
import sys

psql = os.environ.get("PSQL", "psql")
STEMMERS = os.path.join(os.path.dirname(__file__), "../../crates/rustyelephant-snowball/src/snowball/algorithms")
COMMON = """the cat sat on a mat with fat rats and new york is big apple supernovae star foot ball booked rebookings skies sky
running runs ran quickly 12 -3.14 1e-10 5.6.7 foo@bar.com www.example.com http://aew.werc.ewr/?ad=qwe&dw /usr/local/fff
state-of-the-art well-known äpfel-büro O'Neil it's <b>bold</b> &amp; &nbsp; #tag ab_cd Ístanbul ΣΊΣΥΦΟ straße naïve 東京 हिन्दी
<a href=\"x\"> </a> <!-- no --> <script>x<y</script> ftp://a.b/c.d x*y a.b.c:80/z?q=1#f 192.168.1.1 v2.0.1 file.txt ./a/b ../x ~/z user@host 1,234 +7
postgres indexes indices booking unbook footballklubber ashes class""".split()

# (glibc counts the digits of other scripts as letters, as rustyelephant does.
# PostgreSQL's own C.UTF-8, which run_checks.py takes elsewhere, does not)
GLIBC = sys.platform == "linux"
if GLIBC:
    COMMON += ["٣كما", "ab٩", "९७", "１２x"]


class Text:
    def __init__(self, rnd):
        self.rnd = rnd
        self.parts = {}
        for f in sorted(glob.glob(STEMMERS + "/*_stemmer.rs")):
            s = open(f, encoding="utf-8").read()
            ends = [re.sub(r"\\u\{(\w+)\}", lambda m: chr(int(m[1], 16)), w) for w in re.findall(r'(?:Among\(|eq_s(?:_b)?\(&?)"([^"]*)"', s)]
            ends = [w for w in ends if w and "\\" not in w and w.isprintable() and (GLIBC or not re.search("[^\\D0-9]", w))] or ["a"]
            self.parts[os.path.basename(f)[:-11]] = ends
        self.letters = {k: sorted({c for w in v for c in w if c.isalpha()}) or ["a"] for k, v in self.parts.items()}
        self.languages = [l for l in self.parts if l not in ("porter", "dutch_porter", "czech", "persian", "sesotho", "lovins")]

    def word(self, language=None):
        """Letters of the language, and what its stemmer looks for"""
        r = self.rnd
        l = language or r.choice(self.languages)
        w = "".join(r.choice(self.letters[l]) for _ in range(r.randint(0, 7)))
        w += "".join(r.choice(self.parts[l]) for _ in range(r.choice([0, 1, 1, 1, 2, 3])))
        # (lower() knows a Σ at the end of a word and the İ, as the locale
        # PG_UNICODE_FAST does; C.UTF-8 does not)
        if r.random() < 0.1 and not set(w.upper()) & {"Σ", "İ"}:
            w = w.upper() if r.random() < 0.5 else w.capitalize()
        return w.replace("Σ", "σ") or "a"

    def text(self, n=None):
        r = self.rnd
        n = n if n is not None else r.choice([0, 1, 3, 8, 20, 60, 150])
        seps = [" "] * 12 + [", ", ". ", "\n", " - ", "-", "/", ":", "  ", "'", "(", ") ", "<", ">", "&", "@", "_", "\t", "?", "\\"]
        return "".join((r.choice(COMMON) if r.random() < 0.8 else self.word()) + r.choice(seps) for _ in range(n))

    def lexeme(self):
        return self.rnd.choice(["cat", "rat", "fat", "new", "york", "star", "a", "b", "supernova", "foot", "x y", "o'n", "", "ß", "東京", "12"])

    def vector(self):
        r = self.rnd
        out = []
        for _ in range(r.choice([0, 1, 2, 4, 8])):
            w = quoted(self.lexeme() or "z")
            if r.random() < 0.7:
                w += ":" + ",".join(f"{r.choice([r.randint(1, 20), r.randint(1, 20), 16383, 20000])}{r.choice(['', '', 'A', 'b', 'C', 'd', '*'])}" for _ in range(r.randint(1, 4)))
            out.append(w)
        return " ".join(out)

    def query(self, depth=0, words=None):
        r = self.rnd
        k = r.random()
        if depth > 3 or k < 0.35 + 0.1 * depth:
            w = words() if words else quoted(self.lexeme() or "z")
            if r.random() < 0.2:
                w += ":" + r.choice(["*", "A", "ab", "*C", "D", "ABCD"])
            return w
        if k < 0.5 + 0.1 * depth:
            return "!" + self.query(depth + 1, words)
        op = r.choice([" & ", " & ", " | ", " <-> ", f" <{r.randint(0, 4)}> "])
        return "(" + self.query(depth + 1, words) + op + self.query(depth + 1, words) + ")"

    def web(self):
        r = self.rnd
        return "".join(r.choice(["", "", '"', "-", "or ", '-"']) + r.choice(COMMON) + r.choice([" ", " ", '" ', ' "', "  or "]) for _ in range(r.randint(0, 7)))


def quoted(w):
    return "'" + w.replace("\\", "\\\\").replace("'", "''") + "'"


def lit(s):
    return "'" + s.replace("'", "''") + "'"


def functions(t, rnd, n):
    pick = rnd.choice
    out = []
    configs = ["english", "simple", "german", "russian", "french"]
    for _ in range(n):
        k = rnd.random()
        c = pick(configs)
        if k < 0.16:
            l = pick(t.languages)
            words = [t.word(l) for _ in range(12)]
            out.append(f"select w, ts_lexize('{l}_stem', w) from unnest(array[{', '.join(map(lit, words))}]) w;")
        elif k < 0.28:
            out.append(f"select * from ts_parse('default', {lit(t.text())});")
        elif k < 0.32:
            out.append(f"select * from ts_debug('{c}', {lit(t.text(5))});")
        elif k < 0.46:
            out.append(f"select to_tsvector('{c}', {lit(t.text())});")
        elif k < 0.56:
            f = pick(["to_tsquery", "plainto_tsquery", "phraseto_tsquery", "websearch_to_tsquery"])
            q = t.query(words=lambda: pick([quoted(pick(COMMON)), quoted(t.text(2)), pick(["cat", "rats", "the", "new"])])) if f == "to_tsquery" else pick([t.web(), t.text(4)])
            out.append(f"select {f}('{c}', {lit(q)});")
        elif k < 0.72:
            q = pick([lit(t.query(words=lambda: pick(["cat", "rat", "fat", "new", "york", "star", "foot", "run", "booked"]))), lit("cat <-> sat | new & york"), lit("")])
            o = [f"MaxWords={rnd.randint(2, 40)}", f"MinWords={rnd.randint(1, 20)}", f"ShortWord={rnd.randint(0, 5)}", f"MaxFragments={rnd.randint(0, 4)}", "HighlightAll=on", "StartSel=<<, StopSel=>>", "FragmentDelimiter=' | '"]
            o = ", ".join(rnd.sample(o, rnd.randint(0, 5)))
            text = " ".join(pick(COMMON) for _ in range(pick([0, 5, 30, 100, 300])))
            out.append(f"select ts_headline('{pick(['english', 'simple'])}', {lit(text)}, {q}{pick(['::tsquery', '::tsquery', '::tsquery'])}{', ' + lit(o) if o else ''});")
        elif k < 0.8:
            v, q = f"{lit(t.vector())}::tsvector", f"{lit(t.query())}::tsquery"
            w = pick(["", "'{0.1,0.2,0.4,1}', ", "'{0,0.5,0,1}', "])
            m = pick(["", f", {rnd.choice([0, 1, 2, 4, 8, 16, 32, 33, 63])}"])
            out.append(f"select v, q, v @@ q, ts_rank({w}v, q{m}), ts_rank_cd({w}v, q{m}), querytree(q), numnode(q) from (select {v}, {q}) x(v, q);")
        elif k < 0.9:
            a, b, q, p = lit(t.vector()), lit(t.vector()), lit(t.query()), lit(t.query())
            out.append(pick([
                f"select {a}::tsvector || {b}, {a}::tsvector < {b}, strip({a}), length({a}::tsvector), setweight({a}::tsvector, 'B'), setweight({a}::tsvector, 'A', '{{cat,a,b}}');",
                f"select ts_delete({a}, 'cat'), ts_delete({a}, array['a','rat']), ts_filter({a}, '{{a,b}}'), tsvector_to_array({a}), array_to_tsvector(tsvector_to_array({a}));",
                f"select * from unnest({a}::tsvector);",
                f"select {q}::tsquery && {p}, {q}::tsquery || {p}, {q}::tsquery <-> {p}, tsquery_phrase({q}, {p}, 3), !! {q}::tsquery;",
                f"select {q}::tsquery @> {p}, {q}::tsquery <@ {p}, {q}::tsquery < {p}, {q}::tsquery = {p};",
                f"select ts_rewrite({q}, {lit(t.query(3))}, {p});",
                f"select ts_rewrite({q}, 'select t, s from ts_alias order by t::text, s::text');",
                f"select {q}::tsquery, {a}::tsvector;",
            ]))
        elif k < 0.95:
            d = pick(["ispell_d", "hunspell_d", "long_d", "num_d", "syn_d", "thes_d"])
            w = pick(["foot", "ball", "klubber", "book", "booking", "bookings", "rebook", "unbook", "sky", "skies", "footballklubber", "footballyklubber", "postgres", "pgsql", "gogle", "indices", "one", "supernovae", "the", "ex", "stars", "machine"]) + pick(["", "", "", "s", "ings", "klubber", "ball"])
            out.append(f"select ts_lexize('{d}', {lit(w)});")
        else:
            w = " ".join(pick("one two three supernovae star stars crab nebulae of the to tycho booking sn 12 indices postgres foot klubber the booked ticket".split()) for _ in range(rnd.randint(1, 12)))
            c = pick(["thes_c", "ispell_c", "syn_c"])
            out.append(pick([f"select to_tsvector('{c}', {lit(w)});", f"select plainto_tsquery('{c}', {lit(w)});", f"select phraseto_tsquery('{c}', {lit(w)});", f"select ts_headline('{c}', {lit(w)}, plainto_tsquery('{c}', {lit(w[:20])}));"]))
    return out


# (all types of tokens: after a thesaurus' word before a token it is not
# asked about, LexizeExec() keeps tmpRes and uses it later, freed)
SETUP = """
set client_min_messages = warning;
drop text search configuration if exists thes_c, ispell_c, syn_c;
drop text search dictionary if exists ispell_d, hunspell_d, long_d, num_d, syn_d, thes_d;
drop table if exists ts_t, ts_k cascade;
set client_min_messages = notice;
create temp table ts_alias (t tsquery, s tsquery);
insert into ts_alias values ('new & york', 'big & apple | nyc'), ('cat', 'feline'), ('a | b', '!c'), ('fat', '');
create text search dictionary ispell_d (template = ispell, dictfile = ispell_sample, afffile = ispell_sample);
create text search dictionary hunspell_d (template = ispell, dictfile = ispell_sample, afffile = hunspell_sample);
create text search dictionary long_d (template = ispell, dictfile = hunspell_sample_long, afffile = hunspell_sample_long);
create text search dictionary num_d (template = ispell, dictfile = hunspell_sample_num, afffile = hunspell_sample_num, stopwords = english);
create text search dictionary syn_d (template = synonym, synonyms = synonym_sample);
create text search dictionary thes_d (template = thesaurus, dictfile = thesaurus_sample, dictionary = english_stem);
create text search configuration thes_c (copy = english);
alter text search configuration thes_c alter mapping for asciiword, asciihword, hword_asciipart, word, hword, hword_part, hword_numpart, numhword, numword, uint, int, float, sfloat, version, email, host, url, url_path, file with syn_d, thes_d, english_stem;
create text search configuration ispell_c (copy = simple);
alter text search configuration ispell_c alter mapping for asciiword, word with long_d, ispell_d, english_stem;
create text search configuration syn_c (copy = simple);
alter text search configuration syn_c alter mapping for asciiword with syn_d, simple;
"""
END = """
drop text search configuration thes_c, ispell_c, syn_c;
drop text search dictionary ispell_d, hunspell_d, long_d, num_d, syn_d, thes_d;
drop table ts_t, ts_k cascade;
"""


def tables(t, rnd, n):
    pick = rnd.choice
    words = lambda: pick(["cat", "rat", "fat", "new", "york", "star", "foot", "run", "book", "big", "appl", "12", "ß"])
    text = lambda: "null" if rnd.random() < 0.04 else lit(" ".join(pick(COMMON[:30] + ["ß", "12"]) for _ in range(pick([0, 1, 3, 6, 12, 40, 400 if rnd.random() < 0.1 else 9]))))
    query = lambda: "null" if rnd.random() < 0.04 else lit(t.query(1, words)) + "::tsquery"
    out = [
        "create table ts_t (id int primary key, body text, v tsvector, q tsquery, n int);",
        "create table ts_k (id text, x int, body text, v tsvector generated always as (to_tsvector('english', body)) stored, q tsquery, n int, primary key (x, id));",
        "create trigger ts_t_v before insert or update on ts_t for each row execute function tsvector_update_trigger(v, 'pg_catalog.english', body);",
    ]
    made = {"ts_t": [], "ts_k": []}
    count = [0]

    def row(tb, i):
        q, b = query(), text()
        return f"insert into ts_t values ({i}, {b}, null, {q}, {i % 9})" if tb == "ts_t" else f"insert into ts_k (id, x, body, q, n) values ('k{i}', {i % 5}, {b}, {q}, {i % 9})"

    def index(tb):
        count[0] += 1
        name = f"{tb}_i{count[0]}"
        made[tb].append(name)
        return f"create index {name} on {tb} using " + pick([
            "gin (v)", "gin (v)", "gin (v, to_tsvector('simple', body))", "gin (to_tsvector('simple', body))", "gist (v)", "gist (v)", "gist (q)", "gist (q, v)",
            "gist (v tsvector_ops (siglen = 32))", "gist (to_tsvector('german', body), v) where n > 3", "gin (v) where n < 6",
        ]) + ";"

    def where(tb):
        return pick([
            lambda: f"v @@ {query()}", lambda: f"v @@ {query()}", lambda: f"v @@ {query()}", lambda: f"{query()} @@ v",
            lambda: f"to_tsvector('simple', body) @@ {query()}", lambda: f"to_tsvector('german', body) @@ {query()}",
            lambda: f"v @@ to_tsquery('english', {lit(words() + pick([':*', '', ' & ' + words(), ' | ' + words() + ':*']))})",
            lambda: f"v @@ any (array[{query()}, {query()}])",
            lambda: f"q @> {query()}", lambda: f"q <@ {query()}", lambda: f"{query()} @> q", lambda: "v is null", lambda: f"n > {rnd.randint(0, 8)}",
        ])()

    for tb in made:
        out += [row(tb, i) + ";" for i in range(120)] + [index(tb), index(tb)]
    deep = 0
    for _ in range(n):
        tb = pick(list(made))
        i = rnd.randint(0, 150)
        key = f"id = 'k{i}'" if tb == "ts_k" else f"id = {i}"
        cond = lambda: key if rnd.random() < 0.7 else where(tb)
        k = rnd.random()
        if k < 0.6:
            w = " and ".join(where(tb) for _ in range(pick([1, 1, 1, 2, 3])))
            out += [f"set enable_seqscan = {pick(['off', 'off', 'on'])};", f"set enable_bitmapscan = {pick(['off', 'on'])};", f"select count(*), md5(string_agg(id::text, ',' order by id::text)) from {tb} where {w};"]
        elif k < 0.64:
            out += [f"set enable_seqscan = {pick(['off', 'on'])};", f"select y.n, count(x.id) from {pick(list(made))} y join {tb} x on {pick(['x.v @@ y.q', 'x.q @> y.q', 'x.v @@ y.q and x.q <@ y.q'])} where y.n < 3 group by 1 order by 1;"]
        elif k < 0.74:
            out.append(f"update {tb} set {pick([f'body = {text()}', f'q = {query()}', 'n = n + 1'])} where {cond()};")
        elif k < 0.79:
            out.append(f"delete from {tb} where {cond()};")
        elif k < 0.86:
            out.append(row(tb, i) + " on conflict do nothing" + ";")
        elif k < 0.89:
            out.append(index(tb) if len(made[tb]) < 6 else f"drop index if exists {made[tb].pop(rnd.randrange(len(made[tb])))};")
        elif k < 0.95:
            if not deep:
                out += ["begin;", "savepoint s;"]
                deep = 1
            else:
                out.append(pick(["rollback;", "commit;", "rollback to s;", "savepoint s;"]))
                deep = 0 if out[-1] in ("rollback;", "commit;") else 1
        elif not deep:
            out.append(pick([f"vacuum {tb};", f"reindex table {tb};", f"analyze {tb};", f"select * from ts_stat('select v from {tb}') order by ndoc desc, nentry desc, word limit 20;", f"select * from ts_stat('select v from {tb}', 'ab');"]).replace(", 'ab');", ", 'ab') order by word;"))
    return out + ["commit;"] + [f"select id, body, v, q, n from {tb} order by id::text;" for tb in made]


def differ():
    real, ours, seed = sys.argv[1:4]
    count = int(sys.argv[4]) if len(sys.argv) > 4 else 400
    rnd = random.Random(seed)
    t = Text(rnd)
    sql = [SETUP] + functions(t, rnd, count) + tables(t, rnd, count) + [END]
    path = f"/tmp/tsearch_check_{seed}"
    open(path + ".sql", "w").write("\n".join(sql) + "\n")
    for port, name, db in ((real, "real", "u8"), (ours, "ours", "postgres")):
        subprocess.run(["bash", "-c", f"{psql} -X -a -h 127.0.0.1 -p {port} -U postgres {db} < {path}.sql > {path}.{name} 2>&1"])
    a, b = (open(f"{path}.{n}", encoding="utf-8", errors="replace").read() for n in ("real", "ours"))
    # (where in the query a notice is about is not said here)
    a = re.sub(r"(NOTICE:.*\n)LINE \d+: .*\n *\^\n", r"\1", a)
    if a == b:
        print(f"seed {seed}: the same, {len(sql)} statements, {a.count('ERROR:')} errors")
        return 0
    open(path + ".real", "w").write(a)
    print(f"seed {seed}: DIFFERENT, see diff {path}.real {path}.ours")
    return 1


def race():
    import threading
    import time

    import psycopg

    port, seed = sys.argv[2:4]
    seconds = float(sys.argv[4]) if len(sys.argv) > 4 else 20
    words = "cat rat star york apple foot ball book ticket sky".split()
    connect = lambda: psycopg.connect(host="127.0.0.1", port=port, user="postgres", dbname="postgres", autocommit=True)
    with connect() as c:
        c.execute("drop table if exists ts_r")
        c.execute("create table ts_r (id int primary key, body text, v tsvector generated always as (to_tsvector('english', body)) stored)")
        c.execute("insert into ts_r select g, %s::text || ' ' || (g %% 50) || ' ' || (array['cats','rats','stars'])[1 + g %% 3] from generate_series(1, 1500) g", ("book",))
        c.execute("create index ts_r_gin on ts_r using gin (v)")
        c.execute("create index ts_r_gist on ts_r using gist (to_tsvector('simple', body))")
    stop = time.time() + seconds
    done, failed, wrong = [0, 0], [0], []

    def write(n):
        r = random.Random(f"{seed}w{n}")
        with connect() as c:
            while time.time() < stop:
                try:
                    with c.transaction():
                        for _ in range(r.randint(1, 4)):
                            i, body = r.randint(1, 1700), " ".join(r.choices(words, k=r.randint(0, 6))) + f" {r.randint(0, 49)}"
                            k = r.random()
                            if k < 0.7:
                                c.execute("update ts_r set body = %s where id = %s", (body, i))
                            elif k < 0.85:
                                c.execute("delete from ts_r where id = %s", (i,))
                            else:
                                c.execute("insert into ts_r values (%s, %s) on conflict (id) do update set body = excluded.body", (i, body))
                        if r.random() < 0.2:
                            raise psycopg.Rollback()
                    done[0] += 1
                except (psycopg.errors.SerializationFailure, psycopg.errors.DeadlockDetected):
                    failed[0] += 1

    def read(n):
        r = random.Random(f"{seed}r{n}")
        with connect() as c:
            while time.time() < stop:
                v = r.choice(["v", "to_tsvector('simple', body)"])
                w = f"{v} @@ '{r.choice(words)}{r.choice(['', ':*', ' & ' + r.choice(words), ' & !' + r.choice(words), ' <-> ' + r.choice(words), ' | ' + str(r.randint(0, 49))])}'"
                with c.transaction():
                    c.execute("set transaction isolation level repeatable read")
                    c.execute("set local enable_seqscan = off")
                    a = c.execute(f"select id, body, v::text from ts_r where {w} order by id").fetchall()
                    c.execute("set local enable_seqscan = on")
                    c.execute("set local enable_bitmapscan = off")
                    c.execute("set local enable_indexscan = off")
                    b = c.execute(f"select id, body, v::text from ts_r where {w} order by id").fetchall()
                if a != b:
                    wrong.append((w, len(a), len(b)))
                done[1] += 1

    threads = [threading.Thread(target=f, args=(n,)) for f in (write, read) for n in range(4)]
    [t.start() for t in threads]
    [t.join() for t in threads]
    print(f"race {seed}: {done[0]} transactions ({failed[0]} failed), {done[1]} comparisons, {len(wrong)} wrong {wrong[:3]}")
    return bool(wrong) or not done[0] or not done[1]


sys.exit(race() if sys.argv[1] == "race" else differ())
