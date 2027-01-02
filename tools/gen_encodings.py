#!/usr/bin/env python3
"""Pack the maps of PostgreSQL 19 between UTF-8 and other encodings
(src/backend/utils/mb/Unicode/*.map, and the tables of conversion_procs for
pairs of one-byte encodings) into one file, which encoding.rs reads.

A C program made of the maps themselves prints them, so gcc is needed.

usage: python3 -I tools/gen_encodings.py POSTGRES_SOURCE crates/rustyelephant-core/src/pgcat/encodings.bin
"""
import os
import re
import subprocess
import sys
import tempfile

SRC, OUT = sys.argv[1:3]
MB = f"{SRC}/src/backend/utils/mb"


def dump():
    """The maps as lines: "# name", "code utf8"; "@ name", "code utf8 utf8" """
    src = """#include <stdint.h>
#include <stdio.h>
#include <stddef.h>
typedef uint8_t uint8; typedef uint16_t uint16; typedef uint32_t uint32;
"""
    h = open(f"{SRC}/src/include/mb/pg_wchar.h").read()
    last = "} pg_local_to_utf_combined;"
    src += h[h.index("typedef struct\n{\n\t/*\n\t * Array containing all"):h.index(last) + len(last)] + "\n"
    c = open(f"{MB}/conv.c").read()
    i = c.index("static inline uint32\npg_mb_radix_conv")
    src += c[i:c.index("\n}\n", i) + 3]
    trees, comb = [], []
    for m in sorted(f[:-4] for f in os.listdir(f"{MB}/Unicode") if f.endswith(".map")):
        t = open(f"{MB}/Unicode/{m}.map").read()
        src += t + "\n"
        trees += [(m, n) for n in re.findall(r"const pg_mb_radix_tree (\w+)", t)]
        comb += [(m, ty, n) for ty, n in re.findall(r"const (pg_\w+_combined) (\w+)", t)]
    src += "#define GO(v, lo, hi) for (int v = lo; v <= hi; v++)\nint main(void) {\n"
    for m, n in trees:
        src += f'''{{ const pg_mb_radix_tree *t = &{n}; uint32 v; printf("# {m}\\n");
GO(a, 0x80, 255) if ((v = pg_mb_radix_conv(t, 1, 0, 0, 0, a))) printf("%x %x\\n", a, v);
if (t->b2root) GO(a, t->b2_1_lower, t->b2_1_upper) GO(b, t->b2_2_lower, t->b2_2_upper) if ((v = pg_mb_radix_conv(t, 2, 0, 0, a, b))) printf("%x %x\\n", a << 8 | b, v);
if (t->b3root) GO(a, t->b3_1_lower, t->b3_1_upper) GO(b, t->b3_2_lower, t->b3_2_upper) GO(c, t->b3_3_lower, t->b3_3_upper) if ((v = pg_mb_radix_conv(t, 3, 0, a, b, c))) printf("%x %x\\n", a << 16 | b << 8 | c, v);
if (t->b4root) GO(z, t->b4_1_lower, t->b4_1_upper) GO(a, t->b4_2_lower, t->b4_2_upper) GO(b, t->b4_3_lower, t->b4_3_upper) GO(c, t->b4_4_lower, t->b4_4_upper) if ((v = pg_mb_radix_conv(t, 4, z, a, b, c))) printf("%x %x\\n", (uint32) z << 24 | a << 16 | b << 8 | c, v);
}}\n'''
    for m, ty, n in comb:
        f = ("utf1", "utf2", "code") if "utf_to" in ty else ("code", "utf1", "utf2")
        src += f'printf("@ {m}\\n"); for (size_t i = 0; i < sizeof({n}) / sizeof({n}[0]); i++) printf("%x %x %x\\n", ' + ", ".join(f"{n}[i].{x}" for x in f) + ");\n"
    src += "return 0; }\n"
    with tempfile.TemporaryDirectory() as d:
        open(f"{d}/d.c", "w").write(src)
        subprocess.run(["gcc", "-O1", "-w", "-o", f"{d}/d", f"{d}/d.c"], check=True)
        return subprocess.run([f"{d}/d"], check=True, capture_output=True, text=True).stdout.splitlines()


def direct():
    """local2local(): from, to, and the 128 upper bytes"""
    out = []
    for f in ["cyrillic/cyrillic.c", "latin2_and_win1250/latin2_and_win1250.c"]:
        t = open(f"{MB}/conversion_procs/{f}").read()
        tables = {n: [int(x, 16) for x in re.findall(r"0x[0-9A-Fa-f]+", b)] for n, b in re.findall(r"static const unsigned char (\w+)\[\] = \{(.*?)\};", t, re.S)}
        for a, b, n in re.findall(r"local2local\(src, dest, len, PG_(\w+), PG_(\w+),\s*(\w+), noError\)", t):
            assert len(tables[n]) == 128, n
            out.append((a, b, tables[n]))
    return out


