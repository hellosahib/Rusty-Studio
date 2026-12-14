#!/bin/sh
# Sample a process's RSS and footprint (MB) every INTERVAL seconds, COUNT times.
# Usage: scripts/measure.sh <pid> [interval=2] [count=10]
# Prints: elapsed_s rss_mb footprint_mb, then min/max/last.
pid=$1; interval=${2:-2}; count=${3:-10}
[ -n "$pid" ] || { echo "usage: $0 <pid> [interval] [count]" >&2; exit 2; }
i=0
while [ "$i" -lt "$count" ] && kill -0 "$pid" 2>/dev/null; do
  rss=$(ps -o rss= -p "$pid" | tr -d ' ')
  fp=$(footprint "$pid" 2>/dev/null | sed -n 's/.*Footprint: \([0-9.]* [KMG]B\).*/\1/p' | head -1 | tr -d ' ')
  echo "$((i * interval)) $((rss / 1024)) ${fp:-?}"
  i=$((i + 1))
  sleep "$interval"
done | awk '{print} {r=$2; if (min==""||r<min) min=r; if (r>max) max=r; last=r} END {print "rss_mb min", min, "max", max, "last", last}'
