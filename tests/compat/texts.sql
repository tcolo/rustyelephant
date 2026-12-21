-- varlena.c, oracle_compat.c, like.c, regexp.c: text functions and the
-- SQL-syntax forms gram.y turns into calls of them

-- SUBSTRING / POSITION / OVERLAY / TRIM syntax
SELECT substring('hello world' from 2 for 3), substring('hello' from 3), substring('hello' for 2), substring('hello' for 2 from 2);
SELECT substr('hello', 0, 3), substr('hello', -1, 3), substr('hello', 2), substr('héllo', 2, 2), substring('hello', 10), substring('hello', 2, 0);
SELECT substr('hello', 1, -1);
SELECT substring('Thomas' from '...$'), substring('Thomas' from 'o(.)a'), substring('Thomas' from 'z'), substring('abc' from '(x)?b');
SELECT substring('Thomas' from '%#"o_a#"_' for '#'), substring('foobar' similar '%#"o_b#"%' escape '#'), substring('foobar' similar 'f%' escape '#');
SELECT substring('foobar' similar '#"f#"o#"o#"%' escape '#');
SELECT position('lo' in 'hello'), position('' in 'hello'), position('z' in 'hello'), strpos('hello', 'z'), strpos('héllo', 'l'), position('b' in 'a' || 'b');
SELECT overlay('Txxxxas' placing 'hom' from 2 for 4), overlay('Txxxxas' placing 'hom' from 2), overlay('abc' placing 'XY' from 5), overlay('abc' placing '' from 2 for 1), overlay('héllo' placing 'E' from 2 for 1);
SELECT overlay('abc' placing 'x' from 0);
SELECT overlay('abc' placing 'x' from 1 for -1);
SELECT overlay('abc', 'x', 2, 1);
SELECT trim('  x  '), trim(leading 'x' from 'xxaxx'), trim(trailing 'x' from 'xxaxx'), trim(both 'xy' from 'xyaxy'), trim(from '  a '), trim('x' from 'xax'), trim(both from '  b  '), trim(leading from '  c'), trim('  d', ' ');
SELECT btrim('xyaxy', 'xy'), ltrim('  a'), rtrim('a  '), ltrim('xxa', 'x'), rtrim('axx', 'x'), btrim(E'\txy\n'), btrim('');

-- left/right, padding, repeat
SELECT left('hello', 2), left('hello', -2), right('hello', 2), right('hello', -2), left('hello', 0), left('héllo', 2), right('hello', 10), left('hello', -10);
SELECT repeat('ab', 3), repeat('x', 0), repeat('x', -1), lpad('hi', 5, 'xy'), rpad('hi', 5, 'xy'), lpad('hello', 2), lpad('hi', 5, ''), rpad('héllo', 7, 'é'), lpad('hi', -1);

-- split_part, string_to_array, string_to_table
SELECT split_part('a,b,c', ',', 2), split_part('a,b,c', ',', -1), split_part('a,b,c', ',', 5), split_part('abc', '', 1), split_part('', ',', 1), split_part('a,b,c', ',', -3), split_part('a,b,c', ',', -4);
SELECT split_part('a,b', ',', 0);
SELECT string_to_array('a,b,,c', ','), string_to_array('a,b,,c', ',', ''), string_to_array('abc', NULL), string_to_array('abc', ''), string_to_array('', ','), string_to_array(NULL, ','), string_to_array('a--b--c', '--');
SELECT string_to_array('1,x,2', ',', 'x'), string_to_array('abc', NULL, 'b'), array_to_string(string_to_array('a b c', ' '), '-'), array_length(string_to_array('a,b', ','), 1);
SELECT unnest(string_to_array('x y z', ' '));
SELECT * FROM string_to_table('a,b,c', ',');
SELECT * FROM string_to_table('abc', NULL);
SELECT string_to_table('a|b|x', '|', 'x');
SELECT * FROM string_to_table('', ',');

-- format()
SELECT format('Hello %s, %I, %L', 'World', 'my col', E'O\'Reilly'), format('%2$s %1$s', 'a', 'b'), format('%-5s|%5s|', 'x', 'y'), format('%s', NULL), format('%L', NULL), format('%%'), format('%*s|', 4, 'a');
SELECT format('%s %s', VARIADIC ARRAY['x', 'y']), format('%s', 42), format('%s|%s', 1.5, true), format('%I', 'select'), format('%L', 'a\b'), format('%-*s|', 3, 'x'), format('%*-s|', -3, 'x');
SELECT format('%1$s %1$s %s', 'a', 'b'), format('no args'), format(NULL), format('%s', VARIADIC ARRAY[]::text[]), format('%3$s', 'a', 'b', 'c'), format('%*2$s|', 'x', 5);
SELECT format('%z', 1);
SELECT format('%s %s', 'a');
SELECT format('%');
SELECT format('%0$s', 'a');
SELECT format('%I', NULL);
SELECT format('%*1s', 1);
SELECT format('%s', VARIADIC 'abc');
SELECT concat(VARIADIC ARRAY['a', 'b', NULL, 'c']), concat_ws('-', VARIADIC ARRAY['a', NULL, 'b']), concat('x', 1, NULL, true), concat_ws(NULL, 'a', 'b');

