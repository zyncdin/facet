#!/bin/sh
# Records the clip at the top of the README: `facet demo` as it runs, from a headless browser.
#
#   cd scripts/clip && bun install
#   sh take.sh ../../target/release/facet ../../docs/assets/facet-demo.webp
#
# It plays the demo once at three quarters of its usual pauses, records 31 seconds of the
# city, and encodes them a fifth faster as an animated WebP of 960x540 at 12.5 frames a second.
set -eu
exe="$1"; out="$2"; port="${3:-7482}"
# In Git Bash on Windows the scripts are given paths a Windows program understands.
here="$(cd "$(dirname "$0")" && (pwd -W 2>/dev/null || pwd))"
take="$here/take"
"$exe" demo swarm --ui --no-open --pace 0.75 --port "$port" > "$here/demo.log" 2>&1 &
demo=$!
trap 'kill $demo 2>/dev/null || true' EXIT
sleep 1
bun "$here/record.mjs" "http://127.0.0.1:$port/" "$take" 31 1200 675 0.8 gpu
bun "$here/encode.mjs" "$take" "$out" 0.5 27.7 1.2 12.5 960 56
