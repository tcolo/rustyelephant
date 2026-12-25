-- CREATE RULE and what rules make of statements
create table ra(a int primary key, b text default 'dflt', c numeric(6,2), d int generated always as (a * 2) stored);
create table rlog(id serial, op text, old_a int, new_a int, old_b text, new_b text, c numeric, d int);
create rule ra_ins as on insert to ra do also insert into rlog(op, new_a, new_b, c, d) values ('ins', new.a, new.b, new.c, new.d);
create rule ra_upd as on update to ra where old.b is distinct from new.b do also insert into rlog(op, old_a, new_a, old_b, new_b) values ('upd', old.a, new.a, old.b, new.b);
create rule ra_del as on delete to ra do also insert into rlog(op, old_a, old_b) select 'del', old.a, old.b;
insert into ra values (1, 'one', 1.005);
insert into ra(a) values (2), (3);
insert into ra(c, a) select i / 3.0, i from generate_series(10, 12) i;
insert into ra values (20, default, 7) returning *;
update ra set b = b || '!' where a < 10;
update ra set c = 0 where a = 2;
update ra set a = a + 100, b = 'far' from (values (10), (11)) v(x) where ra.a = v.x;
delete from ra where a > 100;
with w as (select 12 as k) delete from ra using w where ra.a = w.k;
select op, old_a, new_a, old_b, new_b, c, d from rlog order by op, coalesce(old_a, new_a), id;
select * from ra order by a;

-- printing
select rulename, definition from pg_rules where tablename in ('ra') order by 1;
select pg_get_ruledef(oid) from pg_rewrite where ev_class = 'ra'::regclass order by rulename;
select pg_get_ruledef(oid, true) from pg_rewrite where ev_class = 'ra'::regclass order by rulename;
select rulename, ev_type, ev_enabled, is_instead from pg_rewrite where ev_class = 'ra'::regclass order by 1;
select relhasrules from pg_class where oid = 'ra'::regclass;
\d ra

-- views
create view rv as select a, b, upper(b) as u from ra;
create rule rv_ins as on insert to rv do instead insert into ra(a, b) values (new.a, coalesce(new.b, new.u, 'none')) returning a, b, upper(b);
create rule rv_upd as on update to rv do instead update ra set b = new.b where a = old.a returning ra.a, ra.b, upper(ra.b);
create rule rv_del as on delete to rv do instead delete from ra where a = old.a returning old.a, old.b, old.u;
insert into rv values (30, null, 'U') returning *, a + 1 as more;
insert into rv(a) values (31), (32) returning u, rv.a;
update rv set b = u || a where a >= 31 returning a, u;
delete from rv where u like 'NONE%' returning *;
select * from rv order by a;
select table_name, is_updatable, is_insertable_into from information_schema.views where table_name = 'rv';
select pg_relation_is_updatable('rv'::regclass, false), pg_relation_is_updatable('ra'::regclass, false);
select pg_get_ruledef(oid) from pg_rewrite where ev_class = 'rv'::regclass order by rulename;

-- instead, conditions, several actions, order
create table rt(x int, y int);
create table rt2(x int, y int, w text);
create rule b_second as on insert to rt where new.x > 10 do instead insert into rt2 values (new.*, 'second');
create rule a_first as on insert to rt do also (insert into rt2 values (new.x, new.y, 'first'); insert into rt2 select x, count(*), 'seen' from rt where x = new.x group by x);
insert into rt values (5, 1), (11, 2);
insert into rt select 6, 7;
select * from rt order by x;
select * from rt2 order by x, w, y;
create rule c_none as on delete to rt where old.x = 5 do instead nothing;
delete from rt;
select * from rt;
create rule d_none as on delete to rt do instead nothing;
delete from rt;
insert into rt values (99, 1) returning *;
delete from rt returning *;
select * from rt;
drop rule d_none on rt;
drop rule c_none on rt;
drop rule if exists c_none on rt;
drop rule c_none on rt;
drop rule if exists c_none on no_such_table;