-- translate, reverse, case, lengths
SELECT replace('abcabc', 'b', 'X'), replace('abc', '', 'X'), translate('12345', '143', 'ax'), translate('héllo', 'é', 'e'), translate('abc', 'aa', 'xy'), reverse('héllo'), initcap('hello wORLD-foo bar_baz');
SELECT upper('héllo'), lower('HÉLLO'), length('héllo'), octet_length('héllo'), bit_length('héllo'), char_length('abc'), character_length('ab'), ascii('é'), ascii(''), chr(233), chr(65);
SELECT chr(0);
SELECT chr(-1);
SELECT chr(1114112);
SELECT chr(55296);

-- quoting, starts_with, to_hex/to_bin/to_oct, unistr, parse_ident
SELECT md5('abc'), quote_ident('Foo'), quote_ident('select'), quote_ident('ok_1'), quote_literal('it''s'), quote_literal(E'a\\b'), quote_nullable(1), quote_nullable(NULL::text);
SELECT starts_with('hello', 'he'), 'hello' ^@ 'he', 'hello' ^@ 'lo', starts_with('', ''), starts_with('a', '');
SELECT to_hex(255), to_hex(-1), to_hex(255::int8), to_hex(-1::int8), to_bin(5), to_bin(-1), to_oct(8), to_oct(-8::int8), to_hex(0);
SELECT unistr('d\0061t\+000061'), unistr('\u00e9\U0001F600'), unistr('a\\b'), unistr('\D83D\DE00');
SELECT unistr('\xyz');
SELECT unistr('\D83D');
SELECT unistr('\0000');
SELECT parse_ident('"Foo".bar'), parse_ident('a . b . "c""d"'), parse_ident('  MyTable  '), parse_ident('foo.bar()', false);
SELECT parse_ident('foo.bar()');
SELECT parse_ident('"foo');
SELECT parse_ident('.foo');
SELECT parse_ident('foo.');
SELECT parse_ident('""');

-- LIKE / ILIKE / ESCAPE / SIMILAR TO
SELECT 'abc' LIKE 'a%', 'abc' LIKE 'a\%' ESCAPE '', 'a%c' LIKE 'a\%c', 'a_c' LIKE 'a\_c', 'abc' LIKE 'a\_c', 'A' ILIKE 'a', 'ABC' NOT ILIKE 'a%';
SELECT 'a%c' LIKE 'a#%c' ESCAPE '#', 'abc' LIKE 'a#%c' ESCAPE '#', 'a#c' LIKE 'a##c' ESCAPE '#', 'a\c' LIKE 'a\c' ESCAPE '#', 'ab' NOT LIKE 'a#b' ESCAPE '#', 'AB' ILIKE 'a#b' ESCAPE '#';
SELECT 'abc' LIKE 'abc\';
SELECT 'abc' LIKE 'a%' ESCAPE 'xy';
SELECT like_escape('a#%b', '#'), like_escape('a\b', ''), 'x' ~~ like_escape('x', '');
SELECT 'abc' SIMILAR TO 'a(b|c)+', 'abc' SIMILAR TO 'a', 'abc' NOT SIMILAR TO 'a%', 'a.c' SIMILAR TO 'a.c', 'abc' SIMILAR TO 'a.c', 'a_c' SIMILAR TO 'a#_c' ESCAPE '#', 'abd' SIMILAR TO 'a[bc]d', 'a*' SIMILAR TO 'a\*';
SELECT 'abc' SIMILAR TO 'a' ESCAPE 'xy';
SELECT similar_to_escape('a%_(b|c)'), similar_to_escape('a#%', '#'), similar_escape('x.y', NULL), similar_escape(NULL, 'x');
SELECT substring('abc' similar '#"a#"#"b#"#"c#"' escape '#');

