#!/usr/bin/env bash
# Regenerates every showcase image from real program output. Offline: no network, no keys.
# Usage: docs/showcase/make-screenshots.sh [--text|--render]   (default: both)
#   --text    run each command below into docs/showcase/<name>.txt   (needs cargo)
#   --render  turn each .txt into an SVG terminal frame and a PNG    (needs rsvg-convert, from librsvg)
set -euo pipefail
cd "$(dirname "$0")/../.."
out=docs/showcase
stage=${1:-all}
shots=(
  "showcase|cargo run -q --example showcase"
)
for shot in "${shots[@]}"; do
  name=${shot%%|*}; cmd=${shot#*|}; txt=$out/$name.txt; svg=$out/$name.svg
  if [ "$stage" != --render ]; then bash -o pipefail -c "$cmd" > "$txt"; fi
  [ "$stage" != --text ] || continue
  width=$({ echo "$ $cmd"; cat "$txt"; } | awk '{ if (length > m) m = length } END { print (m < 60 ? 60 : m) * 11 + 56 }')
  lines=$(wc -l < "$txt"); height=$((lines * 26 + 86))
  esc() { sed -e 's/&/\&amp;/g' -e 's/</\&lt;/g' -e 's/>/\&gt;/g'; }
  {
    printf '<svg xmlns="http://www.w3.org/2000/svg" width="%s" height="%s" font-family="Menlo, Monaco, Courier New, monospace" font-size="18">\n' "$width" "$height"
    printf '<rect width="%s" height="%s" rx="12" fill="#1e2127"/>\n' "$width" "$height"
    printf '<circle cx="28" cy="26" r="7" fill="#ff5f56"/><circle cx="52" cy="26" r="7" fill="#ffbd2e"/><circle cx="76" cy="26" r="7" fill="#27c93f"/>\n'
    printf '<text x="28" y="66" fill="#7f848e" xml:space="preserve">$ %s</text>\n' "$(printf '%s' "$cmd" | esc)"
    y=66
    while IFS= read -r line; do
      y=$((y + 26))
      printf '<text x="28" y="%s" fill="#d7dae0" xml:space="preserve">%s</text>\n' "$y" "$(printf '%s' "$line" | esc)"
    done < "$txt"
    printf '</svg>\n'
  } > "$svg"
  rsvg-convert -w "$width" "$svg" -o "$out/$name.png"
  size=$(wc -c < "$out/$name.png"); [ "$size" -lt 300000 ] || { echo "$name.png is $size bytes (limit 300000)" >&2; exit 1; }
done
