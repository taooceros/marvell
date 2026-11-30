# MRV-283 explainer facts ledger

Every number shown or spoken in the video, with its source. `data/verify_facts.py` recomputes each one from the raw logs
(`python3 data/verify_facts.py` from this directory prints `ALL FACTS VERIFIED`). Medians are over `n = 3` interleaved
repeats (`summary.json` `*_med` fields). `[INF]` marks interpretations.

## §0 Testbed and conditions

- `mercury` (ConnectX-5 `mlx5_2`, `IBV_QPT_RAW_PACKET` raw client) ⇄ 100GbE ⇄ CN106 (`cn10ka_b0`, Neoverse-N2 `2.00 GHz`,
  NIX0 `0002:02:00.0`) ⇄ PCIe Gen5 x4 ⇄ `saturn` (host Maglev core, `host_min_ghz >= 3.862` in every run).
- Frames: `60 B` Ethernet/IPv4/UDP + `4 B` FCS = `64 B` (`84 B` on the wire), stateful Maglev (`mrv282_host`).
- DirectPush path: NIX0 RX queue → card RX core reads CQE + payload → `PEM0 WC` store into host `rx_zone` → host core
  Maglev → `MOVDIR64B` into card BAR4 ring → card TX core → NIX0 TX → `mercury`, which verifies every reply.
- Logs: `logs/mrv283-2026-11-30/{summary.json,runs.jsonl (117),stage0_gate.json (40)}`; per-core ceilings from
  `logs/mrv282-2026-11-30/summary.json`.

## §1 Per-core ceilings (Act 1)

- 1 host core: `76.69 Mpps` (MRV-282 `g1 split_16_4 H=1 W=1024 cached`, `host_all_cyc 52.4`). Shown `76.7`.
- 1 ARM TX core: `69.43 Mpps` (MRV-282 `g3 split_16_1 H=4 W=1536 cached`, `tx_cyc 28.39`). Shown `69.4` / `69.43`.
- 1 ARM RX core, stock DPDK S0, rx-only: `27.26 Mpps` (`A1_rxonly rx1 s0_dpdk`). Shown `27.3`.
- Ratios: `69.43 / 27.26 = 2.55`, `76.69 / 27.26 = 2.81` → "2.5–2.8× slower".
- Single flow → one RX queue (`RQ 0`) → one RX core; strict in-order E2E with S0: `30.56 Mpps` (`B1_e2e_sf split_1_1 s0_dpdk`, `H=1 T=8 W=1024`). Shown `30.6` / `30.56`.

## §2 RX ladder, one ARM core, rx-only (`A1_rxonly`, `T=16 txonly`, `pool_delta = 0`)

| Step | profile | Mpps | cyc/pkt | inst/pkt | L1D refill/pkt | stall_backend cyc |
|---|---|---|---|---|---|---|
| S0 stock DPDK | `s0_dpdk` | 27.26 | 72.3 | 196.2 | 2.75 | 29.6 |
| S1 zero-mbuf + NPA LMTST | `s1_raw` | 46.47 | 42.4 | 90.4 | 2.17 | 22.8 |
| S2d CQE line 1, 16 B clear | `s2d_1line` | 58.25 | 33.8 | 82.4 | 1.88 | 16.5 |
| S2l CQE line 1 + LDADDA, 0 writes | `s2l_1line` | 61.55 | 32.0 | 76.3 | 1.94 | 15.5 |
| S3 +8/+4 prefetch pipeline | `s3l_pipe` | 69.53 | 28.3 | 91.4 | 0.71 | 8.6 |
| Compact 2 MiB pool | `s3l_compact` | 78.00 | 25.3 | 91.3 | 0.40 | 6.1 |

- S1 gain `46.47 / 27.26 = 1.705` → `+70%`; inst `196 → 90`.
- Total `78.00 / 27.26 = 2.86×`; IPC `91.29 / 25.26 = 3.61` (rx-only), `106.99 / 27.76 = 3.85` (with WC).
- S0 mechanics (`testbed/crates/dpdk-sys/wrapper.h` `dpdk_sys_cn10k_rx_burst_cqe_direct_safe`, S0 passes `full_clear = true`):
  reads CQE line 0 (`w0`, `w1`, `w2`) and line 1 (`w8`, `w9`), writes `rte_mbuf` `rearm_data/ol_flags/packet_type/pkt_len/data_len/next`,
  zeroes the full `128 B` CQE (`dpdk_sys_zero_cqe_full`) → 4 cache lines per packet (2 CQE + `rte_mbuf` + payload).
- S0 pool: `RX_POOL_MBUFS_DEFAULT = 8191` buffers of `ETH_MBUF_BUF_SIZE = 2176 B` data room (`> 2 KiB`, `> 16 MiB` total).
- S1 (`s1-raw-direct`): no `rte_mbuf`; frees via `NpaLmtFreer`: `15` pointers per `128 B` LMT line (`1` header word), up to
  `16` lines = `240` pointers per `STEORL` (`testbed/experiments/mrv283/src/lib.rs`).
