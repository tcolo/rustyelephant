#!/usr/bin/env python3
"""Generated statements, run against a reference PostgreSQL and rustyelephant.

    tests/compat/generated.py KIND [SEED [COUNT [SHOWN]]]

KIND: dt   dates, times and timestamps as people (and typos) write them
      iv   intervals in all styles
      ops  arithmetic, extract(), date_trunc(), time zones, casts
      fmt  to_timestamp() and to_date() with random templates
      jp   jsonpath values and the jsonb_path_* functions
      rg   ranges and multiranges: input, constructors and operators
DateStyle, IntervalStyle and TimeZone change every 40 statements. The ports
are REF_PORT (5433) and OXIDE_PORT (5440); PSQL is the psql to use. The exit
status is 1 if an answer or an error message differs.
"""
import os
import random
import subprocess
import sys
import tempfile

if len(sys.argv) < 2:
    sys.exit(__doc__)
random.seed(int(sys.argv[2]) if len(sys.argv) > 2 else 1)
R=random.choice; ri=random.randint
kind=sys.argv[1]; N=int(sys.argv[3]) if len(sys.argv)>3 else 3000
mon=['jan','Feb','MARCH','apr','May','june','jul','AUG','sept','sep','oct','november','dec']
zones=['UTC','PST','EST','CET','MET DST','America/New_York','Europe/Madrid','+02','-08:00','+0530','-3','+15:59','z','zulu','MSK','LMT','GMT','EST5EDT','+16','Asia/Kolkata','CEST','BST','America/Nowhere','-07:30:15','utc','EDT','PST8PDT','ist','NZST']
def num(a,b,w=None):
    v=ri(a,b); return str(v) if w is None or R([0,1]) else str(v).zfill(w)
def date():
    y=R([num(1,9999),num(1900,2100),num(0,99,2),num(1990,2030)]); m=num(0,13,2) if ri(0,9)==0 else num(1,12,2); d=num(0,32,2) if ri(0,9)==0 else num(1,28,2)
    s=R(['-','/','.',' '])
    return R([f'{y}{s}{m}{s}{d}',f'{m}{s}{d}{s}{y}',f'{d}{s}{m}{s}{y}',f'{d}{s}{R(mon)}{s}{y}',f'{R(mon)} {d}, {y}',f'{R(mon)} {d} {y}',f'{y}-{R(mon)}-{d}',f'{d} {R(mon)} {y}',f'{num(1000,2999)}{num(1,12).zfill(2)}{num(1,28).zfill(2)}',f'{num(0,99,2)}{num(1,12).zfill(2)}{num(1,28).zfill(2)}',f'J{ri(0,5000000)}',f'{num(1900,2100)}.{num(1,366).zfill(3)}',f'{num(1900,2100)}-{num(1,366).zfill(3)}',R(['today','epoch','infinity','-infinity','yesterday','tomorrow','allballs','invalid','now2'])])
def time():
    h=num(0,24,2) if ri(0,9)==0 else num(0,23,2); m=num(0,60,2) if ri(0,9)==0 else num(0,59,2); s=num(0,61,2) if ri(0,9)==0 else num(0,59,2)
    f=R(['','','.'+num(0,9999999),'.5','.'])
    t=R([f'{h}:{m}',f'{h}:{m}:{s}{f}',f'{h.zfill(2)}{m.zfill(2)}{s.zfill(2)}{f}',f'{h.zfill(2)}{m.zfill(2)}',f'{h}:{m}:{s}'])
    return t+R(['','','','',' am',' PM','pm'])
def zone(): return R(['','','',' ',''])+R(zones) if ri(0,2) else ''
def ts():
    sep=R([' ',' ','T',' at ','  ','t'])
    x=date()+sep+time()+zone()+R(['','','','',' BC',' AD'])
    r=ri(0,30)
    if r==0: x=date()
    elif r==1: x=time()+' '+date()
    elif r==2: x=R(['mon','Tuesday','thurs'])+' '+x
    elif r==3 and len(x)>3:
        i=ri(0,len(x)-1); x=x[:i]+R(list('0123456789:-+/. ,abTz'))+x[i+1:]
    return x
