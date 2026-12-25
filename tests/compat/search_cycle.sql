-- SEARCH and CYCLE of WITH RECURSIVE
create table g (f int, t int, label text);
insert into g values (1, 2, 'a'), (1, 3, 'b'), (2, 3, 'c'), (1, 4, 'd'), (4, 5, 'e'), (3, 1, 'back');
create table tree (id int, parent int, name text);
insert into tree values (1, null, 'root'), (2, 1, 'left'), (3, 1, 'right'), (4, 2, 'x'), (5, 2, 'y'), (6, 3, 'z');

with recursive r (id, name) as (select id, name from tree where parent is null union all select t.id, t.name from tree t join r on t.parent = r.id) search depth first by id set ord select * from r order by ord;
with recursive r (id, name) as (select id, name from tree where parent is null union all select t.id, t.name from tree t join r on t.parent = r.id) search breadth first by id set ord select * from r order by ord;
with recursive r as (select id, name from tree where parent is null union select t.id, t.name from tree t join r on t.parent = r.id) search depth first by name, id set ord select name from r order by ord;
with recursive r as (select id, name from tree where parent is null union select t.id, t.name from tree t, r where t.parent = r.id) search breadth first by name, id set "The Order" select name, "The Order" from r order by 2;
with recursive r as (select f, t from g where f = 1 union all select g.f, g.t from g join r on g.f = r.t) cycle f, t set done using path select * from r order by path;
with recursive r as (select f, t from g where f = 1 union all select g.f, g.t from g join r on g.f = r.t) cycle t set done to 'Y' default 'N' using path select * from r order by path;
with recursive r as (select f, t from g where f = 1 union select g.f, g.t from g join r on g.f = r.t) cycle f, t set done to 1 default 2.5 using path select * from r order by path;
with recursive r as (select f, t from g where f = 1 union select g.f, g.t from g join r on g.f = r.t) cycle f, t set done to date '2020-01-02' default '2020-01-01' using path select f, t, done from r order by path;
with recursive r as (select f, t from g where f = 1 union distinct select g.f, g.t from g join r x on g.f = x.t) search depth first by f, t set seq cycle f, t set done using path select * from r order by seq;
with recursive r as (select f, t from g where f = 1 union all select g.f, g.t from g join r x on g.f = x.t) search breadth first by f, t set seq cycle f, t set done using path select f, t, seq, done, path from r order by seq, path;
with recursive r as (select f, t from g where f = 1 union all select g.f, g.t from g join r on g.f = r.t where not r.done) cycle f, t set done using path select * from r order by path;
with recursive r as (select f, t, 1 as n from g where f = 1 union all select g.f, g.t, cardinality(r.path) from g join r on g.f = r.t) cycle f, t set done using path select f, t, n from r order by path;
with recursive r as (select f, t from g where f = 1 union all select g.f, g.t from g left join r on g.f = r.t where r.f is not null) cycle f set done using path select count(*) from r;

-- the columns are not in every *
with recursive r as (select f, t from g where f = 1 union all select g.f, g.t from g join r on g.f = r.t) cycle f, t set done using path select * from (select * from r) s order by 1, 2 limit 3;
with recursive r as (select f, t from g where f = 1 union all select g.f, g.t from g join r on g.f = r.t) cycle f, t set done using path, s as (select * from r) select * from s order by 1, 2 limit 3;
with recursive r as (select f, t from g where f = 1 union all select (select r.f), g.t from g join r on g.f = r.t) cycle f, t set done using path select r.*, x.done from r, r x where r.path = x.path order by r.path limit 2;
with recursive r (a) as (select f, t from g where f = 1 union all select g.f, g.t from g join r on g.f = r.t) cycle a, t set done using path select a, t, done from r order by path;
with recursive r as (select f, t from g where f = 1 union all select g.f, g.t from g join r on g.f = r.t) cycle f, t set done using path select done, count(*) from r group by done order by 1;
select x.f, (with recursive r as (select x.t as n union all select g.t from g join r on g.f = r.n) cycle n set done using path select string_agg(n::text, ',' order by path) from r) as reach from g x order by 1, 2;

