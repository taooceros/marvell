# Hardware & Testbed Nuances

Concise ledger of non-obvious hardware, SDK, OS, and measurement pitfalls discovered on `saturn` ⇄ OCTEON 10 CN106xx, together with the shared code in `main` that prevents them.

> **When you hit a new nuance:** add a 1–2 line entry here in the same `main` commit (symptom → rule → shared helper/MRV issue) so future work never rediscovers it the hard way.

---

## Host CPU, Clocks & Memory

- **Uncore frequency shifts W=1 RTT by ~0.3 µs**: host uncore idles at 0.8 GHz and ramps slowly, causing bimodal latency (0.92 vs 1.23 µs). Always pin before measurements with `sudo bench/host_power.sh pin` (2.2 GHz uncore, `performance` governor on cpu40/104) and `restore` afterwards.
- **Idle Socket-1 worker cores start at ~2.2 GHz**: `host_power.sh pin` only sets `performance` on cpu40/104; other node-1 cores under `schedutil` can stay near base clock for ~3 s after waking (MRV-24). Put the measured core on cpu40/104 or pin it (`sudo CPU=<n> bench/host_power.sh pin`), and check with `perf stat -C <cpu> -e cycles,ref-cycles`.
- **Plain `rdtsc` under-measures MMIO polling RTT by ~0.5 µs**: `rdtsc` executes speculatively before the preceding MMIO load completes. Always timestamp arrivals with `dpdk::rdtsc_after_loads()` (`RDTSCP`).
- **Minor page faults distort tail latency**: always lock memory and bind NUMA policy via `testbed::rt` (`mlockall` + `MPOL_BIND` + `PageFaults` audit) before entering measurement loops.
- **Background builds disturb live Socket-1 measurements**: pin background `cargo build` / `mrv-check` runs to Socket 0 (`taskset -c 0-31`) when Socket 1 is running live card benchmarks.
- **Per-worker table replication overflows L3/DDIO**: cloning a 32.5 MiB KV table per host worker (`4 × 32.5 = 130 MiB > 60 MiB` LLC) inflated LLC load misses 846× and cut throughput; share one table across host workers and ensure every measured Socket-1 core (not just `cpu40`) stays frequency-pinned (MRV-259).
- **Single host core saturates high-window closed-loop benchmarks**: with `H = 1` running per-reply `RDTSCP` + batch `SFENCE`, host submission caps around `16–28 Mpps` and leaves `W = 256/512` underloaded (`W_actual = done_mpps × avg_us ≪ W_cfg`); always verify Little's Law `W_actual ≈ W_cfg` (or use `H ≥ 2`) before reporting closed-loop tail latency (MRV-265).

## BAR4, MMIO & Card Memory Ordering

