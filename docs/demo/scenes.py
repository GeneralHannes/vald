import sys, os, shutil
sys.path.insert(0, os.path.dirname(__file__))
from record import record
D = os.path.join(os.path.dirname(os.path.abspath(__file__)), "scene")
V = os.environ.get("VALD", os.path.join(os.path.dirname(os.path.abspath(__file__)), "../../target/release/vald"))
def reset():
    shutil.copy(f"{D}/notes.orig", f"{D}/home/shop/notes.md")
    shutil.rmtree(f"{D}/state", ignore_errors=True)
if not os.path.exists(f"{D}/notes.orig"): shutil.copy(f"{D}/home/shop/notes.md", f"{D}/notes.orig")

nvim = [("wait", 2.0), ("type", "cd shop && nvim notes.md"), ("key", "\r"), ("wait", 2.2),
        ("key", "G"), ("wait", 0.5), ("key", "A"), ("wait", 0.5), ("key", "\r"), ("wait", 0.6),
        ("type", "- publish to the AUR and Homebrew"), ("wait", 0.4), ("key", "\x1b"), ("wait", 0.7),
        ("type", ":wq"), ("key", "\r"), ("wait", 1.2)]
only = sys.argv[1] if len(sys.argv) > 1 else None
for mode in ["never", "adaptive"] if only in (None, "nvim") else []:
    reset()
    record(f"{D}/../nvim-{mode}.cast", [V, "--predict", mode, "tty"], nvim, lag="250", speed=(0.06, 0.11))

if only in (None, "mosh"):
    reset()
    here = os.path.dirname(os.path.abspath(__file__))
    record(f"{D}/../nvim-mosh.cast", [f"{here}/mosh-demo.sh"], nvim, lag="0",
           speed=(0.06, 0.11))

def drop_connection():
    """What a network drop looks like to vald: its bridge to the session dies."""
    import glob, signal
    for att in glob.glob(f"{D}/home/.cache/vald/s/*.att"):
        for pid in map(int, open(att).read().split()):  # bridge shell, its tail and cat
            try: os.kill(pid, signal.SIGKILL)
            except ProcessLookupError: pass

if only == "roam":
    import subprocess
    reset()
    roam = [("wait", 2.0), ("type", "cd shop"), ("key", "\r"), ("wait", 0.6),
            ("type", "for i in 1 2 3 4 5 6 7 8; do echo step $i; sleep 0.6; done"), ("key", "\r"),
            ("wait", 1.5), ("call", drop_connection), ("wait", 5.5),
            ("type", "echo still in $(basename $PWD)"), ("key", "\r"), ("wait", 1.5)]
    record(f"{D}/../roam.cast", [V], roam, cols=72, rows=18)

if only not in (None, "shell"):
    sys.exit()
reset()
shell = [("wait", 2.0), ("type", "cd sh"), ("key", "\t"), ("wait", 0.5), ("key", "\r"), ("wait", 0.7),
         ("type", "ls"), ("key", "\r"), ("wait", 0.8),
         ("type", "cat src/m"), ("key", "\t"), ("wait", 0.6), ("key", "\r"), ("wait", 0.9),
         ("type", "c"), ("key", "\x1b[A"), ("wait", 0.8), ("key", "\x1b[A"), ("wait", 0.8),
         ("key", "\x15"), ("type", "nvim notes.md"), ("key", "\r"), ("wait", 1.5),
         ("key", "G"), ("key", "A"), ("wait", 0.4), ("type", " (today)"), ("key", "\x1b"), ("wait", 0.5),
         ("type", ":wq"), ("key", "\r"), ("wait", 2.0), ("type", "head -3 notes.md"), ("key", "\r"), ("wait", 1.2)]
record(f"{D}/../shell.cast", [V], shell, cols=72, rows=18)
reset()