-- SELECT actions
create table rs(i int);
create rule rs1 as on insert to rs do also select * from rs;
create rule rs2 as on insert to rs do also select new.i as added, count(*) from rs;
insert into rs values (1);
insert into rs values (2);
create rule rs3 as on insert to rs do also values (new.i, 'x'), (0, 'y');
insert into rs values (3);
update rs set i = 7 where i = 0;
drop rule rs1 on rs;
create or replace rule rs2 as on insert to rs do instead select new.i * 2 as twice;
insert into rs values (3);

-- a view that is not updatable, whose WITH query has its name
create recursive view rrec(n) as values (1) union all select n + 1 from rrec where n < 3;
insert into rrec values (1);
delete from rrec;
drop view rrec;

-- subqueries, WITH, joins
create table rq(k int, v int);
create table rq_sum(k int primary key, total int);
insert into rq_sum values (1, 0), (2, 0);
create rule rq_add as on insert to rq do also update rq_sum s set total = s.total + new.v from rq_sum t where s.k = t.k and s.k = new.k;
create rule rq_del as on delete to rq do also delete from rq_sum using generate_series(1, 2) g where rq_sum.k = old.k and g = rq_sum.k and not exists (select 1 from rq r where r.k = old.k and r.v <> old.v);
create rule rq_upd as on update to rq do also with m as (select max(v) as mv from rq) insert into rq_sum select 100 + new.k, m.mv from m where new.v > 5 on conflict (k) do update set total = excluded.total + rq_sum.total;
insert into rq values (1, 5), (2, 6);
insert into rq values (1, 7);
select * from rq_sum order by k;
update rq set v = v + 1;
select * from rq_sum order by k;
delete from rq where k = 2;
select * from rq_sum order by k;
with data(k, v) as (values (1, 50)) insert into rq select * from data;
select * from rq_sum order by k;
select pg_get_ruledef(oid) from pg_rewrite where ev_class = 'rq'::regclass order by rulename;

-- errors
create rule bad as on insert to ra do also insert into rlog(old_a) values (old.a);
create rule bad as on delete to ra do also insert into rlog(old_a) values (new.a);
create rule bad as on select to ra do instead select 1;
create rule bad as on insert to ra do also insert into rlog(nope) values (new.a);
create rule bad as on insert to ra do also insert into rlog(old_a) values (new.nope);
create rule bad as on insert to ra do also insert into rlog(old_a) values (a);
create rule bad as on insert to ra where x = 1 do nothing;
create rule bad as on insert to ra do also insert into rlog(op) values ('x') returning *;
create rule bad as on insert to ra do instead insert into rlog(op) values ('x') returning *;
create rule bad as on insert to ra where new.a = 1 do instead insert into rlog(op) values ('x') returning 1;
create rule bad as on insert to ra do instead (insert into rt values (1, 1) returning 1, 'x', 1.0::numeric(6,2), 2; insert into rt values (1, 1) returning 1, 'x', 1.0::numeric(6,2), 2);
create rule bad as on insert to pg_class do instead nothing;
create rule bad as on insert to nowhere do instead nothing;
create rule ra_ins as on insert to ra do instead nothing;
create rule "_RETURN" as on insert to ra do instead nothing;
create rule "_RETURN" as on select to rv do instead select 1;
create or replace rule "_RETURN" as on select to rv do instead select 1;
create or replace rule "_RETURN" as on select to rv do instead (select a, b, b as u from ra);
create or replace rule "_RETURN" as on select to rv do instead (select a, b, b from ra);
create or replace rule "_RETURN" as on select to rv do also select a, b, lower(b) as u from ra;
create or replace rule "_RETURN" as on select to rv do instead select a, b, lower(b) as u from ra;
select * from rv order by a;
create rule bad as on update to ra do also merge into rlog using ra on true when matched then do nothing;
create rule bad as on insert to ra do also with w as (select new.a) insert into rlog(new_a) select a from w;
create rule bad as on update to ra do also select new.a union select old.a;
insert into ra values (1, 'x') on conflict do nothing;
merge into ra using (values (1)) v(x) on ra.a = v.x when matched then delete;
with x as (insert into ra values (77) returning *) select * from x;
with x as (insert into rv values (78, 'cte') returning *) select * from x;
with x as (delete from rs returning *) insert into rt values (1, 1);
create rule loop1 as on delete to rs do instead delete from rq_sum;
create rule loop2 as on delete to rq_sum do instead delete from rs;
delete from rs;
insert into rs values (1) returning i;