def asian():
    """Pairs of encodings of Japan and Taiwan that are converted by functions:
    the result for every character, by these functions themselves"""
    src = """#include <stdio.h>
#include <setjmp.h>
#include <string.h>
#include <stdbool.h>
#include <stdint.h>
static jmp_buf out; static int why;
#define IS_HIGHBIT_SET(c) ((c) & 0x80)
#define report_invalid_encoding(...) (why = 1, longjmp(out, 1))
#define report_untranslatable_char(...) (why = 2, longjmp(out, 1))
#define pg_encoding_verifymbchar(e, s, len) (len)
"""
    h = open(f"{SRC}/src/include/mb/pg_wchar.h").read()
    src += "\n".join(re.findall(r"#define (?:SS2|SS3|LC_CNS11643_\d)\s.*", h)) + "\n"
    procs = f"{MB}/conversion_procs"
    read = lambda f: open(f"{procs}/{f}").read()
    src += re.sub(r"#include.*", "", read("euc_tw_and_big5/big5.c")) + "\n"
    jobs = [("EUC_JP", "SJIS", "euc_jp2sjis"), ("SJIS", "EUC_JP", "sjis2euc_jp"), ("EUC_TW", "BIG5", "euc_tw2big5"), ("BIG5", "EUC_TW", "big52euc_tw"),
            ("EUC_JIS_2004", "SHIFT_JIS_2004", "euc_jis_20042shift_jis_2004"), ("SHIFT_JIS_2004", "EUC_JIS_2004", "shift_jis_20042euc_jis_2004")]
    for f in ["euc_jp_and_sjis/euc_jp_and_sjis.c", "euc_tw_and_big5/euc_tw_and_big5.c", "euc2004_sjis2004/euc2004_sjis2004.c"]:
        t = read(f).replace('#include "sjis.map"', read("euc_jp_and_sjis/sjis.map"))
        t = re.sub(r"#include.*|PG_MODULE_MAGIC_EXT\([^;]*\);|PG_FUNCTION_INFO_V1.*", "", t)
        src += re.sub(r"\nDatum\n\w+\(PG_FUNCTION_ARGS\)\n\{.*?\n\}\n", "\n", t, flags=re.S)
    src += """
typedef int (*conv)(const unsigned char *, unsigned char *, int, bool);
int main(void) {
    conv f[] = {""" + ", ".join(j[2] for j in jobs) + """};
    int n; char hex[20];
    while (scanf("%d %19s", &n, hex) == 2) {
        unsigned char in[9] = {0}, res[64] = {0}; int len = strlen(hex) / 2;
        for (int i = 0; i < len; i++) { unsigned v; sscanf(hex + 2 * i, "%2x", &v); in[i] = v; }
        why = 0;
        if (!setjmp(out)) f[n](in, res, len, false);
        printf("%d ", why);
        if (!why) for (int i = 0; res[i]; i++) printf("%02x", res[i]);
        printf("\\n");
    }
}
"""
    euc = range(0xa1, 0xff)
    lead = [*range(0x81, 0xa0), *range(0xe0, 0xfd)]
    sjis = [bytes([c]) for c in range(0xa1, 0xe0)] + [bytes([a, b]) for a in lead for b in range(0x40, 0xfd) if b != 0x7f]
    eucs = [bytes([0x8e, c]) for c in range(0xa1, 0xe0)] + [bytes([0x8f, a, b]) for a in euc for b in euc] + [bytes([a, b]) for a in euc for b in euc]
    tw = [bytes([0x8e, p, a, b]) for p in range(0xa1, 0xa8) for a in euc for b in euc] + [bytes([a, b]) for a in range(0x80, 0x100) if a not in (0x8e, 0x8f) for b in euc]
    big5 = [bytes([a, b]) for a in range(0x80, 0x100) for b in range(1, 0x100) if (a, b) != (0x8d, 0x20)]
    chars = [eucs, sjis, tw, big5, eucs, sjis]
    with tempfile.TemporaryDirectory() as d:
        open(f"{d}/d.c", "w").write(src)
        subprocess.run(["gcc", "-O1", "-w", "-o", f"{d}/d", f"{d}/d.c"], check=True)
        lines = subprocess.run([f"{d}/d"], check=True, input="".join(f"{i} {c.hex()}\n" for i, l in enumerate(chars) for c in l), capture_output=True, text=True).stdout.splitlines()
    lines = iter(lines)
    out = []
    for (a, b, _), l in zip(jobs, chars):
        res = {int.from_bytes(c, "big"): next(lines).split(" ") for c in l}
        errors = {w for w, _ in res.values() if w != "0"}
        good = {c: int(v, 16) for c, (w, v) in res.items() if w == "0"}
        # what stands for all that there is not
        often = max(set(good.values()), key=list(good.values()).count)
        alt = often if list(good.values()).count(often) > 100 else 0
        assert len(errors) + (alt != 0) <= 1, (a, b, errors, alt)
        out.append((a, b, alt or int(min(errors, default="1")), sorted((c, v) for c, v in good.items() if v != alt)))
    return out