-- regular expressions
SELECT 'abc' ~ 'b', 'abc' ~ '^b', 'ABC' ~* 'b', 'abc' !~ 'x', 'abc' !~* 'B', 'a.c' ~ 'a\.c', 'axc' ~ 'a\.c';
SELECT 'foo bar' ~ '\mbar\M', 'foobar' ~ '\mbar', 'a1' ~ '[[:alpha:]][[:digit:]]', 'tab	x' ~ '\t', 'x' ~ '***=x', 'a.b' ~ '***=.', 'AB' ~ '(?i)ab', 'a b' ~ '(?x) a \  b';
SELECT 'line1
line2' ~ '^line2', 'line1
line2' ~ '(?n)^line2$', 'a
b' ~ 'a.b', 'a
b' ~ '(?p)a.b', 'abc' ~ 'a{1,2}b', 'aaab' ~ '^a{2}b', 'ab' ~ '[^\d]b';
SELECT regexp_replace('foobarbaz', 'b..', 'X'), regexp_replace('foobarbaz', 'b..', 'X', 'g'), regexp_replace('abc', '(b)', '[\1]'), regexp_replace('abc', 'b', '\&\&'), regexp_replace('abc', 'b', '\\'), regexp_replace('abc', 'b', '\x'), regexp_replace('abc', 'b', 'x\');
SELECT regexp_replace('aaa', 'a', 'X', 2), regexp_replace('aaa', 'a', 'X', 1, 2), regexp_replace('aaa', 'a', 'X', 1, 0), regexp_replace('aAa', 'a', 'X', 1, 0, 'i'), regexp_replace('abc', '', '-', 'g'), regexp_replace('héllo', 'l', 'L', 'g'), regexp_replace('abc', '(x)?b', '[\1]');
SELECT regexp_replace('abc', 'b', 'x', '1');
SELECT regexp_replace('abc', 'b', 'x', 0);
SELECT regexp_replace('abc', 'b', 'x', 1, -1);
SELECT regexp_replace('abc', 'b', 'x', 'z');
SELECT regexp_match('foobar', 'o(b)'), regexp_match('foobar', 'x'), regexp_match('foobar', 'o+'), regexp_match('abc', '(a)(x)?(c)?'), regexp_match('ABC', 'b', 'i');
SELECT regexp_match('abc', 'b', 'g');
SELECT regexp_matches('foobarbaz', 'ba(.)', 'g');
SELECT * FROM regexp_matches('a1b22c333', '\d+', 'g');
SELECT regexp_matches('abc', '(b)(c)');
SELECT * FROM regexp_matches('abc', 'x');
SELECT regexp_split_to_array('a1b2c', '\d'), regexp_split_to_array('hello', ''), regexp_split_to_array('a,b,,c', ','), regexp_split_to_array('', ','), regexp_split_to_array('aXbxc', 'x', 'i');
SELECT * FROM regexp_split_to_table('a b  c', '\s+');
SELECT regexp_split_to_table('abc', '');
SELECT regexp_split_to_array('abc', 'b', 'g');
SELECT regexp_count('abcabc', 'b'), regexp_count('abcabc', 'b', 3), regexp_count('ABC', 'b', 1, 'i'), regexp_count('aaa', ''), regexp_count('', 'x');
SELECT regexp_count('abc', 'b', 0);
SELECT regexp_count('abc', 'b', 1, 'g');
SELECT regexp_instr('abcabc', 'c', 1, 2), regexp_instr('abcabc', 'b'), regexp_instr('abcabc', 'b', 3), regexp_instr('abcabc', 'bc', 1, 1, 1), regexp_instr('abcabc', '(b)(c)', 1, 1, 0, '', 2), regexp_instr('abc', 'x'), regexp_instr('abc', '(b)', 1, 1, 0, '', 3);
SELECT regexp_instr('abc', 'b', 1, 0);
SELECT regexp_instr('abc', 'b', 1, 1, 2);
SELECT regexp_instr('abc', 'b', 1, 1, 0, '', -1);
SELECT regexp_substr('abcabc', 'b.', 1, 2), regexp_substr('abcabc', 'b.'), regexp_substr('abcabc', 'x'), regexp_substr('abcabc', '(b)(c)', 1, 1, '', 2), regexp_substr('ABC', 'b', 1, 1, 'i'), regexp_substr('abc', 'b', 3);
SELECT regexp_like('abc', 'B', 'i'), regexp_like('abc', 'B'), regexp_like('abc', '^a');
SELECT regexp_like('abc', 'b', 'g');
SELECT regexp_like('abc', 'b', 'Q');

-- regular expression syntax errors (regerror messages)
SELECT 'abc' ~ '[';
SELECT 'abc' ~ '(a';
SELECT 'abc' ~ 'a)';
SELECT 'abc' ~ '*a';
SELECT 'abc' ~ 'a**';
SELECT 'abc' ~ 'a{2,1}';
SELECT 'abc' ~ 'a{1';
SELECT 'abc' ~ 'a{256}';
SELECT 'abc' ~ '[z-a]';
SELECT 'abc' ~ '[[:foo:]]';
SELECT 'abc' ~ '\q';
SELECT 'abc' ~ 'a\';
SELECT 'abc' ~ '(a)\2';
SELECT 'abc' ~ '(?z)a';
SELECT 'abc' ~ '***?';
SELECT 'abc' ~ '^*';
SELECT 'a{x' ~ 'a{x', 'a}' ~ 'a}', ']' ~ '[]]', '-' ~ '[a-]', 'b' ~ '[^]a]';

-- text comparison and concatenation
SELECT 'a' || 'b' || NULL, 'x' < 'y', 'abc' > 'abd', text 'abc' = 'abc ', 'a' || 1 || true, 1 || 'a';
SELECT string_agg(x, ',' ORDER BY x DESC), length(string_agg(x, '')) FROM (VALUES ('a'), ('c'), ('b')) v(x);
