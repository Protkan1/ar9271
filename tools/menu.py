"""Opens the menu in a terminal, takes a wrong choice, then leaves."""

import os
import pty
import sys

pid, terminal = pty.fork()
if pid == 0:
    os.execv(sys.argv[1], [sys.argv[1]])
text = b""


def until(what):
    global text
    while what not in text:
        text += os.read(terminal, 1000)
    before, _, text = text.partition(what)
    return before + what


shown = until("Seçiminiz: ".encode())
os.write(terminal, b"99\n")
shown += until("Seçiminiz: ".encode())
os.write(terminal, b"0\n")
_, status = os.waitpid(pid, 0)
print(shown.decode())
assert "Çıkış" in shown.decode() and "arasında" in shown.decode()
sys.exit(os.waitstatus_to_exitcode(status))
