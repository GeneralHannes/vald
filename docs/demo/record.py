# Records a real vald session into an asciicast v2 file, typing at human speed.
import os, pty, time, select, struct, fcntl, termios, json, random, sys
def record(out, argv, steps, cols=64, rows=16, lag="150", env_extra=None, speed=(0.08, 0.15)):
    random.seed(7)
    D = os.path.join(os.path.dirname(os.path.abspath(__file__)), "scene")
    pid, fd = pty.fork()
    if pid == 0:
        env = dict(os.environ, HOME=f"{D}/home", SHELL="/bin/bash", VALD_CONFIG=f"{D}/vald.toml",
                   XDG_STATE_HOME=f"{D}/state", VALD_LAG_MS=lag, TERM="xterm-256color", LANG="C.UTF-8")
        env.pop("PROMPT_COMMAND", None)
        for k in list(env):
            if k.startswith(("XDG_", "NVIM")) and k != "XDG_STATE_HOME":
                env.pop(k)
        env.update(XDG_CONFIG_HOME=f"{D}/home/.config", XDG_DATA_HOME=f"{D}/home/.local/share",
                   XDG_CACHE_HOME=f"{D}/home/.cache")
        env.update(env_extra or {})
        os.chdir(f"{D}/home")
        os.execvpe(argv[0], argv, env)
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
    events, t0 = [], time.time()
    def pump(t):
        end = time.time() + t
        while time.time() < end:
            r,_,_ = select.select([fd],[],[],0.003)
            if r:
                try: data = os.read(fd, 65536)
                except OSError: return
                events.append([round(time.time()-t0, 4), "o", data.decode("utf-8", "replace")])
    for kind, val in steps:
        if kind == "wait": pump(val)
        elif kind == "type":
            for ch in val:
                events.append([round(time.time()-t0, 4), "i", ch])
                os.write(fd, ch.encode()); pump(random.uniform(*speed))
        elif kind == "until":
            # wait (up to 60 s) until the screen output contains `val`; mark that moment
            import re
            end = time.time() + 60
            while time.time() < end and not re.search(val, "".join(e[2] for e in events[-200:] if e[1] == "o")):
                pump(0.05)
            events.append([round(time.time()-t0, 4), "m", "ready"])
        elif kind == "call":
            val(); pump(0.05)
        elif kind == "key":
            events.append([round(time.time()-t0, 4), "i", val])
            os.write(fd, val.encode()); pump(0.05)
    pump(0.5)
    # Start the recording at the "ready" mark, if any: everything before plays instantly.
    mark = next((e[0] for e in events if e[1] == "m"), 0.0)
    events = [[max(0.0, round(e[0] - mark, 4)), e[1], e[2]] for e in events if e[1] != "m"]
    with open(out, "w") as f:
        f.write(json.dumps({"version": 2, "width": cols, "height": rows, "env": {"TERM": "xterm-256color"}}) + "\n")
        for e in events: f.write(json.dumps(e) + "\n")
    try: os.kill(pid, 9)
    except: pass
