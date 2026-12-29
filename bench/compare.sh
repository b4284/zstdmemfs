#!/bin/bash
# Compare how fast this version is with an earlier one, to see that neither of what the file
# system is used for has become slower: one large log, and a repository of many small files.
#
#   bench/compare.sh [REVISION] [mount options...]
#
# REVISION is what to compare with, main by default. The program itself does as well. Fails if
# something has become slower by more than TOLERANCE percent. Needs root, to drop the page cache,
# git and fio(1).
set -euo pipefail
cd "$(dirname "$0")/.."

revision=${1:-main}
shift $(($# < 1 ? $# : 1))
options=("$@")
runs=${RUNS:-5}
tolerance=${TOLERANCE:-15}
# About 600 MB
lines=${LINES_OF_LOG:-3700000}
export LC_ALL=C

cargo build --release --examples --bins --quiet
bin=$PWD/target/release
dir=$PWD/target/bench
mkdir -p "$dir"
new=$bin/zstdmemfs
if [ -x "$revision" ]; then
    old=$revision
else
    commit=$(git rev-parse --short "$revision^{commit}")
    old=$dir/zstdmemfs-$commit
    if ! [ -e "$old" ]; then
        source=$(mktemp -d)
        git archive "$commit" | tar x -C "$source"
        cargo build --release --quiet --manifest-path "$source/Cargo.toml" --target-dir "$dir/build"
        cp "$dir/build/release/zstdmemfs" "$old"
        rm -r "$source"
    fi
fi

log=$dir/random-$lines.log
[ -e "$log" ] || "$bin/examples/genlog" "$lines" > "$log"
# As many files again in .git, as nothing has packed them yet
repository=$dir/repository
if ! [ -e "$repository/.git/index" ]; then
    rm -rf "$repository"
    mkdir -p "$repository"/{000..199}
    awk -v dir="$repository" '
        NR > 200 * 4000 { exit }
        NR % 40 == 1 { close(file); file = sprintf("%s/%03d/%05d", dir, (NR - 1) / 4000, NR / 40) }
        { print > file }' "$log"
    git -C "$repository" init --quiet
    git -C "$repository" -c gc.auto=0 add .
    git -C "$repository" -c gc.auto=0 -c user.name=bench -c user.email=bench@localhost \
        commit --quiet --message bench
fi

mount=$(mktemp -d)
results=$(mktemp)
trap 'mountpoint -q "$mount" && umount "$mount"; rmdir "$mount"; rm "$results"' EXIT

last='status=5[0-9]{2} .*latency=[0-9]{5}us'
first='status=5[0-9]{2} .*latency=[0-9]{6}us'

drop_caches() {
    sync
    echo 3 > /proc/sys/vm/drop_caches
    # The programs and what is copied are not to be read from disk
    cat "$bin/examples/rsearch" "$log" > /dev/null
    grep -rq "not in there" "$repository" /usr/bin/{grep,git,fio,cp,find} || true
}

record() {
    echo "$1 $2 $3" >> "$results"
}

# Note how long a command takes, in milliseconds
time_of() {
    local version=$1 what=$2 start=$EPOCHREALTIME
    shift 2
    "$@" > /dev/null
    record "$version" "$what" "$(echo "$EPOCHREALTIME $start" | awk '{printf "%.1f", ($1 - $2) * 1e3}')"
}

number() {
    "$program" stat --json "$mount" | grep -o "\"$1\": [0-9]*" | cut -d' ' -f2
}

# Closing the file waits for no compression, so wait for it here
write_log() {
    cp "$log" "$mount/log"
    until [ "$(number uncompressed_blocks)" = 0 ]; do :; done
}

try() {
    local version=$1 program=$2
    "$program" mount "${options[@]}" "$mount" &
    until mountpoint -q "$mount"; do sleep 0.05; done
    drop_caches
    time_of "$version" log:write write_log
    # Time for memory to be given back
    sleep 1.5
    record "$version" log:memory_MiB $(($(number resident_bytes) >> 20))
    drop_caches
    time_of "$version" log:search_forward grep -E -m1 "$last" "$mount/log"
    time_of "$version" log:search_forward_again grep -E -m1 "$last" "$mount/log"
    drop_caches
    time_of "$version" log:search_backward "$bin/examples/rsearch" "$first" "$mount/log"
    fio --name=seek --filename="$mount/log" --readonly --rw=randread --bs=4k --direct=1 \
        --ioengine=psync --number_ios=10000 --randseed=1 --output-format=terse --terse-version=3 |
        awk -F';' -v version="$version" '{print version, "log:10000_seeks", $9}' >> "$results"
    rm "$mount/log"

    time_of "$version" repository:copy cp -r "$repository" "$mount/repository"
    time_of "$version" repository:git_status_first git -C "$mount/repository" status
    git -C "$mount/repository" status > /dev/null
    # What the kernel keeps for a second only is not to help
    sleep 1.5
    time_of "$version" repository:git_status_again git -C "$mount/repository" status
    time_of "$version" repository:find_by_size find "$mount/repository" -size +1G
    umount "$mount"
    while pgrep --full "mount.* $mount\$" > /dev/null; do sleep 0.05; done
}

for _ in $(seq "$runs"); do
    try old "$old"
    try new "$new"
done

echo "$revision and this version; milliseconds, median of $runs runs"
echo
awk -v tolerance="$tolerance" '
    function median(version, what, sorted, n, i, j, value) {
        n = split(values[version, what], sorted, " ")
        for (i = 2; i <= n; i++) {
            value = sorted[i]
            for (j = i - 1; j >= 1 && sorted[j] + 0 > value + 0; j--) sorted[j + 1] = sorted[j]
            sorted[j + 1] = value
        }
        return sorted[int(n / 2) + 1]
    }
    {
        if (!($2 in seen)) { seen[$2] = 1; order[++count] = $2 }
        values[$1, $2] = values[$1, $2] " " $3
    }
    END {
        print "| | before | after | change |"
        print "|---|---|---|---|"
        for (i = 1; i <= count; i++) {
            before = median("old", order[i]); after = median("new", order[i])
            change = 100 * (after / before - 1)
            slower = change > tolerance
            failed += slower
            name = order[i]; gsub("_", " ", name); sub(":", ": ", name)
            printf "| %s | %.0f | %.0f | %+.0f%%%s |\n", name, before, after, change, slower ? " slower" : ""
        }
        exit failed > 0
    }' "$results"