- **Never touch BAR4 slot 15 without an active lease**: host tools must acquire a lease from `inline_reflector` via `testbed::lease` (`10.10.0.2:7526`, READY + nonce check, `LeasedSlot::check`) before mapping or writing slot 15. After a `kill -9` on the card, run `inline_reflector --restore` to reset slot 15 (`0x2ff71`) and PEM0 regions 248–255 (MRV-26).
- **Never `read_volatile` a 64 B cell struct on the card**: LLVM lowers it to 64 byte loads plus a store-forwarding stall. Always read cells word by word with `testbed::inline::Cell::poll`.
- **Single 64-bit loads only on card CSR `/dev/mem` mmaps**: never slice (`m[o:o+8]`) or iterate an mmap array (raises SEI-UER errors; EDAC logs them ~20 s later). Read known registers via single 64-bit accesses only, as in `card-scripts/bar4idx7.py`, and never probe guessed CSR offsets.
- **Card BAR4 ring `MT_NORMAL_NC` needs no `MAIR_EL1` edit**: use `card-kmod/bar4_mair/` (`enable_custom_mair=0`) + `testbed::bar4_nc` to map the 4 MiB BAR4 slot-15 ring as standard Linux `MT_NORMAL_NC (0x44)` (MRV-245, MRV-259).
- **PEM0 outbound regions (248–255) are store-only**: loading through an outbound region that the host does not complete raises an SError on the card. Always restore regions on exit (`ctrlc` with `termination` feature + `testbed::mmio`).
- **BAR4 `Normal-WB` snoop wall requires both TX catching up AND unbatched host `MOVDIR64B`**: `Normal-WB` collapses to ~10–13 Mrps only when card TX polling catches the host write frontier without cross-request MMIO batching (`bm=0`); TX-saturated loops or batched `MOVDIR64B` bursts naturally stagger the frontier so `Normal-WB` retains L1/L2 prefetching (+26%–45% when TX-bound), whereas `MT_NORMAL_NC (0x44) + u1_ldpq` eliminates the snoop wall unconditionally without backoff (MRV-259).
- **Avoid shared per-packet `AtomicU64` arrays across split RX/TX card cores**: packing 8 `u64` timestamps per 64 B line (`host_t0`) written by RX cores and read by TX cores adds ~6.6 `EXLMN/RPC` and ~4.1 `L2D inval/RPC` of cross-core false sharing; sample or carry timestamps inline in the request slot instead (MRV-259).
- **Dual-attribute BAR4 split mapping (`NC-Meta + WB-Bulk`) needs `DC CIVAC` on the WB arena**: mapping `[0..nc_bytes)` as `MT_NORMAL_NC (0x44)` and `[nc_bytes..4 MiB)` as `Normal-WB (0xFF)` via `testbed::bar4_nc::Bar4SplitMapping` (`bar4_mair.ko` `enable_custom_mair=0`) and issuing `dc civac` after reading each WB span cuts `TAD EXLMN/pkt` by `4.92×` (`1.11 → 0.23`), though subsequent `NIX0` reads of evicted BAR4 lines re-trigger `TAD` traffic (MRV-265).
- **`MT_NORMAL_NC` `2× ldp q` can tear 16 B beats on an active `MOVDIR64B` frontier**: ~`1 / 3M` polled 64 B cells observe fresh `q0/q1/q3` with stale `q2`; for fields stored in `q2` (such as `OP_DMA` IOVA/args), embed a `seq` copy in `q2` and verify it alongside head/tail `seq` (MRV-265).
- **Neoverse-N2 speculates buffer loads ahead of `rte_dma_completed()`**: `cn10k_dma_completed()` uses a plain non-acquire load, so async DPI rings read stale DMA payloads at ~`1–10 / 10M` DMAs unless `std::sync::atomic::fence(Ordering::Acquire)` (`dmb ishld`) immediately follows `rte_dma_completed() > 0` (MRV-265).
- **CN106 LMT lines live in coherent `Normal-WB` L1D cache and benefit from 16-line bank double-buffering**: copying BAR4 `MT_NORMAL_NC` payloads into LMT lines lets the core read back and strip/restore 1-bit ordering toggles in-place in L1D (`36.14 Mpps` vs register strip `37.07 Mpps`), and alternating Banks `0..15` / `16..31` with deferred `dsb st` (before firing the next bank) plus 16 B aligned `NIX_SEND_IMM_S apad=0` stores hides `STEORL` drain latency (`K = 16` peaks at `37.07 Mpps`, whereas `K = 32` forfeits double-buffering and drops to `28.32 Mpps`; `dpdk_sys_cn10k_lmt_write_imm_raw`, MRV-272).
- **ARM `prfm` is a hardware NOP on `MT_NORMAL_NC` BAR4 rings; use hit-adaptive `u1 ↔ u4` NEON `ldp q` load-pipelining instead**: `prfm pldl1strm` reduces `l1d_refill/pkt` `4.4×` on `Normal-WB` (`0.31 → 0.07`, `41.80 Mpps`) but has zero effect on `MT_NORMAL_NC` (`25.29 → 24.79 Mpps`); switching from `u1` (`K = 1` fast-fire when idle) to `8× ldp q` (`MLP = 4`) on `≥ 4` consecutive hits and back to `u1` on first empty eliminates the `+49 ns` `W = 1` lookahead tax (`962.7 ns` vs `964.5 ns` `K = 1` floor) while reaching `37.07 Mpps` `sf1c` / `92.68 Mpps` `mf4c` with `l2d_inval = 0.00` (MRV-272).
- **BAR4 `Normal-WB` `13.4 M/s` snoop wall is a sharp window-driven phase transition (`W ≤ 512` vs `W ≥ 1024` on 4-core `mf4c`)**: whenever the in-flight window drops below the credit-return BDP or closed-loop flow control lets 4 card cores catch the host write frontier (`mf4c` oneway `W = 64/256/512` or closed `W = 64/256/512`), `Normal-WB` hard-locks onto `13.41–13.60 Mpps` (`l2d_inval = 1.68–1.89`, `EXLMN = 4.71–4.92`, `CHA WCiLF` up to `126.8`, `W = 512` `p99 = 39.73 µs`), whereas `MT_NORMAL_NC + adapt-u4` stays completely immune (`92.93 Mpps` at `W = 512` oneway, `p99 = 3.03 µs` closed; MRV-272).
- **Faster card TX (`LMT-Hybrid`) triggers the BAR4 `Normal-WB` snoop wall earlier (`split_4_4`)**: eliminating `mbuf` overhead lets 4 dedicated TX cores catch the 4 host cores, crashing `Normal-WB` from `30.39/21.13 Mrps` (`mbuf`) down to `13.27/11.35 Mrps` (`LMT-Hybrid`, `p99 = 50.15/64.55 µs`), whereas `MT_NORMAL_NC (0x44) + adapt-u4 + LMT-Hybrid` hits `40.99 / 35.10 Mrps` (`97.2 Gbps` wire, `l2d_inval = 0.02`; MRV-274).
- **8-TX-core tight-spinning `MT_NORMAL_NC` empty polls (`~280–296 M/s`) contend with inbound `MOVDIR64B` inside CN106 TAD**: even with `0` L2D invalidations, 8 over-provisioned zero-`mbuf` TX cores polling BAR4 with `bar4_backoff_ns = 0` slow host `MOVDIR64B` (`busy_ns`: `65 → 110 ns` on `kv split_4_8`, `378 → 422 ns` on `mc bm=0`); a `500 ns` empty-poll `yield` backoff cuts TAD NC read floods `26–30×` (`→ 9.7–10.9 M/s`) and restores `41.09 / 21.04 Mrps` (MRV-274).
- **`KvStore` BAR4 `RpcCell` needs full-cell integrity sealing (`kv_cell_tail_tag`) and write-tail-first order under `MT_NORMAL_NC` `8× ldp q`**: sealing `w[7]` over `w[0..7]` and issuing `MOVDIR64B` for cells `1..N-1` before Cell 0 lets `mrv274` distinguish benign transient 16 B beat tears (`bar4_tear_retries`) from persistent corruption (`torn_bar4 = 0`; `mrv274::kv_cell_tail_tag`, MRV-274).

