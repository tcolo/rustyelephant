"""Has a statement in a thread ended, or does it wait for another session?
The server is asked, not the clock: a slow disk is no lock."""
import time
import psycopg

control = {}


def settled(session, thread, least):
    """Until the statement that `thread` runs in `session` has ended (True) or
    waits (False). For `least` seconds it is only watched."""
    thread.join(least)
    i = session.info
    if i.port not in control:
        control[i.port] = psycopg.connect(host="127.0.0.1", port=i.port, user="postgres", dbname="postgres", autocommit=True)
    end = time.time() + 10
    while thread.is_alive() and time.time() < end:
        if control[i.port].execute("select pg_blocking_pids(%s)", (i.backend_pid,)).fetchone()[0]:
            break
        thread.join(0.02)
    return not thread.is_alive()
