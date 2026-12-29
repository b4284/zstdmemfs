# zstdmemfs

[English](README.md)

放在記憶體裡、內容自動以 zstd 壓縮的檔案系統，用 Rust 和 FUSE 寫成。

把大 log 複製進去之後，`grep`、`less`、`tail` 等工具都能照常讀寫，看到的是原本的內容。檔案切成一塊一塊各自壓縮，所以 seek 到任何位置都只解壓碰到的區塊，不必從頭解起。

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

**內容只存在記憶體裡。** 卸載、程式結束或重開機之後就沒有了，請把原始檔留在別處。

## 安裝

需要 Linux、Rust 1.88 以上與 C 編譯器。不需要 libfuse。一般使用者掛載時需要 `fusermount3`（多數發行版的 `fuse3` 套件），卸載用 `fusermount3 -u`。

```sh
cargo build --release
sudo install -m 755 target/release/zstdmemfs /usr/local/bin/
```

要當成 systemd 服務，用 [`contrib/zstdmemfs@.service`](contrib/zstdmemfs@.service)：

```sh
sudo cp contrib/zstdmemfs@.service /etc/systemd/system/
sudo systemctl enable --now "zstdmemfs@$(systemd-escape --path /srv/logs).service"
```

## 掛載選項

`zstdmemfs mount [選項] 掛載點` 掛載完成後就會返回，可以馬上複製檔案進去，之後由背景的程式提供服務，直到卸載為止。掛載失敗時會說明原因並以 1 結束。背景程式收到 SIGINT、SIGTERM 或 SIGHUP 也會卸載並結束。