## DPDK, `octeon_ep` & Card Control Path

- **Disabling flow control requires `fc.autoneg = 0`**: setting `fc.mode = RTE_ETH_FC_NONE` alone fails or is ignored unless `autoneg = 0`. Use `dpdk_sys_eth_disable_flow_ctrl` in `testbed/crates/dpdk-sys/wrapper.h`.
- **`rx_poll_mem=1` sees the info word before the frame tail**: this experimental `octeon_ep` devarg counts RX packets from the in-buffer info word instead of reading `OUT_CNTS`; only callers that verify a trailing `seq` copy may enable it.
- **Never bind `sdp1-0` (`ens1`) to DPDK**: `sdp1-0` is the SSH control path (`10.10.0.2`). DPDK uses host VF0 (`0000:99:02.0`) ⇄ card `sdp1-1` (`0002:01:00.2`).
- **Unpatched `octeon_ep` stalls host RTNL when the card dies**: reading `/sys/class/net/ens1/speed` or running `ethtool ens1` while the card heartbeat is lost blocks RTNL for 8 s per call (MRV-31). Keep `host-tools/octeon_ep-patches/0001-*` applied.
- **Card-initiated reboot leaves host `ens1` down**: `octeon_ep` does not recover `ens1` after a `systemctl reboot` on the card; run `sudo bench/host_boot_persist.sh reload` on the host to reload the driver and recreate VFs.
- **CN10K `marvell_cn10k_tad_pmu` requires `attr.disabled = 1` at `perf_event_open`**: opening enabled fails; open disabled and call `PERF_EVENT_IOC_ENABLE` via `testbed::pmu::PerfCounter::open_cpu_raw` (MRV-265).
- **CN106 `NIX0` `df=1` zero-copy BAR4 credit return must wait on `txq->fc_mem`**: returning BAR4 ring credits before `STEORL` drains through `fc_mem` lets the host overwrite in-flight `NIX` payloads under backpressure; also verify wire-level ordering with an active DPDK receiver on `mercury` rather than a passive kernel RX ring (MRV-265).
- **CN106 `LMT-Hybrid` (`62 B` RoCEv2 `NIX_SEND_IMM_S apad=2` + `SG1 df=1`) needs `LMT_RING_SLOTS > ETH_TX_DESC_LMT` and host control-thread pre-allocation**: keep `2048 > 1024` per-core L2-hot staging slots (`dpdk_sys_cn10k_lmt_write_hybrid_imm62_sg1`) so `NIX0` never reads overwritten slots without `mbuf` alloc/free, and pre-allocate host `STATS` / Memcached LRU buffers after `testbed::rt::lock_all_memory()` for `minor_pf = 0` (MRV-274).
- **Audit `mercury` 100GbE `ens6f1np1` (`Active FEC: Off`) `rx_crc_errors_phy` per run**: occasional physical Lane-3 CRC bit-flips drop 1–2 wire frames; diff `ethtool -S ens6f1np1` around every E2E run and reject/retry any run with `rx_crc_errors_phy_delta > 0` (MRV-274).

## Build & Secondary `jj` Workspaces

- **Never symlink `sysroot-card/`**: a symlinked sysroot breaks aarch64 linking against `libmvec.so.1`. `devenv.nix` automatically falls back to `../marvell/{marvell-dpdk,sysroot-card}` in secondary `../marvell-<issue>` workspaces.
- **New DPDK C functions go in `dpdk-sys`**: add them to `FUNCTIONS` in `testbed/crates/dpdk-sys/build.rs` (and `wrapper.h` for macros/bitfields) — never write ad-hoc `extern "C"` blocks in experiment crates.
- **Host cross-language LTO needs `-flto -mno-rtm`**: `saturn` has TSX disabled so `rustc -C target-cpu=native` omits `rtm`, while `libdpdk.pc` passes `-mrtm`. `devenv.nix` sets `CFLAGS_x86_64_unknown_linux_gnu = "-flto -mno-rtm"` so LTO inlining works cleanly.

---

### Adding a New Nuance

```markdown
- **<Short symptom or rule>**: <one-sentence cause and what to do instead; point to `testbed::...` / `bench/...`> (MRV-<N>).
```
