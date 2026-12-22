-- what a function sees of the functions it calls
create table vv(a int);
create function va() returns void language plpgsql as $$ begin insert into vv values (1); end$$;
create function vb() returns bigint language plpgsql as $$ declare n bigint; begin perform va(); select count(*) into n from vv; perform va(); insert into vv select count(*) from vv; return n; end$$;
select vb(); select * from vv;
select vb(), vb(); select * from vv;
create function vc() returns bigint language sql as $$ select va(); insert into vv select 100 + count(*) from vv; select va(); select count(*) from vv $$;
select vc(); select * from vv order by 1;
create function vd() returns bigint language plpgsql as $$ declare n bigint := 0; begin perform va(); n := (select count(*) from vv); if (select count(*) from vv) = n then perform va(); end if; for i in 1..2 loop n := n + vc(); end loop; return n; end$$;
select vd(); select count(*) from vv;
create function ve() returns int language plpgsql as $$ begin update vv set a = a + 1; return 1; end$$;
update vv set a = a + ve();
create function vf() returns text language plpgsql as $$ begin perform ve(); update vv set a = a + 1; perform ve(); delete from vv where a > 100; return (select string_agg(a::text, ',' order by a) from vv); end$$;
select vf();
create function vs() returns bigint language plpgsql stable as $$ begin return (select count(*) from vv); end$$;
create function vt() returns text language plpgsql as $$ declare a bigint; begin a := vs(); perform va(); return a || ' ' || vs(); end$$;
select vt(), vs(); select vs();
drop function va, vb, vc, vd, ve, vf, vs, vt; drop table vv;
