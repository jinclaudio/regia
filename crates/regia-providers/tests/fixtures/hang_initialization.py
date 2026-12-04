#!/usr/bin/env python3
import os
import signal
import subprocess
import sys

pid_file = sys.argv[1]
# Wait for the first protocol request before exposing the test window.
sys.stdin.readline()
child = subprocess.Popen([sys.executable, "-c", "import signal; signal.signal(signal.SIGTERM, signal.SIG_IGN); signal.pause()"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
with open(pid_file, "w", encoding="utf-8") as out:
    out.write(f"{os.getpid()} {child.pid}")
signal.pause()
