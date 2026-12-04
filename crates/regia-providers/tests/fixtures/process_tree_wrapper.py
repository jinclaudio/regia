#!/usr/bin/env python3
"""Start a ready, TERM-ignoring descendant before execing a scripted provider."""
import os
import subprocess
import sys

pid_file, fixture, *fixture_args = sys.argv[1:]
read_fd, write_fd = os.pipe()
code = "import os,signal,sys; signal.signal(signal.SIGTERM,signal.SIG_IGN); os.write(int(sys.argv[1]),b'R'); signal.pause()"
if os.environ.get("REGIA_TREE_CHATTER"):
    code = "import os,signal,sys,time; signal.signal(signal.SIGTERM,signal.SIG_IGN); os.write(int(sys.argv[1]),b'R'); exec('while True: print(\"\",flush=True); time.sleep(0.01)')"
stdout = None if os.environ.get("REGIA_TREE_INHERIT_STDOUT") else subprocess.DEVNULL
child = subprocess.Popen([sys.executable, "-c", code, str(write_fd)], stdout=stdout, stderr=subprocess.DEVNULL, pass_fds=(write_fd,))
with open(pid_file, "w", encoding="utf-8") as output:
    output.write(f"{os.getpid()} {child.pid}")
os.close(write_fd)
assert os.read(read_fd, 1) == b"R"
os.close(read_fd)
os.execv(sys.executable, [sys.executable, fixture, *fixture_args])
