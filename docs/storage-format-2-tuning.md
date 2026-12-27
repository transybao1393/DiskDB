# Storage format 2: settings and measurements

This document records how a storage format 2 database is opened and read, what each setting was measured to gain and cost, how format 2 compares with format 1 in speed and size, and which costs remain. It belongs to the staged rewrite of the storage layout; the format itself is described in the README under "Storage format version".

**Status.** Format 2 is the format a new database is created in, and its on-disk layout is stable: `the_format_2_layout_is_frozen` in `tests/v2_format_test.rs` pins the bytes of every kind of record, and a change to them would be a new format version with a migration. An existing database keeps the format it was created in; `DISKDB_STORAGE_FORMAT=1` (`StorageOptions { new_database_format: 1, .. }`) still creates a format-1 database, and `diskdb migrate` converts in either direction. A release from before format 2 cannot open a format-2 database. `SMEMBERS` and `HGETALL` reply in ascending byte order in format 2 and in no particular order in format 1. The settings below are not part of the layout and may still change from one release to the next. Where this document says "the default" or "defaults" it means the default settings of a format-2 database, not the default format. The measurements were taken while format 2 was still created only on request; they compare the two formats as they are and were not repeated for the change of default. The [costs that remain](#known-remaining-costs) are the reasons one might still choose format 1.

All numbers come from one machine (see [Method](#method)). They show which of two configurations is faster on that machine and by roughly how much. They are not a statement about other hardware, and nothing here was measured on a disk that is slower than the page cache.

## Summary

Settings of a format-2 database (`StorageOptions::format2`, type `Format2Tuning`). None is part of the on-disk format; a database opens, reads and writes the same under any combination, and the combination may change between opens. A format-1 database is opened with the options it always had.

| Setting | Default | Measured effect | Cost |
|---|---|---|---|
| `prefix_extractor` with `prefix_seek` | on | Reads of up to ten entries from a collection that is not in the newer table files: 8 to 12% faster (4.4 to 3.9 µs). No effect on a collection that is in every file | 8 bytes of filter per collection and table file. Every iterator outside a collection scan must ask for total-order seek (see [Iterators](#iterators-under-the-prefix-extractor)) |
| `memtable_prefix_bloom` | on | With the two above, for a collection that is not in the memtable: whole reads 6 to 11% faster (`HGETALL` of 130 to 500 fields 36.0 to 32.8 µs). With all the defaults, reads of up to ten entries are 17 to 28% faster under a memtable than with no settings | Shares the 1.3 MiB memtable filter |
| `memtable_whole_key_filter` | on | Point reads of a key that is not in the memtable: `GET` hit 1,194 to 883 ns, `GET` miss 689 to 330 ns, `HGET`, `SISMEMBER` and `ZSCORE` 10 to 30% faster, `SADD` of 100 new members to an existing set 97 to 59 µs | 1.3 MiB per memtable. A batch of 200 new element keys 7% slower with this filter alone, 18% with the prefix bloom as well |
| `blind_set` | on | `SET` over a key in a table file: 3,315 to 2,422 ns (format 1: 2,150). Outside the block cache: 5,635 to 2,628 ns (format 1: 2,486) | A damaged header under the key is overwritten instead of reported |
| `teardown_flush_limit` | 2000 | The first read after a `DEL` of a per-element collection stays near 80 µs (99th percentile 155 µs). Without it the read grows with the number of collections removed since the last flush: 370 µs where collections are created and removed in turn, 7 ms after 100,000 removals with no other writes | One small table file per 2,000 removed collections |
| `churn_compaction_limit` with `churn_compaction_rest` | 2000, 19 | Scans of a collection whose entries were removed or replaced many times: `HGETALL` of a 1,000-field hash during 100,000 changes 4.3 ms to 0.28 ms at the median, and 8.7 ms to 0.1 ms once the changes stop; `ZRANGE 0 -1` 3.5 to 0.49 ms and 10 to 0.09 ms. Without it nothing but a compaction that happens to come brings the scan back | Background compactions of one collection's key range, each of which rewrites every table file that overlaps the memtable: about the whole database below 256 MiB (measured: 212 MiB written in 0.4 s for a 212 MiB database). At most one at a time, and after each a rest of 19 times as long as it took. Whole scans 2 to 6% slower from counting tombstones |
| `data_block_hash_index` | off | None found: point reads within the difference between two identical databases | Table files 6 to 7% larger |

The three decisions this stage had to record:

1. **Inline thresholds stay at 128 entries and 4,096 bytes.** Over the nine combinations of 32, 128, 512 entries and 1, 4, 16 KiB the mixed workload took 7.4 to 8.0 µs per command, with overlapping ranges. Larger thresholds make whole reads of mid-sized collections faster and the database up to 6% smaller, and make each change of such a collection rewrite a record of up to 16 KiB ([Thresholds](#thresholds)).
2. **`SET` does not read the old header** when the key certainly has no per-element collection. The check is `key_may_exist` on the key's directory record, which reads nothing from disk ([Blind SET](#blind-set)).
3. **A removed collection is deleted at once with one range tombstone**, as before; no graveyard sweeper. The cost that range tombstones have in the memtable is bounded by the flush limit ([Range tombstones](#range-tombstones-and-the-flush-limit)).

Format 2 against format 1, with the default settings:

- Commands that touch one entry, or ten at either end, of a per-element collection do not depend on its size: 0.7 to 4 µs at 1,000 and at 1,000,000 entries, where format 1 takes 23 to 280 µs at 1,000 and 29 to 320 ms at 1,000,000.
- `GET` is the same (879 against 879 ns from a table file). `SET` is 11 to 13% slower (2,431 against 2,150 ns over an existing key, 2,049 against 1,843 ns for a new key).
- A read of a whole collection of 130 to 500 entries is 2.1 to 2.8 times slower for hashes, sets and lists (40 against 20 µs, 31 against 11 µs, 34 against 12 µs) and about 10% faster for sorted sets and streams. At 1,000,000 entries format 2 is faster for all types but lists (80 against 40 ms).
- The mixed database is 1.24 times the size of its format-1 copy as built and 1.17 times after a full compaction. By type at 1,000,000 entries the ratio runs from 0.83 (hash) to 3.26 (sorted set); see [Size](#size).
- A collection whose entries are replaced or removed many times is slower to scan until a compaction removes the tombstones: after 100,000 changes to a 1,000-entry hash, `HGETALL` took 8.6 ms instead of 0.1 ms. Format 1 has no such effect. Since Stage 4b the engine asks for that compaction itself (`churn_compaction_limit`). In a small database that holds the scan to a few hundred microseconds while the changes go on; in a database of 212 MiB a compaction takes 0.4 s and is followed by a rest of 8 s, so under continuous changes at full speed the scan still reaches several milliseconds between two compactions, and comes back to 0.1 ms only after the changes stop ([Tombstones inside a collection](#tombstones-inside-a-collection)).

## Method

- Machine: Apple M4 Pro, 12 cores, 48 GiB memory, macOS 26.4, internal SSD. `rustc` 1.97.1, release profile, RocksDB 8.1.1 through the `rocksdb` crate 0.21.
- Every measurement is an `#[ignore]` test in `tests/v2_tuning_bench.rs`, run one at a time:

  ```bash
  cargo test --offline --release --test v2_tuning_bench <name> -- --ignored --nocapture --test-threads=1
  ```

  The names are listed at the top of that file and under each table here. `DISKDB_BENCH_SIZES`, `DISKDB_BENCH_CHURN` and `DISKDB_BENCH_SCALE` make the heavy ones smaller.
- Commands are passed to `CommandExecutor::execute` as `Request` values on one task: no socket, no parsing, no concurrency. `SyncMode::No`, so no `fsync` is in any number. The block cache is the default 64 MiB unless a table says otherwise.
- Every database is created in a temporary directory under the system's and removed at the end. Before each heavy case the test prints `memory_pressure` and `df`; free memory was 60% or more and free disk 55 GiB or more throughout.
- Unless a table says otherwise a cell is the median and, in brackets, the 99th percentile of the individual commands, in microseconds. Tables in nanoseconds give the median of whole runs and the least and greatest run.
- Setups are measured in rounds, and every other round goes through them in the opposite order. The first round is a warm-up and is not counted.
- Where one database is measured under several settings, one setup appears twice ("no settings, a second database"). The two are identical in every respect, so the difference between those two columns is what a difference between any two columns can be without meaning anything. It is up to 4% for commands on table files. Under a memtable it is larger, because the memtable's skip list is built with random tower heights and no two are alike: up to 0.4 µs for a point read, and in one pair of databases 14% for a read of ten entries.
- The table files are in the operating system's page cache in every measurement. A block-cache miss costs a copy, a checksum and an LZ4 decompression, not a disk read.

"No settings" is a format-2 database opened with the RocksDB options of a format-1 database and `Format2Tuning::NONE`. "Defaults" is `Format2Tuning::default()`.

## Settings

### Strings

`strings_by_setting`: 200,000 strings of about 60 bytes loaded, flushed and compacted; then 40,000 commands per workload on keys picked at random; seven runs, each on a new database. Nanoseconds per command, median (least..greatest).

| workload | format 1 | format 2, no settings | format 2, memtable whole-key filter only | format 2, blind SET only | format 2, defaults |
|---|---|---|---|---|---|
| GET hit, table file | 879 (846..893) | 894 (874..977) | 887 (872..986) | 884 (869..893) | 879 (869..999) |
| GET miss, table file | 246 (241..256) | 306 (297..317) | 304 (299..311) | 304 (299..310) | 305 (299..313) |
| SET over a key in the table file | 2150 (2141..2229) | 3315 (3249..3738) | 3148 (3082..3590) | 2422 (2365..2580) | 2431 (2346..3036) |
| SET new key | 1843 (1805..1984) | 2391 (2312..2436) | 2150 (2043..2245) | 2111 (2075..2137) | 2049 (2013..2525) |
| SET over a key in the memtable | 2099 (2080..2148) | 2521 (2451..2574) | 2526 (2484..2652) | 2357 (2297..2443) | 2331 (2262..2807) |
| GET hit, memtable | 638 (573..668) | 618 (581..702) | 659 (605..715) | 645 (593..660) | 628 (597..671) |
| GET hit, table file under a memtable | 1159 (1124..1363) | 1194 (1163..1264) | 883 (858..953) | 1207 (1148..1277) | 882 (865..1012) |
| GET miss under a memtable | 548 (415..656) | 689 (530..777) | 330 (324..334) | 596 (545..709) | 334 (320..356) |

The other settings, for completeness. None of them is expected to change a command on a string, and none does:

| workload | no settings | prefix extractor, total-order scans | prefix extractor, prefix scans | + memtable prefix bloom | data-block hash index only | everything on |
|---|---|---|---|---|---|---|
| GET hit, table file | 894 (874..977) | 880 (871..911) | 882 (868..967) | 883 (877..908) | 876 (865..884) | 868 (863..935) |
| GET miss, table file | 306 (297..317) | 303 (300..311) | 303 (296..312) | 306 (298..316) | 303 (296..307) | 305 (299..311) |
| SET over a key in the table file | 3315 (3249..3738) | 3290 (3242..3320) | 3347 (3280..3377) | 3286 (3230..3453) | 3308 (3282..3356) | 2390 (2352..2746) |
| SET new key | 2391 (2312..2436) | 2394 (2336..2440) | 2410 (2371..2541) | 2366 (2316..2401) | 2369 (2324..2439) | 2040 (2013..2126) |
| SET over a key in the memtable | 2521 (2451..2574) | 2517 (2477..3052) | 2517 (2500..2612) | 2560 (2457..2604) | 2501 (2474..2559) | 2328 (2243..2457) |
| GET hit, memtable | 618 (581..702) | 604 (586..657) | 625 (613..702) | 609 (586..630) | 610 (592..645) | 648 (601..681) |
| GET hit, table file under a memtable | 1194 (1163..1264) | 1184 (1149..1256) | 1277 (1144..1411) | 1179 (1148..1270) | 1158 (1132..1346) | 899 (849..986) |
| GET miss under a memtable | 689 (530..777) | 586 (500..763) | 627 (531..754) | 618 (524..724) | 589 (511..760) | 328 (323..365) |

`set_over_data_outside_the_block_cache`: 2,000,000 strings (223 to 242 MiB of table files) with a block cache of 8 MiB; 20,000 `SET`s per run on keys picked at random; five runs.

| setup | SET over an existing key | GET (for scale) | SETs that were blind |
|---|---|---|---|
| format 1 | 2486 (2242..2643) | 3151 (2773..3320) | 0 of 100000 |
| format 2, SET reads the header | 5635 (5094..5799) | 2966 (2597..3167) | 0 of 100000 |
| format 2, blind SET | 2628 (2329..2685) | 3000 (2787..3083) | 100000 of 100000 |
| format 2, defaults | 2606 (2376..3036) | 2353 (2286..2575) | 100000 of 100000 |

### A database of mixed collections

`settings_on_a_mixed_database`: 200,000 strings and 13,160 collections holding 2,810,759 entries (per type 2,000 collections of 2 to 20 entries, 600 of 130 to 500, 30 of 5,000 and 2 of 100,000). It is built in ten passes, each adding a tenth of every collection and ending in a flush, with full compactions in between, so that it ends as one compacted level and two newer files, and every per-element collection has entries in all three. Format 1 stores each collection whole at every pass. Three counted rounds; 5,000 commands per workload and round (600 for the whole reads of 130 to 500 entries, 100 for 5,000).

Everything in table files:

| workload | format 1 | no settings | no settings, a second database | prefix extractor, prefix scans | + memtable prefix bloom | memtable whole-key filter only | data-block hash index only | defaults |
|---|---|---|---|---|---|---|---|---|
| GET hit | 1.83 (4.25) | 1.75 (4.83) | 1.67 (4.88) | 1.79 (4.75) | 1.75 (5.12) | 1.71 (4.33) | 1.71 (4.62) | 1.67 (4.38) |
| GET miss | 0.21 (3.29) | 0.46 (0.96) | 0.42 (0.92) | 0.46 (0.96) | 0.42 (0.92) | 0.42 (0.92) | 0.42 (0.88) | 0.42 (0.92) |
| HGET hit | 23.5 (374) | 1.88 (3.21) | 1.88 (3.17) | 1.92 (3.25) | 1.88 (3.25) | 1.88 (3.25) | 1.83 (3.04) | 1.92 (3.21) |
| HGET miss, field | 23.5 (372) | 1.00 (2.00) | 1.00 (2.00) | 1.00 (2.04) | 1.00 (1.96) | 1.00 (1.96) | 0.96 (1.79) | 1.00 (2.00) |
| HGET miss, key | 0.21 (0.75) | 0.38 (0.88) | 0.38 (0.83) | 0.38 (0.88) | 0.38 (0.83) | 0.38 (0.88) | 0.38 (0.79) | 0.38 (0.83) |
| SISMEMBER hit | 12.4 (182) | 1.67 (3.71) | 1.62 (3.46) | 1.62 (3.67) | 1.67 (3.67) | 1.62 (3.50) | 1.62 (3.62) | 1.67 (3.50) |
| ZSCORE hit | 32.2 (600) | 1.79 (4.29) | 1.79 (4.17) | 1.79 (4.33) | 1.79 (4.38) | 1.83 (4.38) | 1.79 (4.33) | 1.79 (4.33) |
| LRANGE 10 | 9.04 (129) | 5.21 (8.75) | 5.00 (8.29) | 5.12 (9.04) | 5.12 (8.88) | 5.12 (9.54) | 5.04 (8.42) | 5.12 (9.04) |
| ZRANGE 0 9 | 36.3 (670) | 5.00 (7.04) | 4.96 (7.08) | 5.00 (7.04) | 5.04 (7.00) | 4.92 (6.71) | 4.88 (6.62) | 5.00 (7.08) |
| ZRANGE -10 -1 | 36.2 (672) | 6.62 (8.79) | 6.62 (9.96) | 6.67 (8.83) | 6.71 (8.54) | 6.54 (8.50) | 6.54 (8.46) | 6.62 (8.83) |
| XRANGE 10 | 36.2 (594) | 5.42 (10.3) | 5.54 (11.0) | 5.54 (9.71) | 5.50 (9.71) | 5.38 (10.0) | 5.42 (9.83) | 5.46 (10.8) |
| HSCAN 10 | 29.8 (461) | 5.42 (7.38) | 5.58 (8.12) | 5.54 (7.67) | 5.54 (7.71) | 5.46 (7.67) | 5.50 (7.75) | 5.38 (7.75) |
| HGETALL, 130..500 | 19.6 (29.0) | 39.9 (58.6) | 40.6 (60.8) | 40.6 (59.2) | 41.5 (61.5) | 40.3 (59.2) | 40.3 (59.6) | 40.2 (58.4) |
| SMEMBERS, 130..500 | 11.0 (17.5) | 31.0 (45.8) | 31.0 (46.0) | 31.7 (50.0) | 32.0 (47.3) | 32.0 (47.9) | 31.7 (46.9) | 31.3 (46.0) |
| LRANGE 0 -1, 130..500 | 12.3 (20.3) | 34.0 (50.2) | 33.7 (49.4) | 35.2 (57.1) | 35.0 (51.9) | 34.6 (50.8) | 34.4 (51.0) | 33.8 (48.8) |
| ZRANGE 0 -1, 130..500 | 45.8 (71.5) | 42.7 (64.3) | 42.8 (63.4) | 43.6 (68.7) | 43.1 (65.0) | 43.2 (63.9) | 42.6 (63.3) | 42.0 (62.9) |
| XRANGE - +, 130..500 | 56.0 (93.1) | 51.4 (82.5) | 51.0 (80.2) | 52.3 (86.7) | 51.2 (83.6) | 52.1 (83.6) | 51.2 (81.5) | 50.2 (79.5) |
| HGETALL, 5,000 | 289 (333) | 526 (578) | 538 (595) | 527 (564) | 528 (570) | 531 (573) | 532 (588) | 520 (566) |

The same after 100,000 other strings and 200 other collections of 300 entries were written and left in the memtable:

| workload | format 1 | no settings | no settings, a second database | prefix extractor, prefix scans | + memtable prefix bloom | memtable whole-key filter only | data-block hash index only | defaults |
|---|---|---|---|---|---|---|---|---|
| GET hit | 2.04 (3.46) | 1.83 (3.96) | 1.88 (4.29) | 1.92 (4.17) | 1.96 (4.04) | 1.71 (3.83) | 2.04 (4.12) | 1.62 (3.62) |
| GET miss | 0.38 (6.00) | 0.67 (1.17) | 0.62 (1.17) | 0.71 (1.25) | 0.79 (1.29) | 0.50 (1.00) | 0.83 (1.29) | 0.50 (1.00) |
| HGET hit | 24.0 (376) | 2.54 (3.75) | 2.38 (4.17) | 2.29 (3.62) | 2.50 (3.79) | 2.00 (3.17) | 2.38 (3.46) | 1.96 (3.17) |
| HGET miss, field | 24.0 (373) | 1.62 (2.67) | 1.42 (4.21) | 1.33 (2.46) | 1.62 (2.71) | 1.08 (2.21) | 1.50 (2.38) | 1.04 (2.00) |
| HGET miss, key | 0.38 (3.38) | 0.62 (1.12) | 0.54 (1.08) | 0.71 (1.21) | 0.71 (1.25) | 0.42 (0.92) | 0.79 (1.29) | 0.38 (0.88) |
| SISMEMBER hit | 12.5 (181) | 2.08 (4.38) | 2.00 (5.08) | 2.17 (4.50) | 2.08 (4.00) | 1.71 (3.54) | 2.29 (4.42) | 1.67 (3.50) |
| ZSCORE hit | 32.5 (601) | 2.17 (5.17) | 2.17 (5.79) | 2.29 (5.04) | 2.25 (4.71) | 1.88 (4.38) | 2.42 (5.04) | 1.83 (4.25) |
| LRANGE 10 | 9.29 (133) | 5.71 (10.0) | 5.71 (10.4) | 5.92 (9.58) | 5.88 (9.58) | 5.17 (8.67) | 6.25 (9.96) | 5.08 (8.33) |
| ZRANGE 0 9 | 36.8 (677) | 5.50 (7.38) | 5.50 (7.42) | 5.79 (7.79) | 5.75 (7.88) | 5.08 (6.79) | 6.08 (8.21) | 5.00 (7.00) |
| ZRANGE -10 -1 | 37.0 (686) | 7.25 (9.25) | 7.21 (9.42) | 7.54 (9.42) | 7.50 (10.6) | 6.75 (8.62) | 7.79 (10.1) | 6.58 (8.46) |
| XRANGE 10 | 36.3 (594) | 5.83 (10.5) | 5.88 (10.8) | 6.00 (11.0) | 5.96 (11.8) | 5.54 (9.79) | 6.38 (11.0) | 5.42 (10.3) |
| HSCAN 10 | 29.8 (460) | 6.12 (8.17) | 5.83 (8.08) | 5.88 (9.50) | 6.08 (10.6) | 5.54 (7.50) | 6.25 (8.83) | 5.46 (9.54) |
| HGETALL, 130..500 | 19.8 (29.3) | 40.9 (59.6) | 40.3 (59.8) | 42.1 (62.8) | 41.2 (61.7) | 41.0 (59.3) | 42.2 (63.8) | 40.2 (60.4) |
| SMEMBERS, 130..500 | 11.4 (18.4) | 31.5 (45.7) | 31.2 (45.6) | 32.7 (49.3) | 32.3 (48.0) | 31.5 (46.3) | 32.5 (49.0) | 31.5 (47.7) |
| LRANGE 0 -1, 130..500 | 12.8 (21.3) | 34.7 (50.2) | 34.0 (49.1) | 35.6 (52.4) | 35.3 (51.3) | 34.0 (49.9) | 35.8 (52.7) | 33.9 (49.3) |
| ZRANGE 0 -1, 130..500 | 45.4 (69.2) | 44.0 (65.0) | 43.2 (64.3) | 44.8 (66.0) | 44.0 (66.0) | 44.0 (64.7) | 45.4 (68.0) | 42.7 (63.8) |
| XRANGE - +, 130..500 | 55.2 (91.5) | 51.2 (82.7) | 50.5 (80.2) | 52.2 (84.3) | 52.1 (82.8) | 51.4 (81.0) | 53.3 (94.2) | 50.0 (79.2) |
| HGETALL, 5,000 | 289 (328) | 532 (564) | 516 (590) | 534 (582) | 529 (690) | 521 (575) | 535 (577) | 520 (557) |

Writes in that state. Each addition to a collection is removed again, untimed. `SADD 100 new members` goes to an existing set, so it reads 100 member records that do not exist; `SADD 200 members to a new key` creates a per-element set:

| workload | format 1 | no settings | no settings, a second database | prefix extractor, prefix scans | + memtable prefix bloom | memtable whole-key filter only | data-block hash index only | defaults |
|---|---|---|---|---|---|---|---|---|
| SET new key | 1.88 (2.67) | 2.96 (5.33) | 2.79 (5.38) | 2.75 (4.75) | 2.92 (6.62) | 2.46 (4.92) | 2.71 (5.38) | 2.92 (6.58) |
| HSET new field | 67.2 (1012) | 4.29 (8.33) | 4.12 (7.71) | 4.21 (7.79) | 4.29 (8.96) | 4.04 (7.71) | 4.25 (7.83) | 4.33 (9.00) |
| SADD new member | 34.0 (442) | 4.25 (7.75) | 4.17 (7.29) | 4.21 (7.42) | 4.42 (8.50) | 3.96 (7.42) | 4.33 (7.38) | 4.46 (9.46) |
| ZADD new member | 57.9 (925) | 4.83 (8.25) | 4.83 (9.00) | 5.00 (9.25) | 5.12 (9.96) | 4.79 (8.58) | 5.08 (8.38) | 5.08 (10.2) |
| SADD 100 new members | 46.8 (469) | 96.9 (140) | 97.5 (148) | 94.5 (137) | 96.6 (153) | 59.3 (87.6) | 95.6 (145) | 66.5 (103) |
| SADD 200 members to a new key | 22.9 (120) | 33.6 (49.4) | 33.6 (50.0) | 33.5 (46.7) | 34.7 (45.8) | 36.0 (57.7) | 33.0 (54.5) | 39.7 (60.0) |
| RPUSH one | 28.9 (358) | 3.38 (6.21) | 3.29 (5.92) | 3.33 (6.62) | 3.42 (5.88) | 3.50 (6.21) | 3.38 (7.62) | 3.46 (6.71) |

Size and memory (bytes):

| setup | build seconds | table bytes as built | table files per level (L0/L1/...) | table readers' memory (index and filter blocks), bytes | memtable bytes after the later writes | block cache in use, bytes | table bytes after a full compaction |
|---|---|---|---|---|---|---|---|
| format 1 | 4.9 | 50441091 | 0/1/0/0/0/0/0 | 564802 | 49285120 | 60003247 | 58169381 |
| no settings | 8.6 | 62425094 | 2/1/0/0/0/0/0 | 5392480 | 34605056 | 66951770 | 67654578 |
| no settings, a second database | 8.4 | 62425094 | 2/1/0/0/0/0/0 | 5392480 | 34605056 | 66950618 | 67654578 |
| prefix extractor, total-order scans | 8.6 | 62436568 | 2/1/0/0/0/0/0 | 5403954 | 34605056 | 66955223 | 67658744 |
| prefix extractor, prefix scans | 8.6 | 62436568 | 2/1/0/0/0/0/0 | 5403954 | 34605056 | 66950022 | 67658744 |
| + memtable prefix bloom | 8.6 | 62436568 | 2/1/0/0/0/0/0 | 5403954 | 35947296 | 66954954 | 67658744 |
| memtable whole-key filter only | 8.0 | 62425094 | 2/1/0/0/0/0/0 | 5392480 | 35947296 | 66948760 | 67654578 |
| data-block hash index only | 8.7 | 66944291 | 2/1/0/0/0/0/0 | 5428243 | 34605056 | 67049687 | 72382322 |
| blind SET only | 8.5 | 62425094 | 2/1/0/0/0/0/0 | 5392480 | 34605056 | 66953873 | 67654578 |
| everything on | 8.2 | 66955765 | 2/1/0/0/0/0/0 | 5439717 | 35947296 | 67045842 | 72386558 |
| defaults | 8.1 | 62436568 | 2/1/0/0/0/0/0 | 5403954 | 35947296 | 66950788 | 67658744 |

The last column is taken at the end, with the later writes included. Format 2 has about seventeen times as many records as format 1 here (3.5 million against 0.2 million), so the filter and index blocks that RocksDB keeps in memory for the table files are 5.4 MB instead of 0.6 MB. The format-1 database holds more in its memtable after the same writes because each write to a collection puts the whole value there.

In this database a prefix filter can rule out no file, because every collection is in every file, and the columns with the prefix settings are within the difference between the two identical databases. The memtable whole-key filter is what the "defaults" column gains here.

### Collections that are not in the newer files

`settings_on_cold_collections`: 50,000 strings and 2,010 collections (400 of 130 to 500 entries and 2 of 5,000 per type) compacted into one level; above them three table files of other strings and other collections. This is the case the prefix filter is for, and probably the common one: most collections of a database are not in its most recent files.

| workload | no settings | no settings, a second database | prefix extractor, total-order scans | prefix extractor, prefix scans | + memtable prefix bloom | memtable whole-key filter only | data-block hash index only | defaults |
|---|---|---|---|---|---|---|---|---|
| GET hit | 0.92 (2.04) | 0.96 (2.25) | 0.92 (2.46) | 0.92 (2.04) | 0.92 (2.21) | 0.92 (1.92) | 1.00 (2.08) | 0.88 (2.04) |
| GET miss | 0.29 (0.54) | 0.29 (0.54) | 0.25 (0.71) | 0.25 (0.71) | 0.25 (0.71) | 0.25 (0.54) | 0.29 (0.54) | 0.25 (0.71) |
| HGET hit | 1.75 (4.21) | 1.75 (2.62) | 1.75 (2.62) | 1.67 (2.58) | 1.75 (2.62) | 1.71 (2.67) | 1.75 (2.58) | 1.71 (2.79) |
| HGET miss, field | 1.04 (1.58) | 1.04 (1.58) | 1.04 (1.71) | 1.00 (1.50) | 1.00 (1.54) | 1.00 (1.54) | 1.00 (1.62) | 1.00 (1.58) |
| HGET miss, key | 0.29 (0.54) | 0.29 (0.71) | 0.29 (0.62) | 0.29 (0.50) | 0.29 (0.71) | 0.29 (0.54) | 0.29 (0.54) | 0.29 (0.67) |
| SISMEMBER hit | 1.46 (2.17) | 1.42 (2.12) | 1.42 (2.17) | 1.42 (2.04) | 1.42 (2.08) | 1.42 (2.04) | 1.42 (3.88) | 1.38 (2.21) |
| ZSCORE hit | 1.54 (2.33) | 1.50 (2.29) | 1.50 (2.33) | 1.50 (2.25) | 1.50 (2.25) | 1.50 (2.25) | 1.54 (4.42) | 1.46 (2.25) |
| LRANGE 10 | 4.42 (5.38) | 4.46 (5.42) | 4.33 (5.29) | 3.96 (5.29) | 4.04 (5.42) | 4.33 (5.33) | 4.42 (5.75) | 3.96 (5.38) |
| ZRANGE 0 9 | 4.42 (5.25) | 4.42 (5.29) | 4.38 (5.08) | 3.92 (4.88) | 3.96 (5.67) | 4.38 (4.92) | 4.38 (5.25) | 3.96 (5.21) |
| ZRANGE -10 -1 | 5.33 (6.12) | 5.29 (6.12) | 5.38 (6.33) | 4.83 (5.67) | 4.83 (5.88) | 5.29 (6.04) | 5.25 (6.67) | 4.83 (5.62) |
| XRANGE 10 | 4.62 (5.71) | 4.58 (5.71) | 4.71 (6.00) | 4.21 (5.50) | 4.08 (5.42) | 4.58 (5.67) | 4.54 (5.71) | 4.17 (5.67) |
| HSCAN 10 | 4.83 (6.00) | 4.83 (5.92) | 4.88 (8.00) | 4.42 (5.54) | 4.33 (5.46) | 4.75 (5.83) | 4.75 (5.88) | 4.38 (5.67) |
| HGETALL, 130..500 | 33.6 (51.5) | 33.3 (51.0) | 34.2 (53.6) | 32.6 (50.8) | 32.6 (50.0) | 33.1 (51.9) | 32.7 (50.9) | 33.5 (52.7) |
| SMEMBERS, 130..500 | 25.7 (39.7) | 25.5 (40.2) | 26.1 (40.3) | 24.9 (38.2) | 25.2 (39.3) | 25.5 (39.2) | 25.8 (39.7) | 25.5 (39.5) |
| LRANGE 0 -1, 130..500 | 27.4 (43.2) | 27.2 (42.3) | 27.8 (43.5) | 26.5 (41.4) | 27.0 (42.4) | 27.0 (42.0) | 27.3 (41.9) | 27.2 (43.1) |
| ZRANGE 0 -1, 130..500 | 32.3 (51.3) | 32.0 (50.5) | 33.5 (105) | 30.8 (48.8) | 31.2 (50.5) | 31.2 (50.1) | 31.2 (50.0) | 31.5 (53.3) |
| XRANGE - +, 130..500 | 44.9 (73.2) | 44.9 (72.6) | 45.0 (76.2) | 43.2 (70.6) | 43.7 (71.0) | 43.7 (71.0) | 43.8 (71.0) | 43.8 (70.8) |
| HGETALL, 5,000 | 477 (505) | 472 (496) | 476 (566) | 476 (531) | 469 (489) | 472 (507) | 474 (511) | 474 (503) |

The same under a memtable that holds 30,000 other strings and 100 other collections:

| workload | no settings | no settings, a second database | prefix extractor, total-order scans | prefix extractor, prefix scans | + memtable prefix bloom | memtable whole-key filter only | data-block hash index only | defaults |
|---|---|---|---|---|---|---|---|---|
| GET hit | 1.29 (2.04) | 1.08 (1.83) | 1.25 (2.00) | 1.21 (1.92) | 1.25 (2.00) | 1.00 (1.79) | 1.17 (1.92) | 0.96 (1.71) |
| GET miss | 0.62 (1.08) | 0.42 (0.79) | 0.58 (1.04) | 0.54 (1.00) | 0.58 (1.04) | 0.29 (0.75) | 0.50 (0.75) | 0.29 (0.71) |
| HGET hit | 2.42 (3.33) | 2.25 (3.21) | 2.33 (3.25) | 2.42 (3.38) | 2.00 (3.00) | 1.79 (2.75) | 2.29 (3.12) | 1.75 (2.62) |
| HGET miss, field | 1.71 (2.29) | 1.54 (2.08) | 1.62 (2.17) | 1.75 (2.33) | 1.29 (1.83) | 1.08 (1.62) | 1.58 (2.12) | 1.04 (1.62) |
| HGET miss, key | 0.67 (1.04) | 0.42 (0.83) | 0.62 (1.04) | 0.58 (1.00) | 0.58 (0.92) | 0.29 (0.67) | 0.50 (0.75) | 0.29 (0.71) |
| SISMEMBER hit | 2.00 (2.71) | 1.62 (2.29) | 2.00 (2.67) | 1.92 (2.62) | 1.83 (2.54) | 1.46 (2.08) | 1.71 (2.33) | 1.42 (2.08) |
| ZSCORE hit | 2.08 (2.83) | 1.71 (2.46) | 2.12 (2.88) | 2.04 (2.79) | 1.92 (2.71) | 1.54 (2.25) | 1.83 (2.58) | 1.50 (2.21) |
| LRANGE 10 | 5.71 (6.58) | 5.42 (6.25) | 5.54 (6.42) | 5.29 (6.33) | 4.42 (5.67) | 4.58 (5.50) | 5.46 (6.42) | 3.92 (4.92) |
| ZRANGE 0 9 | 5.54 (6.21) | 4.79 (5.54) | 5.42 (6.25) | 4.92 (5.58) | 4.79 (5.50) | 4.54 (5.46) | 5.00 (6.17) | 3.92 (4.54) |
| ZRANGE -10 -1 | 6.46 (7.25) | 5.75 (6.50) | 6.29 (7.50) | 5.79 (6.58) | 5.62 (6.38) | 5.50 (8.88) | 5.88 (7.17) | 4.79 (5.58) |
| XRANGE 10 | 5.21 (6.21) | 4.96 (5.92) | 5.21 (7.21) | 4.79 (6.12) | 4.54 (5.75) | 4.75 (8.12) | 5.08 (6.54) | 4.12 (5.08) |
| HSCAN 10 | 5.54 (6.62) | 5.42 (6.54) | 5.54 (7.62) | 5.21 (6.50) | 4.58 (5.54) | 4.92 (8.67) | 5.46 (6.71) | 4.33 (5.29) |
| HGETALL, 130..500 | 36.0 (54.5) | 35.9 (54.9) | 36.5 (56.2) | 35.5 (54.6) | 32.8 (50.5) | 35.0 (53.7) | 35.9 (55.6) | 33.0 (50.7) |
| SMEMBERS, 130..500 | 27.7 (42.5) | 27.5 (42.0) | 28.1 (43.2) | 27.0 (41.8) | 25.1 (38.5) | 27.3 (42.1) | 27.9 (42.8) | 25.0 (38.8) |
| LRANGE 0 -1, 130..500 | 30.0 (45.5) | 29.9 (45.6) | 30.5 (46.6) | 29.8 (45.2) | 26.6 (41.1) | 28.8 (44.4) | 30.5 (46.5) | 26.8 (41.3) |
| ZRANGE 0 -1, 130..500 | 34.2 (52.1) | 33.7 (52.8) | 34.5 (53.5) | 34.2 (53.7) | 31.4 (48.6) | 33.2 (52.0) | 34.2 (55.7) | 30.8 (48.2) |
| XRANGE - +, 130..500 | 48.0 (82.2) | 46.7 (75.3) | 48.3 (80.7) | 47.3 (78.1) | 43.8 (70.8) | 46.1 (74.7) | 47.0 (75.9) | 43.8 (70.9) |
| HGETALL, 5,000 | 508 (531) | 503 (537) | 519 (564) | 499 (575) | 471 (491) | 501 (554) | 505 (546) | 471 (495) |

| setup | table files per level (L0/L1/...) | table bytes |
|---|---|---|
| no settings | 3/1/0/0/0/0/0 | 22878673 |
| no settings, a second database | 3/1/0/0/0/0/0 | 22878673 |
| prefix extractor, total-order scans | 3/1/0/0/0/0/0 | 22881577 |
| prefix extractor, prefix scans | 3/1/0/0/0/0/0 | 22881577 |
| + memtable prefix bloom | 3/1/0/0/0/0/0 | 22881577 |
| memtable whole-key filter only | 3/1/0/0/0/0/0 | 22878673 |
| data-block hash index only | 3/1/0/0/0/0/0 | 24243997 |
| blind SET only | 3/1/0/0/0/0/0 | 22878673 |
| everything on | 3/1/0/0/0/0/0 | 24246901 |
| defaults | 3/1/0/0/0/0/0 | 22881577 |

### The size of the memtable filter

`memtable_filter_size`, at the level of RocksDB: 200,000 keys in a compacted table file and 300,000 other keys in the memtable. Nanoseconds per key, median of nine passes (least..greatest).

| fraction of the write buffer | filter bytes (64 MiB write buffer) | read a key that is in the table file | read a key that is nowhere | read a key that is in the memtable | write 200 new keys in one batch, per key | write one new key | write the 200 element keys of a new collection in one batch, per key |
|---|---|---|---|---|---|---|---|
| 0 | 0 | 1218 (993..1238) | 509 (377..708) | 902 (843..992) | 709 (517..1048) | 725 (646..1211) | 165 (159..168) |
| 0.005 | 335544 | 853 (796..908) | 231 (162..290) | 862 (828..904) | 601 (516..810) | 669 (587..758) | 168 (166..169) |
| 0.01 | 671088 | 835 (777..854) | 155 (144..184) | 915 (820..977) | 704 (491..883) | 712 (604..835) | 167 (164..172) |
| 0.02 | 1342177 | 786 (774..800) | 145 (142..152) | 880 (824..903) | 671 (556..875) | 715 (647..810) | 168 (163..174) |
| 0.05 | 3355443 | 792 (781..901) | 149 (142..168) | 907 (833..950) | 692 (471..812) | 691 (587..767) | 177 (173..184) |
| 0.1 | 6710886 | 822 (795..920) | 159 (156..221) | 887 (831..993) | 681 (495..1022) | 729 (629..907) | 185 (182..200) |
| 0.25 | 16777216 | 846 (825..1000) | 194 (188..252) | 929 (889..1223) | 629 (566..765) | 707 (618..788) | 220 (213..251) |

RocksDB's documentation suggests a tenth of the write buffer. A fiftieth (1.3 MiB for the default 64 MiB write buffer) reads as fast, and writing the 200 element keys of a new collection costs 168 ns a key instead of 185 (165 with no filter). The larger filter does not fit in the processor's cache, and every key written touches one line of it. `MEMTABLE_BLOOM_RATIO` in `src/storage/rocksdb_storage.rs` is therefore 0.02.

### Recommendation for each setting

**`prefix_extractor`** (the prefix of an element key is `00 01` and its collection ID; no other key has a prefix) and **`prefix_seek`** (scans inside one collection seek by prefix). On. On their own they make reads of up to ten entries from a cold collection 8 to 12% faster (`LRANGE 10` 4.42 to 3.96 µs, `ZRANGE 0 9` 4.42 to 3.92 µs, `HSCAN 10` 4.83 to 4.42 µs), because the scan skips the three table files whose filter does not hold the collection. Whole-collection reads and point reads do not change. The extractor without prefix seek changes nothing measurable; it exists as a separate switch so that the scans can be returned to total-order seek without rewriting filters. The filter grows by 8 bytes per collection and file (22,878,673 to 22,881,577 bytes). The real cost is a rule that the code must keep; see [Iterators](#iterators-under-the-prefix-extractor).

**`memtable_prefix_bloom`**. On. Under a memtable that does not hold the collection, whole reads get 6 to 11% faster than with prefix seek alone: `HGETALL` of 130 to 500 fields 35.5 to 32.8 µs, `LRANGE 0 -1` 29.8 to 26.6 µs, `HGETALL` of 5,000 fields 499 to 471 µs (the two databases with no settings: 36.0 and 35.9, 30.0 and 29.9, 508 and 503). Reads of ten entries go from 4.8–5.8 µs with prefix seek alone to 4.4–5.6 µs, which is within what two identical databases differ by; with the whole-key filter as well, which serves the read of the header, they are at 3.9–4.8 µs, 17 to 28% below the faster of the two databases with no settings. It shares the filter of the next setting.

**`memtable_whole_key_filter`**. On. Under a memtable: `GET` of a key in a table file 1,194 to 883 ns and `GET` of a missing key 689 to 330 ns (strings table); `HGET` hit 2.3–2.4 to 1.8 µs, `HGET` of a missing field 1.5–1.7 to 1.1 µs, `ZSCORE` 1.7–2.1 to 1.5 µs (cold collections, both databases with no settings). Writes that look for an entry first gain as well: `SADD` of 100 new members to an existing set 97 to 59 µs, `SET` of a new key 2,391 to 2,150 ns. Cost: 1.3 MiB per memtable (35,947,296 against 34,605,056 bytes after the same writes) and a filter insert per key written: `SADD` of 200 members to a new key 33.6 to 36.0 µs with this filter alone and to 39.7 µs with the defaults; `SADD` of 130 to a new key 22 to 24 µs in the tombstone benchmark.

**`data_block_hash_index`**. Off. Point reads did not get faster in any table (mixed, cold, or at the level of RocksDB below), and table files grew by 6 to 7% (62,425,094 to 66,944,291 bytes as built, 67,654,578 to 72,382,322 compacted, 22,878,673 to 24,243,997 in the cold database). Keys of one collection share a 10-byte prefix, so a binary search inside a block of at most 4 KiB is already short.

**`blind_set`**. On. See [Blind SET](#blind-set).

**`teardown_flush_limit`**. 2000. See [Range tombstones](#range-tombstones-and-the-flush-limit).

**`churn_compaction_limit`**. 2000, with **`churn_compaction_rest`** 19. See [Tombstones inside a collection](#tombstones-inside-a-collection).

One environment variable covers all of them: `DISKDB_FORMAT2_TUNING=off` opens a format-2 database with `Format2Tuning::NONE`. The individual switches are in `StorageOptions::format2` only. An operator needs a way to rule the settings out when a wrong result is suspected, without a new build; nobody is expected to choose among them per deployment, and each additional variable would be another combination to support.

## Format 1 against format 2

### Collections by size

`collections_by_size`: one collection of 10, 1,000 and 1,000,000 entries, stored whole and flushed. All reads are measured first, then the writes; an addition is followed by its removal, which is not timed. Microseconds, median (99th percentile). At 1,000,000 entries a format-1 command reads or rewrites the whole value, so those cells have 15 to 40 samples; the others have 6,000 (`XADD`: 150, and 15 at ten entries, because a stream cannot give an entry back).

**hash**

| command | entries | format 1 | format 2, no settings | format 2, defaults | format 2 defaults / format 1 |
|---|---|---|---|---|---|
| HSET new field | 10 | 3.83 (6.71) | 2.42 (5.38) | 2.46 (5.29) | 0.64 |
| HSET new field | 1,000 | 153 (185) | 3.00 (4.00) | 2.83 (3.54) | 1/54 |
| HSET new field | 1,000,000 | 323094 (350865) | 3.08 (4.08) | 3.04 (4.21) | 1/110,000 |
| HGET hit | 10 | 1.17 (1.33) | 0.62 (0.83) | 0.62 (0.92) | 0.53 |
| HGET hit | 1,000 | 59.9 (67.0) | 1.08 (1.25) | 1.08 (1.33) | 1/55 |
| HGET hit | 1,000,000 | 169403 (182039) | 1.79 (4.25) | 1.88 (2.46) | 1/90,000 |
| HGET miss | 10 | 1.12 (1.29) | 0.58 (0.71) | 0.58 (0.88) | 0.52 |
| HGET miss | 1,000 | 60.6 (70.2) | 0.67 (0.79) | 0.71 (0.92) | 1/85 |
| HGET miss | 1,000,000 | 166030 (184463) | 0.71 (0.96) | 0.79 (0.96) | 1/210,000 |
| HGETALL | 10 | 1.17 (1.29) | 0.92 (1.12) | 0.92 (1.25) | 0.79 |
| HGETALL | 1,000 | 47.9 (54.9) | 97.1 (108) | 96.2 (110) | 2.01 |
| HGETALL | 1,000,000 | 137312 (142399) | 97247 (104890) | 98381 (106326) | 0.72 |

**set**

| command | entries | format 1 | format 2, no settings | format 2, defaults | format 2 defaults / format 1 |
|---|---|---|---|---|---|
| SADD new member | 10 | 3.08 (5.75) | 2.17 (4.71) | 2.12 (5.00) | 0.69 |
| SADD new member | 1,000 | 82.0 (119) | 3.08 (5.88) | 2.88 (3.92) | 1/28 |
| SADD new member | 1,000,000 | 150782 (176677) | 3.12 (4.38) | 2.92 (3.67) | 1/52,000 |
| SISMEMBER hit | 10 | 0.96 (1.08) | 0.58 (0.71) | 0.54 (0.75) | 0.56 |
| SISMEMBER hit | 1,000 | 32.5 (38.7) | 1.04 (1.21) | 1.04 (1.17) | 1/31 |
| SISMEMBER hit | 1,000,000 | 89644 (115796) | 1.67 (2.21) | 1.62 (2.12) | 1/55,000 |
| SMEMBERS | 10 | 0.88 (1.00) | 0.83 (1.00) | 0.79 (1.04) | 0.90 |
| SMEMBERS | 1,000 | 27.9 (33.2) | 71.5 (79.5) | 74.2 (83.1) | 2.66 |
| SMEMBERS | 1,000,000 | 79249 (92225) | 71496 (76465) | 72220 (74749) | 0.91 |

**list**

| command | entries | format 1 | format 2, no settings | format 2, defaults | format 2 defaults / format 1 |
|---|---|---|---|---|---|
| RPUSH one | 10 | 2.92 (5.79) | 2.12 (4.83) | 2.08 (4.83) | 0.71 |
| RPUSH one | 1,000 | 67.5 (93.2) | 2.46 (2.75) | 2.67 (3.04) | 1/25 |
| RPUSH one | 1,000,000 | 73604 (76923) | 2.62 (3.25) | 2.83 (3.92) | 1/26,000 |
| LRANGE head 10 | 10 | 0.79 (0.88) | 0.75 (0.83) | 0.71 (0.92) | 0.90 |
| LRANGE head 10 | 1,000 | 22.9 (26.8) | 2.33 (2.54) | 2.33 (2.71) | 0.10 |
| LRANGE head 10 | 1,000,000 | 29354 (32748) | 2.50 (2.67) | 2.46 (2.62) | 1/12,000 |
| LRANGE middle 10 | 10 | 0.71 (0.79) | 0.62 (0.71) | 0.62 (0.75) | 0.87 |
| LRANGE middle 10 | 1,000 | 23.1 (26.5) | 2.46 (2.62) | 2.46 (2.62) | 0.11 |
| LRANGE middle 10 | 1,000,000 | 29931 (34383) | 2.58 (2.75) | 2.58 (2.71) | 1/12,000 |
| LRANGE tail 10 | 10 | 0.75 (0.92) | 0.71 (0.83) | 0.71 (0.88) | 0.95 |
| LRANGE tail 10 | 1,000 | 23.1 (25.8) | 2.54 (2.71) | 2.58 (2.75) | 0.11 |
| LRANGE tail 10 | 1,000,000 | 29349 (33865) | 2.67 (2.79) | 2.62 (2.79) | 1/11,000 |
| LRANGE 0 -1 | 10 | 0.75 (0.92) | 0.71 (0.88) | 0.71 (0.88) | 0.95 |
| LRANGE 0 -1 | 1,000 | 33.7 (37.4) | 80.8 (88.0) | 80.4 (90.3) | 2.39 |
| LRANGE 0 -1 | 1,000,000 | 40425 (42867) | 81213 (83231) | 80076 (83243) | 1.98 |

**sorted set**

| command | entries | format 1 | format 2, no settings | format 2, defaults | format 2 defaults / format 1 |
|---|---|---|---|---|---|
| ZADD new member | 10 | 3.33 (6.12) | 2.38 (5.04) | 2.29 (4.92) | 0.69 |
| ZADD new member | 1,000 | 159 (182) | 3.88 (4.88) | 3.54 (4.42) | 1/45 |
| ZADD new member | 1,000,000 | 219102 (229362) | 3.92 (5.12) | 3.71 (5.00) | 1/59,000 |
| ZSCORE hit | 10 | 0.96 (1.17) | 0.54 (0.58) | 0.54 (0.58) | 0.56 |
| ZSCORE hit | 1,000 | 102 (113) | 1.21 (1.38) | 1.21 (1.38) | 1/84 |
| ZSCORE hit | 1,000,000 | 157365 (159110) | 1.79 (4.88) | 2.79 (6.50) | 1/56,000 |
| ZRANGE head 10 | 10 | 1.38 (1.46) | 0.67 (0.71) | 0.62 (0.71) | 0.45 |
| ZRANGE head 10 | 1,000 | 113 (124) | 3.08 (3.25) | 3.08 (3.29) | 1/37 |
| ZRANGE head 10 | 1,000,000 | 233919 (245728) | 2.96 (3.08) | 3.04 (3.25) | 1/77,000 |
| ZRANGE middle 10 | 10 | 1.17 (1.29) | 0.58 (0.62) | 0.54 (0.62) | 0.46 |
| ZRANGE middle 10 | 1,000 | 113 (126) | 45.5 (54.8) | 45.6 (53.2) | 0.40 |
| ZRANGE middle 10 | 1,000,000 | 234339 (239878) | 43742 (44917) | 43977 (46345) | 0.19 |
| ZRANGE tail 10 | 10 | 1.38 (1.46) | 0.67 (0.71) | 0.67 (0.71) | 0.49 |
| ZRANGE tail 10 | 1,000 | 114 (122) | 3.79 (4.04) | 3.83 (4.04) | 1/30 |
| ZRANGE tail 10 | 1,000,000 | 234699 (246631) | 3.42 (3.62) | 3.46 (3.67) | 1/68,000 |
| ZRANGE 0 -1 | 10 | 1.38 (1.46) | 0.67 (0.75) | 0.62 (0.71) | 0.45 |
| ZRANGE 0 -1 | 1,000 | 138 (153) | 91.9 (102) | 90.9 (101) | 0.66 |
| ZRANGE 0 -1 | 1,000,000 | 286412 (297482) | 95273 (99294) | 94155 (98120) | 0.33 |

**stream**

| command | entries | format 1 | format 2, no settings | format 2, defaults | format 2 defaults / format 1 |
|---|---|---|---|---|---|
| XADD * | 10 | 6.67 (9.88) | 3.04 (9.25) | 3.04 (5.83) | 0.46 |
| XADD * | 1,000 | 283 (320) | 2.79 (6.25) | 2.96 (5.29) | 1/96 |
| XADD * | 1,000,000 | 286200 (314456) | 3.17 (11.8) | 3.17 (8.96) | 1/90,000 |
| XRANGE middle 10 | 10 | 1.88 (2.04) | 1.12 (1.21) | 1.12 (1.21) | 0.60 |
| XRANGE middle 10 | 1,000 | 102 (113) | 2.88 (3.21) | 2.83 (2.96) | 1/36 |
| XRANGE middle 10 | 1,000,000 | 120151 (122655) | 3.04 (3.21) | 3.00 (3.21) | 1/40,000 |
| XRANGE - + | 10 | 2.33 (2.42) | 1.38 (1.50) | 1.38 (1.50) | 0.59 |
| XRANGE - + | 1,000 | 169 (182) | 134 (147) | 134 (146) | 0.79 |
| XRANGE - + | 1,000,000 | 225592 (248138) | 140956 (150160) | 139956 (150810) | 0.62 |

A collection of 10 entries is inline in format 2: one record, as in format 1, in a more compact encoding.

`ZSCORE` at 1,000,000 members is not slower with the defaults than without, though one row above reads that way: the same measurement over all nine setting combinations gave 1.9 to 3.0 µs with no pattern (2.96 µs with no settings, 2.58 µs with the defaults). The sorted set is about 70 MB before compression and does not fit in the 64 MiB block cache, so the time depends on what the cache holds.

`ZRANGE` by rank reads from the nearer end of the score index, so a range in the middle of a sorted set of n members steps over n/2 index records: 46 µs at 1,000 and 44 ms at 1,000,000. `LRANGE` in the middle of a list is a seek, because a list item's key is its position.

### Whole-collection reads

`whole_collection_scan`: one hash of 100,000 fields. Nanoseconds per field, median of 15 passes.

| what | ns per field |
|---|---|
| format 1: HGETALL | 73.7 |
| format 1: HSCAN walk, COUNT 1000 | 9425.0 |
| format 1: read and decode the value (Storage::get) | 80.9 |
| format 2, no settings: HGETALL | 95.6 |
| format 2, no settings: HSCAN walk, COUNT 1000 | 111.4 |
| format 2, no settings: RocksDB iterator only, total-order seek | 52.3 |
| format 2, no settings: RocksDB iterator only, total-order, fill_cache(false) | 50.0 |
| format 2, no settings: RocksDB iterator only, total-order, readahead 2 MiB | 49.3 |
| format 2, no settings: RocksDB iterator only, total-order, pin_data | 50.9 |
| format 2, no settings: RocksDB iterator only, total-order, verify_checksums(false) | 49.9 |
| format 2, no settings: PartScan, total-order | 52.6 |
| format 2, no settings: PartScan, total-order, building the reply's strings | 103.3 |
| format 2, defaults: HGETALL | 94.5 |
| format 2, defaults: HSCAN walk, COUNT 1000 | 110.4 |
| format 2, defaults: RocksDB iterator only, total-order seek | 51.4 |
| format 2, defaults: RocksDB iterator only, prefix seek | 51.1 |
| format 2, defaults: RocksDB iterator only, total-order, fill_cache(false) | 50.2 |
| format 2, defaults: RocksDB iterator only, total-order, readahead 2 MiB | 49.9 |
| format 2, defaults: RocksDB iterator only, total-order, pin_data | 54.0 |
| format 2, defaults: RocksDB iterator only, total-order, verify_checksums(false) | 51.4 |
| format 2, defaults: PartScan, total-order | 53.9 |
| format 2, defaults: PartScan, total-order, building the reply's strings | 105.8 |
| format 2, defaults: PartScan, prefix | 53.2 |
| format 2, defaults: PartScan, prefix, building the reply's strings | 105.3 |

The RocksDB iterator takes about 50 ns per record whatever `ReadOptions` it is given (read-ahead, `fill_cache`, `pin_data`, checksums, prefix or total-order seek: 49 to 54 ns). Building the two strings of the reply for each field takes the other 50. Format 1 decodes one value at about 75 ns per field for a hash of this size, and reads a set or a list of 1,000 entries in 28 to 34 µs where format 2 takes 74 to 80 µs. No setting changes this. An `HSCAN` walk of the same hash costs format 2 about 15% more than `HGETALL`, and format 1 about 130 times its `HGETALL`.

### Size

Table bytes of one collection of `collections_by_size`, format 1 against format 2 with the defaults. Each is one table file, and a full compaction leaves it at the same size:

| type | entries | format 1 | format 2 | format 2 / format 1 |
|---|---|---|---|---|
| hash | 10 | 1,323 | 1,301 | 0.98 |
| hash | 1,000 | 11,488 | 11,927 | 1.04 |
| hash | 1,000,000 | 12,971,217 | 10,737,651 | 0.83 |
| set | 10 | 1,265 | 1,253 | 0.99 |
| set | 1,000 | 6,253 | 9,681 | 1.55 |
| set | 1,000,000 | 7,225,214 | 8,444,895 | 1.17 |
| list | 10 | 1,262 | 1,253 | 0.99 |
| list | 1,000 | 6,247 | 14,235 | 2.28 |
| list | 1,000,000 | 5,189,313 | 13,015,126 | 2.51 |
| sorted set | 10 | 1,306 | 1,294 | 0.99 |
| sorted set | 1,000 | 9,889 | 28,719 | 2.90 |
| sorted set | 1,000,000 | 9,596,536 | 31,307,098 | 3.26 |
| stream | 10 | 1,327 | 1,291 | 0.97 |
| stream | 1,000 | 10,379 | 18,680 | 1.80 |
| stream | 1,000,000 | 9,343,472 | 15,494,731 | 1.66 |

`table_options_on_a_mixed_database`: the mixed database above, format 1 against format 2 with no settings (the defaults add 11,474 bytes of prefix filter):

| format | table bytes as built | after a full compaction |
|---|---|---|
| 1 | 50441135 | 50441135 |
| 2 | 62425094 | 58962098 |
| 2 / 1 | 1.24 | 1.17 |

Where the bytes of the format-2 copy are, before compression:

| kind | records | key bytes | value bytes | bytes per record |
|---|---|---|---|---|
| directory record | 3160 | 64294 | 25280 | 28.3 |
| element, Hash, part 00 | 540524 | 14053624 | 13078656 | 50.2 |
| element, List, part 00 | 540081 | 10261539 | 8101215 | 34.0 |
| element, Set, part 00 | 542134 | 14095484 | 0 | 26.0 |
| element, Stream, part 00 | 535511 | 14458797 | 15099210 | 55.2 |
| element, ZSet, part 00 | 543230 | 14123980 | 4345840 | 34.0 |
| element, ZSet, part 01 | 543230 | 18469820 | 0 | 34.0 |
| header, Hash, inline | 2000 | 32000 | 889217 | 460.6 |
| header, Hash, per-element | 632 | 10710 | 7586 | 28.9 |
| header, List, inline | 2000 | 32000 | 359184 | 195.6 |
| header, List, per-element | 632 | 10710 | 16432 | 42.9 |
| header, Set, inline | 2000 | 30000 | 347952 | 189.0 |
| header, Set, per-element | 632 | 10078 | 7586 | 27.9 |
| header, Stream, inline | 2000 | 36000 | 723653 | 379.8 |
| header, Stream, per-element | 632 | 11974 | 17698 | 46.9 |
| header, String, raw | 200000 | 2600000 | 22298400 | 124.5 |
| header, ZSet, inline | 2000 | 44000 | 533184 | 288.6 |
| header, ZSet, per-element | 632 | 14502 | 7586 | 34.9 |
| other reserved record | 2 | 30 | 20 | 25.0 |
| all | 3461032 | 88359542 | 65858699 | 44.6 |

An element record's key is 19 bytes of overhead (`00 01`, the collection ID, the part) plus the member, field, position or ID, and it is stored once per record, where format 1 stores each member once inside one value. A sorted set stores every member twice (member to score, and score with member in the index). A list item's key is 19 bytes for an item that format 1 stores with a length prefix. This is the cost of the layout and no setting removes it.

The same records under other table options, written in key order to a fresh database and compacted. "Cached": a 512 MiB block cache after a warm-up. "Uncached": a 1 MiB block cache, so that nearly every block comes from the page cache and is verified and decompressed. Nanoseconds per record or per read, median of seven passes:

| table options | table bytes | against the server's | scan of one collection, cached, ns/record | scan, uncached | element point read, cached, ns | element point read, uncached | header point read, cached | header point read, uncached |
|---|---|---|---|---|---|---|---|---|
| the server's options (LZ4, 4 KiB blocks, restart interval 16, 10-bit whole-key bloom) | 69988774 | 1.000 | 28 | 32 | 826 | 1487 | 667 | 1200 |
| no compression | 133970760 | 1.914 | 28 | 30 | 810 | 1204 | 632 | 1142 |
| no bloom filter | 65662034 | 0.938 | 29 | 33 | 781 | 1428 | 709 | 1167 |
| + prefix extractor (prefix entries in the filter) | 69992702 | 1.000 | 29 | 33 | 860 | 1496 | 756 | 1196 |
| + data-block hash index | 74448808 | 1.064 | 29 | 33 | 845 | 1539 | 752 | 1198 |
| restart interval 4 | 75676149 | 1.081 | 29 | 34 | 779 | 1534 | 699 | 1145 |
| restart interval 64 | 68260273 | 0.975 | 28 | 31 | 969 | 1699 | 764 | 1324 |
| 16 KiB blocks | 66632261 | 0.952 | 28 | 31 | 789 | 1267 | 645 | 890 |
| 16 KiB blocks, restart interval 64 | 65075804 | 0.930 | 28 | 30 | 888 | 1515 | 848 | 1162 |
| Zstandard | 44862234 | 0.641 | 28 | 42 | 823 | 3491 | 663 | 3770 |
| Zstandard, 16 KiB blocks | 41167640 | 0.588 | 28 | 37 | 749 | 2471 | 633 | 3223 |

Zstandard would make the database 36% smaller and a point read outside the block cache 2.3 to 3.1 times slower. 16 KiB blocks would make it 5% smaller, and were not slower here, but with the files in the page cache a larger block costs only its decompression; on a device that has to read it the result may differ. Neither is adopted: both are options that format 1 shares, both change the cost of a read outside the block cache, and that cost was not measured on a disk.

### Opening

`open_time`: milliseconds to open the mixed database at a quarter of its size, median of nine (least..greatest).

| setup | table bytes | after a clean close (nothing in the log) | with about 20 MiB of unflushed writes in the log |
|---|---|---|---|
| format 1 | 101745649 | 2.1 (1.9..5.5) | 57.2 (56.7..58.8) |
| format 2, no settings (one open) | 101376638 | 1.9 (1.8..2.7) | 56.5 (55.7..57.7) |
| format 2, defaults (opened twice) | 101377672 | 3.4 (3.1..4.4) | 59.0 (58.0..59.9) |

A database is opened as format 1 first; if its marker says format 2 and the settings need other RocksDB options, it is closed and opened again. The second open costs about 1.5 ms. A new database that is to be created in format 2 is opened once.

## Decisions

### Thresholds

`inline_against_per_element`: 200 collections of one size, all inline or all per element. Every entry carries eight characters that differ from collection to collection, so that a block of records does not compress to nothing. Microseconds, median (99th percentile) of 1,000 commands (200 for "read all"); "read one or ten" is one entry for hashes, sets and sorted sets and ten for lists and streams.

**hash, short entries (about 24 bytes)**

| entries | encoding | add one | read one or ten | read all | bytes per collection |
|---|---|---|---|---|---|
| 16 | inline | 3.25 (8.29) | 0.79 (2.08) | 1.42 (2.46) | 152 |
| 16 | per element | 3.29 (6.62) | 1.33 (3.00) | 3.71 (6.83) | 246 |
| 32 | inline | 3.88 (9.21) | 1.00 (2.50) | 2.00 (4.12) | 302 |
| 32 | per element | 3.25 (8.17) | 1.38 (3.17) | 5.21 (12.8) | 430 |
| 64 | inline | 6.33 (10.3) | 1.25 (3.62) | 3.21 (5.79) | 583 |
| 64 | per element | 3.29 (8.38) | 1.38 (3.92) | 8.67 (14.2) | 797 |
| 128 | inline | 8.54 (14.7) | 1.88 (5.08) | 5.92 (8.46) | 1248 |
| 128 | per element | 3.25 (6.08) | 1.42 (3.79) | 15.0 (22.0) | 1540 |
| 256 | inline | 13.0 (21.1) | 3.17 (7.17) | 10.5 (13.9) | 2411 |
| 256 | per element | 3.25 (9.88) | 1.54 (4.42) | 28.6 (41.6) | 3004 |
| 512 | inline | 21.2 (29.6) | 5.71 (11.2) | 20.3 (26.8) | 4744 |
| 512 | per element | 3.17 (6.92) | 1.71 (4.42) | 53.8 (68.7) | 5955 |
| 2048 | inline | 66.1 (576) | 21.1 (35.2) | 82.8 (97.1) | 19011 |
| 2048 | per element | 3.38 (8.62) | 2.75 (6.25) | 212 (244) | 23623 |


**set, short entries (about 24 bytes)**

| entries | encoding | add one | read one or ten | read all | bytes per collection |
|---|---|---|---|---|---|
| 16 | inline | 2.83 (5.79) | 0.71 (1.83) | 1.04 (1.38) | 107 |
| 16 | per element | 3.12 (5.83) | 1.29 (3.04) | 3.29 (6.04) | 206 |
| 32 | inline | 3.33 (8.71) | 0.75 (2.21) | 1.33 (3.08) | 192 |
| 32 | per element | 3.33 (6.50) | 1.33 (3.29) | 4.75 (8.08) | 361 |
| 64 | inline | 4.12 (8.04) | 0.92 (3.08) | 2.00 (4.29) | 359 |
| 64 | per element | 3.29 (6.00) | 1.38 (3.29) | 7.54 (14.7) | 669 |
| 128 | inline | 6.33 (9.88) | 1.12 (3.62) | 3.12 (6.25) | 697 |
| 128 | per element | 3.25 (5.58) | 1.42 (3.50) | 13.0 (17.0) | 1288 |
| 256 | inline | 8.54 (12.0) | 1.62 (4.17) | 5.46 (7.88) | 1363 |
| 256 | per element | 3.29 (6.12) | 1.50 (3.62) | 22.7 (32.8) | 2506 |
| 512 | inline | 12.8 (20.8) | 2.58 (8.46) | 9.96 (15.8) | 2654 |
| 512 | per element | 3.21 (5.75) | 1.58 (3.83) | 42.4 (50.3) | 4945 |
| 2048 | inline | 36.7 (50.6) | 8.25 (16.7) | 37.8 (50.0) | 10513 |
| 2048 | per element | 3.17 (5.58) | 2.96 (5.88) | 170 (187) | 19592 |


**list, short entries (about 24 bytes)**

| entries | encoding | add one | read one or ten | read all | bytes per collection |
|---|---|---|---|---|---|
| 16 | inline | 2.75 (5.92) | 0.92 (3.29) | 1.00 (2.38) | 107 |
| 16 | per element | 2.88 (5.50) | 3.33 (5.92) | 3.92 (12.2) | 256 |
| 32 | inline | 2.96 (8.17) | 0.96 (2.21) | 1.29 (3.08) | 192 |
| 32 | per element | 3.04 (7.67) | 3.38 (5.29) | 5.29 (9.50) | 460 |
| 64 | inline | 3.46 (6.75) | 1.08 (2.46) | 1.83 (3.33) | 359 |
| 64 | per element | 2.75 (5.25) | 3.33 (5.38) | 7.96 (11.5) | 867 |
| 128 | inline | 5.33 (7.21) | 1.33 (3.50) | 3.00 (5.38) | 697 |
| 128 | per element | 2.83 (5.67) | 3.33 (6.29) | 12.8 (18.1) | 1685 |
| 256 | inline | 6.67 (10.3) | 1.75 (4.88) | 5.08 (9.38) | 1363 |
| 256 | per element | 2.79 (10.8) | 3.58 (6.00) | 24.0 (28.4) | 3314 |
| 512 | inline | 9.58 (16.2) | 2.71 (8.25) | 9.50 (16.9) | 2654 |
| 512 | per element | 2.79 (5.54) | 3.58 (7.00) | 43.8 (56.1) | 6577 |
| 2048 | inline | 21.9 (39.0) | 8.17 (16.3) | 35.2 (43.3) | 10513 |
| 2048 | per element | 2.83 (5.46) | 4.75 (7.46) | 180 (190) | 26170 |


**sorted set, short entries (about 24 bytes)**

| entries | encoding | add one | read one or ten | read all | bytes per collection |
|---|---|---|---|---|---|
| 16 | inline | 2.92 (5.83) | 0.71 (2.00) | 0.92 (2.21) | 145 |
| 16 | per element | 3.75 (6.21) | 1.33 (3.33) | 4.25 (6.42) | 515 |
| 32 | inline | 3.25 (6.38) | 0.79 (2.33) | 1.21 (3.25) | 279 |
| 32 | per element | 3.79 (9.00) | 1.42 (4.21) | 5.96 (23.3) | 1009 |
| 64 | inline | 5.21 (9.38) | 0.92 (2.96) | 1.71 (4.25) | 573 |
| 64 | per element | 3.79 (6.25) | 1.42 (3.62) | 9.00 (13.6) | 2007 |
| 128 | inline | 6.58 (10.5) | 1.21 (3.58) | 2.75 (5.21) | 1261 |
| 128 | per element | 3.75 (6.12) | 1.50 (3.58) | 16.8 (22.8) | 3924 |
| 256 | inline | 9.58 (11.8) | 1.83 (5.12) | 4.92 (8.29) | 2448 |
| 256 | per element | 3.96 (6.79) | 1.67 (3.79) | 31.1 (37.5) | 7690 |
| 512 | inline | 14.9 (20.0) | 3.04 (10.6) | 9.12 (15.0) | 4766 |
| 512 | per element | 3.88 (6.75) | 2.92 (3.88) | 58.8 (64.8) | 14962 |
| 2048 | inline | 41.6 (547) | 10.4 (23.2) | 36.7 (52.9) | 17907 |
| 2048 | per element | 3.92 (8.29) | 3.29 (6.42) | 216 (228) | 57831 |


**stream, short entries (about 24 bytes)**

| entries | encoding | add one | read one or ten | read all | bytes per collection |
|---|---|---|---|---|---|
| 16 | inline | 3.50 (6.67) | 1.75 (3.12) | 2.12 (3.71) | 148 |
| 16 | per element | 3.04 (5.58) | 3.29 (5.21) | 4.42 (6.38) | 299 |
| 32 | inline | 3.92 (8.62) | 2.33 (3.83) | 3.38 (5.08) | 291 |
| 32 | per element | 3.08 (5.58) | 3.46 (5.79) | 6.92 (10.4) | 569 |
| 64 | inline | 6.46 (9.04) | 3.42 (5.04) | 5.71 (7.54) | 584 |
| 64 | per element | 3.12 (5.83) | 3.46 (6.29) | 11.4 (14.8) | 1198 |
| 128 | inline | 9.04 (14.3) | 5.79 (7.42) | 10.7 (13.6) | 1268 |
| 128 | per element | 3.00 (5.54) | 3.54 (6.54) | 20.6 (25.2) | 2451 |
| 256 | inline | 14.0 (19.8) | 10.5 (15.3) | 20.7 (24.7) | 2490 |
| 256 | per element | 3.21 (5.88) | 3.67 (6.71) | 38.3 (46.3) | 4461 |
| 512 | inline | 24.9 (35.4) | 20.5 (41.3) | 41.9 (105) | 4817 |
| 512 | per element | 3.12 (5.75) | 3.83 (6.96) | 75.0 (87.7) | 8975 |
| 2048 | inline | 80.2 (114) | 84.2 (102) | 172 (191) | 19082 |
| 2048 | per element | 3.21 (8.21) | 5.33 (11.7) | 307 (358) | 32211 |

With entries about 100 bytes longer:

**hash, long entries (about 124 bytes)**

| entries | encoding | add one | read one or ten | read all | bytes per collection |
|---|---|---|---|---|---|
| 16 | inline | 5.00 (9.12) | 0.83 (3.62) | 1.38 (2.58) | 187 |
| 16 | per element | 3.25 (6.50) | 1.38 (3.33) | 3.75 (8.33) | 297 |
| 32 | inline | 6.04 (9.12) | 1.00 (2.17) | 2.08 (3.29) | 370 |
| 32 | per element | 3.33 (6.38) | 1.42 (2.83) | 5.67 (9.67) | 542 |
| 64 | inline | 8.00 (11.7) | 1.33 (2.75) | 3.33 (6.50) | 659 |
| 64 | per element | 3.29 (6.21) | 1.50 (2.79) | 9.38 (16.1) | 1021 |
| 128 | inline | 11.7 (18.2) | 1.96 (3.88) | 5.96 (8.29) | 1256 |
| 128 | per element | 3.33 (6.75) | 1.67 (3.00) | 17.5 (22.4) | 1989 |
| 256 | inline | 20.9 (33.8) | 3.29 (6.21) | 11.5 (14.5) | 2417 |
| 256 | per element | 3.38 (6.29) | 1.79 (3.04) | 33.7 (40.3) | 3923 |
| 512 | inline | 28.9 (73.3) | 5.88 (12.7) | 22.5 (31.9) | 4753 |
| 512 | per element | 3.25 (6.54) | 2.21 (3.17) | 64.9 (74.6) | 7792 |
| 2048 | inline | 107 (665) | 21.8 (36.5) | 93.4 (109) | 19069 |
| 2048 | per element | 3.46 (7.79) | 2.62 (6.12) | 247 (273) | 24948 |


**set, long entries (about 124 bytes)**

| entries | encoding | add one | read one or ten | read all | bytes per collection |
|---|---|---|---|---|---|
| 16 | inline | 4.71 (9.04) | 0.71 (2.42) | 1.04 (2.17) | 133 |
| 16 | per element | 3.46 (7.17) | 1.33 (2.58) | 3.58 (6.54) | 250 |
| 32 | inline | 6.25 (10.8) | 0.79 (3.71) | 1.46 (4.71) | 236 |
| 32 | per element | 3.38 (6.33) | 1.38 (2.71) | 5.04 (7.71) | 445 |
| 64 | inline | 7.38 (14.2) | 0.96 (3.08) | 2.21 (4.42) | 396 |
| 64 | per element | 3.25 (6.04) | 1.46 (3.50) | 8.00 (15.8) | 860 |
| 128 | inline | 9.75 (15.5) | 1.17 (3.50) | 3.46 (6.12) | 726 |
| 128 | per element | 3.38 (6.04) | 1.50 (3.67) | 13.7 (19.7) | 1674 |
| 256 | inline | 14.1 (23.6) | 1.71 (7.58) | 6.17 (10.2) | 1371 |
| 256 | per element | 3.42 (6.33) | 1.71 (4.00) | 26.7 (36.8) | 3311 |
| 512 | inline | 21.4 (35.8) | 2.79 (6.21) | 11.5 (16.4) | 2662 |
| 512 | per element | 3.42 (6.62) | 2.21 (5.21) | 53.7 (60.0) | 6569 |
| 2048 | inline | 70.4 (665) | 8.83 (19.0) | 44.3 (54.8) | 10574 |
| 2048 | per element | 3.54 (8.46) | 2.38 (5.75) | 191 (215) | 13970 |


**list, long entries (about 124 bytes)**

| entries | encoding | add one | read one or ten | read all | bytes per collection |
|---|---|---|---|---|---|
| 16 | inline | 4.38 (6.21) | 0.96 (1.88) | 1.04 (2.04) | 133 |
| 16 | per element | 2.96 (6.29) | 3.33 (5.50) | 3.88 (6.12) | 302 |
| 32 | inline | 5.50 (7.21) | 1.04 (2.17) | 1.46 (2.54) | 236 |
| 32 | per element | 2.96 (6.17) | 3.38 (5.71) | 5.25 (9.12) | 554 |
| 64 | inline | 6.62 (8.71) | 1.17 (2.38) | 2.04 (3.38) | 396 |
| 64 | per element | 3.00 (5.92) | 3.42 (5.75) | 8.67 (12.6) | 1050 |
| 128 | inline | 8.67 (12.0) | 1.42 (2.83) | 3.29 (4.88) | 726 |
| 128 | per element | 3.04 (5.92) | 3.58 (6.00) | 14.4 (20.0) | 2040 |
| 256 | inline | 12.0 (18.6) | 1.92 (4.12) | 5.92 (8.25) | 1371 |
| 256 | per element | 2.88 (5.92) | 4.12 (6.12) | 28.1 (32.9) | 4032 |
| 512 | inline | 18.4 (30.2) | 2.92 (6.25) | 10.8 (16.4) | 2662 |
| 512 | per element | 2.92 (5.88) | 4.29 (6.29) | 55.4 (64.0) | 8027 |
| 2048 | inline | 61.2 (605) | 9.17 (19.9) | 40.8 (50.8) | 10574 |
| 2048 | per element | 3.08 (6.04) | 4.58 (8.08) | 206 (224) | 27832 |


**sorted set, long entries (about 124 bytes)**

| entries | encoding | add one | read one or ten | read all | bytes per collection |
|---|---|---|---|---|---|
| 16 | inline | 4.83 (8.58) | 0.75 (1.83) | 1.00 (2.04) | 196 |
| 16 | per element | 4.04 (7.42) | 1.42 (2.92) | 4.33 (8.04) | 643 |
| 32 | inline | 5.79 (9.38) | 0.83 (2.00) | 1.33 (2.50) | 410 |
| 32 | per element | 4.08 (7.12) | 1.46 (2.88) | 6.42 (9.29) | 1217 |
| 64 | inline | 7.25 (11.2) | 1.00 (4.00) | 2.00 (4.04) | 734 |
| 64 | per element | 4.04 (7.21) | 1.58 (3.08) | 11.4 (18.5) | 2409 |
| 128 | inline | 9.71 (15.0) | 1.33 (5.42) | 3.42 (7.04) | 1399 |
| 128 | per element | 4.17 (7.33) | 2.33 (3.12) | 19.8 (25.2) | 4764 |
| 256 | inline | 15.2 (45.5) | 1.96 (4.62) | 5.79 (8.92) | 2714 |
| 256 | per element | 4.12 (7.17) | 2.50 (5.42) | 36.0 (42.2) | 9393 |
| 512 | inline | 23.2 (56.0) | 3.21 (7.67) | 10.8 (17.8) | 5283 |
| 512 | per element | 4.12 (7.42) | 2.62 (5.54) | 67.2 (79.8) | 18568 |
| 2048 | inline | 83.8 (619) | 12.2 (33.0) | 43.2 (63.9) | 20107 |
| 2048 | per element | 4.25 (7.92) | 2.83 (6.25) | 239 (261) | 55893 |


**stream, long entries (about 124 bytes)**

| entries | encoding | add one | read one or ten | read all | bytes per collection |
|---|---|---|---|---|---|
| 16 | inline | 5.50 (6.96) | 1.75 (2.92) | 2.08 (3.46) | 202 |
| 16 | per element | 3.12 (5.71) | 3.29 (5.38) | 4.46 (7.25) | 370 |
| 32 | inline | 6.67 (10.0) | 2.29 (3.46) | 3.29 (4.46) | 404 |
| 32 | per element | 3.08 (5.83) | 3.46 (5.54) | 7.08 (14.1) | 749 |
| 64 | inline | 8.83 (13.3) | 3.33 (5.04) | 5.67 (7.46) | 724 |
| 64 | per element | 3.12 (5.83) | 3.58 (6.08) | 12.3 (17.2) | 1438 |
| 128 | inline | 12.7 (19.0) | 5.75 (8.08) | 11.0 (17.1) | 1402 |
| 128 | per element | 3.12 (6.50) | 3.75 (6.46) | 22.8 (28.1) | 2824 |
| 256 | inline | 18.9 (25.7) | 10.2 (15.6) | 20.9 (27.8) | 2752 |
| 256 | per element | 3.17 (6.71) | 4.17 (6.71) | 45.0 (51.9) | 5100 |
| 512 | inline | 34.5 (97.5) | 19.5 (26.5) | 40.8 (50.2) | 5332 |
| 512 | per element | 3.08 (5.96) | 4.50 (6.62) | 88.1 (101) | 10478 |
| 2048 | inline | 118 (612) | 81.0 (102) | 171 (193) | 20998 |
| 2048 | per element | 3.25 (8.67) | 4.79 (9.04) | 337 (357) | 28820 |

- Adding one entry to an inline collection rewrites the record. Per element it is 3 to 4 µs at every size. Inline it passes that at about 32 short entries and is 5 to 9 µs at 128, 10 to 25 µs at 512, and 29 µs for 512 long hash entries (a 70 KiB record).
- Reading one entry inline is faster up to about 128 entries (hash: 1.9 against 1.4 µs at 128, the crossing is between 64 and 128), because it is one point read instead of two.
- Reading everything is 2 to 6 times faster inline at every size.
- An inline collection of 128 entries takes 32% (sorted set) to 81% (hash) of the bytes of the same collection per element.

`threshold_sweep`: 2,000 collections of 4 to 2,000 entries (648,507 entries), a third of them with long entries; 30,000 commands on collections picked at random: 40% read one entry, 30% add one entry and remove it again, 20% read ten, 10% read all. The first column pair is the threshold; "ns per command" is the median of three rounds (least..greatest).

| max entries | max bytes | ns per command | read one, µs | add and remove one, µs | read ten, µs | read all, µs | per-element collections | table bytes |
|---|---|---|---|---|---|---|---|---|
| 32 | 1024 | 7813 (7531..8225) | 2.29 (5.33) | 7.96 (13.5) | 4.79 (9.92) | 15.5 (217) | 1491 | 8074955 |
| 32 | 4096 | 8037 (7505..8123) | 2.25 (5.33) | 7.83 (13.2) | 4.58 (9.79) | 15.3 (217) | 1323 | 8053049 |
| 32 | 16384 | 7965 (7433..9215) | 2.33 (5.75) | 8.17 (15.2) | 4.71 (9.83) | 15.8 (220) | 1316 | 8051607 |
| 128 | 1024 | 7727 (7611..8180) | 2.38 (5.29) | 7.62 (12.8) | 4.79 (10.3) | 15.5 (217) | 1470 | 8075209 |
| 128 | 4096 | 7440 (7112..7687) | 2.12 (5.12) | 7.83 (13.7) | 4.17 (8.96) | 11.8 (215) | 1040 | 7950562 |
| 128 | 16384 | 7620 (7120..7670) | 2.04 (5.21) | 7.75 (18.2) | 3.46 (9.21) | 5.00 (214) | 885 | 7876703 |
| 512 | 1024 | 7801 (7547..7915) | 2.33 (5.04) | 7.71 (14.5) | 4.79 (9.71) | 15.3 (216) | 1470 | 8075209 |
| 512 | 4096 | 7604 (7384..7943) | 2.17 (5.67) | 8.08 (14.3) | 4.21 (9.96) | 10.5 (218) | 1016 | 7938450 |
| 512 | 16384 | 7908 (7529..8236) | 2.08 (10.6) | 8.12 (27.9) | 2.92 (11.6) | 4.46 (219) | 608 | 7556292 |
| all inline |  | 13148 (12966..14740) | 2.54 (62.1) | 14.0 (148) | 3.25 (61.3) | 5.00 (127) | 0 | 5037744 |
| all per element |  | 8002 (8001..8463) | 2.42 (5.46) | 7.88 (13.4) | 5.04 (9.58) | 15.0 (216) | 2000 | 8117383 |
| format 1 |  | 42193 (42186..43010) | 7.00 (173) | 27.0 (645) | 8.79 (188) | 8.62 (274) | 0 | 5286878 |

The nine settings are within 8% of each other and their ranges overlap. What moves is the balance: 512 entries and 16 KiB make "read all" three times faster at the median and the database 6% smaller, and double the 99th percentile of a change (13.7 to 27.9 µs). 128 entries and 4,096 bytes sit where a read of one entry stops being faster inline, and bound the record a change rewrites (and the log entry it writes) to 4 KiB. They stay. "All inline" and format 1 show what no bound costs.

### Blind SET

`SET` replaces whatever is at the key. If that is a per-element collection, its directory record and its element records must be deleted in the same batch, so format 2 read the old header first. That read is the whole difference to format 1: with the check replaced by a constant (an experiment, not in the tree) `SET` took 2,121 ns against 2,155 for format 1.

With `blind_set`, `SET` asks `DB::key_may_exist` for the key's directory record (`00 02` and the key) and, if the answer is no, writes the string without reading anything.

- A directory record is written in the same batch as the header of a per-element collection and deleted in the same batch as that header, so it exists exactly while the key holds a per-element collection.
- `key_may_exist` looks at the memtables and at the filters and blocks that are already in memory. It answers no only when the key is certainly absent; a filter's false positive or a block that is not in memory answers yes, and then `SET` reads the header as before.
- The command holds the key's stripe lock, so no other command can create the collection between the check and the write.

A `SET` over a per-element collection of every type, in the memtable, flushed, compacted and after a reopen, removes all of it, and the checker finds nothing left (`a_blind_set_never_orphans_a_per_element_collection`); the same with `SET`s racing conversions on the same keys from four tasks (`blind_sets_beside_conversions_on_the_same_keys_leave_no_orphans`).

What remains is 11 to 13% over format 1 when the data is in memory (2,431 against 2,150 ns), which is the cost of the check, and 5% when it is not (2,606 against 2,486 ns), where 100,000 of 100,000 `SET`s were blind. Keeping the set of keys with a directory record in memory would remove the check as well; it would cost memory per collection, a scan at open, and one more thing that must agree with the disk. It is not done.

One behaviour changes: a header that does not decode is overwritten by a blind `SET` instead of being reported as corrupt.

### Range tombstones and the flush limit

Removing a per-element collection (`DEL`, `SET` or `Storage::set` over it, expiry) writes one range tombstone over its element records, in the same batch as the deletion of its header and directory record. The alternative was a graveyard: record the collection ID, delete the header at once, and let a sweeper remove the elements later.

`teardown_tombstones`: 100,000 strings and 100 hashes of 300 fields, compacted; then 100,000 sets of 130 members. The first table of each pair is the state of the database before and after; the second follows the run in ten parts.

With no settings, each set created and deleted before the next:

| state | GET hit | GET miss | HGET hit | HGETALL of 300 | SADD of 130 to a new key | SET new key | table files | table MiB | memtable MiB |
|---|---|---|---|---|---|---|---|---|---|
| before | 0.88 (3.08) | 0.29 (0.46) | 1.42 (3.58) | 43.8 (51.3) | 21.9 (25.5) | 2.96 (4.83) | 1 | 1 | 2 |
| after, as it is | 1.38 (2.00) | 0.71 (0.92) | 2.12 (4.92) | 200 (216) | 22.9 (31.2) | 3.21 (5.96) | 3 | 2 | 15 |
| after a flush | 0.92 (1.54) | 0.42 (0.88) | 1.42 (2.08) | 45.5 (58.7) | 22.7 (32.5) | 3.00 (6.25) | 4 | 2 | 2 |
| after a full compaction | 0.88 (3.08) | 0.29 (0.38) | 1.42 (3.50) | 43.4 (51.0) | 22.3 (31.6) | 3.08 (5.83) | 1 | 1 | 2 |

| collections so far | SADD of 130 | DEL | GET straight after the DEL | worst such GET | table files | memtable MiB |
|---|---|---|---|---|---|---|
| 10000 | 22.7 (31.9) | 4.50 (9.83) | 377 (759) | 1479 | 2 | 66 |
| 20000 | 23.0 (30.8) | 4.50 (9.83) | 361 (734) | 1209 | 3 | 67 |
| 30000 | 22.7 (31.1) | 4.38 (9.54) | 369 (750) | 1596 | 4 | 68 |
| 40000 | 23.2 (33.6) | 4.38 (10.6) | 362 (761) | 1640 | 6 | 7 |
| 50000 | 22.4 (32.7) | 4.25 (9.71) | 388 (752) | 1840 | 2 | 8 |
| 60000 | 22.6 (30.9) | 4.42 (10.0) | 371 (750) | 1221 | 3 | 9 |
| 70000 | 22.3 (29.8) | 4.21 (9.12) | 366 (760) | 1461 | 4 | 10 |
| 80000 | 22.8 (32.0) | 4.29 (9.79) | 370 (781) | 2443 | 1 | 11 |
| 90000 | 22.5 (31.5) | 4.29 (9.67) | 364 (749) | 1835 | 2 | 12 |
| 100000 | 22.5 (29.3) | 4.42 (8.17) | 377 (758) | 1392 | 3 | 14 |

`DEL` takes 4.4 µs; it writes one range tombstone whatever the size of the collection. But the `GET` that follows it takes 370 µs. RocksDB keeps the range tombstones of a memtable in a sorted list that it builds on the first read after a range tombstone was written, from all the range tombstones the memtable holds. In this run the memtable fills with members and is flushed every 8,000 collections or so, and the rebuild grows to about 750 µs before each flush.

With no settings, all sets made first and compacted, then deleted one after the other, so that nothing but tombstones is written and the memtable never fills:

| state | GET hit | GET miss | HGET hit | HGETALL of 300 | SADD of 130 to a new key | SET new key | table files | table MiB | memtable MiB |
|---|---|---|---|---|---|---|---|---|---|
| before the deletes | 0.96 (2.42) | 0.29 (0.54) | 1.46 (2.83) | 42.2 (53.0) | 19.9 (28.5) | 2.88 (4.25) | 1 | 39 | 2 |
| after the deletes, as it is | 1.62 (2.21) | 0.88 (1.21) | 2.42 (3.21) | 7518 (7834) | 26.3 (45.6) | 4.46 (9.79) | 1 | 39 | 15 |
| after a flush | 1.04 (2.08) | 0.62 (1.04) | 1.58 (2.67) | 43.3 (52.4) | 22.7 (26.8) | 3.00 (8.17) | 2 | 44 | 2 |
| after a full compaction | 0.92 (3.29) | 0.29 (0.42) | 1.42 (3.83) | 41.9 (50.2) | 19.8 (28.7) | 2.83 (5.21) | 1 | 1 | 2 |

| collections deleted | DEL | GET straight after the DEL | worst such GET | HGET after that | memtable KiB |
|---|---|---|---|---|---|
| 10000 | 5.00 (10.5) | 388 (778) | 1329 | 2.75 (5.33) | 3074 |
| 20000 | 5.33 (20.1) | 1148 (1543) | 3481 | 3.29 (6.92) | 4098 |
| 30000 | 6.38 (36.2) | 1923 (2324) | 5113 | 3.67 (10.2) | 5122 |
| 40000 | 6.83 (30.2) | 2665 (3095) | 4333 | 3.83 (9.29) | 6146 |
| 50000 | 7.46 (36.2) | 3391 (3887) | 6820 | 4.00 (10.3) | 8194 |
| 60000 | 7.75 (42.5) | 4128 (4639) | 7298 | 4.12 (11.6) | 9218 |
| 70000 | 8.92 (46.0) | 4900 (5458) | 8197 | 4.42 (12.2) | 10242 |
| 80000 | 9.04 (47.5) | 5665 (6207) | 8768 | 4.46 (12.9) | 11266 |
| 90000 | 9.54 (50.4) | 6403 (6999) | 9325 | 4.46 (13.0) | 12290 |
| 100000 | 9.50 (52.8) | 7142 (7802) | 11872 | 4.50 (14.0) | 13314 |

Here the read after a `DEL` reaches 7 ms, and stays there until something flushes the memtable. After a flush the tombstones are in a table file, where they cost a `GET` of a missing key 0.1 to 0.3 µs and nothing else that was measured; a compaction removes them.

`teardown_flush_limit` asks RocksDB for a flush, without waiting for it, once that many collections were removed since the last time it asked. The two runs again with the defaults (limit 2,000):

| state | GET hit | GET miss | HGET hit | HGETALL of 300 | SADD of 130 to a new key | SET new key | table files | table MiB | memtable MiB |
|---|---|---|---|---|---|---|---|---|---|
| before | 1.00 (4.50) | 0.33 (0.46) | 1.54 (3.83) | 45.3 (53.5) | 29.3 (39.5) | 2.96 (6.75) | 1 | 1 | 3 |
| after, as it is | 1.04 (1.79) | 0.42 (0.67) | 1.67 (4.42) | 57.8 (65.0) | 25.0 (33.0) | 3.33 (4.75) | 3 | 1 | 4 |
| after a flush | 0.92 (1.33) | 0.42 (0.92) | 1.42 (1.79) | 43.1 (51.8) | 24.4 (35.9) | 3.42 (6.50) | 4 | 1 | 3 |
| after a full compaction | 0.92 (3.17) | 0.29 (0.50) | 1.42 (3.71) | 39.9 (47.5) | 23.8 (37.3) | 2.71 (5.38) | 1 | 1 | 3 |

| collections so far | SADD of 130 | DEL | GET straight after the DEL | worst such GET | table files | memtable MiB |
|---|---|---|---|---|---|---|
| 10000 | 24.5 (39.0) | 4.29 (7.79) | 82.8 (153) | 237 | 6 | 3 |
| 20000 | 24.0 (36.0) | 4.25 (7.00) | 78.2 (152) | 359 | 3 | 17 |
| 30000 | 24.2 (34.7) | 4.21 (6.58) | 77.7 (152) | 171 | 4 | 17 |
| 40000 | 24.0 (36.1) | 4.17 (5.62) | 78.5 (150) | 251 | 5 | 17 |
| 50000 | 24.1 (34.6) | 4.21 (6.79) | 77.8 (151) | 173 | 7 | 17 |
| 60000 | 23.8 (31.5) | 4.12 (7.08) | 78.4 (151) | 178 | 3 | 17 |
| 70000 | 24.5 (43.2) | 4.21 (7.96) | 79.2 (158) | 474 | 4 | 17 |
| 80000 | 24.8 (34.5) | 4.17 (7.42) | 78.6 (153) | 236 | 5 | 17 |
| 90000 | 25.5 (41.5) | 4.25 (8.33) | 81.2 (154) | 241 | 7 | 17 |
| 100000 | 24.4 (44.8) | 4.29 (7.92) | 79.5 (155) | 403 | 3 | 17 |

| state | GET hit | GET miss | HGET hit | HGETALL of 300 | SADD of 130 to a new key | SET new key | table files | table MiB | memtable MiB |
|---|---|---|---|---|---|---|---|---|---|
| before the deletes | 0.96 (3.29) | 0.33 (0.67) | 1.50 (3.58) | 40.2 (50.0) | 24.9 (39.8) | 2.75 (8.71) | 1 | 39 | 3 |
| after the deletes, as it is | 1.04 (1.54) | 0.42 (0.79) | 1.67 (2.08) | 59.5 (66.3) | 24.5 (32.2) | 3.58 (7.79) | 4 | 3 | 3 |
| after a flush | 0.96 (1.33) | 0.42 (0.92) | 1.46 (1.79) | 43.8 (52.4) | 25.0 (36.3) | 3.79 (5.92) | 6 | 3 | 3 |
| after a full compaction | 0.88 (4.29) | 0.29 (0.46) | 1.42 (3.38) | 41.1 (51.3) | 24.2 (38.9) | 2.75 (4.88) | 1 | 1 | 3 |

| collections deleted | DEL | GET straight after the DEL | worst such GET | HGET after that | memtable KiB |
|---|---|---|---|---|---|
| 10000 | 4.79 (10.7) | 78.1 (155) | 302 | 2.29 (5.42) | 2336 |
| 20000 | 5.04 (11.6) | 82.1 (158) | 258 | 2.42 (5.54) | 2336 |
| 30000 | 5.04 (11.8) | 80.3 (156) | 164 | 2.46 (3.75) | 3882 |
| 40000 | 4.62 (10.7) | 78.7 (153) | 372 | 2.38 (4.79) | 2336 |
| 50000 | 4.54 (8.25) | 78.8 (153) | 175 | 2.29 (4.25) | 2336 |
| 60000 | 4.58 (10.0) | 79.3 (153) | 161 | 2.29 (4.75) | 3882 |
| 70000 | 4.67 (14.0) | 79.1 (156) | 344 | 2.38 (5.92) | 2336 |
| 80000 | 4.58 (9.12) | 77.5 (154) | 167 | 2.21 (4.21) | 2336 |
| 90000 | 4.58 (9.50) | 79.0 (154) | 339 | 2.21 (5.08) | 2336 |
| 100000 | 4.46 (8.04) | 77.5 (152) | 176 | 2.08 (4.29) | 2336 |

`teardown_flush_limit`, the benchmark of that name, at four limits: first each set created and deleted before the next, then all made first.

| limit | seconds for all the deletes and the reads between them | DEL | GET straight after the DEL | worst such GET | HGET after that | flushes asked for | table files per level at the end | then: GET hit | GET miss | HGETALL of 300 |
|---|---|---|---|---|---|---|---|---|---|---|
| 500 | 2.9 | 4.00 (7.08) | 22.2 (42.3) | 218 | 2.12 (4.62) | 200 | 3/1/0/0/0/0/0 | 1.00 (2.71) | 0.33 (0.54) | 43.2 (56.8) |
| 2000 | 8.7 | 4.17 (7.33) | 79.8 (155) | 527 | 2.29 (5.04) | 50 | 1/1/0/0/0/0/0 | 1.17 (2.00) | 0.46 (0.67) | 44.3 (67.6) |
| 8000 | 31.0 | 4.42 (9.38) | 293 (610) | 1632 | 2.58 (5.54) | 12 | 0/1/0/0/0/0/0 | 1.04 (1.67) | 0.42 (0.54) | 344 (371) |
| 32000 | 35.0 | 4.46 (9.54) | 317 (743) | 2430 | 2.58 (5.42) | 3 | 0/1/0/0/0/0/0 | 1.08 (1.83) | 0.42 (0.62) | 348 (366) |

| limit | seconds for all the deletes and the reads between them | DEL | GET straight after the DEL | worst such GET | HGET after that | flushes asked for | table files per level at the end | then: GET hit | GET miss | HGETALL of 300 |
|---|---|---|---|---|---|---|---|---|---|---|
| 500 | 2.9 | 4.38 (9.67) | 21.8 (41.5) | 208 | 2.17 (4.50) | 200 | 9/1/0/0/0/0/0 | 1.08 (1.75) | 0.46 (0.71) | 47.3 (55.9) |
| 2000 | 8.7 | 4.54 (10.3) | 78.8 (155) | 546 | 2.33 (5.33) | 50 | 3/1/0/0/0/0/0 | 1.12 (1.96) | 0.42 (0.75) | 45.5 (54.1) |
| 8000 | 30.9 | 4.75 (12.9) | 295 (602) | 3103 | 2.50 (5.62) | 12 | 0/1/0/0/0/0/0 | 1.04 (3.25) | 0.46 (0.75) | 351 (370) |
| 32000 | 118.0 | 5.29 (20.3) | 1170 (2402) | 5586 | 2.96 (7.67) | 3 | 3/1/0/0/0/0/0 | 1.17 (2.29) | 0.54 (0.88) | 383 (414) |

The read after a `DEL` costs about 0.08 µs per range tombstone in the memtable at the median. A limit of 500 keeps it at 22 µs but asks for 200 flushes per 100,000 removals and left 9 table files in level 0 at the end of the second run, half-way to the 20 at which RocksDB slows writes down; 2,000 keeps it at 80 µs with 50 flushes and 3 files. 8,000 is no limit in the first run, where the memtable fills first.

The decision: the range tombstone stays, with a limit of 2,000.

- A graveyard sweeper would have to delete the elements with a range tombstone as well, with the same cost at another time, or one by one, which for the 130-member sets here would cost about what writing them does (22 to 24 µs, against 4.4 µs) and leaves 130 tombstones that only a compaction removes.
- It adds a state in which element records exist without a header, which the checker, the migration and every scan would have to know about. The range tombstone has no such state.
- The cost that was found is in the memtable and is bounded by a flush.

Format 2 keeps the graveyard key space (`00 03`) reserved and drains it at open, so a later version can still use it.

## Iterators under the prefix extractor

With a prefix extractor, an iterator that does not ask for total-order seek may skip any table file or memtable whose filter does not hold the prefix of the key it seeks to. That is what makes a scan inside one collection faster. For an iterator that crosses collections it silently loses records: when RocksDB steps over a range tombstone or a run of deleted keys it seeks again, internally, to a key inside the element key space, and skips every file whose filter has not seen that key's prefix. A database whose first collections were all removed makes such an iterator return nothing at all.

The rule: every iterator sets `total_order_seek`, except a scan of one part of one collection, which is bounded to that part. Every iterator in the tree:

| Iterator | Where | Mode | Why |
|---|---|---|---|
| `PartScan` on the database and on a snapshot, forwards, backwards and `seek_for_prev` | `src/storage/v2/elements.rs` | prefix, if `prefix_seek`; otherwise total order | Bounded to one part of one collection, so every key it can reach has the prefix it sought |
| `PartScan` on part `ff` | same | total order always | Its upper bound is the next collection's prefix, and RocksDB starts a backward scan at the upper bound |
| The checker, both passes | `src/storage/v2/check.rs` | total order | Reads the whole key space |
| Graveyard drain at open | `src/storage/v2/mod.rs` | total order | Bounded to `00 03`, outside the extractor's domain; the flag is a precaution and no test can tell the difference |
| Format-1 reader of a migration | `src/storage/migrate/v1_reader.rs` | total order | Reads the whole key space |
| Format-2 reader of a migration | `src/storage/migrate/v2_reader.rs` | total order | Reads the whole key space |
| Emptiness probe when a database has no marker | `src/storage/rocksdb_storage.rs` | total order | Looks for the first key of any kind |

The format-1 engine has no iterator. `FLUSHDB` deletes ranges without reading. Backups copy files.

For each of them a test fails when the flag is removed; this was tried, one at a time (`tests/v2_tuning_test.rs`, and `rocksdb_storage::tests` for the probe). Three of the tests had to be made harder before they did: a reader loses records only when the keys it steps over were removed and the file it then seeks into has never held the prefix it lands on.

What RocksDB does when the extractor differs between writing and reading was read in its source and is covered by `records_written_under_any_settings_read_the_same_under_any_other`: a table file records the name of the extractor it was written with, and a file written with none, or with another name, is never skipped by prefix. Since Stage 4b a migration to format 2 creates its destination with the extractor and the table settings of the default `Format2Tuning` (`destination_options` in `src/storage/migrate/mod.rs`), so the table files of a migrated database have their prefix filter from the start; `a_migration_to_format_2_writes_table_files_with_the_prefix_extractor` reads the extractor's name out of every table file and out of the `OPTIONS` file. Before that the files of a migrated database had no prefix filter until they were compacted. The memtable filters are not set for a migration: it only writes, and nothing of them reaches a file. A migration to format 1 creates its destination as before. The migration's own iterators are the two readers in the table above, both total order.

## Known remaining costs

### Tombstones inside a collection

The first three tables are from Stage 4, before the engine compacted anything itself; "format 2, defaults" in them is what `churn_compaction_limit: 0` gives now. They show the cost. What is done about it since Stage 4b follows them.

`churn_inside_a_collection`: one collection of 1,000 entries, flushed, then changed. Format 1 rewrites the value at every change and is the same before and after (three of its rows are shown; it was given a tenth of the changes).

*sorted set: each change is a ZADD of an existing member with a new score*

| setup | changes so far | ZSCORE | ZRANGE 0 9 | ZRANGE -10 -1 | ZRANGE 0 -1 |
|---|---|---|---|---|---|
| format 1 | 0 | 102 (113) | 114 (122) | 112 (123) | 136 (148) |
| format 1 | 10000 | 101 (111) | 112 (122) | 113 (123) | 139 (144) |
| format 1 | 10000, compacted | 102 (112) | 113 (115) | 112 (116) | 138 (141) |
| format 2, defaults | 0 | 1.29 (1.46) | 3.33 (3.75) | 4.08 (4.71) | 92.5 (103) |
| format 2, defaults | 1000 | 1.25 (1.58) | 4.96 (14.8) | 7.75 (7.96) | 169 (178) |
| format 2, defaults | 10000 | 1.21 (1.58) | 90.2 (99.2) | 23.6 (25.8) | 764 (793) |
| format 2, defaults | 100000 | 1.38 (1.75) | 176 (185) | 461 (482) | 7825 (13696) |
| format 2, defaults | 100000, flushed | 1.33 (1.54) | 133 (141) | 70.2 (79.0) | 3673 (3920) |
| format 2, defaults | 100000, compacted | 1.25 (1.46) | 3.33 (3.71) | 4.25 (4.67) | 90.6 (94.5) |

*hash: each change is an HSET of a new field and an HDEL of the oldest of the added ones (the hash keeps its size)*

| setup | changes so far | HGET | HSCAN 10 from the start | HGETALL |
|---|---|---|---|---|
| format 1 | 0 | 60.6 (66.4) | 70.5 (75.0) | 48.3 (51.2) |
| format 1 | 10000 | 63.2 (71.6) | 76.2 (85.1) | 52.2 (56.2) |
| format 1 | 10000, compacted | 62.3 (70.8) | 76.3 (80.9) | 52.3 (58.0) |
| format 2, defaults | 0 | 1.08 (1.25) | 2.62 (2.92) | 95.3 (104) |
| format 2, defaults | 1000 | 1.12 (1.33) | 80.6 (88.9) | 194 (222) |
| format 2, defaults | 10000 | 1.12 (1.38) | 842 (915) | 953 (996) |
| format 2, defaults | 100000 | 1.04 (1.25) | 8507 (9022) | 8618 (9032) |
| format 2, defaults | 100000, flushed | 1.17 (1.50) | 3841 (4212) | 3909 (4428) |
| format 2, defaults | 100000, compacted | 1.17 (1.38) | 2.67 (3.00) | 102 (106) |

*list as a queue: each change is an RPUSH and an LPOP*

| setup | changes so far | LRANGE 0 9 | LRANGE -10 -1 | LRANGE 0 -1 |
|---|---|---|---|---|
| format 1 | 0 | 23.2 (25.5) | 23.4 (24.8) | 32.6 (34.5) |
| format 1 | 10000 | 23.4 (29.0) | 23.4 (26.5) | 32.2 (37.8) |
| format 1 | 10000, compacted | 22.3 (25.4) | 22.5 (24.7) | 32.1 (37.9) |
| format 2, defaults | 0 | 2.38 (2.58) | 2.58 (2.75) | 77.8 (85.1) |
| format 2, defaults | 1000 | 2.71 (9.75) | 2.75 (2.92) | 72.3 (82.0) |
| format 2, defaults | 10000 | 2.79 (3.17) | 2.88 (2.96) | 72.3 (78.0) |
| format 2, defaults | 100000 | 3.08 (3.25) | 3.17 (3.29) | 71.8 (82.0) |
| format 2, defaults | 100000, flushed | 3.46 (3.79) | 3.46 (3.83) | 78.8 (88.5) |
| format 2, defaults | 100000, compacted | 2.46 (2.67) | 2.67 (2.88) | 72.1 (79.9) |

Every removed or replaced element record leaves a tombstone that a scan steps over, at about 40 ns each in a table file and about 85 ns per replaced entry in the memtable, until a compaction reaches it. A flush does not remove them. Point reads are not affected, and a list used as a queue is not either, because its scans start at the head position that the header holds. The hash case is the worst one: the fields that come and go sort before the fields that stay, so every scan from the start crosses all of them.

#### What a scan steps over

Counted with RocksDB's per-thread counters (`internal_delete_skipped_count` and the others of `PerfContext`) on a 1,000-entry collection after 100,000 changes, release build:

| collection and change | state | whole read | first ten | tombstones a whole read steps over |
|---|---|---|---|---|
| hash, `HSET` of a new field and `HDEL` of an older one | before | 93 µs | 2.8 µs | 0 |
| | 100,000 changes, in the memtable | 6,330 µs | 6,468 µs | 99,900 |
| | flushed | 3,419 µs | 3,335 µs | 99,900 |
| | compacted | 92 µs | 2.7 µs | 0 |
| sorted set, `ZADD` of a member with a new score | before | 88 µs | 3.1 µs | 0 |
| | 100,000 changes, in the memtable | 6,585 µs | 163 µs | 99,993 |
| | flushed | 3,325 µs | 127 µs | 99,993 |
| | compacted | 90 µs | 3.2 µs | 0 |
| hash, `HSET` over the existing fields | 100,000 changes, in the memtable | 1,105 µs | | 0 |
| | flushed | 129 µs | | 0 |

The cause is the tombstone of each removed record, and nothing else: about 33 ns for each one a scan steps over in a table file, and about 63 ns in the memtable, where the scan also steps over the record the tombstone hides. A flush writes the tombstones to a table file as they are. Only a compaction that carries them to the lowest level that holds anything in their range drops them, and RocksDB starts compactions by the size and number of files, which a few megabytes of tombstones do not move.

- In a hash or a set the removed fields are where their names sort. In the measurement they sort before the fields that stay, so `HSCAN` from the start crosses all of them before its first entry.
- In a sorted set a new score writes a new score-index record and removes the old one; the member record is overwritten in place. The tombstones are spread through the score index, so `ZRANGE 0 9` crosses only those before the tenth entry and `ZRANGE 0 -1` all of them.
- Overwriting a record without removing one (`HSET` over an existing field) leaves no tombstone. Many versions of one key in the memtable cost a scan about 1 µs per key, a flush keeps one version of each, and the scan is back at 129 µs. This case is bounded by the size of the memtable and is not touched by anything below.
- A list used as a queue is not affected, because its scans start at the head position that the header holds.

#### Compactions the engine asks for

`churn_compaction_limit` (default 2,000; 0 turns it off) and `churn_compaction_rest` (default 19), in `src/storage/v2/churn.rs`:

1. **A scan counts.** While a scan of one part of a collection runs, the thread counts the tombstones RocksDB steps over. When the scan ends, if it stepped over at least `limit × (1 + steps / 2000)` tombstones, where `steps` is the number of records it read, it asks for a compaction of that collection. With the default, a scan that reads ten records asks at 2,000 tombstones (about 70 µs of extra time), and one that reads 1,000 records at 3,000. Counting is on only while a scan runs.
2. **Removals count.** Every removed element record is counted per collection (list pops are not: they leave nothing a list scan crosses). After `8 × limit` of them with no scan having asked, a background thread scans the collection itself and applies the same rule, so that a collection that is changed for a long time and then read is not at its worst for the first reader. If the rule says no, it looks again after as many removals as the rule was short by, and no sooner than after `8 × limit`.
3. **One thread compacts**, one collection at a time: `compact_range` over the collection's element keys, not exclusive of RocksDB's own compactions, with the lowest level forced so that the tombstones are dropped. Requests for a collection already waiting are merged; more than 256 waiting requests are dropped. After a compaction that took `t` the thread does nothing for `rest × t`, so compactions take at most 1/(1 + rest) of the time: 5% with the default.
4. **Nothing is stored.** The counts are in memory, for at most 4,096 collections; after a restart the first scan that crosses enough tombstones asks again. The on-disk format, the write path and the content of every reply are what they were. `DISKDB_FORMAT2_TUNING=off` turns it off with the rest.

A compaction of a range that no longer holds anything (the collection was removed or converted meanwhile) is harmless: collection IDs are never used again, so the range can only hold tombstones. Closing the database while a compaction runs cancels it (`cancel_all_background_work`), which RocksDB answers by abandoning the compaction's output; the close does not wait for it. `compactions_beside_removals_and_conversions_of_the_same_collections_harm_nothing` and `closing_a_database_in_the_middle_of_a_compaction_neither_waits_nor_loses_anything` in `tests/v2_tuning_test.rs` hold this; in the second, a close during a 50 ms compaction (debug build) returned in at most 1.1 ms in 25 of 25 rounds.

`churn_compaction` (release build): one collection of 1,000 entries, 100,000 changes to it (format 1: 10,000), median (99th percentile) microseconds per command. "During" is read five times after every 500 changes; "after" is read once the background thread has nothing left to do.

*alone in its database*

| collection | setup | the change | whole read during | first ten during | whole read after | first ten after | compactions | table MiB written |
|---|---|---|---|---|---|---|---|---|
| hash | format 1 | 165 (246) | 57.7 (69.5) | 80.4 (88.2) | 58.8 | 79.1 | | 0.2 |
| hash | format 2, never | 3.17 (5.17) | 4,332 (8,432) | 4,240 (8,404) | 8,667 | 8,617 | 0 | 0.8 |
| hash | limit 200 | 2.92 (5.50) | 288 (566) | 176 (462) | 105 | 3.21 | 27 | 1.1 |
| hash | limit 2,000, the default | 2.96 (5.96) | 281 (494) | 173 (387) | 106 | 3.12 | 27 | 1.1 |
| hash | limit 20,000 | 3.00 (5.33) | 972 (1,857) | 861 (1,740) | 1,622 | 1,522 | 4 | 0.9 |
| sorted set | format 1 | 162 (191) | 141 (159) | 114 (119) | 139 | 112 | | 0.1 |
| sorted set | format 2, never | 4.75 (8.88) | 3,480 (9,178) | 115 (213) | 9,957 | 190 | 0 | 1.5 |
| sorted set | limit 200 | 4.12 (7.00) | 508 (911) | 8.88 (23.3) | 117 | 4.62 | 14 | 2.3 |
| sorted set | limit 2,000, the default | 4.12 (7.25) | 486 (909) | 9.12 (25.1) | 89.5 | 3.54 | 13 | 2.3 |
| sorted set | limit 20,000 | 4.38 (7.92) | 1,043 (2,776) | 21.1 (115) | 841 | 11.3 | 4 | 1.8 |

With the default the worst whole read during the changes was 553 µs (hash) and 1,000 µs (sorted set). The median and the 99th percentile of the change itself are the same with and without. The slowest single change was 0.7 to 6.9 ms in the format-2 setups ("never": 1.8 and 0.7 ms; the default: 1.5 and 3.9 ms; limit 200: 6.9 and 2.2 ms) and 34 ms in format 1. Whether a compaction was behind any of them the run does not show. Limits 200 and 2,000 come out the same here because the rest between compactions, not the limit, decides how often one runs. With limit 20,000 the collection is left with up to 20,000 tombstones for good, which is what "after" shows.

The same, not read at all until the 100,000 changes are over (which takes 0.5 to 0.7 s), then read at once:

| collection | setup | first whole read | ms until the compactions are over | whole read after | looks | compactions |
|---|---|---|---|---|---|---|
| hash | format 2, never | 6,659 | | 6,268 | 0 | 0 |
| hash | limit 2,000, the default | 444 | 82 | 126 | 6 | 7 |
| hash | limit 20,000 | 8,757 | 23 | 101 | 0 | 1 |
| sorted set | format 2, never | 9,037 | | 7,373 | 0 | 0 |
| sorted set | limit 2,000, the default | 1,546 | 192 | 86.6 | 4 | 4 |
| sorted set | limit 20,000 | 11,569 | 26 | 85.2 | 0 | 1 |

*beside 1,000,000 strings of 200 bytes (212 MiB of table files), one of which is overwritten at every tenth change*

| collection | setup | the change | whole read during | whole read after | compactions | table MiB written | seconds for the changes and reads |
|---|---|---|---|---|---|---|---|
| hash | format 1 | 165 (204) | 55.5 (67.4) | 56.3 | | 657.8 | 4.4 |
| hash | format 2, never | 3.08 (5.33) | 3,165 (5,998) | 6,024 | 0 | 2.9 | 7.0 |
| hash | limit 200 | 3.12 (5.50) | 4,159 (8,406) | 102 | 3 | 631.1 | 9.0 |
| hash | limit 2,000, the default | 3.12 (5.88) | 4,144 (8,514) | 238 | 2 | 421.7 | 8.9 |
| hash | limit 20,000 | 3.12 (6.08) | 2,612 (6,925) | 99.4 | 2 | 421.7 | 6.8 |
| sorted set | format 2, never | 5.00 (9.17) | 3,849 (7,548) | 7,388 | 0 | 3.6 | 4.3 |
| sorted set | limit 2,000, the default | 4.96 (9.42) | 4,166 (9,729) | 91.0 | 2 | 422.5 | 5.2 |

Here the mechanism does not help while the changes go on, and this is its limit. A compaction of the collection's range starts with a flush of the memtable, whose table file spans the whole key space because the strings are written too; RocksDB then merges that file with every file of level 1, which in a database below 256 MiB is the whole database. One compaction wrote 212 MiB and took about 0.4 s, the thread then rested for about 8 s, and the 100,000 changes were over after 9 s with two compactions done. Between two compactions the collection gathers tombstones at the rate of the changes: at the 11,000 changes per second of this run about 90,000 in 8 s, 3 to 8 ms per scan, which is what "never" costs after the same number of changes. What the mechanism gives in such a database is the end of it: once the changes stop, or slow to a rate at which 8 s of them leave few tombstones, the scan is back at 0.1 to 0.24 ms without anyone running a compaction, where "never" stays at 6 to 7 ms until something else compacts the range. Not read until the changes were over, the first read took 7,498 µs (the first compaction had not finished), and the compactions were over 7.2 s later.

Costs:

- **Writes to disk.** Each compaction rewrites the files that overlap the memtable's range: under 0.1 MiB each when the collection is alone, 212 MiB each beside 212 MiB of strings, and by the same reasoning (not measured) up to level 1's 256 MiB plus about one file in each lower level in a larger database. With the rest of 19 that is at most one database-sized rewrite per twenty times the time it takes. In the run above: 422 MiB written for 100,000 changes that themselves wrote 2.9 MiB, against 658 MiB that format 1 wrote for a tenth as many changes of the same hash.
- **The rewrite is not selective.** A compaction asked for one collection rewrites its neighbours in the files it touches.
- **Scans count.** Whole reads of a 1,000-entry collection were 2.3 to 5.7% slower with the limit set than with 0 in three runs (103 to 106 µs, 104 to 110 µs); reads of ten entries, `GET`, `HGET` and `HSET` showed no difference outside the spread of the runs. `HSET` and `HDEL` in turn, which is what the per-collection count is charged to, came out between 13% faster and 15% slower over five runs with the spread of one setup as wide as the difference; the median of the change in the tables above is the same with and without.
- **One more thread**, idle unless asked.

What it does not do:

- It does not bound the scan during continuous heavy changes in a large database, as shown above. The bound there is the rate of removals times `(1 + rest)` times the duration of one compaction.
- The counts are lost at a restart, and the look after `8 × limit` unread removals may find the thread resting. The first scan after either can cross every tombstone there is; it then asks.
- A compaction cannot drop tombstones that an open snapshot still needs. The engine holds snapshots only for the length of one command, so this was not seen; a compaction that drops nothing costs what one that does costs, and is asked for again after the rest.
- The `rocksdb` crate does not return the status of `compact_range`, so a compaction that fails is counted as one that ran.

Why not what RocksDB has for this: `CompactOnDeletionCollector` schedules a compaction for a table file in which a window of entries holds many tombstones. It is in the C API of the linked library (`rocksdb_options_add_compact_on_deletion_collector_factory` in `librocksdb-sys`), but the `rocksdb` crate at 0.21 has no function for it and keeps the pointer it would need private (`Options::inner` is `pub(crate)`). Reaching it would take a direct dependency on `librocksdb-sys` and a cast that relies on the layout of the crate's `Options`. It would also act only on table files, not on the memtable, where the measured cost is highest, and it would rewrite the same files. Deleting with `SingleDelete`, which lets a tombstone and its record cancel at the first compaction, is not safe for records that are overwritten, which hash fields are.

### The others

- **Size.** 1.17 times format 1 for the mixed database after compaction; 2.5 times for a large list and 3.3 times for a large sorted set ([Size](#size)).
- **Whole-collection reads** of hashes, sets and lists of a few hundred entries are 2.1 to 2.8 times slower than in format 1 ([Whole-collection reads](#whole-collection-reads)).
- **`ZRANGE` by rank far from both ends** costs time in proportion to the distance from the nearer end.
- **`SET`** is 11 to 13% slower than in format 1 when the data is in memory.
- **Scans of a collection under continuous heavy changes in a database of hundreds of megabytes** still reach several milliseconds between two background compactions ([Tombstones inside a collection](#tombstones-inside-a-collection)).
- **The first read after a removed per-element collection** takes up to about 150 µs under the flush limit.
- **A batch of new element keys** is 9 to 18% slower to write with the memtable filters than without.
- **Memory for filters and indexes** grows with the number of records: 5.4 MB against 0.6 MB for the mixed database.
- **Blind `SET`** overwrites a damaged header without reporting it.
- **Peak memory of a migration** grew from 392 to 574 MiB over an eightfold growth of the database in an earlier stage. This stage did not look into it.

## Running the measurements again

```bash
# One at a time. Each prints its tables on standard output.
for name in strings_by_setting set_over_data_outside_the_block_cache \
    settings_on_a_mixed_database settings_on_cold_collections memtable_filter_size \
    collections_by_size churn_inside_a_collection whole_collection_scan open_time \
    table_options_on_a_mixed_database inline_against_per_element threshold_sweep \
    teardown_flush_limit teardown_tombstones churn_compaction; do
  cargo test --offline --release --test v2_tuning_bench "$name" -- --ignored --nocapture --test-threads=1
done
```

The whole list took about 25 minutes on the machine above. `collections_by_size` at 1,000,000 entries and the two tombstone benchmarks at 100,000 collections are the heavy ones; `DISKDB_BENCH_SIZES=10,1000` and `DISKDB_BENCH_CHURN=2000` shorten them.

The tests that hold the settings to their contract are `tests/v2_tuning_test.rs` (every combination at write against every combination at read, switching between opens, the iterator rule, the options of a format-1 database, blind `SET`, the flush limit, compactions of churned collections beside removals, conversions and a close) and `format1_matches_format2_under_every_setting_*` in `tests/differential_test.rs`.
