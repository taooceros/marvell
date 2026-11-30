# MRV-285: How Low Can Host RX CPU Occupancy Go? (English Explainer Script)

All measurements come from the 324 MRV-285 runs in `logs/mrv285-2026-11-30/` (`runs.jsonl` 267 main + `stage0_gate.json` 40 + `stage0b_gate.json` 17; 309 clean runs carry 27,389,052,830 verified packets) plus the MRV-284 H = 1 / H = 2 baseline in `logs/mrv284-2026-11-30/summary.json`, all recomputed by `data/verify_facts.py`. Every number's provenance is in `data/FACTS.md`; `[INF]` marks inferences.

## Build

1. Edit captions/narration only in `tts/script_data.py`, then `python3 tts/gen_scenes.py --script` (rewrites only the `// <cues>` blocks and this file).
2. Narration: `bun tts/manifest.ts && ~/tts/asr/bin/python tts/synth.py --jobs 4` (edge-tts en-US-AndrewNeural +8%, cached by text), then rerun `gen_scenes.py --script` to retime.
3. Check: `python3 data/verify_facts.py`; `npx tsc -p .`; `./stills.sh S02 3 12 24` -> half-size contact sheet `out/S02-sheet.png`.
4. Final: `./render.sh` -> `out/mrv285-host-rx-cpu.mp4` (1920x1080 @ 30 fps); `python3 tts/qa_frames.py` -> `out/qa/S*.png`.

## Scenes

| Scene | Title | Length | Cues | Source |
|---|---|---|---|---|
| S01 | MRV-285 · How Low Can Host RX CPU Go? | 17 s | 2 | saturn cpu40 · CN106 · mercury · 64 B Maglev |
| S02 | Act 1 · The Measurement Trap | 21 s | 2 | MRV-284 H = 1 vs 2 · MRV-285 full-rate Maglev |
| S03 | Act 2 · R0: The 4-Beat Baseline | 18 s | 2 | rx-sink · card-synthesized · 4 rings · 3.90 GHz |
| S04 | Act 2 · R1, R2: Stop Writing, Batch the Index | 35 s | 4 | rx-sink · 4 rings · n = 3 medians |
| S05 | Act 2 · The Caveat: A Latency Shadow | 19 s | 2 | stage-0 gates (n = 1) · ar = 3 saturated (n = 3) |
| S06 | Act 2 · R3: Fewer Rings | 25 s | 3 | rx-sink · R2 · card-synthesized / real wire |
| S07 | Act 3 · Maglev at Fixed Rates | 28 s | 3 | split_4_4 · H = 1 · W = 2048 · Poisson · Cached |
| S08 | Act 3 · R4: Reuse the NIC's Hash | 28 s | 3 | split_8_4 · H = 1 · closed loop · CC = 1 |
| S09 | Act 4 · R5: Let the Idle Core Sleep | 21 s | 2 | split_1_4 · 1 ring · H = 1 · low load |
| S10 | Act 4 · UMWAIT vs TPAUSE | 19 s | 2 | W = 1 closed loop · 1 / 10 Mpps · cpu104 = sibling |
| S11 | Recap · Verified, Packet by Packet | 21 s | 2 | 324 runs · logs/mrv285-2026-11-30 |

## Cues (caption / narration / provenance)

### S01 MRV-285 · How Low Can Host RX CPU Go? (17 s)

1. `   0.6s` One host core already runs stateful Maglev at **96.4 Mpps** (MRV-284). How much of that core does **receiving** cost?
   - spoken: One host core already runs stateful Maglev at ninety-six point four million packets per second. How much of that core does receiving cost?
   - source: FACTS §1
2. `   8.3s` Five single-variable steps, **R1 → R5**. The first three cut pure receive from **99.3%** of the core to **32.2%**: **3.1×** less.
   - spoken: Five single-variable steps. The first three cut pure receive from ninety-nine percent of the core to thirty-two: three point one times less.
   - source: FACTS §2, §6

### S02 Act 1 · The Measurement Trap (21 s)

1. `   0.6s` Mpps can't show RX savings: a 2nd host core adds nothing (**96.4 → 95.5**), and R0 **95.6** ≈ R4 **94.9 Mpps**. Busy time can: **99.4% → 90.5%**.
   - spoken: Throughput can't show this. A second host core adds nothing, and R zero and R four both run near ninety-five million. Busy time can: ninety-nine percent versus ninety.
   - source: FACTS §1
2. `  10.7s` **Busy %** = share of cpu40's time in sweeps that found packets. Four axes: **pure RX · fixed rate · CPU-saturated · low load**.
   - spoken: So we measure busy time: the share of the core spent on sweeps that found packets. Four axes: pure receive, fixed rate, saturated, and low load.
   - source: FACTS §0