units=['year','years','y','yr','month','mons','mon','m','week','w','day','d','days','hour','h','hours','hr','min','minute','mins','sec','s','second','seconds','ms','msec','us','microseconds','decade','century','c','millennium','mil','quarter','qtr','xyz']
def interval():
    r=ri(0,9); n=lambda: R(['','','','-','+'])+R([num(0,100),num(0,100),num(0,5)+'.'+num(0,99999),'.5',num(0,3000000000)])
    if r<5: s=' '.join(n()+R([' ',' ',''])+R(units) for _ in range(ri(1,4)))
    elif r==5: s=R(['','-','+'])+f'{ri(0,300)}-{ri(0,13)} {R(["","-","+"])}{ri(0,400)} {R(["","-","+"])}{ri(0,40)}:{num(0,61,2)}:{num(0,61,2)}'
    elif r==6: s='P'+''.join(R(['',R(['','-'])+R([str(ri(0,50)),str(ri(0,9))+'.5'])+u]) for u in 'YMWD')+R(['','T'+''.join(R(['',R(['','-'])+R([str(ri(0,50)),str(ri(0,9))+'.25'])+u]) for u in 'HMS')])
    elif r==7: s=R([f'P{num(0,3000).zfill(4)}-{num(0,12).zfill(2)}-{num(0,31).zfill(2)}T{num(0,23).zfill(2)}:{num(0,59).zfill(2)}:{num(0,59).zfill(2)}',f'P{ri(0,99999999):08d}T{ri(0,235959):06d}',f'P{ri(0,3000):04d}-{ri(0,12):02d}'])
    elif r==8: s=R(['','-'])+f'{ri(0,30)} {ri(0,30)}:{num(0,59,2)}{R(["",":"+num(0,59,2)+R(["","."+num(0,999999)])])}'
    else: s=R(['infinity','-infinity','@ 1 day ago','','1','1.5','-1:2','1 2','@ 3','1 day infinity'])
    return s+R(['','','','',' ago'])
q=lambda s:"'"+s.replace("'","''")+"'"
out=["\\set VERBOSITY default","set timezone='America/New_York';"]
styles=["set datestyle='ISO, MDY';","set datestyle='Postgres, DMY';","set datestyle='SQL, YMD';","set datestyle='German';","set datestyle='SQL, DMY';","set datestyle='Postgres, MDY';"]
istyles=["set intervalstyle='postgres';","set intervalstyle='postgres_verbose';","set intervalstyle='sql_standard';","set intervalstyle='iso_8601';"]
tzs=["set timezone='America/New_York';","set timezone='Europe/Madrid';","set timezone='UTC';","set timezone='Asia/Kolkata';","set timezone='-3.5';","set timezone='Europe/Moscow';"]
def fmtgen():
    keys=['YYYY','YYY','YY','Y','MM','MON','Month','DD','DDD','D','Day','Dy','HH','HH12','HH24','MI','SS','MS','US','FF3','FF1','SSSS','AM','P.M.','IYYY','IW','ID','IDDD','WW','W','CC','BC','Q','RM','J','TZ','TZH','TZM','TZH:TZM','OF','Y,YYY']
    base=R([['YYYY','MM','DD'],['YYYY','MM','DD','HH24','MI','SS'],['DD','Mon','YYYY'],['IYYY','IW','ID'],['YYYY','DDD'],['HH12','MI','AM'],['CC','YY'],['J']])
    ks=list(base)+[R(keys) for _ in range(ri(0,2))]
    return ks
