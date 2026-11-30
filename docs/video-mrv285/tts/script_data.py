"""Single source of truth for the English MRV-285 explainer: how low can host RX CPU occupancy go?

Every scene is a dict(id, file, title, stage, source, cues=[(caption, spoken_or_None, src)]).
- Every on-screen / spoken number is recomputed by data/verify_facts.py from the raw logs; provenance in data/FACTS.md.
- Captions stay <= ~135 visible chars (<= 2 lines at 35 px in the 1640 px box) and support **accent** and `code`.
- `source` stays <= ~50 chars so it never runs into the top-right rail at x=760.
- `spoken` follows en-US-AndrewNeural rules: spaced acronyms, numbers as words, units spelled out.
"""

SCENES = [
    dict(
        id="S01",
        file="s01_intro",
        title="MRV-285 · How Low Can Host RX CPU Go?",
        stage=None,
        source="saturn cpu40 · CN106 · mercury · 64 B Maglev",
        cues=[
            (
                "One host core already runs stateful Maglev at **96.4 Mpps** (MRV-284). How much of that core does **receiving** cost?",
                "One host core already runs stateful Maglev at ninety-six point four million packets per second. How much of that core does receiving cost?",
                "FACTS §1",
            ),
            (
                "Five single-variable steps, **R1 → R5**. The first three cut pure receive from **99.3%** of the core to **32.2%**: **3.1×** less.",
                "Five single-variable steps. The first three cut pure receive from ninety-nine percent of the core to thirty-two: three point one times less.",
                "FACTS §2, §6",
            ),
        ],
    ),
    dict(
        id="S02",
        file="s02_trap",
        title="Act 1 · The Measurement Trap",
        stage=0,
        source="MRV-284 H = 1 vs 2 · MRV-285 full-rate Maglev",
        cues=[
            (
                "Mpps can't show RX savings: a 2nd host core adds nothing (**96.4 → 95.5**), and R0 **95.6** ≈ R4 **94.9 Mpps**. Busy time can: **99.4% → 90.5%**.",
                "Throughput can't show this. A second host core adds nothing, and R zero and R four both run near ninety-five million. Busy time can: ninety-nine percent versus ninety.",
                "FACTS §1",
            ),
            (
                "**Busy %** = share of cpu40's time in sweeps that found packets. Four axes: **pure RX · fixed rate · CPU-saturated · low load**.",
                "So we measure busy time: the share of the core spent on sweeps that found packets. Four axes: pure receive, fixed rate, saturated, and low load.",
                "FACTS §0",
            ),
        ],
    ),
    dict(
        id="S03",
        file="s03_r0",
        title="Act 2 · R0: The 4-Beat Baseline",
        stage=1,
        source="rx-sink · card-synthesized · 4 rings · 3.90 GHz",
        cues=[
            (
                "**R0** (MRV-284's protocol): the card stamps a sequence number into all **4 beats** of each 64 B slot. The host polls, checks all four, then **resets** it.",
                "In R zero, the card stamps a sequence number into all four beats of each slot. The host polls, checks all four, then resets the slot.",
                "FACTS §2",
            ),
            (
                "With the card pushing **177.5 Mpps** into **4 rings**, that takes **99.3%** of cpu40: **21.8 cycles** and **3.2 stores** per packet.",
                "With the card pushing a hundred seventy-seven million packets per second, that takes ninety-nine percent of the core: twenty-two cycles per packet.",
                "FACTS §2",
            ),
        ],
    ),
    dict(
        id="S04",
        file="s04_batch",
        title="Act 2 · R1, R2: Stop Writing, Batch the Index",
        stage=1,
        source="rx-sink · 4 rings · n = 3 medians",
        cues=[
            (
                "**R1**: sequence numbers only grow, so a stale slot never matches again. No reset: stores **3.2 → 0.2** per packet, yet busy stays **99.25%**.",
                "R one drops the reset, since sequence numbers only grow: almost no stores. Yet the core stays ninety-nine percent busy.",
                "FACTS §3",
            ),
            (
                "**R2** (Ensō-style): the card writes up to **64 untouched frames**, `dmb oshst`, then **one 64 B `prod_idx` line**. The host reads one index.",
                "R two, like Enso: the card writes up to sixty-four untouched frames, a store barrier, then one producer index. The host reads it once, and walks the slots.",
                "FACTS §4",
            ),
            (
                "No per-packet poll, check or reset: busy **99.3% → 45.4%**, **21.8 → 10.1 cycles** per packet.",
                "No per-packet poll, check or reset: forty-five percent busy instead of ninety-nine, ten cycles per packet instead of twenty-two.",
                "FACTS §4",
            ),
            (
                "The barrier keeps frames ahead of the index: **0 torn** in **7.83 B** verified R2–R5 packets. Price: **+0.1 µs** at W = 1 (p50 4.45 → 4.55).",
                "The barrier keeps the frames ahead of the index: zero torn in seven point eight billion verified packets, for a tenth of a microsecond of latency.",
                "FACTS §4, §10",
            ),
        ],
    ),
    dict(
        id="S05",
        file="s05_shadow",
        title="Act 2 · The Caveat: A Latency Shadow",
        stage=1,
        source="stage-0 gates (n = 1) · ar = 3 saturated (n = 3)",
        cues=[
            (
                "Why so large? R0 retires only **34.4 instr**/packet (IPC **1.56**). Add **31** of `jhash` or **34** of byte checks: still **21.8 cycles**. It **waits**.",
                "Why so big? R zero retires just thirty-four instructions per packet. Add thirty more, and it still takes twenty-two cycles. It is waiting on L three, not working.",
                "FACTS §5",
            ),
            (
                "With app work on the same core, that wait gets overlapped. R2's real saving: **−11.8 instr**/packet, **+3.9%** (133.95 → 139.18 Mpps).",
                "With real app work on the same core, that wait gets overlapped. Then R two saves twelve instructions per packet: three point nine percent more throughput.",
                "FACTS §5",
            ),
        ],
    ),
    dict(
        id="S06",
        file="s06_rings",
        title="Act 2 · R3: Fewer Rings",
        stage=1,
        source="rx-sink · R2 · card-synthesized / real wire",
        cues=[
            (
                "**R3**: fewer rings to sweep. 8 rings **47.0%** → 4 rings **45.4%** → 1 ring **37.7%** → 1 ring, 1 writer **32.2%**.",
                "R three sweeps fewer rings: from eight rings at forty-seven percent, down to one ring with a single writer, at thirty-two.",
                "FACTS §6",
            ),
            (
                "That is **7.2 cycles = 1.84 ns** per packet at **174.7 Mpps**: about **18.4%** of one core per **100 Mpps**.",
                "That is seven point two cycles, one point eight four nanoseconds per packet: about eighteen percent of a core per hundred million packets per second.",
                "FACTS §6",
            ),
            (
                "On the real **100 GbE** wire (**98.8–99.0 Mpps** from mercury, 4 rings): R2 cuts busy **74.5% → 33.4%**.",
                "And on the real hundred-gig wire, at about ninety-nine million packets per second, R two cuts busy time from seventy-five to thirty-three percent.",
                "FACTS §6",
            ),
        ],
    ),
    dict(
        id="S07",
        file="s07_fixed",
        title="Act 3 · Maglev at Fixed Rates",
        stage=2,
        source="split_4_4 · H = 1 · W = 2048 · Poisson · Cached",
        cues=[
            (
                "Full stateful Maglev, end to end: mercury offers **40 / 60 / 80 Mpps** over 100 GbE, and cpu40 answers every packet.",
                "Now full stateful Maglev, end to end. Mercury offers forty, sixty and eighty million packets per second, and one host core answers every one.",
                "FACTS §7",
            ),
            (
                "**R0 → R4** frees **11.3 / 15.4 / 18.8 points** of the core. At 80 Mpps, free headroom grows **2.66×**: **11.3% → 30.1%**.",
                "R zero to R four frees eleven, fifteen and nineteen points of the core. At eighty million, headroom grows two point six six times, from eleven to thirty percent.",
                "FACTS §7",
            ),
            (
                "Rings matter end to end too: at **40 Mpps**, **8 rings 72.3% → 1 ring 33.6%** of the core (**−38.7 points**, R2).",
                "Rings matter here too: at forty million, going from eight rings to one cuts busy time from seventy-two to thirty-four percent.",
                "FACTS §7",
            ),
        ],
    ),
    dict(
        id="S08",
        file="s08_rss",
        title="Act 3 · R4: Reuse the NIC's Hash",
        stage=2,
        source="split_8_4 · H = 1 · closed loop · CC = 1",
        cues=[
            (
                "The CN106 **NIX** already computes a **32-bit Toeplitz RSS hash** per packet. **R4** ships it in the 4 bytes R2 freed: `[60..64)`.",
                "The card's network unit already computes a thirty-two-bit R S S hash for every packet. R four ships it in the four bytes that R two freed.",
                "FACTS §8",
            ),
            (
                "The flow table finds the bucket by that hash and checks the exact key: hits skip the **21-step `jhash`**. **118.4 → 84.2 instr**/packet.",
                "The host's flow table finds the bucket by that hash and checks the exact key, so every hit skips the software hash: from one eighteen to eighty-four instructions per packet.",
                "FACTS §8",
            ),
            (
                "CPU-bound (+4 hash rounds of app work): **68.87 → 77.18 Mpps**, **+12.1%**, **0** misrouted. SYN flood, nearly all misses: **+5.6%**.",
                "With the core saturated by app work, throughput rises twelve point one percent, with zero misrouted packets. Under a SYN flood, five point six.",
                "FACTS §8, §10",
            ),
        ],
    ),
    dict(
        id="S09",
        file="s09_sleep",
        title="Act 4 · R5: Let the Idle Core Sleep",
        stage=3,
        source="split_1_4 · 1 ring · H = 1 · low load",
        cues=[
            (
                "At **1 Mpps**, spinning cpu40 still retires **19.98 G instr/s**. **R5**: `UMONITOR` the `prod_idx` line, then `UMWAIT` (wake on write) or `TPAUSE` (timed).",
                "At one million packets per second, a spinning core still retires twenty billion instructions per second. R five lets it sleep, with U M wait or T pause.",
                "FACTS §9",
            ),
            (
                "Sapphire Rapids gotcha: `CPU_CLK_UNHALTED` **keeps ticking** while waiting, and `UMWAIT` returns in **~0.16–0.20 µs**. So we count **instructions** and the **SMT sibling**.",
                "A Sapphire Rapids gotcha: the cycle counter keeps ticking while it waits, and U M wait returns within about two hundred nanoseconds. So we count instructions, and the sibling's work.",
                "FACTS §9",
            ),
        ],
    ),
    dict(
        id="S10",
        file="s10_trade",
        title="Act 4 · UMWAIT vs TPAUSE",
        stage=3,
        source="W = 1 closed loop · 1 / 10 Mpps · cpu104 = sibling",
        cues=[
            (
                "**UMWAIT C0.2**: p50 **+0 µs** (mean ≈ **+20 ns**), instructions **÷17.5** at W = 1; sibling cpu104 **86.7% → 92.6%** at 1 Mpps.",
                "U M wait adds no measurable latency, about twenty nanoseconds, cuts instructions seventeen-fold, and lifts the sibling from eighty-seven to ninety-three percent.",
                "FACTS §9",
            ),
            (
                "**TPAUSE C0.2, 1 µs**: **+0.40–0.50 µs**, instructions **÷94.3**; sibling back to **97.9%** at 1 Mpps, **92.5%** at 10 Mpps.",
                "T pause for one microsecond costs about half a microsecond, but cuts instructions ninety-four times, and the sibling gets back ninety-eight percent of its speed.",
                "FACTS §9",
            ),
        ],
    ),
    dict(
        id="S11",
        file="s11_recap",
        title="Recap · Verified, Packet by Packet",
        stage=4,
        source="324 runs · logs/mrv285-2026-11-30",
        cues=[
            (
                "**324 runs**: **27.39 B** packets in the **309** clean ones, **12.37 B** hard-verified; **0** bad, torn, misrouted or lost. PMU **100%** non-multiplexed.",
                "Three hundred twenty-four runs: twenty-seven point four billion packets, twelve point four billion fully verified, with zero bad, torn, misrouted or lost.",
                "FACTS §10",
            ),
            (
                "Pure RX **99.3% → 32.2%** · 80 Mpps headroom **2.66×** · CPU-bound **+12.1%** · sibling back to **97.9%**. Independent audit: **PASS**.",
                "Pure receive: ninety-nine to thirty-two percent. Headroom at eighty million: two point six six times. Saturated: plus twelve percent. Independent audit: pass.",
                "FACTS §2, §6–§10",
            ),
        ],
    ),
]
