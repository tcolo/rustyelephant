"""Runs a check on Windows, which has no signals and a bash of its own:
  python tests/windows.py CHECK.py ARGUMENTS   (tests/run_checks.py does it)

What the checks do on Unix, in the words of Windows: SIGINT and SIGTERM are
Ctrl+Break, on which the server shuts down as on those, SIGKILL is
TerminateProcess(), and `bash` is Git's, not WSL's."""
import os, runpy, shutil, signal, subprocess, sys

signal.SIGKILL = 9
real = subprocess.Popen


class Popen(real):
    def __init__(self, args, *more, **kw):
        if isinstance(args, list) and args[0] == "bash":
            # (Git's bash has another /tmp than the check)
            tmp = os.path.abspath("/tmp").replace("\\", "/")
            args = [shutil.which("bash"), *[a.replace("/tmp/", tmp + "/") for a in args[1:]]]
        # Ctrl+Break goes to a process and what it started
        kw["creationflags"] = kw.get("creationflags", 0) | subprocess.CREATE_NEW_PROCESS_GROUP
        super().__init__(args, *more, **kw)

    def send_signal(self, sig):
        if self.poll() is None:
            if sig == signal.SIGKILL:
                super().terminate()
            else:
                os.kill(self.pid, signal.CTRL_BREAK_EVENT)

    def terminate(self):
        self.send_signal(signal.SIGTERM)

    def kill(self):
        self.send_signal(signal.SIGKILL)


subprocess.Popen = Popen
sys.argv = sys.argv[1:]
sys.path[0] = os.path.dirname(os.path.abspath(sys.argv[0]))
runpy.run_path(sys.argv[0], run_name="__main__")
