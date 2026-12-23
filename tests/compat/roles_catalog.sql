-- What the catalogs, psql and the information schema show of roles
create role regress_pca login;
create role regress_pcb valid until '2031-05-05' connection limit 3;
create role regress_pcc superuser;
create role "regress PC d";
comment on role regress_pcb is 'b, the second';
grant regress_pca to regress_pcb with admin option;
grant regress_pca to regress_pcc with inherit false, set false;
create schema pcs authorization regress_pca;
set search_path = pcs;
set role regress_pca;
create table t (a int primary key, b text, c int);
create view v as select a from t;
create sequence s;
create function f(int) returns int language sql as 'select 1';
create function f(int, text) returns int language sql as 'select 1';
create procedure p() language sql as 'select 1';
create type y as enum ('a');
create domain d as int;
create type comp as (a int, b d);
reset role;
\du regress*
\du+ regress*
\dg regress*
\drg regress*
\dp
\dn+ pcs
\dt t
\df f
\df+ p
\dT+
\dD+
grant select, insert (a), update (b, c) on t to regress_pcb;
grant select on t to "regress PC d" with grant option;
grant all on v to regress_pcb with grant option;
revoke select on v from regress_pcb;
grant usage on sequence s to public;
grant all on schema pcs to regress_pcb;
grant execute on function f(int) to regress_pcb;
revoke all on function f(int) from public;
revoke all on procedure p from public, regress_pca;
grant usage on type y to regress_pcb;
grant usage on domain d to regress_pcb with grant option;
alter default privileges for role regress_pca in schema pcs grant select on tables to regress_pcb;
alter default privileges for role regress_pca revoke all on functions from public;
alter default privileges for role regress_pca grant all on types to regress_pcb;
alter default privileges for role regress_pcb grant all on schemas to regress_pca;
\dp
\z t
\ddp regress*
\ddp
\dn+ pcs
\df+ f
\dT+
\dD+
select relname, relowner::regrole, relacl from pg_class where relnamespace = 'pcs'::regnamespace order by 1;
select attrelid::regclass, attname, attacl from pg_attribute where attrelid = 't'::regclass and attnum > 0 order by attnum;
select proname, pronargs, proowner::regrole, proacl from pg_proc where pronamespace = 'pcs'::regnamespace order by 1, 2;
select typname, typowner::regrole, typacl from pg_type where typnamespace = 'pcs'::regnamespace order by 1;
select nspname, nspowner::regrole, nspacl from pg_namespace where nspname in ('pcs', 'public', 'pg_catalog', 'information_schema') order by 1;
select defaclrole::regrole, defaclnamespace::regnamespace, defaclobjtype, defaclacl from pg_default_acl order by defaclrole::regrole::text, defaclobjtype;
select tablename, tableowner from pg_tables where schemaname = 'pcs';
select viewname, viewowner from pg_views where schemaname = 'pcs';
select sequencename, sequenceowner from pg_sequences where schemaname = 'pcs';
select classid::regclass, count(*), deptype, refobjid::regrole from pg_shdepend where refobjid::regrole::text like '%regress%' group by classid::regclass::text, 1, 3, 4 order by classid::regclass::text, refobjid::regrole::text, 3;
-- functions
select r, p, has_table_privilege(r, 't', p) as tab, has_any_column_privilege(r, 't', case when p = 'delete' then 'select' else p end) as anycol, has_column_privilege(r, 't', 'a', case when p = 'delete' then 'select' else p end) as col
  from unnest(array['regress_pca', 'regress_pcb', 'regress_pcc', 'regress PC d', 'public']) r, unnest(array['select', 'insert', 'update', 'delete']) p order by r collate "C", p;