| 選項 | 預設 | 作用 |
|---|---|---|
| `--fast[=N]` | `--fast=1` | 用 zstd 的快速等級壓縮。N 越大越快，但壓得越少 |
| `-l`, `--level N` | | 改用一般等級 1 到 22 |
| `--block-size SIZE` | `128K` | 一次壓縮多少，4K 到 4M 之間的 2 的次方。越小 seek 越快，越大通常壓得越好 |
| `-T`, `--threads N` | CPU 數 | 壓縮執行緒數 |
| `--nice N` | 比程式其他部分多 5 | 壓縮執行緒的 nice 值，-20 到 19。預設讓它們禮讓負責回應的執行緒，免得互搶 CPU |
| `--ionice CLASS[:LEVEL]` | 沿用 | 壓縮執行緒的 I/O 優先權：`idle`、`best-effort[:0-7]`、`realtime[:0-7]` |
| `--size SIZE` | `50%` | 內容壓縮後最多佔多少記憶體，可寫 `4G` 或 `25%`。滿了之後寫入會得到 ENOSPC |
| `--ttl TIME` | 不刪 | 檔案閒置這麼久就刪除，可寫 `90`（秒）、`30m`、`12h`、`7d`。個別檔案可以[另外指定](#個別檔案的-ttl) |
| `--retention SIZE` | 不刪 | 內容超過這個量就從最久沒用的檔案開始刪 |
| `--allow-other` | 關 | 讓其他使用者也能存取，仍依檔案權限檢查 |
| `-f`, `--foreground` | 關 | 留在前景執行，給 systemd 之類的服務管理程式用。訊息會寫到 stderr，而不是系統日誌 |

`--nice` 和 `--ionice` 只影響壓縮執行緒，讀取時的解壓不受影響。壓縮執行緒本身不讀寫磁碟，所以 `--ionice` 只有在記憶體被換出到 swap 時才有作用。

### 自動清掉看完的檔案

`--ttl` 和 `--retention` 預設都關閉，可以單獨用，也可以一起用：

```sh
zstdmemfs mount --ttl=12h --retention=4G /srv/logs
```

- 開啟、關閉、寫入和 `touch` 都算「用過」，`ls` 不算。
- 開著的檔案不會被刪，不論閒置多久。
- `--retention` 算的是壓縮後的大小。它會留下最後關閉的那個檔案，即使單獨一個就超過上限，這樣剛放進來的檔案不會馬上消失。只有在 `--size` 也滿了、不刪它就寫不進新資料時，才會刪到它。
- 刪掉的檔案會記在系統日誌（用 `--foreground` 時是 stderr），總數可以從 `zstdmemfs stat` 看到。空目錄會留著。

### 個別檔案的 TTL

`zstdmemfs ttl` 可以讓檔案有自己的 TTL，取代掛載時的 `--ttl`。掛載時沒有給 `--ttl` 也能用：

```console
$ zstdmemfs ttl --set 30m /srv/logs/debug.log
$ zstdmemfs ttl --set never /srv/logs/incident.log
$ zstdmemfs ttl /srv/logs/*.log
/srv/logs/app.log: 12h (default)
/srv/logs/debug.log: 30m
/srv/logs/incident.log: never
```

- 時間從設定的當下開始算，之後每次用到檔案就重新計時。查看 TTL 不算用過。
- `--set default` 會改回使用掛載時的 `--ttl`。
- 檔案改名或直接覆寫內容時，TTL 會保留。新建立的檔案一律從預設值開始，即使名稱以前用過。
- 只有檔案的擁有者和 root 可以設定。
- `--retention` 仍然有效，TTL 設為 `never` 的檔案也可能因此被刪。

## 看數字

`zstdmemfs stat PATH` 會顯示 PATH 所在的那個掛載，加上 `--json` 則輸出 JSON，大小以 byte 為單位。

| 欄位 | 意義 |
|---|---|
| `raw size` | 檔案內容壓縮前的總量，不含 hole |
| `allocated` | 內容實際配置的記憶體，含檔名與屬性，以及佔 `--size` 的比例 |
| `ratio` | 前兩者相除 |
| `process RSS` | 整個程式佔的實體記憶體，比 `allocated` 多出緩衝區、最多 16 MiB 的解壓快取，以及配置器的零頭 |
| `kept` | ttl 與 retention 的設定、有多少檔案另外指定了 ttl，以及已經刪了多少 |
| `blocks` | 壓縮過、壓不動而原樣保存、尚未壓縮的區塊數 |
| `compressed` | 掛載以來壓縮的總量，與每個執行緒的速度 |
| `decompressed` | 讀取時解壓的區塊數與平均時間，以及直接從快取拿到的次數 |

`du` 看到的是壓縮後的大小，`ls -l` 是原始大小，`df` 是佔 `--size` 多少。

## 效能

在 4 vCPU（Xeon 2.3 GHz）、15 GB 記憶體的虛擬機上量測，每次執行之間約有 25% 的誤差。

### regex 搜尋：磁碟上的原始檔與 zstdmemfs

隨機產生的 1000 萬行 log，1.6 GB。要找的內容只出現在最後才會搜到的那一行，所以每次都搜完整個檔案。單位是秒，取三次的中位數。

| page cache | 搜尋方式 | 磁碟原始檔 | zstdmemfs |
|---|---|---|---|
| cold | 由頭往尾，`grep -E` | 2.05 | 2.01 |
| cold | 由尾往頭，seek 到檔尾再逐行往回 | 1.93 | 1.99 |
| cold | 由尾往頭，`tac \| grep -E`（參考） | 10.70 | 9.35 |
| warm | 由頭往尾，`grep -E` | 1.61 | 1.62 |
| warm | 由尾往頭，seek 到檔尾再逐行往回 | 0.68 | 0.70 |
| warm | 由尾往頭，`tac \| grep -E`（參考） | 1.86 | 1.85 |

- 「cold」是先清掉 kernel 的 page cache 再搜，「warm」是整個檔案已經在 page cache 裡。
- 由尾往頭用的是 [`bench/rsearch.rs`](bench/rsearch.rs)：先 seek 到檔尾，每次往回讀 128 KiB，在裡面一行一行往回比對。它的 regex 引擎與 grep 不同，所以由頭往尾與由尾往頭的時間不能直接互比。
- 這台機器的磁碟循序讀取有 2.4 到 2.7 GB/s，很快，所以兩者差不多。瓶頸在磁碟時差距才會出現：例如循序讀取只有 200 MB/s 的磁碟，光讀完 1.6 GB 就要約 8 秒（這是計算，不是量測）。
- `tac` 在 cold cache 下特別慢，因為它每次只往回讀一小塊。

### 壓縮等級與區塊大小

同樣的隨機 log，200 萬行，325 MB。seek 是跳過 page cache、在隨機位置讀 4 KiB 的時間。

| 選項 | 壓縮比 | 寫入 MB/s | seek 中位數 µs | seek 99% µs |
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

隨機資料比真的 log 難壓。同樣的設定用在 [loghub](https://github.com/logpai/loghub) 的 16 份真實 log 樣本（共 4.3 MiB）上：

| 選項 | 壓縮比 |
|---|---|
| `--fast=1` | 7.2x |
| `--fast=3` | 6.3x |
| `--fast=10` | 4.2x |
| `--level=1` | 9.4x |
| `--level=3` | 9.3x |
| `--level=9` | 10.5x |

### 大量小檔案

複製一個有 13.6 萬個檔案的 git repository（其中 7.6 萬個是 `.git` 裡的 loose objects），再執行 `git status`。單位是秒：

| | tmpfs | zstdmemfs |
|---|---|---|
| `cp -r` | 2.0 | 10.7 |
| 第一次 `git status` | 1.1 | 4.7 |
| 之後的 `git status` | 0.08 | 0.10 |

這和壓縮關係不大：壓縮總共只用了 1.4 秒的 CPU 時間，還分散在各執行緒。時間花在來回詢問上，每建立一個檔案，kernel 大約要向程式發出四次請求，每次都等到回覆才繼續，這是 FUSE 檔案系統共通的成本。第一次 `git status` 還會重讀所有檔案，在任何檔案系統上都一樣，因為複製出來的檔案有新的 inode 編號和時間。

處理大型 repository 時，這些做法有幫助：

- 複製前先執行 `git gc`，把 loose objects 打包成一個檔案。這個 repository 的複製時間因此減半。
- 用 `xargs -P` 之類的方式同時執行多個 `cp`。同時四個比一個少花約 40% 的時間。
- 用 `cp -a` 複製，並在複製出來的 repository 設定 `git config core.checkStat minimal`。第一次 `git status` 就不必重讀檔案，只要 0.9 秒。

### 自己量

```sh
# 都需要 root，才能清掉 page cache
bench/search.sh                             # 1000 萬行，約 3 分鐘
bench/search.sh 1000000 /data --level=1     # 行數、放原始檔的目錄、掛載選項
bench/options.sh                            # 需要 fio
bench/compare.sh main                       # 和另一個版本比較：600 MB 的 log 與一個 repository
                                            # 任何一項慢了 15% 就算失敗。需要 fio
```

## 限制

- 讀過的內容會由 kernel 以未壓縮的形式留在 page cache，所以 `free` 的 buff/cache 會變大。記憶體不夠時 kernel 會自行收回。
- 正在寫入、還沒寫滿的區塊不壓縮，寫滿、換到別的區塊或關閉檔案時才壓縮。
- 改寫已壓縮區塊的一部分，要先解壓整塊再重新壓縮，適合寫一次讀多次，不適合大量隨機改寫。
- 每個檔案都要在 kernel 與程式之間來回幾次，所以複製大量小檔案要花 tmpfs 幾倍的時間。
- 不支援 extended attributes 與 ACL。

## 測試

```sh
cargo test    # 會實際掛載，需要能用 FUSE
```

另外用 [fsx](https://github.com/asomers/fsx-rs) 與 [pjdfstest](https://github.com/saidsay-so/pjdfstest) 檢查過：fsx 在 4K、64K、128K 區塊與 level 3 下的隨機讀寫都沒有資料錯誤，pjdfstest 的 398 項中 384 項通過、0 失敗，其餘 14 項沒有執行（13 項需要唯讀掛載，1 項測 hard link 數量上限）。
