"""Exercise tty ownership and RAII cleanup against a real POSIX pseudoterminal."""
import os
import pty
import select
import signal
import subprocess
import sys
import termios
import time

for action, expected in [(b"/quit\r", 0), (signal.SIGTERM, 0), (b"/sessions\r", 4)]:
    master, slave = pty.openpty()
    original = termios.tcgetattr(slave)

    child = subprocess.Popen([sys.argv[1], "tui", "--origin", "http://127.0.0.1:1"],
                             stdin=slave, stdout=slave, stderr=slave)
    data = bytearray()
    limit = time.monotonic() + 5
    try:
        while b"/help" not in data and time.monotonic() < limit:
            if select.select([master], [], [], .1)[0]:
                data += os.read(master, 8192)
        assert b"/help" in data, data
        assert termios.tcgetattr(slave) != original
        if isinstance(action, bytes):
            os.write(master, action)
        else:
            child.send_signal(action)
        assert child.wait(timeout=5) == expected, data
        until = time.monotonic() + .5
        while time.monotonic() < until and select.select([master], [], [], .02)[0]:
            chunk = os.read(master, 8192)
            if not chunk:
                break
            data += chunk
        restored = termios.tcgetattr(slave)
        # Darwin sets the kernel-maintained PENDIN bit on the transition back to canonical mode.
        pendin = getattr(termios, "PENDIN", 0)
        restored[3] &= ~pendin
        original[3] &= ~pendin
        assert restored == original, (action, restored, original)
        assert b"\x1b[?1049l" in data, data
    finally:
        if child.poll() is None:
            child.kill()
            child.wait()
        os.close(master)
        os.close(slave)
