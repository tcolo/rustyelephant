-- Rows in the order of an index: both directions, NULLs, LIMIT, ranges and
-- lists; and the joins that need an order
CREATE TABLE io (id int PRIMARY KEY, k int, t text);
INSERT INTO io SELECT i, nullif(i % 40, 7), 'v' || i % 9 FROM generate_series(1, 400) i;
CREATE INDEX io_k ON io (k, id);
CREATE INDEX io_t ON io (t, id) WHERE id > 200;
ANALYZE io;
SET enable_seqscan = off; SET enable_bitmapscan = off; SET enable_sort = off;
SELECT id FROM io ORDER BY id LIMIT 3; SELECT id FROM io ORDER BY id DESC LIMIT 3 OFFSET 2; SELECT k, id FROM io ORDER BY k, id LIMIT 4;
SELECT k, id FROM io ORDER BY k DESC, id DESC LIMIT 12; SELECT k, id FROM io ORDER BY k DESC NULLS LAST, id DESC LIMIT 3;
SELECT k, id FROM io WHERE k > 30 ORDER BY k, id LIMIT 12; SELECT k, id FROM io WHERE k > 30 AND k <= 33 ORDER BY k DESC, id DESC;
SELECT id FROM io WHERE id IN (9, 3, 3, 27, 1000) ORDER BY id DESC; SELECT id FROM io WHERE id = 9 OR id = 3 OR id = 9 ORDER BY id;
SELECT k, id FROM io WHERE k IS NULL ORDER BY k, id LIMIT 2; SELECT k, id FROM io WHERE k = 5 ORDER BY id DESC LIMIT 2;
SELECT t, id FROM io WHERE id > 200 ORDER BY t DESC, id DESC LIMIT 3; SELECT t, id FROM io WHERE id > 390 AND t >= 'v3' ORDER BY t, id;
SELECT id FROM io WHERE k = (SELECT max(k) FROM io) ORDER BY id; SELECT id FROM io WHERE id > (SELECT 397) ORDER BY id;
BEGIN; DECLARE c CURSOR FOR SELECT id FROM io ORDER BY id; FETCH 2 FROM c; DELETE FROM io WHERE id < 10; FETCH 2 FROM c; ROLLBACK;
BEGIN; UPDATE io SET k = 100 - k WHERE k < 3; SELECT k, id FROM io ORDER BY k DESC NULLS LAST, id DESC LIMIT 3; SELECT count(*) FROM (SELECT * FROM io ORDER BY k) s; ROLLBACK;
RESET enable_seqscan; RESET enable_sort; SET enable_hashjoin = off; SET enable_nestloop = off;
SELECT count(*), sum(a.id), sum(b.id) FROM io a JOIN io b ON a.k = b.k; SELECT count(*), count(a.k), count(b.id) FROM io a LEFT JOIN io b ON a.k = b.k AND b.id < 20;
SELECT count(*), count(a.id), count(b.id) FROM (SELECT * FROM io WHERE k < 20) a FULL JOIN (SELECT * FROM io WHERE k > 10) b ON a.k = b.k;
SELECT a.id, b.id FROM io a RIGHT JOIN io b ON a.id = b.k WHERE b.id < 12 ORDER BY b.id; SELECT a.id, b.id FROM io a JOIN io b ON a.k = b.k AND a.id = b.id ORDER BY a.k DESC, a.id LIMIT 3;
SELECT count(*) FROM io a JOIN io b ON a.k = b.k AND a.id = b.id JOIN io c ON c.id = a.id;
RESET ALL;
DROP TABLE io;
