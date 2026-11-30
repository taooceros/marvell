"""Single source of truth for the English MRV-283 explainer: one CN106 ARM RX core, 2.86x faster.

Every scene is a dict(id, file, title, stage, source, cues=[(caption, spoken_or_None, src)]).
- Every on-screen / spoken number is recomputed by data/verify_facts.py from the raw logs; provenance in data/FACTS.md.
- Captions stay <= ~125 chars (<= 2 lines at 35 px in the 1640 px box) and support **accent** and `code`.
- `source` stays <= ~50 chars so it never runs into the top-right rail at x=760.
- `spoken` follows en-US-AndrewNeural rules: spaced acronyms, numbers as words, units spelled out.
"""

SCENES = [
    dict(
        id="S01",
        file="s01_intro",
        title="MRV-283 · Making One RX Core Faster",
        stage=None,
        source="CN106 DirectPush · 64 B raw Ethernet Maglev",
        cues=[
            (
                "Can **one ARM core** receive packets fast enough that a **single in-order flow** stops being the bottleneck?",
                "Can one A R M core receive packets fast enough that a single, in-order flow stops being the bottleneck?",
                "FACTS §0",
            ),
            (
                "Five single-variable steps took one CN106 RX core from **27.3 to 78.0 Mpps**: **2.86×**, on the same silicon.",
                "Five single-variable steps took one receive core from twenty-seven point three to seventy-eight million packets per second. Two point eight six times.",
                "FACTS §2",
            ),
        ],
    ),
    dict(
        id="S02",
        file="s02_puzzle",
        title="Act 1 · The Puzzle",
        stage=0,
        source="per-core ceilings: MRV-282 · RX baseline: S0",
        cues=[
            (
                "**DirectPush**: an ARM **RX core** pushes each packet to the host, a **host core** runs Maglev, an ARM **TX core** replies.",
                "In DirectPush, an A R M receive core pushes each packet to the host, a host core runs Maglev, and an A R M transmit core replies.",
                "FACTS §0, §1",
            ),
            (
                "One core per stage: host **76.7 Mpps**, TX **69.4 Mpps**, but RX only **27.3 Mpps**: **2.5–2.8×** slower.",
                "One core per stage: the host runs seventy-six point seven, transmit sixty-nine point four, but receive only twenty-seven point three.",
                "FACTS §1",
            ),
            (
                "A single flow hashes to **one RX queue**, so one RX core capped in-order traffic at **30.6 Mpps** end to end.",
                "And a single flow hashes to one receive queue, so that one slow core capped in-order traffic at thirty point six, end to end.",
                "FACTS §1, §3",
            ),
        ],
    ),
    dict(
        id="S03",
        file="s03_anatomy",
        title="Act 2 · Where 72 Cycles Go",
        stage=1,
        source="S0 = stock DPDK · rx-only · ARM64 PMU",
        cues=[
            (
                "Stock DPDK: **72.3 cycles**, **196 instructions**, **4 cache lines** per packet, and it **writes**: a 128 B CQE wipe plus `rte_mbuf` fields.",
                "Stock D P D K spends seventy-two cycles and one ninety-six instructions per packet. It touches four cache lines, and dirties them with writes.",
                "FACTS §2 (A1 s0_dpdk; wrapper.h full_clear)",
            ),
            (
                "And its pool of **8,191 × 2 KiB+** buffers dwarfs the core's caches: **2.75 L1D misses** per packet.",
                "And its pool of over eight thousand buffers dwarfs the core's caches: two point seven five L one misses per packet.",
                "FACTS §2",
            ),
        ],
    ),
    dict(
        id="S04",
        file="s04_strip",
        title="Act 2 · Strip the Software (S1, S2)",
        stage=1,
        source="rx-only · 1 RX core · n = 3 medians",
        cues=[
            (
                "**S1**: bypass `rte_mbuf`. Free buffers straight to the **NPA**: 15 pointers per LMT line, up to **240** per store.",
                "Step one bypasses the em-buf, and frees buffers straight to the hardware pool, up to two hundred forty per store.",
                "FACTS §2 (mrv283 lib.rs NpaLmtFreer)",
            ),
            (
                "Instructions per packet: **196 → 90**. Throughput: **27.3 → 46.5 Mpps**, **+70%**.",
                "Instructions per packet drop from one ninety-six to ninety, and throughput jumps seventy percent, to forty-six point five.",
                "FACTS §2",
            ),
            (
                "**S2**: read only **CQE line 1**. Its 64 B already hold the buffer pointer and length. **S2d**: **58.3 Mpps**.",
                "Step two reads only the second half of each completion entry. It already holds the buffer pointer and length. Fifty-eight point three.",
                "FACTS §2",
            ),
            (
                "**S2l** counts arrivals with one atomic `LDADDA` and writes **nothing** back: **61.5 Mpps**, but **+400 ns** when idle.",
                "Variant L counts arrivals with one atomic load-add and writes nothing back: sixty-one point five, but four hundred nanoseconds slower when idle.",
                "FACTS §2, §4",
            ),
        ],
    ),
    dict(
        id="S05",
        file="s05_feed",
        title="Act 2 · Feed the Core (S3, Compact)",
        stage=1,
        source="rx-only · ARM64 PMU · n = 3 medians",
        cues=[
            (
                "**S3**: a software pipeline. Prefetch CQEs **8 ahead**, payloads **4 ahead**; check and stamp in registers: **69.5 Mpps**.",
                "Step three pipelines the loop, prefetching completions eight ahead and payloads four ahead: sixty-nine point five.",
                "FACTS §2",
            ),
            (
                "**Compact pool**: 4,095 × 512 B = **2.0 MiB**, one hugepage that stays hot in cache. L1D misses: **2.75 → 0.40**.",
                "Step four shrinks the pool to two megabytes, one huge page that stays hot in cache. L one misses fall to zero point four.",
                "FACTS §2",
            ),
            (
                "**78.0 Mpps** on one core: **25.3 cycles** per packet at **IPC 3.61**. That is **2.86×** stock DPDK.",
                "One core now receives seventy-eight million packets per second, at twenty-five cycles each: two point eight six times stock D P D K.",
                "FACTS §2",
            ),
        ],
    ),
    dict(
        id="S06",
        file="s06_payoff",
        title="Act 2 · What One RX Core Now Buys",
        stage=1,
        source="wc-sink + split_1_1 · H = 1 · W = 1024",
        cues=[
            (
                "With the real host write over **PEM0 WC**, one RX core moves **70.98 Mpps**: more than one TX core's **69.43**.",
                "Even with the real write into host memory, one receive core moves seventy point nine eight. That beats one transmit core.",
                "FACTS §3",
            ),
            (
                "Single in-order flow, end to end: **30.56 → 66.10 Mpps** (**2.16×**), with **zero** packets out of order.",
                "And the single in-order flow climbs from thirty point six to sixty-six point one, end to end, with zero packets out of order.",
                "FACTS §3",
            ),
        ],
    ),
    dict(
        id="S07",
        file="s07_s4",
        title="Act 3 · S4: In Order, Across Cores",
        stage=2,
        source="split_1d3w_1 · H = 1 · W = 1024 · ooo = 0",
        cues=[
            (
                "**S4** spreads one queue over cores: a **dispatcher** reads CQEs, numbers packets, deals **13-packet batches** to **3 workers**.",
                "S four spreads one queue over cores: a dispatcher reads completions, numbers the packets, and deals batches of thirteen to three workers.",
                "FACTS §5",
            ),
            (
                "Each worker writes into **pre-assigned host slots** `rx_zone[seq]`: order is fixed by **address**, not by timing.",
                "Each worker writes its packets into pre-assigned host slots, by sequence number. Order is fixed by address, not by timing.",
                "FACTS §5",
            ),
            (
                "**68.91 Mpps**: **99.3%** of the one-TX-core ceiling (**69.43**), with **zero** packets out of order.",
                "The result: sixty-eight point nine one. Ninety-nine point three percent of the one transmit core ceiling, with zero reordering.",
                "FACTS §5",
            ),
            (
                "Workers idle at **~34%**: the single TX core is now the ceiling. The hand-off adds **+300 ns** when idle.",
                "Workers idle at about a third, so the transmit core is now the ceiling. The hand-off costs three hundred nanoseconds when idle.",
                "FACTS §4, §5",
            ),
        ],
    ),
    dict(
        id="S08",
        file="s08_multiflow",
        title="Act 4 · Multiflow: Breaking 84.8",
        stage=3,
        source="split_N_4 · H = 4 · mercury ConnectX-5",
        cues=[
            (
                "Many flows: **4 RX + 4 TX** reach **84.2 Mpps**, the old **84.8** plateau that took **16 RX**. Even **8 RX** stay at **84.7**.",
                "With many flows, four receive cores reach eighty-four point two, the old plateau that took sixteen. Even eight stay at eighty-four point seven.",
                "FACTS §6",
            ),
            (
                "The other end: mercury's ConnectX-5 writes one **64 B CQE per packet**. Compress them (8 per write, `W = 3072`): 4 + 4 reach **91.8–92.3**.",
                "So look at the other end. The generator's ConnectX five writes one completion per packet. Compress eight per write, and four plus four reach about ninety-two.",
                "FACTS §6",
            ),
            (
                "**8 RX + 4 TX: 94.72 Mpps** (**189.4 Mpps** RX + TX), **0 drops**. The 84.8 wall sat on the generator, not the CN106.",
                "Eight plus four reach ninety-four point seven two, one eighty-nine point four both ways, with zero drops. The wall was the generator, not the card.",
                "FACTS §6",
            ),
        ],
    ),
    dict(
        id="S09",
        file="s09_recap",
        title="Recap · Verified Packet by Packet",
        stage=4,
        source="157 runs · 40 stage-0 + 39 configs × 3",
        cues=[
            (
                "**157 runs**, **12.48 B packets** checked: zero bad or torn, zero buffer leaks, zero end-to-end loss; **3.93 B** single-flow packets in order.",
                "All one hundred fifty-seven runs, twelve point four eight billion packets, were checked: no bad packets, no buffer leaks, no end-to-end loss, and no reordering.",
                "FACTS §7",
            ),
            (
                "RX core **27.3 → 78.0**, single flow **30.6 → 68.9**, multiflow **84.8 → 94.7 Mpps**. Strip, pipeline, fit in cache, then split.",
                "One core: twenty-seven to seventy-eight. One flow: thirty-one to sixty-nine. Many flows: eighty-five to ninety-five. Strip, pipeline, fit in cache, then split.",
                "FACTS §2, §5, §6",
            ),
        ],
    ),
]