def val(k):
    k=k.upper()
    return {'YYYY':num(1,9999),'YYY':num(0,999),'YY':num(0,99,2),'Y':num(0,9),'MM':num(0,13,2),'MON':R(mon)[:3],'MONTH':R(['January','May','june','AUGUST','Decem']),'DD':num(0,32,2),'DDD':num(0,367),'D':num(1,7),'DAY':R(['Monday','sunday']),'DY':R(['Mon','fri']),'HH':num(0,13,2),'HH12':num(0,13,2),'HH24':num(0,24,2),'MI':num(0,60,2),'SS':num(0,60,2),'MS':num(0,999),'US':num(0,999999),'FF3':num(0,999),'FF1':num(0,9),'SSSS':num(0,86400),'AM':R(['am','PM']),'P.M.':R(['a.m.','P.M.']),'IYYY':num(1900,2100),'IW':num(0,54,2),'ID':num(0,8),'IDDD':num(0,372),'WW':num(0,54),'W':num(0,6),'CC':num(0,30),'BC':R(['AD','BC']),'Q':num(1,4),'RM':R(['IV','xii','i']),'J':num(0,3000000),'TZ':R(['EST','cet','+03','-0330','MSK']),'TZH':R(['+03','-11']),'TZM':num(0,60,2),'TZH:TZM':R(['+03:30','-11:15']),'OF':R(['+03','-04:30']),'Y,YYY':R(['1,999','2,021'])}[k]
