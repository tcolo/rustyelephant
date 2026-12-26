"""Where PostgreSQL itself is another one on macOS or Windows than on Linux,
which rustyelephant follows everywhere: run.sh calls this there, and takes
these lines, and no others, as the same.

  platforms.py NAME REFERENCE_OUTPUT OUR_OUTPUT      (changes OUR_OUTPUT)
"""
import platform, re, sys

MAC, WINDOWS = sys.platform == "darwin", platform.system() not in ("Darwin", "Linux")
# settings with other values or defaults: what the system has, and how the
# package was built
SETTINGS = """bgwriter_flush_after checkpoint_flush_after debug_exec_backend dynamic_shared_memory_type
 file_copy_method file_extend_method io_combine_limit io_max_combine_limit io_method krb_server_keyfile
 recovery_init_sync_method server_version shared_memory_type syslog_facility timing_clock_source
 unix_socket_directories update_process_title wal_sync_method""".split()
COST = re.compile(r"\d+\.\d\d(?=\.\.|\s+rows=)")


def same(name, ref, own):
    if name == "system_settings":
        # (the widths of the table's columns are those of its longest value)
        a, b = (re.sub(r"-{3,}", "--", re.sub(r"\s+", " ", l)).strip() for l in (ref, own))
        first = a.split(" | ")[0]
        return a == b or first in SETTINGS and first == b.split(" | ")[0]
    if name == "explain_costs" and platform.machine() == "arm64":
        # a multiplication and an addition in one step are rounded once
        return COST.sub("", ref) == COST.sub("", own) and all(abs(float(x) - float(y)) < 0.011 for x, y in zip(COST.findall(ref), COST.findall(own)))
    if name == "system_views" and MAC:
        # Ireland's winter time counts as daylight saving time, or not
        return all(re.match(r" Europe/Dublin +\| GMT +\| 00:00:00 +\| [tf]$", l.rstrip()) for l in (ref, own))
    return False


name, ref, own = sys.argv[1:]
a, b = (open(f, encoding="utf-8", errors="surrogateescape", newline="").read().split("\n") for f in (ref, own))
if len(a) == len(b):
    b = [x if x == y or same(name, x, y) else y for x, y in zip(a, b)]
    with open(own, "w", encoding="utf-8", errors="surrogateescape", newline="") as f:
        f.write("\n".join(b))
