-- SELECT DISTINCT ON
CREATE TABLE dn (g int, v int, t text);
INSERT INTO dn VALUES (1, 5, 'a'), (1, 3, 'b'), (2, 9, 'c'), (2, 1, 'd'), (3, 7, 'e'), (NULL, 2, 'f'), (NULL, 8, 'g');
SELECT DISTINCT ON (g) g, v, t FROM dn ORDER BY g, v;
SELECT DISTINCT ON (g) g, v, t FROM dn ORDER BY g, v DESC;
SELECT DISTINCT ON (g) t FROM dn ORDER BY g NULLS FIRST, v;
SELECT DISTINCT ON (1) g, v FROM dn ORDER BY 1, 2 DESC;
SELECT DISTINCT ON (g, v > 4) g, v > 4 AS big, t FROM dn ORDER BY g, v > 4, t;
SELECT DISTINCT ON (g) g, v FROM dn ORDER BY v;
SELECT DISTINCT ON (g) count(*) FROM dn;
SELECT DISTINCT ON (5) g FROM dn;
SELECT DISTINCT ON (g) g FROM dn ORDER BY g LIMIT 2;
SELECT count(*) FROM (SELECT DISTINCT ON (g) g, v FROM dn) s;
SELECT DISTINCT ON (nosuch) g FROM dn;
DROP TABLE dn;
SELECT 1 ORDER BY 3;