for i in range(N):
    if i%40==0: out+= [R(styles),R(istyles),R(tzs)]
    if kind=='dt':
        t=R(['date','timestamp','timestamptz','timestamptz','time','timetz','timestamp(2)','timestamptz(0)'])
        s=ts() if t[:4]!='time' or 'stamp' in t else R([time()+zone(),time(),ts()])
        if t=='date' and ri(0,1): s=date()
        out.append(f"select {q(s)}::{t} /*{i}*/;")
    elif kind=='iv': out.append(f"select {q(interval())}::interval /*{i}*/;")
    elif kind=='ops':
        a=q(f'{ri(1900,2100)}-{ri(1,12):02d}-{ri(1,28):02d} {ri(0,23):02d}:{ri(0,59):02d}:{ri(0,59):02d}'); b=q(f'{ri(1900,2100)}-{ri(1,12):02d}-{ri(1,28):02d} {ri(0,23):02d}:{ri(0,59):02d}:{ri(0,59):02d}.{ri(0,999999)}')
        iv=q(interval() if ri(0,3)==0 else R(['1 mon','-1 mon','1 year 2 mons -3 days','36 hours','infinity','-infinity','1 day','-40 days 5:06:07.8','100 years','0']))
        f=R(['year','month','day','hour','week','quarter','decade','century','millennium','minute','second','milliseconds','microseconds'])
        g=R(['epoch','year','month','day','hour','week','quarter','decade','century','millennium','minute','second','milliseconds','microseconds','isoyear','dow','isodow','doy','julian','timezone','timezone_h','timezone_minute','foo'])
        T=R(['timestamp','timestamptz','timestamptz','date','timetz','time']); 
        out.append(R([f"select {T} {a} + interval {iv}",f"select {T} {a} - interval {iv}",f"select timestamptz {a} - timestamptz {b}",f"select age(timestamp {a}, timestamp {b})",f"select date_trunc('{f}', timestamptz {b})",f"select date_trunc('{f}', interval {iv})",f"select extract({g} from {T} {b})",f"select extract({g} from interval {iv})",f"select date_part('{g}', {T} {b})",f"select interval {iv} * {R(['2','0.5','-1.7','1e10'])}",f"select interval {iv} / {R(['2','0.3','-7','0'])}",f"select justify_interval({iv}), justify_days({iv}), justify_hours({iv})",f"select {T} {b} at time zone '{R(['UTC','EST','Asia/Tokyo','MSK','+03'])}'",f"select interval {iv} < interval '1 mon', interval {iv} = '30 days'",f"select date_bin(interval {iv}, timestamp {a}, timestamp '2001-01-01')",f"select to_jsonb({T} {b}), {T} {b}::text",f"select ({T} {b})::{R(['time','timetz','date','timestamp','timestamptz','timestamptz(1)','time(3)'])}",f"select make_interval({ri(0,200000)},{ri(0,900)},{ri(0,90)},{ri(0,900)},{ri(0,99)},{ri(0,99)},{ri(0,99)}.5)"])+f" /*{i}*/;")
    elif kind=='fmt':
        ks=fmtgen(); sep=[R(['-',' ','/',':','',' ','"T"',',']) for _ in ks]; 
        f=R(['','','','FX'])+''.join(R(['','','','FM'])+k+s for k,s in zip(ks,sep)); v=''.join(val(k)+(s.strip('"') if ri(0,7) else R(['-',' ','x',''])) for k,s in zip(ks,sep))
        out.append(f"select {R(['to_timestamp','to_date','to_timestamp'])}({q(v)},{q(f)}) /*{i}*/;")
    elif kind=='jp':
        def ex(d):
            r=ri(0,11)
            if d<=0 or r<3: return R(['$','@' if inf[0] else '$','$.a','$.b[*]','$[*]','1','-2','1.5','"x"','"a.b"','null','true','$x','$.c.d','$[last]','$[0 to 1]','$.**','$.**{1}','$.*','lax' if ri(0,40)==0 else '$.a','$."a"','0x1F','1_000','.5','1e3'])
            if r<6: return ex(d-1)+R([' + ',' - ','*',' / ',' % '])+ex(d-1)
            if r<8: return '('+ex(d-1)+')'+R(['','.type()','.size()','.abs()','.double()','.floor()','.ceiling()','.keyvalue()','.string()','.number()','.bigint()','.integer()','.boolean()','.decimal()','.decimal(5,2)','.datetime()','.date()','.time()','.timestamp_tz()','.lower()','.upper()','.ltrim("x")','.replace("a","b")','.split_part(".",1)','[0]','.a','[*]'])
            if r<9: return R(['-','+'])+ex(d-1)
            if r<11:
                inf[0]+=1; p=pr(d-1); inf[0]-=1; return R(['$','$[*]','$.b','$.**'])+' ? ('+p+')'
            return ex(d-1)+R(['.type()','.a','[0]','.*','.size()','.keyvalue().id'])
        def pr(d):
            r=ri(0,9)
            if d<=0 or r<4: return ex(d-1)+R([' == ',' != ',' < ',' >= ',' <> ',' > '])+ex(d-1)
            if r<6: return '('+pr(d-1)+')'+R([' && ',' || '])+'('+pr(d-1)+')'
            if r==6: return '!('+pr(d-1)+')'
            if r==7: return '('+pr(d-1)+') is unknown'
            if r==8: return 'exists('+ex(d-1)+')'
            return ex(d-1)+R([' starts with "x"',' like_regex "^a"',' like_regex "A.B" flag "i"',' starts with $x'])
        inf=[0]; p=R(['','','strict ','lax '])+R([ex,ex,pr])(3)
        docs=['{"a":1,"b":[1,2,"x",null,true,{"c":3}],"c":{"d":"2020-01-02"}}','[1,[2,3],{"a":[4,5]},"abc","12:34:56",-1.50]','"2023-08-15 12:34:56+05:30"','{"a":[{"b":1},{"b":"x y"}],"b":{}}','[]','12.345','null']
        out.append(f"select {q(p)}::jsonpath /*{i}*/;")
        fn=R(['jsonb_path_query','jsonb_path_query_tz','jsonb_path_query_array','jsonb_path_exists','jsonb_path_match','jsonb_path_query_first'])
        out.append(f"select {fn}({q(R(docs))},{q(p)},'{{\"x\":{R(['1','\"x\"','null','[1,2]'])}}}',{R(['true','false','false'])}) /*{i}*/;")
    elif kind=='rg':
        # few values, so that bounds meet
        ty=R(['int4','int4','int8','num','date','ts'])
        def bv():
            n=ri(-2,8)
            if ty in('date','ts'): return R(['infinity','-infinity']) if ri(0,12)==0 else f'2020-01-{n+5:02d}'+('' if ty=='date' or ri(0,2) else ' 12:00')
            return str(n)+(R(['','.0','.50']) if ty=='num' else '')
        def rg():
            if ri(0,14)==0: return R(['empty','Empty',' empty '])
            a=bv() if ri(0,6) else ''; b=bv() if ri(0,6) else ''
            if a and b and ri(0,8) and (float(a)>float(b) if ty not in('date','ts') else a.strip('-')>b.strip('-')): a,b=b,a
            w=lambda s:R([s,s,s,'"'+s+'"',' '+s if s and ty!='text' else s])
            s=R('[[(')+w(a)+','+w(b)+R('))]')
            return s if ri(0,30) else R([s[:-1],s+'x',s.replace(',',''),s[1:],s+',',s+' '])
        def mr():
            s='{'+R([',',', ']).join(rg() for _ in range(R([0,1,2,2,3,4])))+'}'
            return s if ri(0,30) else R([s[:-1],s+'x',s[1:],s.replace('}',',}')])
        L=lambda m:q(mr() if m else rg())+'::'+ty+('multirange' if m else 'range')
        k=ri(0,9)
        if k==0: e=L(ri(0,1))
        elif k<7:
            a,b=ri(0,1),ri(0,1); x,y=L(a),L(b)
            e=R([f"{x} {op} {y}" for op in ['@>','<@','&&','<<','>>','&<','&>','-|-']]*(1 if a==b else 2)+([f"{x} {op} {y}" for op in ['+','-','*','+','-','*','=','<','>=','<>']] if a==b else []))
            if a==b and ri(0,12)==0: e=(f"range_merge({x},{y})" if not a else f"multirange_minus_multi({x},{y})")
            elif not a and not b and ri(0,8)==0: e=f"range_minus_multi({x},{y})"
        elif k==7:
            m=ri(0,1); x=L(m); e=f"{x} @> {q(bv())}::{dict(int4='int4',int8='int8',num='numeric',date='date',ts='timestamp')[ty]}"
        elif k==8:
            m=ri(0,1); x=L(m); e=R([f"lower({x})",f"upper({x})",f"isempty({x})",f"lower_inc({x})",f"upper_inc({x})",f"lower_inf({x})",f"upper_inf({x})",f"{'hash_multirange' if m else 'hash_range'}({x})",f"unnest({x})" if m else f"multirange({x})",f"range_merge({x})" if m else f"{x}::{ty}multirange"])
        else: e=f"{ty}range({R(['null',q(bv())])},{R(['null',q(bv())])},{q(R(['[)','[]','(]','()','[','x']))})"
        out.append(f"select {e} /*{i}*/;")
