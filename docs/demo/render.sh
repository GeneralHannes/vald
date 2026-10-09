#!/usr/bin/env bash
# Re-record and render the README demos. Needs: python3, agg (asciinema), ffmpeg,
# nvim, and a release build (cargo build --release). Latency is simulated with
# VALD_LAG_MS against the built-in `local` host, so no second machine is needed.
set -euo pipefail
cd "$(dirname "$0")"
python3 scenes.py
font=${FONT:-"CaskaydiaMono NFM"}
fontfile=${FONTFILE:-$(fc-match -f '%{file}' "$font")}
for n in nvim-never nvim-adaptive shell; do
  agg --font-family "$font" --font-size 18 --theme dracula --idle-time-limit 2.5 --last-frame-duration 3 "$n.cast" "$n.gif"
done
printf 'no prediction (like ssh)  -  500 ms RTT' > /tmp/vald-l1.txt
printf 'vald  -  same 500 ms link' > /tmp/vald-l2.txt
ffmpeg -v error -y -i nvim-never.gif -i nvim-adaptive.gif -filter_complex "\
[0]pad=iw:ih+44:0:44:color=0x1e1f29,drawtext=fontfile=${fontfile}:textfile=/tmp/vald-l1.txt:fontcolor=0xff79c6:fontsize=20:x=16:y=12[a];\
[1]pad=iw:ih+44:0:44:color=0x1e1f29,drawtext=fontfile=${fontfile}:textfile=/tmp/vald-l2.txt:fontcolor=0x50fa7b:fontsize=20:x=16:y=12[b];\
[a][b]hstack=inputs=2:shortest=0,split[x][y];[x]palettegen=max_colors=64[p];[y][p]paletteuse=dither=none" -loop 0 compare.gif
rm -f nvim-never.gif nvim-adaptive.gif *.cast
echo "wrote compare.gif and shell.gif"
