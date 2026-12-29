#!/bin/bash
# What the level and the block size do to the compression ratio, to the speed of writing and to
# the time that a seek takes.
#
#   bench/options.sh [LINES]
#
# Needs root, and fio(1).
set -euo pipefail
cd "$(dirname "$0")/.."

lines=${1:-2000000}
export LC_ALL=C

cargo build --release --examples --bins --quiet
bin=$PWD/target/release
log=$(mktemp)
mount=$(mktemp -d)
trap 'rm "$log"; rmdir "$mount"' EXIT
"$bin/examples/genlog" "$lines" > "$log"
bytes=$(stat -c %s "$log")

try() {
    local start copy ratio seek
    "$bin/zstdmemfs" mount --foreground "$@" "$mount" &
    until mountpoint -q "$mount"; do sleep 0.05; done
    cat "$log" > /dev/null
    start=$EPOCHREALTIME
    # Closing the file waits for no compression, so wait for it here
    cp "$log" "$mount/log"
    until "$bin/zstdmemfs" stat --json "$mount" | grep -q '"uncompressed_blocks": 0'; do :; done
    copy=$(echo "$EPOCHREALTIME $start $bytes" | awk '{printf "%.0f", $3 / ($1 - $2) / 1e6}')
    ratio=$("$bin/zstdmemfs" stat --json "$mount" | sed 's/.*"ratio": \([0-9.]*\).*/\1/')
    # Past the page cache, so that each read is one that the file system has to answer
    seek=$(fio --name=seek --filename="$mount/log" --readonly --rw=randread --bs=4k --direct=1 \
        --ioengine=psync --runtime=2 --time_based --output-format=terse --terse-version=3 |
        awk -F';' '{split($20, p50, "="); for (i = 18; i <= 37; i++) {split($i, p, "="); v[p[1]] = p[2]}
            print v["50.000000%"] " | " v["99.000000%"]}')
    echo "| $* | $ratio | $copy | $seek |"
    umount "$mount"
    wait
}

echo "$lines lines, $bytes bytes, $(nproc) CPUs"
echo
echo "| options | ratio | write, MB/s | seek and read 4K, median µs | 99% µs |"
echo "|---|---|---|---|---|"
for level in --fast=1 --fast=3 --fast=10 --fast=50 --level=1 --level=3 --level=9; do
    try "$level"
done
for size in 16K 32K 64K 256K 1M; do
    try --block-size="$size"
done
