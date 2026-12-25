-- Full-text search: types, dictionaries, configurations, indexes
\pset null '(null)'
select 'a:1,3A fat:2B,4C ''Joe''''s'':16384'::tsvector, 'cat & (rat | !dog:*AB) <2> ''new york'''::tsquery;
select to_tsvector('english', 'The Fat Rats ate http://example.com/a?b=1 and foo-bar 1.5e-3 times'), to_tsvector('Die Häuser standen');
select to_tsquery('english', 'cats & run:*B'), plainto_tsquery('the fat rats'), phraseto_tsquery('the cat of a dog'), websearch_to_tsquery('"fat rat" or cat -dog');
select to_tsvector('english', '{"a": "running dogs", "b": [1, true, "cats"]}'::jsonb), json_to_tsvector('english', '{"a": 5, "b": "x"}', '["numeric", "key"]');
select ts_rank(v, q), ts_rank_cd(v, q, 2), ts_rank('{0.1, 0.2, 0.3, 0.4}', v, q, 8), v @@ q from (values (to_tsvector('english', 'cats and dogs like a cat'), 'cat & dog'::tsquery), ('cat:1A dog:9', 'cat <-> dog')) x(v, q);
select ts_headline('english', 'The most common type of search is to find all documents containing given query terms and return them in order of their similarity to the query.', to_tsquery('english', 'query & similarity'), 'MaxFragments=2, MaxWords=7, MinWords=3, StartSel=<<, StopSel=>>');
select setweight('a:1 b:2'::tsvector, 'A', '{a}'), strip('a:1'), 'a:1' || 'a:2 b:1'::tsvector, ts_delete('a:1 b:2', 'a'), ts_filter('a:1A b:2', '{a}'), tsvector_to_array('a:1 b'), array_to_tsvector('{b,a}'), length('a b'::tsvector);
select 'a & b'::tsquery && 'c', 'a' || 'b'::tsquery, !!'a'::tsquery, 'a'::tsquery <-> 'b', tsquery_phrase('a', 'b', 3), numnode('a & b'), querytree('a & !b'), 'a & b'::tsquery @> 'a', ts_rewrite('a & b', 'a', 'c | d');
select * from ts_parse('default', 'foo-bar@x.org <b>1.2</b>');
select alias, token, lexemes from ts_debug('english', 'Cats 12');
select unnest('a:1,2B c'::tsvector);
-- dictionaries of the samples, and a configuration
create text search dictionary c_isp (template = ispell, dictfile = ispell_sample, afffile = ispell_sample);
create text search dictionary c_syn (template = synonym, synonyms = synonym_sample);
create text search dictionary c_ths (template = thesaurus, dictfile = thesaurus_sample, dictionary = english_stem);
select ts_lexize('c_isp', 'footballklubber'), ts_lexize('c_syn', 'indices'), ts_lexize('english_stem', 'the'), ts_lexize('simple', 'ABC');
create text search configuration c_conf (copy = english);
alter text search configuration c_conf alter mapping for asciiword with c_ths, c_syn, c_isp, english_stem;
alter text search configuration c_conf drop mapping if exists for email, nosuch;
alter text search configuration c_conf drop mapping for url;
select to_tsvector('c_conf', 'supernovae stars booked indices foo@bar.com');
\dF+ c_conf
\dFd c_*
alter text search dictionary c_syn (casesensitive = 1); alter text search dictionary c_syn (nosuch = 1);
drop text search dictionary c_syn;
set default_text_search_config = c_conf; show default_text_search_config; select get_current_ts_config(); reset default_text_search_config;
set default_text_search_config = nosuch;
-- in tables, with a trigger, a generated column and indexes
create table ts_c(id int primary key, body text, v tsvector, g tsvector generated always as (to_tsvector('english', body)) stored);
create trigger ts_c_v before insert or update on ts_c for each row execute function tsvector_update_trigger(v, 'public.c_conf', body);
insert into ts_c(id, body) select i, 'word' || i % 50 || ' common stars number ' || i % 7 || case when i % 100 = 0 then ' rare booking' else '' end from generate_series(1, 5000) i;
create index ts_c_v on ts_c using gin (v); create index ts_c_g on ts_c using gist (g tsvector_ops (siglen = 100)); create index ts_c_e on ts_c using gin (to_tsvector('simple', body));
analyze ts_c;
\d ts_c
explain (costs off) select * from ts_c where v @@ 'rare';
explain (costs off) select count(*) from ts_c where to_tsvector('simple', body) @@ 'word7 & rare';
select count(*), sum(id) from ts_c where v @@ 'rare & word0'; select count(*) from ts_c where v @@ 'wor:*' and v @@ '!rare & word5';
set enable_seqscan = off; select count(*), sum(id) from ts_c where g @@ 'rare | word3'; select count(*) from ts_c where v @@ 'star <-> number'; select count(*) from ts_c where to_tsvector('simple', body) @@ 'word7'; reset enable_seqscan;
update ts_c set body = 'changed' where id < 10; select count(*) from ts_c where v @@ 'chang';
select * from ts_stat('select v from ts_c') order by ndoc desc, word limit 5;
drop text search configuration c_conf;
drop table ts_c;
drop text search configuration c_conf; drop text search dictionary c_ths, c_syn; drop text search dictionary c_isp; drop text search dictionary c_ths; drop text search dictionary c_syn;