select has_table_privilege('regress_pcb', 't'::regclass, 'select with grant option'), has_table_privilege('regress PC d', 't', 'SELECT WITH GRANT OPTION, delete'), has_table_privilege('t', 'select');
select has_table_privilege('regress_pcb', 'nothing', 'select');
select has_table_privilege('regress_nobody', 't', 'select');
select has_table_privilege('regress_pcb', 't', 'nonsense');
select has_table_privilege('regress_pcb', 't', 'usage');
select has_table_privilege('regress_pcb', 999999, 'select'), has_table_privilege(999999, 't', 'select');
select has_column_privilege('regress_pcb', 't', 'nothing', 'select');
select has_column_privilege('regress_pcb', 't', 2::int2, 'update'), has_column_privilege('regress_pcb', 't', 9::int2, 'update');
select has_sequence_privilege('regress_pcb', 's', 'usage'), has_sequence_privilege('regress_pcb', 's', 'select, update');
select has_sequence_privilege('regress_pcb', 't', 'usage');
select has_function_privilege('regress_pcb', 'f(int)', 'execute'), has_function_privilege('regress_pcb', 'f(int,text)', 'execute'), has_function_privilege('regress_pcb', 'p()', 'execute'), has_function_privilege('regress_pcb', 'abs(int)', 'execute');
select has_function_privilege('regress_pcb', 'f(bool)', 'execute');
select has_schema_privilege('regress_pcb', 'pcs', 'create'), has_schema_privilege('regress PC d', 'pcs', 'usage'), has_schema_privilege('regress PC d', 'public', 'usage'), has_schema_privilege('regress PC d', 'public', 'create');
select has_schema_privilege('regress_pcb', 'nothing', 'create');
select has_type_privilege('regress_pcb', 'd', 'usage with grant option'), has_type_privilege('regress_pcb', 'y', 'usage');
select has_language_privilege('regress_pcb', 'sql', 'usage'), has_language_privilege('regress_pcb', 'c', 'usage');
select has_database_privilege('regress_pcb', current_database(), 'create'), has_database_privilege('regress_pcb', current_database(), 'connect, temp');
select has_tablespace_privilege('regress_pcb', 'pg_default', 'create');
select privilege_type, is_grantable from pg_class, aclexplode(relacl) where oid = 'v'::regclass order by 1, 2;
select grantor::regrole, grantee::regrole, privilege_type, is_grantable from pg_class, aclexplode(relacl) where oid = 't'::regclass order by grantee::regrole::text, 3;
select acldefault('r', 'regress_pca'::regrole), acldefault('f', 'regress_pca'::regrole), acldefault('n', 'regress_pca'::regrole), acldefault('S', 'regress_pca'::regrole);
select acldefault('x', 10);
select pg_typeof(relacl), relacl[1], pg_typeof(relacl[1]) from pg_class where oid = 't'::regclass;
select 'regress_pcb=r*w/regress_pca'::aclitem, '=X/regress_pca'::aclitem, 'user regress_pcb=r/regress_pca'::aclitem;
select 'regress_pcb'::aclitem;
select 'regress_pcb=q/regress_pca'::aclitem;
select 'regress_nobody=r/regress_pca'::aclitem;
select 'regress_pcb=r/regress_pca'::aclitem = 'regress_pcb=r/regress_pca'::aclitem, 'regress_pcb=r/regress_pca'::aclitem = any (relacl) from pg_class where oid = 't'::regclass;
select aclcontains(relacl, 'regress_pcb=r/regress_pca'), relacl @> 'regress_pcb=w/regress_pca'::aclitem from pg_class where oid = 't'::regclass;
select makeaclitem('regress_pca'::regrole, 'regress_pcb'::regrole, 'SELECT', true), makeaclitem(0, 'regress_pcb'::regrole, 'select, insert', false);
select makeaclitem('regress_pca'::regrole, 'regress_pcb'::regrole, 'nonsense', true);
select pg_get_userbyid('regress_pca'::regrole), pg_get_userbyid(999999);
select 'regress_pca'::regrole, '"regress PC d"'::regrole, to_regrole('regress_nobody'), to_regrole('-');
select 'regress_nobody'::regrole;
-- the information schema
select grantor, grantee, table_name, privilege_type, is_grantable, with_hierarchy from information_schema.table_privileges where table_schema = 'pcs' order by 1, 2, 3, 4;
select grantor, grantee, table_name, column_name, privilege_type, is_grantable from information_schema.column_privileges where table_schema = 'pcs' and grantee <> 'regress_pca' order by 1, 2, 3, 4, 5;
select grantor, grantee, routine_name, privilege_type, is_grantable from information_schema.routine_privileges where specific_schema = 'pcs' order by 1, 2, 3;
select grantor, grantee, udt_name, privilege_type, is_grantable from information_schema.udt_privileges where udt_schema = 'pcs' order by 1, 2, 3;
select grantor, grantee, object_name, object_type, privilege_type, is_grantable from information_schema.usage_privileges where object_schema = 'pcs' order by 1, 2, 3;
select grantee, role_name, is_grantable from information_schema.applicable_roles where grantee like 'regress%' order by 1, 2;
select grantee, role_name, is_grantable from information_schema.administrable_role_authorizations where grantee like 'regress%' order by 1, 2;
-- and what others may see there
set role regress_pcb;
select role_name from information_schema.enabled_roles order by 1;
select grantor, grantee, table_name, privilege_type from information_schema.role_table_grants where table_schema = 'pcs' order by 1, 2, 3, 4;
select table_name from information_schema.tables where table_schema = 'pcs' order by 1;
select table_name, view_definition from information_schema.views where table_schema = 'pcs' order by 1;
reset role;
set role "regress PC d";
select table_name from information_schema.tables where table_schema = 'pcs' order by 1;
select table_name, column_name from information_schema.columns where table_schema = 'pcs' order by 1, 2;
select constraint_name from information_schema.table_constraints where table_schema = 'pcs';
select sequence_name from information_schema.sequences where sequence_schema = 'pcs';
select schema_name from information_schema.schemata order by 1;
select grantor, grantee, table_name, privilege_type from information_schema.role_table_grants where table_schema = 'pcs' order by 1, 2, 3, 4;
reset role;
-- settings
alter role regress_pcb set search_path = pcs;
alter role regress_pcb set statement_timeout = '5s';
\drds regress*
reset search_path;
drop owned by regress_pca cascade;
drop owned by regress_pcb cascade;
drop role regress_pca, regress_pcb, regress_pcc, "regress PC d";
