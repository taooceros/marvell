# MRV-285 explainer facts ledger

Every number shown or spoken in the video, with its source. `data/verify_facts.py` recomputes each one from the raw
per-run records (`python3 data/verify_facts.py` from this directory's parent prints `ALL FACTS VERIFIED`). Medians are
over `n = 3` interleaved repeats in `logs/mrv285-2026-11-30/runs.jsonl` (stage-0 gate runs are `n = 1`). The clean/dirty
gate is the experiment's own `check_record` in `logs/mrv285-2026-11-30/audit_mrv285.py`. `[INF]` marks interpretations.

## §0 Testbed, metric and the four axes

- `mercury` (ConnectX-5 `mlx5_2`, raw 64 B Ethernet client) ⇄ 100GbE ⇄ CN106 `NIX0` → card RX cores → `PEM0 WC`
  (write-combining stores over PCIe Gen5 x4) into host `rx_zone` rings in DDIO L3 → one host core, `saturn cpu40`
  (`3.90 GHz` median, `>= 3.88 GHz` in every spinning run, `performance` governor) → `MOVDIR64B` → CN106 TX → `mercury`.
- **Busy %** (`eff_active_busy_pct`): TSC time of sweeps that found at least one packet, over wall time
  (`mrv285_host.rs` `busy_tsc`; empty sweeps are not counted). Host core PMU, host uncore (CHA/IIO/IMC), CN106 TAD and
  CN106 core PMU: `min_running_pct = 100.00` in all 324 runs (non-multiplexed).
- Four axes: (1) pure RX sink (card-synthesized `synth-rx`, or the real wire with `mercury txonly`); (2) fixed-rate
  end-to-end Maglev, Poisson `40 / 60 / 80 Mpps`; (3) CPU-saturated closed-loop Maglev with extra app compute
  (`app_rounds` = chained `jhash_3words` rounds per packet); (4) low load and `W = 1`, `R5` waits and the SMT sibling.

## §1 Context: throughput can no longer see host RX savings

- MRV-284 `H2` (= MRV-285 `R0`), `split_8_4`, Cached, `W = 3072`: 1 host core `96.412 Mpps` (shown `96.4`); 2 host cores
  `95.487 Mpps` (`95.5`) (`logs/mrv284-2026-11-30/summary.json` `A_84_cached` / `D_84_h2`).
- MRV-285 full-rate Maglev `A2_e0_c` (`split_8_4`, `W = 3072`, CQE compression on): R0 `95.62 Mpps` at busy `99.43%`;
  R4 `94.87 Mpps` at busy `90.51%` (shown `95.6` / `94.9`, `99.4% → 90.5%`).

## §2 R0 baseline (`A1_s0`, `synth_4`: 4 card cores → 4 rings, rx-sink, no TX)

- Protocol (`mrv284` `poll_rx_inplace` / `restore_rx_beats_inplace`, `mrv283` `stamp_raw_rx_cell_words`): the card stamps
  `rx_seq` into each 16 B beat of the 64 B slot (`q0 [0..4)`, `q1/q2 [30..34)`, `q3 [60..64)`); the host polls `q3`,
  verifies `q0` and `q1/q2` (tear check), touches the packet, and R0 resets the slot (`reset_rx_slot_4beat_zero`).
- `177.50 Mpps`, busy `99.29%`, `21.81` active cycles, `3.18` stores, `34.36` instructions per packet, IPC `1.56`.

## §3 R1 zero write-back

- Monotonic `rseq` (slot index = `rseq & 2047`): a stale slot can never match the next lap, so no reset is needed.
- Stores `3.18 → 0.18` per packet; busy `99.25%` (median of `99.25, 99.25, 99.23`); `21.77` cycles.

## §4 R2 Ensō-style batched `prod_idx`

- Card: burst of untouched 60 B frames (`pack_raw60_pristine_words`), `dmb oshst`, then one 64 B `rx_meta[lane].prod_idx`
  line per burst `B <= 64` (`rx_batch = 64`, measured `avg_prod_batch = 64.0`); host: one `prod_idx` load per batch, a
  counted loop over the slots, zero per-packet poll / verify / reset (`sweep_rx_sink_batch`). Frees bytes `[60..64)`.
- `174.71 Mpps`, busy `45.41%`, `10.13` cycles. PCIe inbound writes per packet `1.0157 = 65/64` (R0: `1.000`), which is
  why R2 delivers `174.7` where R0 delivered `177.5` from the same card write path.
- `dsb oshst` instead of `dmb oshst`: `174.61 Mpps`, busy `44.93%`: the cheaper barrier costs nothing.
- Tear safety: `0` torn / bad / corrupt in `7,831,789,005` R2–R5 packets that were hard-verified (`7,402,411,661`
  end-to-end packets checked by `mercury` field by field + RFC 1071 checksum + `payload_magic32`, and `429,377,344`
  stage-0 `--verify-rx` packets checked byte by byte on the host). Shown `7.83 B`.
- Latency at `W = 1` (`split_4_4`): p50 `4.45 → 4.55 µs` (`+0.1 µs`); mean RTT `1 / rate`: `+55 ns`.

## §5 The caveat: an L3 latency shadow (audit `#comment-e3cb88fd`)

- R0 retires only `34.4` instructions per packet at IPC `1.56` while every packet is a freshly DDIO-written L3 line
  (`ddio_hit_pct = 100`). Stage-0 gate (`n = 1`, `synth_4`): adding `+31` instructions per packet of `jhash`
  (`S0_A1_sat`, `app_rounds = 1`) or `+34` of byte-by-byte verify (`S0_A1_vrf`) leaves R0 at `21.8` cycles per packet and
  `177.5 Mpps`; IPC rises to `2.98` / `3.11`. So R0 at `ar = 0` is latency-bound, not work-bound. "Waiting on L3" is the
  audit's reading of these numbers `[INF]`.
- CPU-saturated rx-sink (`A1_s3`, `app_rounds = 3`, busy `> 99%` in all variants): R0 `130.32` → R2 `118.48`
  instructions per packet (`−11.8`), `133.95 → 139.18 Mpps` (`+3.9%`). That the out-of-order core overlaps R0's wait
  with app work is the audit's explanation `[INF]`.

## §6 R3 ring consolidation (under R2) and the real wire

- Card-synthesized, R2: 8 rings (`synth_8`) `46.99%` → 4 rings (`synth_4`) `45.41%` → 1 ring fed by 4 card cores
  (`synth_4c1`) `37.71%` → 1 ring fed by 1 card core (`synth_1`) `32.17%`.
- `synth_1`: `7.17` cycles, `1.841 ns` per packet at `174.71 Mpps` → `32.17 / 174.71 × 100 = 18.4%` of one core per
  `100 Mpps`. R0 → R3: `99.29 / 32.17 = 3.09` (shown `3.1×`; cycles `21.81 / 7.17 = 3.04`).
- Real 100GbE wire (`A1_wire`, `rx_4`, `mercury txonly` 8 threads, `eth_imissed = 0`): `98.75 / 99.00 / 98.95 Mpps`
  (R0 / R1 / R2; shown `98.8–99.0`); busy R0 `74.46%` → R2 `33.42%`.

## §7 Fixed-rate end-to-end Maglev (`A2_p40/60/80`: `split_4_4`, `H = 1`, `W = 2048`, Poisson, Cached)

| Offered | R0 | R1 | R2 | R4 | R0 − R4 |
|---|---|---|---|---|---|
| 40 Mpps | 57.49 | 57.62 | 52.69 | 46.23 | 11.26 |
| 60 Mpps | 73.48 | 73.99 | 65.41 | 58.05 | 15.43 |
| 80 Mpps | 88.72 | 88.46 | 78.08 | 69.94 | 18.78 |

- Free headroom at 80 Mpps: `100 − 88.72 = 11.28%` → `100 − 69.94 = 30.06%`: `2.66×`.
- Note (MRV-285 issue rounding): the description writes `−15.5 pp` from rounded `73.5 − 58.0`; the medians give `15.43`.
- Tail at 80 Mpps: the 4 card RX cores run `92–93%` busy; p99 `0.94 ms` (R0) → `3.06 ms` (R4); p50 `21.6–22.4 µs`;
  `0` lost.
- Ring count at 40 Mpps (`A2_r3_p40`, R2, `W = 1536`): 8 rings `72.30%` → 4 rings `52.87%` → 1 ring S4 (1 + 3 card cores)
  `45.84%` → 1 ring (1 card RX core) `33.62%`; `−38.7` points.

## §8 R4: reuse the CN106 `NIX0` CQE RSS hash

- Card: `NIX_CQE_HDR_S.tag` (32-bit Toeplitz RSS hash) packed into the freed `[60..64)`. Host `RssFlowTable`
  (`256 × 4 × 16 B = 16 KiB`): bucket from the hardware hash, exact 64-bit key compare; a hit skips the 21-step
  `jhash_3words`; a miss computes it and walks Maglev as before (`mrv285` `lib.rs`).
- Full rate (`A2_e0_c`): instructions per packet R0 `118.42` → R2 `105.50` → R4 `84.25` (`−34.2`).
- CPU-saturated Cached + 4 app rounds (`A2_e4_c`, `W = 2048`): R0 `68.87` / R1 `68.84` / R2 `70.40` / R4 `77.18 Mpps`
  (`+12.1%`); instructions `245.3 → 197.4`. Flow-table hit rate `> 99.9%`.
- SYN flood + 2 app rounds (`A2_e2_s`): R0 `67.96` / R2 `71.17` / R4 `71.75 Mpps` (`+5.6%`); hit rate `< 0.2%`.
- `misrouted = 0` in all 309 clean runs (§10).

## §9 R5 low load (`split_1_4`: 1 ring, R2 protocol)

- Spinning at 1 Mpps (`A3_p1`): `19.98` G instructions/s retired by cpu40. At `W = 1` (`A4_w1`): `22.57`.
- `UMONITOR` on `rx_meta[0].prod_idx`, then `UMWAIT` (wakes on the card's write) or `TPAUSE` (TSC deadline
  `2200` ticks ≈ `1 µs`, `11000` ≈ `5 µs`), in C0.1 or C0.2.
- `CPU_CLK_UNHALTED`: `unhalted_pct = 100.00` in every UMWAIT / TPAUSE run; `umwait_timeouts = 0` (every call returned
  with `CF = 0`). Wall time per UMWAIT call when idle (`dt × (1 − busy) / calls`): `0.157 µs` (`W = 1`) to `0.199 µs`
  (1 Mpps), shown `~0.16–0.20 µs`, far below its deadline.
- `W = 1`: retired GIPS spin `22.57` → UMWAIT C0.2 `1.29` (`÷17.5`) → TPAUSE C0.2 1 µs `0.239` (`÷94.3`); p50 `4.55`
  → `4.55` (`+0`) → `4.95 µs` (`+0.40`); mean RTT (`1 / rate`) UMWAIT `+19 ns` (shown `≈ +20 ns`).
- 1 Mpps p50: spin `4.65` → UMWAIT `4.65` → TPAUSE 1 µs `5.15 µs` (`+0.50`).
- SMT sibling `cpu104` (solo median `912.64 Mops/s`, `smt_solo.json`), share kept while cpu40 runs RX:
  1 Mpps spin `86.67%` → UMWAIT C0.2 `92.57%` → TPAUSE 1 µs `97.88%`; 10 Mpps TPAUSE 1 µs `92.51%`.

## §10 Verification totals

- `324` runs: `267` main (`89` configs × 3) + `40` stage-0 + `17` stage-0b gate runs.
- `309` clean runs (audit gate) carry `27,389,052,830` packets (shown `27.39 B`; main `22,320,509,302`).
- Hard-verified `12,374,337,043` (`12.37 B`): `11,508,099,157` end-to-end packets checked by `mercury` + `866,237,886`
  stage-0 `--verify-rx` packets checked byte by byte on the host.
- Clean runs: client `bad = corrupt = misrouted = csum_err = lost = torn = send_err = 0`; host `bad = torn = 0`;
  NPA `rx_pool_leaked = 0`. All `207` main end-to-end runs conserve every packet
  (`sent = done = host rx = card eth rx = card eth tx`); all `18` main `txonly` runs have `card eth rx = host rx`.
- The `15` excluded stage-0 runs are boundary probes: `9` overload the CN106 `NIX0` ingress with 16 sender threads
  (`eth_imissed`; one of them, R1 rx-only without flow control, also wrapped a ring: `host.torn = 1`), `5` lost a frame
  to link CRC errors, `1` hit generator-side `rx_discards = 41`.
- Independent `carbon-4` read-only audit on MRV-285 (`#comment-e3cb88fd`): verdict `Pass`.