-- ALTER and COMMENT
alter rule ra_ins on ra rename to ra_insert;
alter rule ra_ins on ra rename to x;
alter rule ra_del on ra rename to ra_insert;
alter rule "_RETURN" on rv rename to other;
alter rule ra_del on ra rename to "_RETURN";
comment on rule ra_insert on ra is 'notes';
select obj_description(oid, 'pg_rewrite') from pg_rewrite where rulename = 'ra_insert';
comment on rule nope on ra is 'x';
alter table ra disable rule ra_insert;
select rulename, ev_enabled from pg_rewrite where ev_class = 'ra'::regclass order by 1;
truncate rlog;
insert into ra(a) values (200);
alter table ra enable always rule ra_insert;
insert into ra(a) values (201);
set session_replication_role = replica;
insert into ra(a) values (202);
update ra set b = 'r' where a = 200;
reset session_replication_role;
alter table ra enable replica rule ra_insert;
insert into ra(a) values (203);
alter table ra enable rule ra_insert;
alter table ra enable rule nope;
select op, old_a, new_a from rlog order by new_a, op;
\d ra

-- names that change
alter table rlog rename to rlog2;
alter table rlog2 rename column new_a to na;
alter table ra rename column b to bb;
alter table ra rename to ra2;
insert into ra2(a, bb) values (300, 'after');
update ra2 set bb = 'later' where a = 300;
select op, old_a, na, old_b, new_b from rlog2 where na = 300 order by op;
select definition from pg_rules where tablename = 'ra2' order by rulename;
alter table ra2 drop column c;
alter table rlog2 drop column na;
drop table rlog2;
drop table rlog2 cascade;
select rulename from pg_rules where tablename = 'ra2' order by 1;
create function rf(int) returns int language sql as 'select $1 + 1';
create type rmood as enum ('sad', 'ok');
create rule uses_f as on insert to rs do also select rf(new.i), 'ok'::rmood;
drop function rf(int);
drop type rmood;
drop function rf(int) cascade;
select rulename from pg_rules where tablename = 'rs' order by 1;
create rule uses_c as on delete to ra2 do also insert into rt values (old.a, 1);
alter table rt drop column y;
alter table rt drop column y cascade;
select rulename from pg_rules where tablename = 'ra2' order by 1;

-- privileges: the actions run with those of the relation's owner
create role rule_owner;
create role rule_user;
create table rp(a int);
create table rp_log(a int, who name);
alter table rp owner to rule_owner;
create rule rp1 as on insert to rp do also insert into rp_log values (new.a, current_user);
set role rule_owner;
insert into rp values (1);
reset role;
grant insert on rp_log to rule_owner;
grant insert on rp to rule_user;
set role rule_user;
insert into rp values (2);
insert into rp_log values (2);
create rule rp2 as on insert to rp do instead nothing;
drop rule rp1 on rp;
alter table rp disable rule rp1;
reset role;
select * from rp_log;

-- plans
create table re(a int, b int);
create rule re1 as on insert to re do instead nothing;
explain (costs off) insert into re values (1, 2);
drop table re;
create table re(a int, b int);
create table re2(a int, b int);
create rule re1 as on insert to re do also insert into re2 values (new.b, new.a);
explain (costs off) insert into re values (1, 2);
drop table ra2, rt, rt2, rs, rq, rq_sum, rp, rp_log, re, re2 cascade;
drop role rule_owner;
drop role rule_user;
drop function if exists rf(int);
drop type if exists rmood;
drop view if exists rv;
drop table if exists rlog, rlog2, ra;