- S2 (`s2d-1line-direct`): skips CQE line 0; line 1 `w8` = SG subdescriptor (`segs == 1`, `seg1_size == 60`), `w9` = buffer
  pointer; clears only `w8, w9` (`stp xzr, xzr, [cq, #64]`, `16 B`). `s2l-1line-ldadda`: amortized `LDADDA` on
  `NIX_LF_CQ_OP_STATUS`, `ldp [cq,#64]`, zero CQE writes.
- S3 (`--rx-pipe`): `+8` CQE / `+4` payload `prfm pldl1strm`, payload loaded by `4 × ldp` into 8 registers, header check and
  `rx_seq` stamp in registers (`check_and_pack_raw60_words`), `4 × stp` into `PEM0 WC`. (Register copy, not NEON.)
- Compact (`--compact-pool`): `4095 × 512 B` NPA blocks (`256 B` data room) = `2.0 MiB`, one hugepage, `mtu = 96`.

## §3 Real host write and single-flow end to end

- `A2_wcsink rx1 s3l_compact` (rx-only + real `PEM0 WC` stores into host `rx_zone`): `70.98 Mpps` (`27.8 cyc`); S0: `25.10`.
  vs 1 TX core `69.43` (§1).
- `B1_e2e_sf split_1_1` (`H=1 T=8 W=1024`, strict single flow, `ooo = 0`): S0 `30.56` → S1 `43.98` → S2d `50.92` /
  S2l `50.72` → S3 `65.00` → compact `B=64` `65.29` → compact `B=128` `66.10`. `66.10 / 30.56 = 2.16×`.

## §4 Idle latency (`W = 1`, p50)

- `B2_w1 split_1_1`: S0 `4.45 µs`, `s3d_compact` (Line-1 peek, no LDADDA) `4.45 µs`, `s3l_compact` (LDADDA) `4.85 µs` → `+400 ns`.
- `C_s4_w1 split_1d2w_1`: `s3d` `4.75 µs`, `s3l` `5.15 µs` → S4 hand-off `+300 ns` for both variants.

## §5 S4 strictly in-order single-flow pipeline (`C_s4_sf`, `H=1 T=16 W=1024`)

- `split_1d3w_1 s3l_compact`: `68.91 Mpps`; `split_1d2w_1 s3l_compact`: `67.32`. `68.91 / 69.43 = 99.3%` of the 1-TX ceiling.
- Dispatcher `R0` polls only `RQ 0` CQE line 1, assigns monotonic `rx_seq`, hands `128 B` batches of up to
  `HANDOFF_BATCH_MAX = 13` pointers round robin to `W` workers (`mrv283_card.rs` ROLE B); each worker loads payload with
  `+4` prefetch, stamps `base_rx_seq + i`, stores to `rx_zone[0][seq]` via its own `PEM0 WC` window and frees via its own
  `NpaLmtFreer` (ROLE C). Measured `rx_batch_med = 12.84`.
- Per-core busy (3 repeats): dispatcher `82.1–82.4%`, workers `32.3–35.7%` (median `34.1%`), TX `85.0–85.3%`.

## §6 Multiflow and RX CQE compression (`M_mf`, `M_mf_cc`, `H=4` unless noted)

- MRV-282 plateau: `16 RX + 4 TX`, `H=2`: `84.83 Mpps` (shown `84.8`).
- `CC = 0`: `split_4_4 H=4 W=1536` `84.20` (shown `84.2`); `split_8_4 W=1536` `84.66` (shown `84.7`).
- `CC = 1` (mercury `mlx5dv_create_cq` compressed CQE, 8 mini-CQEs per `64 B` write, `cqe_compress_active = true`):
  `split_4_4 W=3072` `91.83` cached / `92.26` SYN (shown `91.8–92.3`); `split_8_4 W=3072` `94.72` cached (`93.17` SYN).
  `2 × 94.72 = 189.4 Mpps` RX + TX. `W=1536` with `CC = 1`: `71.80` (`p99 28.15 µs`).
- `merc_rx_discards_delta = 0` in every run (incl. `94.72`).
- Without compression the ConnectX-5 writes one `64 B` CQE per received packet (mlx5 CQE format).
- "The 84.8 wall sat on the generator": between the `84.66` and `94.72` runs only generator-side settings changed (CQE
  compression and the client window). Why the uncompressed CQE stream capped the rate (PCIe bandwidth) is `[INF]`.

## §7 Verification totals (157 runs = 40 stage-0 + 117 main)

- Packets: `12,475,403,312` (rx-only runs count card `rpcs_in`, E2E runs count client `done`), shown `12.48 B`.
- `bad = torn = corrupt = misrouted = csum_err = 0` in all 157; card `bad_wire = eth_tx_drops = rx_fatal_err = 0`;
  NPA `rx_pool_leaked = rx_pool_run_delta = 0` in all 157.
- 113 E2E runs: `sent == done`, `lost = 0`, `merc_rx_discards_delta = 0`. (Rx-only runs overload the NIC on purpose.)
- Single-flow E2E packets with `ooo = 0`: `3,934,384,117` (shown `3.93 B`); S4 alone `1,131,866,089`.
