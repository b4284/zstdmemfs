# zstdmemfs

[繁體中文](README.zh-TW.md)

An in-memory file system that transparently compresses its contents with zstd, written in Rust on top of FUSE.

Copy a large log into it, and `grep`, `less`, `tail` and any other tool read and write it as usual, seeing the original contents. Files are split into blocks that are compressed independently, so seeking anywhere decompresses only the blocks that are touched, never the file from its start.

```console
$ mkdir /tmp/logs
$ zstdmemfs mount /tmp/logs
$ cp app.log /tmp/logs/
$ grep -E 'status=5[0-9]{2}' /tmp/logs/app.log
$ zstdmemfs stat /tmp/logs
raw size      1.5 GiB
allocated     642.8 MiB (8.0% of the 7.9 GiB limit)
ratio         2.41x
process RSS   678.7 MiB
contents      1 files, 1 directories
kept          all files
blocks        12406 of 128 KiB: 12406 compressed, 0 incompressible, 0 not compressed yet
compression   --fast=1, 4 threads, nice 5, ionice none
compressed    1.5 GiB into 642.8 MiB, at 313.2 MiB/s per thread
decompressed  111532 blocks, 157 µs each; 669859 more were at hand
$ umount /tmp/logs
```

**The contents exist only in memory.** They are gone after an unmount, when the process ends, and after a reboot. Keep the original files somewhere else.

## Installation

Requires Linux, Rust 1.88 or later and a C compiler. libfuse is not needed. To mount as an ordinary user you need `fusermount3` (in the `fuse3` package of most distributions), and `fusermount3 -u` to unmount.

```sh
cargo build --release
sudo install -m 755 target/release/zstdmemfs /usr/local/bin/
```

To run it as a systemd service, use [`contrib/zstdmemfs@.service`](contrib/zstdmemfs@.service):

```sh
sudo cp contrib/zstdmemfs@.service /etc/systemd/system/
sudo systemctl enable --now "zstdmemfs@$(systemd-escape --path /srv/logs).service"
```

## Mount options

`zstdmemfs mount [OPTIONS] MOUNTPOINT` returns once the file system is mounted, so files can be copied in right away, and a process in the background serves it until it is unmounted. If mounting fails, the command says why and exits with 1. SIGINT, SIGTERM and SIGHUP also make the process unmount and exit.