### S03 Act 2 · R0: The 4-Beat Baseline (18 s)

1. `   0.6s` **R0** (MRV-284's protocol): the card stamps a sequence number into all **4 beats** of each 64 B slot. The host polls, checks all four, then **resets** it.
   - spoken: In R zero, the card stamps a sequence number into all four beats of each slot. The host polls, checks all four, then resets the slot.
   - source: FACTS §2
2. `   8.6s` With the card pushing **177.5 Mpps** into **4 rings**, that takes **99.3%** of cpu40: **21.8 cycles** and **3.2 stores** per packet.
   - spoken: With the card pushing a hundred seventy-seven million packets per second, that takes ninety-nine percent of the core: twenty-two cycles per packet.
   - source: FACTS §2

### S04 Act 2 · R1, R2: Stop Writing, Batch the Index (35 s)

1. `   0.6s` **R1**: sequence numbers only grow, so a stale slot never matches again. No reset: stores **3.2 → 0.2** per packet, yet busy stays **99.25%**.
   - spoken: R one drops the reset, since sequence numbers only grow: almost no stores. Yet the core stays ninety-nine percent busy.
   - source: FACTS §3
2. `   8.1s` **R2** (Ensō-style): the card writes up to **64 untouched frames**, `dmb oshst`, then **one 64 B `prod_idx` line**. The host reads one index.
   - spoken: R two, like Enso: the card writes up to sixty-four untouched frames, a store barrier, then one producer index. The host reads it once, and walks the slots.
   - source: FACTS §4
3. `  17.6s` No per-packet poll, check or reset: busy **99.3% → 45.4%**, **21.8 → 10.1 cycles** per packet.
   - spoken: No per-packet poll, check or reset: forty-five percent busy instead of ninety-nine, ten cycles per packet instead of twenty-two.
   - source: FACTS §4
4. `  25.4s` The barrier keeps frames ahead of the index: **0 torn** in **7.83 B** verified R2–R5 packets. Price: **+0.1 µs** at W = 1 (p50 4.45 → 4.55).
   - spoken: The barrier keeps the frames ahead of the index: zero torn in seven point eight billion verified packets, for a tenth of a microsecond of latency.
   - source: FACTS §4, §10

### S05 Act 2 · The Caveat: A Latency Shadow (19 s)

1. `   0.6s` Why so large? R0 retires only **34.4 instr**/packet (IPC **1.56**). Add **31** of `jhash` or **34** of byte checks: still **21.8 cycles**. It **waits**.
   - spoken: Why so big? R zero retires just thirty-four instructions per packet. Add thirty more, and it still takes twenty-two cycles. It is waiting on L three, not working.
   - source: FACTS §5
2. `  10.2s` With app work on the same core, that wait gets overlapped. R2's real saving: **−11.8 instr**/packet, **+3.9%** (133.95 → 139.18 Mpps).
   - spoken: With real app work on the same core, that wait gets overlapped. Then R two saves twelve instructions per packet: three point nine percent more throughput.
   - source: FACTS §5

### S06 Act 2 · R3: Fewer Rings (25 s)

1. `   0.6s` **R3**: fewer rings to sweep. 8 rings **47.0%** → 4 rings **45.4%** → 1 ring **37.7%** → 1 ring, 1 writer **32.2%**.
   - spoken: R three sweeps fewer rings: from eight rings at forty-seven percent, down to one ring with a single writer, at thirty-two.
   - source: FACTS §6
2. `   7.8s` That is **7.2 cycles = 1.84 ns** per packet at **174.7 Mpps**: about **18.4%** of one core per **100 Mpps**.
   - spoken: That is seven point two cycles, one point eight four nanoseconds per packet: about eighteen percent of a core per hundred million packets per second.
   - source: FACTS §6
3. `  16.2s` On the real **100 GbE** wire (**98.8–99.0 Mpps** from mercury, 4 rings): R2 cuts busy **74.5% → 33.4%**.
   - spoken: And on the real hundred-gig wire, at about ninety-nine million packets per second, R two cuts busy time from seventy-five to thirty-three percent.
   - source: FACTS §6

### S07 Act 3 · Maglev at Fixed Rates (28 s)

1. `   0.6s` Full stateful Maglev, end to end: mercury offers **40 / 60 / 80 Mpps** over 100 GbE, and cpu40 answers every packet.
   - spoken: Now full stateful Maglev, end to end. Mercury offers forty, sixty and eighty million packets per second, and one host core answers every one.
   - source: FACTS §7
2. `   9.6s` **R0 → R4** frees **11.3 / 15.4 / 18.8 points** of the core. At 80 Mpps, free headroom grows **2.66×**: **11.3% → 30.1%**.
   - spoken: R zero to R four frees eleven, fifteen and nineteen points of the core. At eighty million, headroom grows two point six six times, from eleven to thirty percent.
   - source: FACTS §7
3. `  19.3s` Rings matter end to end too: at **40 Mpps**, **8 rings 72.3% → 1 ring 33.6%** of the core (**−38.7 points**, R2).
   - spoken: Rings matter here too: at forty million, going from eight rings to one cuts busy time from seventy-two to thirty-four percent.
   - source: FACTS §7

### S08 Act 3 · R4: Reuse the NIC's Hash (28 s)

1. `   0.6s` The CN106 **NIX** already computes a **32-bit Toeplitz RSS hash** per packet. **R4** ships it in the 4 bytes R2 freed: `[60..64)`.
   - spoken: The card's network unit already computes a thirty-two-bit R S S hash for every packet. R four ships it in the four bytes that R two freed.
   - source: FACTS §8
2. `   8.6s` The flow table finds the bucket by that hash and checks the exact key: hits skip the **21-step `jhash`**. **118.4 → 84.2 instr**/packet.
   - spoken: The host's flow table finds the bucket by that hash and checks the exact key, so every hit skips the software hash: from one eighteen to eighty-four instructions per packet.
   - source: FACTS §8
3. `  18.1s` CPU-bound (+4 hash rounds of app work): **68.87 → 77.18 Mpps**, **+12.1%**, **0** misrouted. SYN flood, nearly all misses: **+5.6%**.
   - spoken: With the core saturated by app work, throughput rises twelve point one percent, with zero misrouted packets. Under a SYN flood, five point six.
   - source: FACTS §8, §10

### S09 Act 4 · R5: Let the Idle Core Sleep (21 s)

1. `   0.6s` At **1 Mpps**, spinning cpu40 still retires **19.98 G instr/s**. **R5**: `UMONITOR` the `prod_idx` line, then `UMWAIT` (wake on write) or `TPAUSE` (timed).
   - spoken: At one million packets per second, a spinning core still retires twenty billion instructions per second. R five lets it sleep, with U M wait or T pause.
   - source: FACTS §9
2. `   9.7s` Sapphire Rapids gotcha: `CPU_CLK_UNHALTED` **keeps ticking** while waiting, and `UMWAIT` returns in **~0.16–0.20 µs**. So we count **instructions** and the **SMT sibling**.
   - spoken: A Sapphire Rapids gotcha: the cycle counter keeps ticking while it waits, and U M wait returns within about two hundred nanoseconds. So we count instructions, and the sibling's work.
   - source: FACTS §9

### S10 Act 4 · UMWAIT vs TPAUSE (19 s)

1. `   0.6s` **UMWAIT C0.2**: p50 **+0 µs** (mean ≈ **+20 ns**), instructions **÷17.5** at W = 1; sibling cpu104 **86.7% → 92.6%** at 1 Mpps.
   - spoken: U M wait adds no measurable latency, about twenty nanoseconds, cuts instructions seventeen-fold, and lifts the sibling from eighty-seven to ninety-three percent.
   - source: FACTS §9
2. `   9.6s` **TPAUSE C0.2, 1 µs**: **+0.40–0.50 µs**, instructions **÷94.3**; sibling back to **97.9%** at 1 Mpps, **92.5%** at 10 Mpps.
   - spoken: T pause for one microsecond costs about half a microsecond, but cuts instructions ninety-four times, and the sibling gets back ninety-eight percent of its speed.
   - source: FACTS §9

### S11 Recap · Verified, Packet by Packet (21 s)

1. `   0.6s` **324 runs**: **27.39 B** packets in the **309** clean ones, **12.37 B** hard-verified; **0** bad, torn, misrouted or lost. PMU **100%** non-multiplexed.
   - spoken: Three hundred twenty-four runs: twenty-seven point four billion packets, twelve point four billion fully verified, with zero bad, torn, misrouted or lost.
   - source: FACTS §10
2. `  10.4s` Pure RX **99.3% → 32.2%** · 80 Mpps headroom **2.66×** · CPU-bound **+12.1%** · sibling back to **97.9%**. Independent audit: **PASS**.
   - spoken: Pure receive: ninety-nine to thirty-two percent. Headroom at eighty million: two point six six times. Saturated: plus twelve percent. Independent audit: pass.
   - source: FACTS §2, §6–§10