dump = dump()
def cp(u):
    # a code point from the word of its UTF-8 bytes
    b=[x for x in u.to_bytes(4,'big') if x]; return ord(bytes(b).decode())
maps={};comb={}
cur=None
for l in dump:
    p=l.split()
    if p[0]=='#': cur=maps.setdefault(p[1],{})
    elif p[0]=='@': cur=comb.setdefault(p[1],[])
    elif isinstance(cur,dict): cur[int(p[0],16)]=int(p[1],16)
    else: cur.append([int(x,16) for x in p])
enc={'LATIN2':9,'LATIN3':10,'LATIN4':11,'LATIN5':12,'LATIN6':13,'LATIN7':14,'LATIN8':15,'LATIN9':16,'LATIN10':17,'WIN1256':18,'WIN1258':19,'WIN866':20,'WIN874':21,'KOI8R':22,'WIN1251':23,'WIN1252':24,'ISO_8859_5':25,'ISO_8859_6':26,'ISO_8859_7':27,'ISO_8859_8':28,'WIN1250':29,'WIN1253':30,'WIN1254':31,'WIN1255':32,'WIN1257':33,'KOI8U':34,
'EUC_JP':1,'EUC_CN':2,'EUC_KR':3,'EUC_TW':4,'EUC_JIS_2004':5,'SJIS':35,'BIG5':36,'GBK':37,'UHC':38,'GB18030':39,'JOHAB':40,'SHIFT_JIS_2004':41}
file={'LATIN2':'iso8859_2','LATIN3':'iso8859_3','LATIN4':'iso8859_4','LATIN5':'iso8859_9','LATIN6':'iso8859_10','LATIN7':'iso8859_13','LATIN8':'iso8859_14','LATIN9':'iso8859_15','LATIN10':'iso8859_16'}
base={'EUC_KR':'UHC','EUC_CN':'GBK','GBK':'GB18030'}
order=['GB18030','GBK','EUC_CN','UHC','EUC_KR']; order+=[e for e in enc if e not in order]
def var(o,n):
    while n>127: o.append(n&127|128); n>>=7
    o.append(n)
def zz(n): return n*2 if n>=0 else -n*2-1
def runs(o,pairs):
    """pairs sorted (a,b): a+1->b+1 runs"""
    r=[]
    for a,b in pairs:
        if r and r[-1][0]+r[-1][2]==a and r[-1][1]+r[-1][2]==b: r[-1][2]+=1
        else: r.append([a,b,1])
    var(o,len(r)); pa=pb=0
    for a,b,n in r:
        # the lowest bit: is it longer than one?
        var(o,(a-pa)*2+(n>1)); var(o,zz(b-pb))
        if n>1: var(o,n-2)
        pa,pb=a+n,b+n
fwd={};out=bytearray()
for e in order:
    f=file.get(e,e.lower().replace('iso_','iso'))
    fw={c:cp(u) for c,u in maps[f+'_to_utf8'].items()}
    rv={cp(u):c for u,c in maps['utf8_to_'+f].items()}
    fwd[e]=fw; o=bytearray()
    b=fwd[base[e]] if e in base else {}
    o.append(enc[e]); o.append(enc[base[e]] if e in base else 255)
    gone=sorted(c for c in b if c not in fw)
    # ranges of the base that are not there
    rg=[]
    allb=sorted(b); 
    i=0
    for c in allb:
        if c not in fw:
            if rg and rg[-1][2]==i-1: rg[-1][1]=c; rg[-1][2]=i
            else: rg.append([c,c,i])
        i+=1
    var(o,len(rg)); p=0
    for a,z,_ in rg: var(o,a-p); var(o,z-a); p=z
    runs(o,sorted((c,v) for c,v in fw.items() if b.get(c)!=v))
    inv={}
    for c in sorted(fw,reverse=True): inv[fw[c]]=c   # the lowest code
    drop=sorted(v for v in inv if v not in rv); add=sorted((v,c) for v,c in rv.items() if inv.get(v)!=c)
    runs(o,[(v,v) for v in drop]); runs(o,add)
    cb=comb.get(f+'_to_utf8',[])
    var(o,len(cb))
    assert sorted((a,b_,c) for c,a,b_ in cb)==sorted((a,b_,c) for a,b_,c in comb.get('utf8_to_'+f,[])),e
    for c,a,b_ in cb: var(o,c);var(o,cp(a));var(o,cp(b_))
    out+=len(o).to_bytes(4,'little')+o
pairs = direct()
head = bytearray([len(pairs)])
for a, b, t in pairs:
    head += bytes([enc[a], enc[b]] + t)
tail = bytearray()
for a, b, missing, t in asian():
    o = bytearray([enc[a], enc[b]])
    var(o, missing)
    runs(o, t)
    tail += len(o).to_bytes(4, "little") + o
open(OUT, "wb").write(head + len(tail).to_bytes(4, "little") + tail + out)
