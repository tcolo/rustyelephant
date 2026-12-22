-- values longer than MaxAllocSize are refused, by function
select length(repeat('x', 1100000000));
select length(repeat(repeat('x', 1000000), 1000000));
select length(repeat('x', -5)), length(repeat('', 2000000000)), length(repeat('ab', 1000000));
select length(lpad('x', 2000000000, 'ab'));
select length(rpad('x', 2000000000, 'ab'));
select lpad('x', 5, 'ab'), rpad('x', 5, 'ab'), lpad('hello', 2), rpad('x', -1), lpad('é', 3, 'ñ');
select length(format('%2000000000s', 'x'));
select format('%-5s|%5s|%%|%s', 'a', 'é', 'c');
select length(replace(repeat('a', 100000), 'a', repeat('b', 100000)));
select replace('banana', 'an', 'x'), replace('aaa', 'aa', 'b'), replace('abc', '', 'x'), replace('ééé', 'é', 'e'), replace('', 'a', 'b');
select length(regexp_replace(repeat('a', 20000), 'a', repeat('b', 100000), 'g'));
select regexp_replace('banana', '(a)(n)', '<\2\1\&\\>', 'g'), regexp_replace('abc', 'b', '\x');
select concat('a', null, 1, true), concat_ws(',', 'a', null, 'b'), concat_ws(null, 'a'), concat_ws(',', null, null), concat(variadic array['x', null, 'y']), concat_ws('-', variadic array['x', null, 'y']);
select '1'::bit(83886081);
select '1'::varbit(83886081);
select length('1'::bit(8));
