#!/bin/bash
# Compare searching a random log on disk with searching it on zstdmemfs, from the first line to
# the last and from the last to the first. What is searched for is only in the line that comes
# last.
#
#   bench/search.sh [LINES] [DIR] [mount options...]
#
# DIR is where to put the log, on the disk to compare with. Needs root, to drop the page cache.
set -euo pipefail
cd "$(dirname "$0")/.."

lines=${1:-10000000}
dir=${2:-target/bench}
shift $(($# < 2 ? $# : 2))
runs=${RUNS:-3}
export LC_ALL=C

last='status=5[0-9]{2} .*latency=[0-9]{5}us'
first='status=5[0-9]{2} .*latency=[0-9]{6}us'

cargo build --release --examples --bins --quiet
bin=$PWD/target/release
mkdir -p "$dir"
disk=$dir/random-$lines.log
[ -e "$disk" ] || "$bin/examples/genlog" "$lines" > "$disk"

mount=$(mktemp -d)
"$bin/zstdmemfs" mount --foreground "$@" "$mount" &
trap 'umount "$mount"; wait; rmdir "$mount"' EXIT
until mountpoint -q "$mount"; do sleep 0.1; done
cp "$disk" "$mount/log"
memory=$mount/log

forward() { grep -E -m1 "$last" "$1"; }
backward() { "$bin/examples/rsearch" "$first" "$1"; }
tac_grep() { tac "$1" | grep -E -m1 "$first"; }

drop_caches() {
    local program
    sync
    echo 3 > /proc/sys/vm/drop_caches
    # The programs themselves are not to be read from disk
    for program in forward backward tac_grep; do "$program" /etc/hostname > /dev/null || true; done
}

# The median time of a few runs
measure() {
    local how=$1 file=$2 cache=$3 start found
    [ "$cache" = cold ] || cat "$file" > /dev/null
    for _ in $(seq "$runs"); do
        [ "$cache" = warm ] || drop_caches
        start=$EPOCHREALTIME
        found=$("$how" "$file" | wc -l)
        echo "$EPOCHREALTIME $start" | awk '{printf "%.2f\n", $1 - $2}'
        [ "$found" = 1 ] || { echo "$how found $found lines" >&2; exit 1; }
    done | sort -n | sed -n "$((runs / 2 + 1))p"
}

echo "$lines lines, $(stat -c %s "$disk") bytes; seconds, median of $runs runs"
echo
echo "| page cache | search | disk | zstdmemfs |"
echo "|---|---|---|---|"
for cache in cold warm; do
    for how in forward backward tac_grep; do
        echo "| $cache | $how | $(measure $how "$disk" $cache) | $(measure $how "$memory" $cache) |"
    done
done
echo
"$bin/zstdmemfs" stat "$mount"
