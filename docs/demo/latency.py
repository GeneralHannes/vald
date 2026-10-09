# For a recording: how long each typed letter took to show up on screen.
#   python3 latency.py nvim-mosh.cast [text]
import json, sys, pyte, statistics
path = sys.argv[1]
text = sys.argv[2] if len(sys.argv) > 2 else "- publish to the AUR and Homebrew"
L = open(path).read().splitlines()
h = json.loads(L[0]); s = pyte.Screen(h["width"], h["height"]); st = pyte.Stream(s)
evs = [json.loads(l) for l in L[1:]]
keys = [e for e in evs if e[1] == "i"]
# the keystrokes that typed `text`
start = next(i for i in range(len(keys)) if "".join(k[2] for k in keys[i:i+len(text)]) == text)
sent = [k[0] for k in keys[start:start+len(text)]]
shown = [None] * len(text)
for e in evs:
    if e[1] != "o": continue
    st.feed(e[2])
    screen = "\n".join(s.display)
    for n in range(len(text), 0, -1):
        if text[:n] in screen:
            for i in range(n):
                if shown[i] is None and e[0] >= sent[i]: shown[i] = e[0]
            break
lat = [round((b - a) * 1000) for a, b in zip(sent, shown) if b is not None]
print(f"{path:22} median {statistics.median(lat):4.0f} ms   max {max(lat):4} ms   per key: {lat}")