-- views
create view v1 as with recursive r (id, name) as (select id, name from tree where parent is null union all select t.id, t.name from tree t join r on t.parent = r.id) search depth first by id set ord select name from r order by ord;
create view v2 as with recursive r as (select f, t from g where f = 1 union all select g.f, g.t from g join r on g.f = r.t) search breadth first by f, t set seq cycle f, t set done to 'Y' default 'N' using path select f, t, done from r;
create view v3 as with recursive r as (select f, t from g where f = 1 union all select g.f, g.t from g join r on g.f = r.t) cycle f, t set "is Cycle" using "Path" select f, t, "is Cycle" from r where cardinality("Path") > 1;
create view v4 as with recursive r as (select f from g union select f + 1 from r where f < 9) search depth first by f set s cycle f set c to 5 default 7 using p select * from r;
create view v5 as with recursive r as (select f from g union select f + 1 from r where f < 9) cycle f set c to 5 default 7.5 using p select f, c from r;
select relname, pg_get_viewdef(oid), pg_get_viewdef(oid, true) from pg_class where relname ~ '^v[0-9]$' order by 1;
select * from v1; select * from v2 order by 1, 2, 3; select * from v3 order by 1, 2, 3; select * from v5 order by 1, 2;
alter table g rename column f to source;
alter table tree rename column name to title;
alter table g add column f int;
select * from v1; select * from v2 order by 1, 2, 3; select pg_get_viewdef('v1'::regclass), pg_get_viewdef('v2'::regclass);
alter table g drop column f; alter table g rename column source to f; alter table tree rename column title to name;

-- errors
with r as (select 1 as a) search depth first by a set s select * from r;
with recursive r as (select 1 as a) search depth first by a set s select * from r;
with recursive r as (select 1 as a union all select 2) cycle a set s using p select * from r;
with recursive r as (select 1 as a union all select 2 union all select a + 1 from r where a < 3) search depth first by a set s select * from r;
with recursive r as (select 1 as a union all (select 2 union all select a + 1 from r where a < 3)) search depth first by a set s select * from r;
with recursive r as (select 1 as a union all select a + 1 from r where a < 3) search depth first by b set s select * from r;
with recursive r as (select 1 as a union all select a + 1 from r where a < 3) search depth first by a, a set s select * from r;
with recursive r as (select 1 as a union all select a + 1 from r) search depth first by a set a select * from r;
with recursive r as (select 1 as a union all select a + 1 from r where a < 3) cycle b set c using p select * from r;
with recursive r as (select 1 as a union all select a + 1 from r where a < 3) cycle a, a set c using p select * from r;
with recursive r as (select 1 as a union all select a + 1 from r) cycle a set a using p select * from r;
with recursive r as (select 1 as a union all select a + 1 from r) cycle a set c using a select * from r;
with recursive r as (select 1 as a union all select a + 1 from r where a < 3) cycle a set c using c select * from r;
with recursive r as (select 1 as a union all select a + 1 from r where a < 3) search depth first by a set c cycle a set c using p select * from r;
with recursive r as (select 1 as a union all select a + 1 from r where a < 3) search depth first by a set p cycle a set c using p select * from r;
with recursive r as (select 1 as a union all select a + 1 from r where a < 3) cycle a set c to 1 default 'x' using p select * from r;
with recursive r as (select 1 as a union all select a + 1 from r where a < 3) cycle a set c to 1 default true using p select * from r;
with recursive r as (select 1 as a union all select a + 1 from r where a < 3) cycle a set c to json '{}' default json '{}' using p select * from r;
with recursive r as (select 1 as a union all select a + 1 from r where a < 3) cycle a set c to 1 + 1 default 3 using p select * from r;
with recursive r as (select 1 as a union all select a + 1 from r where a < 3) cycle a set c to 1 using p select * from r;
with recursive r as (select 1 as a union all select a + 1 from r where a < 3) search width first by a set s select * from r;
with recursive r as (select 1 as a union all select x.a + 1 from (select * from r) x where x.a < 3) search depth first by a set s select * from r;
with recursive r as (select 1 as a union all select a + 1 from r where a < 3) cycle a set c using p search depth first by a set s select * from r;
create view bad as with recursive r as (select 1 as a union all select a + 1 from r where a < 3) search breadth first by a set s select * from r;
create view bad as with recursive r as (select 1 as a union all select a + 1 from r where a < 3) search depth first by a set s select * from r;

explain (costs off) with recursive r as (select * from g x union all select y.* from g y, r where y.f = r.t) search depth first by f, t set seq select * from r order by seq;
explain (costs off) with recursive r as (select * from g x union all select y.* from g y, r where y.f = r.t) search breadth first by f, t set seq cycle f set c to 'Y' default 'N' using p select * from r order by seq;
drop view if exists v4, v5;
drop table g, tree cascade;

