# MRV-283: One CN106 ARM RX Core, 2.86x Faster (English Explainer Script)

All measurements come from the 157 verified MRV-283 runs in `logs/mrv283-2026-11-30/` (`stage0_gate.json` 40 + `runs.jsonl` 117, 12,475,403,312 packets) plus the MRV-282 per-core ceilings in `logs/mrv282-2026-11-30/summary.json`, all recomputed by `data/verify_facts.py`. Every number's provenance is in `data/FACTS.md`; `[INF]` marks inferences.

## Build

1. Edit captions/narration only in `tts/script_data.py`, then `python3 tts/gen_scenes.py --script` (rewrites only the `// <cues>` blocks and this file).
2. Narration: `bun tts/manifest.ts && ~/tts/asr/bin/python tts/synth.py --jobs 4` (edge-tts en-US-AndrewNeural, cached by text), then rerun `gen_scenes.py --script` to retime.
3. Check: `npx tsc -p .`; `./stills.sh S02 3 12 24` -> half-size contact sheet `out/S02-sheet.png`.
4. Final: `./render.sh` -> `out/mrv283-cn106-rx-speedup.mp4` (1920x1080 @ 30 fps); `python3 tts/qa_frames.py` -> `out/qa/S*.png`.

## Scenes

| Scene | Title | Length | Cues | Source |
|---|---|---|---|---|
| S01 | MRV-283 · Making One RX Core Faster | 16 s | 2 | CN106 DirectPush · 64 B raw Ethernet Maglev |
| S02 | Act 1 · The Puzzle | 26 s | 3 | per-core ceilings: MRV-282 · RX baseline: S0 |
| S03 | Act 2 · Where 72 Cycles Go | 17 s | 2 | S0 = stock DPDK · rx-only · ARM64 PMU |
| S04 | Act 2 · Strip the Software (S1, S2) | 32 s | 4 | rx-only · 1 RX core · n = 3 medians |
| S05 | Act 2 · Feed the Core (S3, Compact) | 24 s | 3 | rx-only · ARM64 PMU · n = 3 medians |
| S06 | Act 2 · What One RX Core Now Buys | 16 s | 2 | wc-sink + split_1_1 · H = 1 · W = 1024 |
| S07 | Act 3 · S4: In Order, Across Cores | 32 s | 4 | split_1d3w_1 · H = 1 · W = 1024 · ooo = 0 |
| S08 | Act 4 · Multiflow: Breaking 84.8 | 28 s | 3 | split_N_4 · H = 4 · mercury ConnectX-5 |
| S09 | Recap · Verified Packet by Packet | 22 s | 2 | 157 runs · 40 stage-0 + 39 configs × 3 |

## Cues (caption / narration / provenance)

### S01 MRV-283 · Making One RX Core Faster (16 s)

1. `   0.6s` Can **one ARM core** receive packets fast enough that a **single in-order flow** stops being the bottleneck?
   - spoken: Can one A R M core receive packets fast enough that a single, in-order flow stops being the bottleneck?
   - source: FACTS §0
2. `   6.7s` Five single-variable steps took one CN106 RX core from **27.3 to 78.0 Mpps**: **2.86×**, on the same silicon.
   - spoken: Five single-variable steps took one receive core from twenty-seven point three to seventy-eight million packets per second. Two point eight six times.
   - source: FACTS §2

### S02 Act 1 · The Puzzle (26 s)

1. `   0.6s` **DirectPush**: an ARM **RX core** pushes each packet to the host, a **host core** runs Maglev, an ARM **TX core** replies.
   - spoken: In DirectPush, an A R M receive core pushes each packet to the host, a host core runs Maglev, and an A R M transmit core replies.
   - source: FACTS §0, §1
2. `   9.3s` One core per stage: host **76.7 Mpps**, TX **69.4 Mpps**, but RX only **27.3 Mpps**: **2.5–2.8×** slower.
   - spoken: One core per stage: the host runs seventy-six point seven, transmit sixty-nine point four, but receive only twenty-seven point three.
   - source: FACTS §1
3. `  17.7s` A single flow hashes to **one RX queue**, so one RX core capped in-order traffic at **30.6 Mpps** end to end.
   - spoken: And a single flow hashes to one receive queue, so that one slow core capped in-order traffic at thirty point six, end to end.
   - source: FACTS §1, §3

### S03 Act 2 · Where 72 Cycles Go (17 s)

1. `   0.6s` Stock DPDK: **72.3 cycles**, **196 instructions**, **4 cache lines** per packet, and it **writes**: a 128 B CQE wipe plus `rte_mbuf` fields.
   - spoken: Stock D P D K spends seventy-two cycles and one ninety-six instructions per packet. It touches four cache lines, and dirties them with writes.
   - source: FACTS §2 (A1 s0_dpdk; wrapper.h full_clear)
2. `   9.5s` And its pool of **8,191 × 2 KiB+** buffers dwarfs the core's caches: **2.75 L1D misses** per packet.
   - spoken: And its pool of over eight thousand buffers dwarfs the core's caches: two point seven five L one misses per packet.
   - source: FACTS §2

### S04 Act 2 · Strip the Software (S1, S2) (32 s)

1. `   0.6s` **S1**: bypass `rte_mbuf`. Free buffers straight to the **NPA**: 15 pointers per LMT line, up to **240** per store.
   - spoken: Step one bypasses the em-buf, and frees buffers straight to the hardware pool, up to two hundred forty per store.
   - source: FACTS §2 (mrv283 lib.rs NpaLmtFreer)
2. `   7.3s` Instructions per packet: **196 → 90**. Throughput: **27.3 → 46.5 Mpps**, **+70%**.
   - spoken: Instructions per packet drop from one ninety-six to ninety, and throughput jumps seventy percent, to forty-six point five.
   - source: FACTS §2
