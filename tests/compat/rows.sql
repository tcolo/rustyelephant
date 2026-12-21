-- row constructors and row comparisons
SELECT ROW(1, 'a', NULL, 'b c', '', 'x"y', 2.5, true);
SELECT (1, 2), ROW(), ROW(1);
SELECT (1, 2) = (1, 2), (1, 2) = (1, 3), (1, 2) <> (1, 3), (1, NULL) = (1, 2), (1, NULL) = (2, NULL);
SELECT (1, 2) < (1, 3), (1, 2) < (1, 2), (1, 2) <= (1, 2), (2, 1) > (1, 9), (1, NULL) < (2, 0), (1, NULL) < (1, 0);
SELECT ROW(1, 2) = ROW(1, 2, 3);
SELECT (1, 2) IN ((1, 2), (3, 4)), (5, 6) IN ((1, 2), (3, 4)), (1, 2) NOT IN ((3, 4));
SELECT (NULL, NULL) IS NULL, (1, NULL) IS NULL, (1, NULL) IS NOT NULL, (1, 2) IS NOT NULL;
SELECT (1, 2) IS DISTINCT FROM (1, 2), (1, NULL) IS DISTINCT FROM (1, NULL), (1, NULL) IS NOT DISTINCT FROM (1, 2);
SELECT ROW(1, 2) = 1;
SELECT (1, 'a') = (1, 2);
SELECT pg_typeof(ROW(1, 2));
CREATE TABLE rw (a int, b text);
INSERT INTO rw VALUES (1, 'x'), (2, 'y'), (3, NULL);
SELECT ROW(a, b) FROM rw ORDER BY a;
SELECT a FROM rw WHERE (a, b) = (2, 'y');
SELECT a FROM rw WHERE (a, b) > (1, 'z') ORDER BY a;
SELECT rw FROM rw;
DROP TABLE rw;
