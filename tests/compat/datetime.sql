\set VERBOSITY terse
SET TimeZone = 'UTC';
-- input formats and output
SELECT date '2024-02-29', date 'March 5, 2024', date '03/05/2024', date '20240305', date '2024-Mar-05', date '5 March 2024';
SELECT date '0001-01-01 BC', date 'infinity', date '-infinity', date 'epoch';
SELECT date '2023-02-29';
SELECT date 'garbage';
SELECT time '13:04:05.123456', time '1:04 pm', time '00:00', time 'allballs', time '23:59:59.9999995';
SELECT timestamp '2024-03-05 13:04:05.120', timestamp '2024-03-05T13:04:05', timestamp 'March 5, 2024 01:04:05 PM', timestamp '2024-03-05 13:04:05+02';
SELECT timestamp 'infinity', timestamp '-infinity', timestamp 'epoch', '2024-01-01'::timestamp(0), '2024-01-01 10:00:00.55555'::timestamp(2);
SELECT timestamptz '2024-03-05 13:04:05+02', timestamptz '2024-03-05 13:04:05 -05:30', timestamptz '2024-03-05 13:04:05Z', timestamptz '2024-03-05 13:04 Europe/Madrid', timestamptz '2024-03-05 13:04 PST';
SELECT interval '1 day', interval '1.5 days 3 hours', interval '-1 days +02:00', interval '1 year 2 months 3 days 04:05:06.5', interval 'P1Y2M3DT4H5M6S', interval '2 hours ago', interval '0', interval '90 minutes', interval '3 weeks', interval '1 mon -1 hour';
SELECT interval '2' hour, interval '1 day 02:03:04' hour to minute, interval '5' day, interval '1.5' second, interval '100' year;
SELECT interval '1 decade 2 centuries', interval '-1 year -2 mons', interval '25:00:00', interval '@ 1 minute ago';
-- arithmetic
SELECT date '2024-01-31' + 1, date '2024-03-01' - 1, date '2024-03-01' - date '2024-01-01', date '2024-01-31' + interval '1 month', date '2024-01-01' + time '10:30', date '2024-01-01' - interval '1 hour';
SELECT date '2024-01-01' + '1';
SELECT date '2024-01-01' - '2023-12-25';
SELECT timestamp '2024-01-31 10:00' + interval '1 mon', timestamp '2024-02-29' + interval '1 year', timestamp '2024-03-02 03:00' - timestamp '2024-03-01', timestamp '2024-01-01' + '1 day', timestamp '2024-01-01' - '2023-12-31 22:00';
SELECT timestamp '2024-01-01 00:00' - timestamp '2024-01-03 12:00', time '10:00' + interval '3 hours', time '23:00' + interval '2 hours', time '10:00' - time '08:30', time '01:00' - interval '2 hours';
SELECT interval '1 day' + interval '2 hours', interval '1 day' - interval '2 hours', -interval '1 day 2 hours', interval '1 mon' * 1.5, interval '1 day' / 3, 2 * interval '1 hour 30 minutes', interval '1 hour' * 0.333;
SELECT interval '1 mon' = interval '30 days', interval '1 day' > interval '23 hours', interval '1 year' < interval '366 days';
-- comparisons across types
SELECT date '2024-01-01' < timestamp '2024-01-01 00:00:01', timestamp '2024-01-01' = timestamptz '2024-01-01 00:00+00', date '2024-01-02' > timestamptz '2024-01-01 23:00+00';
-- extract and date_part
SELECT extract(year from date '2024-05-05'), extract(month from timestamp '2024-05-05 10:20:30.5'), extract(second from timestamp '2024-05-05 10:20:30.5'), extract(epoch from timestamptz '2024-01-01 00:00+00'), extract(epoch from date '2024-01-01');
SELECT extract(dow from date '2024-01-07'), extract(isodow from date '2024-01-07'), extract(doy from date '2024-12-31'), extract(week from date '2024-12-30'), extract(isoyear from date '2024-12-30'), extract(quarter from date '2024-08-01');
SELECT extract(century from date '2000-12-31'), extract(century from date '2001-01-01'), extract(millennium from date '2001-01-01'), extract(decade from date '2024-01-01'), extract(julian from date '2024-01-01');
SELECT extract(milliseconds from time '10:00:12.345'), extract(microseconds from time '10:00:12.345'), extract(hour from time '17:45');
SELECT extract(year from interval '2 years 3 mons'), extract(month from interval '2 years 3 mons'), extract(day from interval '40 days'), extract(epoch from interval '1 day 02:00'), extract(hour from interval '27 hours'), extract(epoch from interval '1 year');
SELECT date_part('year', date '2024-05-05'), date_part('epoch', timestamp '2024-01-01 00:00:00.5'), date_part('minute', interval '2 hours 7 minutes');
SELECT extract(hour from date '2024-01-01');
SELECT extract(year from timestamp 'infinity'), extract(hour from timestamp 'infinity');
-- date_trunc, age, justify, make_*
SELECT date_trunc('month', timestamp '2024-05-17 10:20:30'), date_trunc('year', timestamp '2024-05-17'), date_trunc('week', timestamp '2024-05-17'), date_trunc('hour', timestamp '2024-05-17 10:20:30'), date_trunc('quarter', timestamp '2024-05-17'), date_trunc('decade', timestamp '2024-05-17'), date_trunc('century', timestamp '2024-05-17'), date_trunc('milliseconds', timestamp '2024-05-17 10:20:30.123456');
SELECT date_trunc('day', timestamptz '2024-05-17 23:30+00'), date_trunc('hour', interval '3 days 04:05:06'), date_trunc('month', interval '1 year 2 mons 3 days');
SELECT age(timestamp '2024-03-01', timestamp '2023-01-15'), age(timestamp '2023-01-15', timestamp '2024-03-01'), age(date '2024-02-29', date '2023-02-28'), age(timestamp '2024-01-01 10:00', timestamp '2023-12-31 22:30');
SELECT justify_days(interval '35 days'), justify_hours(interval '27 hours'), justify_interval(interval '1 mon -1 hour'), justify_interval(interval '-1 mon 40 days');
SELECT make_date(2024, 2, 29), make_time(10, 20, 30.5), make_timestamp(2024, 1, 2, 3, 4, 5.25), make_interval(1, 2, 3, 4, 5, 6, 7.5), make_interval(), make_date(2023, 2, 29);
SELECT isfinite(date 'infinity'), isfinite(timestamp '2024-01-01'), isfinite(interval '1 day');
-- to_char / to_timestamp / to_date
SELECT to_char(timestamp '2024-03-05 13:04:05.123', 'YYYY-MM-DD HH24:MI:SS.MS'), to_char(timestamp '2024-03-05 13:04:05', 'Day, DD Month YYYY'), to_char(timestamp '2024-03-05 13:04:05', 'FMDay, FMDD FMMonth YYYY'), to_char(timestamp '2024-03-05 01:04:05', 'HH12:MI AM'), to_char(timestamp '2024-03-05', 'DDD Dy dy MON mon Q WW IW');
SELECT to_char(date '2024-03-01', 'DDth "of" Mon'), to_char(timestamp '2024-03-22', 'FMDDth'), to_char(timestamp '2024-03-23', 'FMDDTH'), to_char(timestamp '2024-01-01 00:00:00', 'J'), to_char(interval '27 hours 5 minutes', 'HH24:MI'), to_char(timestamptz '2024-07-01 12:00+00', 'YYYY-MM-DD HH24:MI TZ OF');
SELECT to_timestamp(1704067200), to_timestamp(1704067200.5), to_timestamp('2024-03-05 13:04:05', 'YYYY-MM-DD HH24:MI:SS'), to_timestamp('05 Mar 2024', 'DD Mon YYYY'), to_date('2024-12-31', 'YYYY-MM-DD'), to_date('31.12.2024', 'DD.MM.YYYY');
-- time zones
SET TimeZone = 'Europe/Madrid';
SHOW TimeZone;
SELECT timestamptz '2024-07-01 12:00', timestamptz '2024-01-01 12:00', timestamptz '2024-03-31 02:30', timestamptz '2024-10-27 02:30', timestamptz '2100-07-01 12:00', timestamptz '1900-01-01 00:00';
SELECT timestamptz '2024-03-30 12:00' + interval '1 day', timestamptz '2024-03-30 12:00' + interval '24 hours', timestamptz '2024-10-26 12:00' + interval '1 day', timestamptz '2024-03-31 12:00' - timestamptz '2024-03-30 12:00';
SELECT timestamptz '2024-06-01 12:00+00' AT TIME ZONE 'America/New_York', timestamp '2024-06-01 12:00' AT TIME ZONE 'Asia/Kolkata', timestamp '2024-06-01 12:00' AT TIME ZONE 'UTC', timestamptz '2024-06-01 12:00+00' AT TIME ZONE INTERVAL '+03:00';
SELECT date_trunc('day', timestamptz '2024-03-31 15:00'), date_trunc('month', timestamptz '2024-10-27 15:00'), date_trunc('day', timestamptz '2024-06-01 01:00+00', 'Asia/Tokyo');
SELECT extract(timezone from timestamptz '2024-07-01 12:00'), extract(timezone_hour from timestamptz '2024-01-01 12:00'), extract(hour from timestamptz '2024-07-01 12:00+00'), extract(epoch from timestamptz '2024-07-01 12:00');
SELECT '2024-07-01 12:00'::timestamptz::timestamp, '2024-07-01 12:00'::timestamp::timestamptz, '2024-07-01 23:30+00'::timestamptz::date, '2024-07-01 23:30+00'::timestamptz::time;
SELECT make_timestamptz(2024, 7, 1, 12, 0, 0), make_timestamptz(2024, 7, 1, 12, 0, 0, 'Asia/Tokyo'), to_char(timestamptz '2024-07-01 12:00', 'TZ OF'), age(timestamptz '2024-04-01 00:00', timestamptz '2024-03-01 00:00');
SET TimeZone = 'America/New_York';
SELECT timestamptz '2024-03-10 02:30', timestamptz '2024-11-03 01:30', timestamptz '2024-01-15 09:00' + interval '6 months';
SET TimeZone = 'Asia/Kolkata';
SELECT timestamptz '2024-01-01 00:00+00', extract(timezone_minute from timestamptz '2024-01-01 00:00');
SET TIME ZONE 2;
SHOW TimeZone;
SELECT timestamptz '2024-01-01 00:00+00';
SET TIME ZONE 'UTC';
SET TimeZone = 'Mars/Olympus';
SHOW TimeZone;
-- tables, ordering, aggregates, indexes
CREATE TABLE ev (id int PRIMARY KEY, at timestamptz NOT NULL, d date, dur interval, t time);
CREATE INDEX ev_at ON ev (at);
INSERT INTO ev VALUES (1, '2024-01-01 10:00+00', '2024-01-01', '1 hour', '10:00'), (2, '2024-01-02 11:30+00', '2024-01-02', '90 minutes', '11:30'), (3, '2023-12-31 23:59:59+00', NULL, '1 day', '23:59:59'), (4, '2024-06-15 00:00+00', '2024-06-15', '-30 minutes', NULL), (5, 'infinity', 'infinity', '1 mon', '00:00');
SELECT id, at, d, dur, t FROM ev ORDER BY at;
SELECT id FROM ev WHERE at >= '2024-01-01' AND at < '2024-01-03' ORDER BY id;
SELECT id FROM ev WHERE d BETWEEN '2024-01-01' AND '2024-12-31' ORDER BY d DESC;
SELECT min(at), max(at), min(d), max(dur), sum(dur), avg(dur), count(t) FROM ev WHERE id < 5;
SELECT date_trunc('month', at) AS m, count(*) FROM ev WHERE id < 5 GROUP BY 1 ORDER BY 1;
SELECT id, at + dur AS ends, at - interval '1 day' AS before FROM ev WHERE id < 5 ORDER BY id;
UPDATE ev SET at = at + interval '1 hour' WHERE id = 1 RETURNING at;
SELECT id, extract(dow from at) AS dow, to_char(at, 'YYYY-MM-DD') FROM ev WHERE id < 5 ORDER BY id;
INSERT INTO ev VALUES (6, 'not a date', NULL, NULL, NULL);
INSERT INTO ev VALUES (7, '2024-01-01', '2024-13-01', NULL, NULL);
SELECT pg_typeof(at), pg_typeof(d), pg_typeof(dur), pg_typeof(t), pg_typeof(at - at), pg_typeof(d - d), pg_typeof(d + 1), pg_typeof(d + t) FROM ev LIMIT 1;
DROP TABLE ev;
SELECT date '2024-01-01' + interval '1 day' AT TIME ZONE 'UTC';

-- precision of the SQL value functions
SELECT localtime(3) = now()::time(3) AS lt, localtimestamp(0) = now()::timestamp(0) AS lts, current_timestamp(2) = now()::timestamptz(2) AS ct, current_timestamp = now() AS full;
SELECT pg_typeof(localtime(3)), pg_typeof(current_timestamp(1));
SELECT localtime(x);
CREATE TABLE svf (a timestamptz DEFAULT current_timestamp(3), b time DEFAULT localtime(0), c timestamp DEFAULT localtimestamp);
\d svf
INSERT INTO svf DEFAULT VALUES;
SELECT a = date_trunc('milliseconds', a), b = date_trunc('second', b::interval)::time FROM svf;
DROP TABLE svf;
