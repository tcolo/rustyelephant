-- regular expressions: what the parentheses hold, short and long matches
-- together, back references, lookaround and basic expressions
select regexp_match(s, p), s, p from (values
  ('foobarbequebaz', '(bar)(beque)'), ('XY1234Z', 'Y*([0-9]{1,3})'), ('XY1234Z', 'Y*?([0-9]{1,3})'), ('abcd', '(a|ab)(c|bcd)(d*)'), ('xabcabc', '(abc)+'), ('xyz', '(?:(x)|(y)|(z))*'),
  ('abab', '((a)|(b))*'), ('aaa', '(a*?)(a*)'), ('aaa', '(a*)(a*?)'), ('aaab', 'a+?b|a+'), ('abcabc', '(.*)\1'), ('aabb', '(.)\1(.)\2'), ('xaax', '(x)(.)\2\1'), ('aXbxA', '(?i)(a)(x).*\2\1'),
  ('foobar', 'foo(?=bar)'), ('foobaz', 'foo(?!bar)'), ('price 100', '(?<=price )\d+'), ('a100 b200', '(?<!a)\m\w+'), ('abc', '(?=(b))'), ('a.b', 'a\.b'), ('ab', 'a\{0,1\}b')) v(s, p);
select regexp_match('ab{2}', 'b{2}', 'b'), regexp_match('abbc', 'b\{2\}', 'b'), regexp_match('xaxa', '\(xa\)\1', 'b'), regexp_match('a*b', '*b', 'b'), regexp_match('a^b$c', 'a^b$c', 'b');
select regexp_match('a|b', 'a|b', 'b'), regexp_match('a+b', 'a+b', 'b'), regexp_match('word', '\<word\>', 'b');
select regexp_match('x', '\(x', 'b');
select regexp_match('x', 'x\{1', 'b');
select regexp_match('x', 'x\', 'b');
select 'x' ~ '(?=(x)\1)', 'x' ~ '(x)(?=\1)';
select 'x' ~ '\1(x)';
select regexp_replace('hello world', '(\w)(\w*)', '<\2\1>', 'g'), regexp_replace('aabbcc', '(.)\1', '[\1]', 'g'), regexp_replace('1234567', '(?<=\d)(?=(\d{3})+$)', ',', 'g');
select regexp_split_to_array('one, two,three', ',\s*'), regexp_split_to_array('aXbXc', '(?=X)'), regexp_split_to_array('abc', '');
select regexp_matches('ab cd ab', '(\w)(\w)', 'g');
select regexp_substr('abcabc', '(b)(c)', 1, 2, '', 2), regexp_instr('abcabc', '(?<=c)a'), regexp_count('aaaa', '(?=a)');
select regexp_match(E'a\nb', 'a.b', 'p'), regexp_match(E'a\nb', 'a\Wb', 'p'), regexp_match(E'a\nb', 'a[^x]b', 'n'), regexp_match(E'a\nb', '^b$', 'w');
select 'a' ~ '$()|^\1', 'a' ~ '.. ()|\1', 'xxx' ~ '((x)\2)*$', 'aba' ~ '^(a|b)*\1$';
select similar_to from (select 'abc' similar to '%(b|d)%' similar_to) x;
select substring('abcdefg' similar 'a#"%#"g' escape '#'), substring('foobar' from '%#"o_b#"%' for '#'), substring('abc' from '(b)(c)');
select count(*) from generate_series(1, 2000) i where i::text ~ '^(\d)\1+$';
select length(regexp_replace(repeat('ab', 5000), '(a)(b)', '\2\1', 'g'));
set statement_timeout = '300ms';
select repeat('a', 2000) ~ '^(.*)(.*)(.*)\3\2\1x$';
reset statement_timeout;
