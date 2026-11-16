#!/usr/bin/env bash
# Fake yt-dlp: `-J` prints the recorded original-file JSON; a download run copies the
# probe fixture to the path that follows `-o`.
for arg in "$@"; do
  if [ "$arg" = "-J" ]; then
    cat "$(dirname "$0")/ytdlp_original.json"
    exit 0
  fi
done
prev=""
out=""
for arg in "$@"; do
  if [ "$prev" = "-o" ]; then out="$arg"; fi
  prev="$arg"
done
if [ -z "$out" ]; then echo "fake yt-dlp: missing -o" >&2; exit 2; fi
cp "$(dirname "$0")/../probe/sine_44100_s16.flac" "$out"
echo "[download] 100% of 100KiB" >&2