3. `  14.5s` **S2**: read only **CQE line 1**. Its 64 B already hold the buffer pointer and length. **S2d**: **58.3 Mpps**.
   - spoken: Step two reads only the second half of each completion entry. It already holds the buffer pointer and length. Fifty-eight point three.
   - source: FACTS §2
4. `  22.0s` **S2l** counts arrivals with one atomic `LDADDA` and writes **nothing** back: **61.5 Mpps**, but **+400 ns** when idle.
   - spoken: Variant L counts arrivals with one atomic load-add and writes nothing back: sixty-one point five, but four hundred nanoseconds slower when idle.
   - source: FACTS §2, §4

### S05 Act 2 · Feed the Core (S3, Compact) (24 s)

1. `   0.6s` **S3**: a software pipeline. Prefetch CQEs **8 ahead**, payloads **4 ahead**; check and stamp in registers: **69.5 Mpps**.
   - spoken: Step three pipelines the loop, prefetching completions eight ahead and payloads four ahead: sixty-nine point five.
   - source: FACTS §2
2. `   7.5s` **Compact pool**: 4,095 × 512 B = **2.0 MiB**, one hugepage that stays hot in cache. L1D misses: **2.75 → 0.40**.
   - spoken: Step four shrinks the pool to two megabytes, one huge page that stays hot in cache. L one misses fall to zero point four.
   - source: FACTS §2
3. `  14.8s` **78.0 Mpps** on one core: **25.3 cycles** per packet at **IPC 3.61**. That is **2.86×** stock DPDK.
   - spoken: One core now receives seventy-eight million packets per second, at twenty-five cycles each: two point eight six times stock D P D K.
   - source: FACTS §2

### S06 Act 2 · What One RX Core Now Buys (16 s)

1. `   0.6s` With the real host write over **PEM0 WC**, one RX core moves **70.98 Mpps**: more than one TX core's **69.43**.
   - spoken: Even with the real write into host memory, one receive core moves seventy point nine eight. That beats one transmit core.
   - source: FACTS §3
2. `   7.5s` Single in-order flow, end to end: **30.56 → 66.10 Mpps** (**2.16×**), with **zero** packets out of order.
   - spoken: And the single in-order flow climbs from thirty point six to sixty-six point one, end to end, with zero packets out of order.
   - source: FACTS §3

### S07 Act 3 · S4: In Order, Across Cores (32 s)

1. `   0.6s` **S4** spreads one queue over cores: a **dispatcher** reads CQEs, numbers packets, deals **13-packet batches** to **3 workers**.
   - spoken: S four spreads one queue over cores: a dispatcher reads completions, numbers the packets, and deals batches of thirteen to three workers.
   - source: FACTS §5
2. `   9.0s` Each worker writes into **pre-assigned host slots** `rx_zone[seq]`: order is fixed by **address**, not by timing.
   - spoken: Each worker writes its packets into pre-assigned host slots, by sequence number. Order is fixed by address, not by timing.
   - source: FACTS §5
3. `  16.6s` **68.91 Mpps**: **99.3%** of the one-TX-core ceiling (**69.43**), with **zero** packets out of order.
   - spoken: The result: sixty-eight point nine one. Ninety-nine point three percent of the one transmit core ceiling, with zero reordering.
   - source: FACTS §5
4. `  23.9s` Workers idle at **~34%**: the single TX core is now the ceiling. The hand-off adds **+300 ns** when idle.
   - spoken: Workers idle at about a third, so the transmit core is now the ceiling. The hand-off costs three hundred nanoseconds when idle.
   - source: FACTS §4, §5

### S08 Act 4 · Multiflow: Breaking 84.8 (28 s)

1. `   0.6s` Many flows: **4 RX + 4 TX** reach **84.2 Mpps**, the old **84.8** plateau that took **16 RX**. Even **8 RX** stay at **84.7**.
   - spoken: With many flows, four receive cores reach eighty-four point two, the old plateau that took sixteen. Even eight stay at eighty-four point seven.
   - source: FACTS §6
2. `   8.9s` The other end: mercury's ConnectX-5 writes one **64 B CQE per packet**. Compress them (8 per write, `W = 3072`): 4 + 4 reach **91.8–92.3**.
   - spoken: So look at the other end. The generator's ConnectX five writes one completion per packet. Compress eight per write, and four plus four reach about ninety-two.
   - source: FACTS §6
3. `  18.0s` **8 RX + 4 TX: 94.72 Mpps** (**189.4 Mpps** RX + TX), **0 drops**. The 84.8 wall sat on the generator, not the CN106.
   - spoken: Eight plus four reach ninety-four point seven two, one eighty-nine point four both ways, with zero drops. The wall was the generator, not the card.
   - source: FACTS §6

### S09 Recap · Verified Packet by Packet (22 s)

1. `   0.6s` **157 runs**, **12.48 B packets** checked: zero bad or torn, zero buffer leaks, zero end-to-end loss; **3.93 B** single-flow packets in order.
   - spoken: All one hundred fifty-seven runs, twelve point four eight billion packets, were checked: no bad packets, no buffer leaks, no end-to-end loss, and no reordering.
   - source: FACTS §7
2. `   9.9s` RX core **27.3 → 78.0**, single flow **30.6 → 68.9**, multiflow **84.8 → 94.7 Mpps**. Strip, pipeline, fit in cache, then split.
   - spoken: One core: twenty-seven to seventy-eight. One flow: thirty-one to sixty-nine. Many flows: eighty-five to ninety-five. Strip, pipeline, fit in cache, then split.
   - source: FACTS §2, §5, §6
