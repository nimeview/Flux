#!/bin/bash
# instructions retired (see ../measure.py), best of 3
C="$(cd "$(dirname "$0")/.." && pwd)"
F="$C/../target/release/flux"
for f in "$@"; do
  best=""
  for i in 1 2 3; do
    n=$(python3 "$C/measure.py" "$F" run --quiet --vm --no-cache "$f" 2>&1 >/dev/null | sed -n "s/.*'instructions': \([0-9]*\).*/\1/p")
    if [ -z "$best" ] || [ "$n" -lt "$best" ]; then best=$n; fi
  done
  echo "$f $best"
done