script=tempfile.NamedTemporaryFile('w',suffix='.sql',delete=False); script.write('\n'.join(out)+'\n'); script.close()
res=[]
for port in (os.environ.get('REF_PORT','5433'),os.environ.get('OXIDE_PORT','5440')):
    p=subprocess.run([os.environ.get('PSQL','psql'),'-X','-a','-A','-t','-h','127.0.0.1','-p',port,'-U','postgres'],stdin=open(script.name),stdout=subprocess.PIPE,stderr=subprocess.STDOUT,text=True).stdout
    blocks={}; cur=None
    for l in p.split('\n'):
        if l.startswith(('select ','set ')): cur=l; blocks[cur]=[] if cur.startswith('select') else []
        elif cur: blocks[cur].append(l)
    res.append(blocks)
bad=[(k,v,res[1].get(k)) for k,v in res[0].items() if k.startswith('select') and v!=res[1].get(k)]
print(kind,'statements',sum(k.startswith('select') for k in res[0]),'errors in ref',sum('ERROR' in ''.join(v) for v in res[0].values()),'different',len(bad))
for k,a,b in bad[:int(sys.argv[4]) if len(sys.argv)>4 else 12]: print(k[:260],'\n   REF',' | '.join(a)[:260],'\n   GOT',' | '.join(b or ['-'])[:260])
os.unlink(script.name)
sys.exit(1 if bad else 0)