| Option | Default | Effect |
|---|---|---|
| `--fast[=N]` | `--fast=1` | Compress with one of zstd's fast levels. A higher N is faster but compresses less |
| `-l`, `--level N` | | Use a regular level instead, 1 to 22 |
| `--block-size SIZE` | `128K` | How much to compress at a time, a power of two from 4K to 4M. Smaller blocks are faster to seek to, larger ones usually compress better |
| `-T`, `--threads N` | number of CPUs | Number of compression threads |
| `--nice N` | 5 more than the rest of the process | Nice value of the compression threads, -20 to 19. They should not keep the thread that serves requests waiting for the CPU |
| `--ionice CLASS[:LEVEL]` | inherited | I/O priority of the compression threads: `idle`, `best-effort[:0-7]` or `realtime[:0-7]` |
| `--size SIZE` | `50%` | The most memory the contents may take after compression, such as `4G` or `25%`. Once it is full, writes fail with ENOSPC |
| `--ttl TIME` | never remove | Remove files that have been idle for this long, such as `90` (seconds), `30m`, `12h` or `7d`. Single files can [have their own](#a-ttl-for-a-single-file) |
| `--retention SIZE` | never remove | Once the contents take more than this, remove files, least recently used first |
| `--allow-other` | off | Let other users in, still subject to file permissions |
| `-f`, `--foreground` | off | Stay in the foreground, for a service manager such as systemd. Messages then go to stderr rather than to the system log |

`--nice` and `--ionice` apply to the compression threads only, not to decompression when reading. The compression threads do no disk I/O of their own, so `--ionice` matters only when memory has been swapped out.

### Removing logs you are done with

`--ttl` and `--retention` are both off by default. Use either one, or both together:

```sh
zstdmemfs mount --ttl=12h --retention=4G /srv/logs
```

- Opening, closing, writing and `touch` count as use. `ls` does not.
- A file that is open is never removed, however long it has been idle.
- `--retention` counts the size after compression. It spares the file that was closed last, even if that file alone is over the limit, so that a file does not vanish right after it is copied in. That file is removed only if `--size` is reached as well and new data could not be written otherwise.
- Removed files are recorded in the system log (on stderr with `--foreground`), and `zstdmemfs stat` shows the totals. Empty directories are kept.

### A TTL for a single file

`zstdmemfs ttl` gives files a TTL of their own, which takes the place of `--ttl`. It works on a mount without `--ttl` as well:

```console
$ zstdmemfs ttl --set 30m /srv/logs/debug.log
$ zstdmemfs ttl --set never /srv/logs/incident.log
$ zstdmemfs ttl /srv/logs/*.log
/srv/logs/app.log: 12h (default)
/srv/logs/debug.log: 30m
/srv/logs/incident.log: never
```

- The time counts from the moment the TTL is set, and starts again whenever the file is used. Showing the TTL does not count as use.
- `--set default` goes back to the `--ttl` of the mount.
- A file keeps its TTL when it is renamed or overwritten in place. A new file starts with the default, even under a name that was used before.
- Only the owner of a file and root can set its TTL.
- `--retention` still applies, even to files whose TTL is `never`.

## Statistics

`zstdmemfs stat PATH` describes the mount that PATH is on. With `--json` it prints JSON, with sizes in bytes.

| Field | Meaning |
|---|---|
| `raw size` | Total size of the file contents before compression, not counting holes |
| `allocated` | Memory allocated for the contents, including names and attributes, and its share of `--size` |
| `ratio` | The first divided by the second |
| `process RSS` | Physical memory of the whole process. On top of `allocated`, this has buffers, a cache of up to 16 MiB of decompressed blocks, and allocator overhead |
| `kept` | The ttl and retention settings, how many files have a ttl of their own, and how much has been removed so far |
| `blocks` | Number of blocks that are compressed, incompressible and stored as they are, or not compressed yet |
| `compressed` | Total compressed since the mount, and the speed per thread |
| `decompressed` | Number of blocks decompressed for reads and the average time each took, and how often a block came straight from the cache |

`du` shows sizes after compression, `ls -l` shows original sizes, and `df` shows how much of `--size` is in use.

## Performance

Measured on a virtual machine with 4 vCPUs (Xeon 2.3 GHz) and 15 GB of memory. Results vary by about 25% from run to run.

### Regex search: the raw file on disk and on zstdmemfs

A randomly generated log of 10 million lines, 1.6 GB. The pattern matches only the line that the search reaches last, so every search goes through the whole file. Times are in seconds, the median of three runs.

| page cache | search | raw file on disk | zstdmemfs |
|---|---|---|---|
| cold | forward, `grep -E` | 2.05 | 2.01 |
| cold | backward, seek to the end and go back line by line | 1.93 | 1.99 |
| cold | backward, `tac \| grep -E` (for reference) | 10.70 | 9.35 |
| warm | forward, `grep -E` | 1.61 | 1.62 |
| warm | backward, seek to the end and go back line by line | 0.68 | 0.70 |
| warm | backward, `tac \| grep -E` (for reference) | 1.86 | 1.85 |

- "Cold" means that the kernel's page cache was dropped before the search, "warm" that the whole file was already in it.
- The backward search is [`bench/rsearch.rs`](bench/rsearch.rs). It seeks to the end of the file, reads backward 128 KiB at a time, and matches line by line from the last line of each chunk to the first. Its regex engine is not the one in grep, so forward and backward times are not directly comparable.
- The disk of this machine is fast, reading 2.4 to 2.7 GB/s sequentially, which is why the two are about equal. A difference appears only where the disk is the bottleneck. A disk that reads 200 MB/s, for example, needs about 8 seconds just to read 1.6 GB (calculated, not measured).
- `tac` is especially slow with a cold cache because it reads backward in small pieces.

### Compression level and block size

The same kind of random log, with 2 million lines, 325 MB. A seek is the time to read 4 KiB at a random position, bypassing the page cache.

| option | ratio | write, MB/s | seek, median µs | seek, 99th percentile µs |
|---|---|---|---|---|
| `--fast=1` | 2.41x | 1047 | 123 | 181 |
| `--fast=3` | 2.21x | 1082 | 118 | 160 |
| `--fast=10` | 1.77x | 1009 | 107 | 154 |
| `--fast=50` | 1.22x | 1208 | 69 | 109 |
| `--level=1` | 3.65x | 1165 | 136 | 177 |
| `--level=3` | 3.47x | 974 | 138 | 183 |
| `--level=9` | 3.70x | 181 | 142 | 187 |
| `--block-size=16K` | 2.32x | 764 | 37 | 64 |
| `--block-size=32K` | 2.37x | 847 | 49 | 80 |
| `--block-size=64K` | 2.40x | 900 | 74 | 123 |
| `--block-size=256K` | 2.45x | 971 | 224 | 321 |
| `--block-size=1M` | 2.43x | 948 | 724 | 1089 |

Random data is harder to compress than real logs. These are the ratios for the 16 samples of real logs from [loghub](https://github.com/logpai/loghub), 4.3 MiB in total:

| option | ratio |
|---|---|
| `--fast=1` | 7.2x |
| `--fast=3` | 6.3x |
| `--fast=10` | 4.2x |
| `--level=1` | 9.4x |
| `--level=3` | 9.3x |
| `--level=9` | 10.5x |

### Many small files

Copying a git repository of 136,000 files, 76,000 of them loose objects in `.git`, and then looking at it. Times are in seconds:

| | tmpfs | zstdmemfs |
|---|---|---|
| `cp -r` | 2.0 | 10.7 |
| first `git status` | 1.1 | 4.7 |
| `git status` after that | 0.08 | 0.10 |

Compression has little to do with it: it took 1.4 seconds of CPU time in all, spread over the threads. The time goes into asking. For every file it creates, the kernel sends about four requests to the process and waits for each answer, which any FUSE file system has to live with. The first `git status` also reads every file again, on any file system, because a copy has new inode numbers and times.

For a large repository, this helps:

- Run `git gc` before copying. It packs the loose objects into one file, which cut the time to copy this repository by half.
- Copy with several `cp` at a time, for example with `xargs -P`. Four took about 40% less time than one.
- Copy with `cp -a`, and set `git config core.checkStat minimal` in the copy. The first `git status` then does not read the files again, and took 0.9 seconds.

### Running the benchmarks

```sh
# All need root, to drop the page cache
bench/search.sh                             # 10 million lines, about 3 minutes
bench/search.sh 1000000 /data --level=1     # lines, directory for the raw file, mount options
bench/options.sh                            # needs fio
bench/compare.sh main                       # this version and another one: a 600 MB log and a
                                            # repository. Fails if anything is 15% slower. Needs fio
```

## Limitations

- The kernel keeps what has been read in its page cache, uncompressed, so buff/cache in `free` grows. The kernel reclaims it when memory runs short.
- A block that is still being written is not compressed until it is full, the writer moves on to another block, or the file is closed.
- Overwriting part of a compressed block means decompressing and recompressing all of it. This suits files that are written once and read many times, not heavy random rewriting.
- Every file costs a few round trips between the kernel and the process, so copying many small files takes several times as long as on tmpfs.
- Extended attributes and ACLs are not supported.

## Tests

```sh
cargo test    # mounts for real, so FUSE has to be usable
```

It has also been checked with [fsx](https://github.com/asomers/fsx-rs) and [pjdfstest](https://github.com/saidsay-so/pjdfstest). Random reads and writes by fsx found no data errors with blocks of 4K, 64K and 128K, nor at level 3. Of the 398 tests in pjdfstest, 384 passed and none failed. The other 14 were not run: 13 need a read-only mount, and 1 tests the maximum number of hard links.
