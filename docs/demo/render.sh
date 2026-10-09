#!/usr/bin/env bash
# Re-record and render the README demos. Needs: python3 (+ pyte for latency.py),
# agg (asciinema), ffmpeg, nvim, mosh, and a release build (cargo build --release).
# Network delay is simulated: VALD_LAG_MS for vald, udpdelay.py for mosh, 250 ms each
# way for both. Set MOSH_BIN to a directory holding mosh-server/mosh-client if needed.
set -euo pipefail
cd "$(dirname "$0")"
python3 scenes.py nvim
python3 scenes.py mosh
python3 scenes.py shell
python3 scenes.py roam
for n in nvim-never nvim-mosh nvim-adaptive; do python3 latency.py "$n.cast"; done

font=${FONT:-"CaskaydiaMono NFM"}
fontfile=${FONTFILE:-$(fc-match -f '%{file}' "$font")}
for n in nvim-never nvim-mosh nvim-adaptive shell roam; do
  agg --font-family "$font" --font-size 18 --theme dracula --idle-time-limit 2.5 --last-frame-duration 3 "$n.cast" "$n.gif"
done

# side_by_side LEFT.gif "left label" LEFT_COLOUR RIGHT.gif "right label" OUT.gif
side_by_side() {
  printf '%s' "$2" > /tmp/vald-l1.txt
  printf '%s' "$5" > /tmp/vald-l2.txt
  ffmpeg -v error -y -i "$1" -i "$4" -filter_complex "\
[0]pad=iw:ih+44:0:44:color=0x1e1f29,drawtext=fontfile=${fontfile}:textfile=/tmp/vald-l1.txt:fontcolor=$3:fontsize=20:x=16:y=12[a];\
[1]pad=iw:ih+44:0:44:color=0x1e1f29,drawtext=fontfile=${fontfile}:textfile=/tmp/vald-l2.txt:fontcolor=0x50fa7b:fontsize=20:x=16:y=12[b];\
[a][b]hstack=inputs=2:shortest=0,split[x][y];[x]palettegen=max_colors=64[p];[y][p]paletteuse=dither=none" -loop 0 "$6"
}
side_by_side nvim-never.gif "no prediction (like ssh)  -  500 ms RTT" 0xff79c6 \
             nvim-adaptive.gif "vald  -  same 500 ms link" compare.gif
side_by_side nvim-mosh.gif "mosh 1.4 (defaults)  -  500 ms RTT" 0x8be9fd \
             nvim-adaptive.gif "vald  -  same 500 ms link" compare-mosh.gif
# caption above a single recording
printf 'the network drops mid-command: vald reconnects, nothing is lost' > /tmp/vald-l1.txt
ffmpeg -v error -y -i roam.gif -filter_complex "\
[0]pad=iw:ih+44:0:44:color=0x1e1f29,drawtext=fontfile=${fontfile}:textfile=/tmp/vald-l1.txt:fontcolor=0x50fa7b:fontsize=20:x=16:y=12,\
split[x][y];[x]palettegen=max_colors=64[p];[y][p]paletteuse=dither=none" -loop 0 roam-captioned.gif
mv roam-captioned.gif roam.gif
rm -f nvim-never.gif nvim-mosh.gif nvim-adaptive.gif *.cast
echo "wrote compare.gif, compare-mosh.gif, shell.gif and roam.gif"
