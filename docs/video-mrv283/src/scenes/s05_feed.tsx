import { C, Cue, K, SceneDef, Stage, Stat, appear, clamp01, countUp, ease, fade, lerp, prog, rng, useRealT, useT } from "../lib";
import { CHART, HText, LadderChart } from "./rx";

// <cues>
const cues: Cue[] = [
  [0.60, 7.10, "**S3**: a software pipeline. Prefetch CQEs **8 ahead**, payloads **4 ahead**; check and stamp in registers: **69.5 Mpps**.", "Step three pipelines the loop, prefetching completions eight ahead and payloads four ahead: sixty-nine point five."], // 0
  [7.45, 14.41, "**Compact pool**: 4,095 × 512 B = **2.0 MiB**, one hugepage that stays hot in cache. L1D misses: **2.75 → 0.40**.", "Step four shrinks the pool to two megabytes, one huge page that stays hot in cache. L one misses fall to zero point four."], // 1
  [14.76, 22.74, "**78.0 Mpps** on one core: **25.3 cycles** per packet at **IPC 3.61**. That is **2.86×** stock DPDK.", "One core now receives seventy-eight million packets per second, at twenty-five cycles each: two point eight six times stock D P D K."], // 2
];
const DUR = 24.14; // <dur>
// </cues>

const T = cues.map((c) => c[0]);
const SLOT = 72; // CQE ring slot pitch
const RING_X = 100;
const RING_Y = 236;
const STATIONS: { at: number; label: string; color: string }[] = [
  { at: 1, label: "work on i", color: C.yellow },
  { at: 5, label: "payload i+4", color: K.pay },
  { at: 9, label: "CQE i+8", color: K.cqe },
];
const CHAIN = ["payload", "4 × LDP", "check + stamp seq", "4 × STP → PEM0 WC"];
const CHAIN_W = [130, 130, 220, 270];
const POOL = { x: 90, y: 650, cols: 60, rows: 12, cell: 10, gap: 2 }; // 720 cells ≈ 17 MiB
const SMALL = { cols: 12, rows: 7, x: 620 }; // 84 cells ≈ 2.0 MiB at the same scale

function Body() {
  const t = useT();
  const r = useRealT();
  const pipe = fade(t, T[0] + 0.2, T[2]);
  const shrink = prog(t, T[1] + 0.6, 1.6);
  // the ring ticks under fixed stations: packet i is worked on while i+4 / i+8 prefetches are in flight;
  // each tick rests aligned for 60% of the period, then slides one slot
  const pos = r * 1.6;
  const base = Math.floor(pos);
  const frac = ease(clamp01((pos - base - 0.6) / 0.4));
  const show = [1, 1, 1, 1, prog(t, T[0] + 4.4, 1.0), prog(t, T[1] + 3.0, 1.2)];
  const hi = t >= T[1] + 3.0 ? 5 : t >= T[0] + 4.4 ? 4 : 3;
  const rand = rng(283);
  const cells = POOL.cols * POOL.rows;
  const l1d = t < T[1] ? countUp(t, T[0] + 4.0, 0.8, 0.71, 2, 1.94) : countUp(t, T[1] + 3.0, 1.0, 0.4, 2, 0.71);
  const ringEnd = RING_X + 11 * SLOT;
  return (
    <>
      <Stage>
        {/* S3: software pipeline over the CQE ring */}
        <g opacity={pipe}>
          <HText x={RING_X} y={160} size={26} color={C.muted} anchor="start" weight={700}>
            S3: one pass over the CQE ring
          </HText>
          {Array.from({ length: 13 }, (_, j) => {
            const x = RING_X + (j - frac) * SLOT;
            const vis = Math.max(0, Math.min(1, (x - RING_X + SLOT) / SLOT, (ringEnd - x) / SLOT));
            return (
              <g key={base + j} opacity={vis}>
                <rect x={x} y={RING_Y} width={SLOT - 10} height={58} rx={8} fill="#121a30" stroke={C.dim} strokeWidth={2} />
                <text x={x + (SLOT - 10) / 2} y={RING_Y + 30} fontSize={17} fontWeight={700} fill={C.muted} textAnchor="middle" dominantBaseline="central" fontFamily="JetBrains Mono">
                  {base + j}
                </text>
              </g>
            );
          })}
          {STATIONS.map((s) => {
            const x = RING_X + s.at * SLOT;
            return (
              <g key={s.label}>
                <rect x={x - 6} y={RING_Y - 6} width={SLOT + 2} height={70} rx={11} fill="none" stroke={s.color} strokeWidth={4} />
                <HText x={x + (SLOT - 10) / 2} y={RING_Y + 96} size={22} color={s.color} weight={800}>
                  {s.label}
                </HText>
              </g>
            );
          })}
          <path d={`M${RING_X + 5 * SLOT + 31} ${RING_Y - 10} Q ${RING_X + 3 * SLOT + 31} ${RING_Y - 56} ${RING_X + 1 * SLOT + 31} ${RING_Y - 10}`} fill="none" stroke={K.pay} strokeWidth={3} strokeDasharray="8 6" />
          <path d={`M${RING_X + 9 * SLOT + 31} ${RING_Y - 10} Q ${RING_X + 5 * SLOT + 31} ${RING_Y - 84} ${RING_X + 1 * SLOT + 31} ${RING_Y - 10}`} fill="none" stroke={K.cqe} strokeWidth={3} strokeDasharray="8 6" />
          {/* register-only copy */}
          {CHAIN.map((s, i) => {
            const x = RING_X + CHAIN_W.slice(0, i).reduce((a, b) => a + b + 26, 0);
            return (
              <g key={s} opacity={prog(t, T[0] + 1.6 + i * 0.4, 0.4)}>
                <rect x={x} y={404} width={CHAIN_W[i]} height={60} rx={10} fill="#121a30" stroke={i === 3 ? K.wc : C.line} strokeWidth={2.5} />
                <text x={x + CHAIN_W[i] / 2} y={435} fontSize={21} fontWeight={700} fill={i === 3 ? K.wc : C.text} textAnchor="middle" dominantBaseline="central" fontFamily="Inter">
                  {s}
                </text>
                {i > 0 && <polygon points={`${x - 20},428 ${x - 8},434 ${x - 20},440`} fill={C.muted} />}
              </g>
            );
          })}
          <HText x={RING_X} y={500} size={21} color={C.muted} anchor="start" weight={500} opacity={prog(t, T[0] + 3.0, 0.4)}>
            the 64 B frame stays in 8 registers: no stack copy, no extra loads
          </HText>
          <HText x={RING_X} y={556} size={26} color={C.text} anchor="start" weight={700} opacity={prog(t, T[0] + 4.4, 0.4)}>
            backend stalls: 15.5 → 8.6 cycles / packet
          </HText>
        </g>

        {/* compact pool: 8,191 × 2 KiB+ -> 4,095 × 512 B = 2.0 MiB */}
        <g opacity={fade(t, T[1] + 0.1)}>
          <HText x={POOL.x} y={POOL.y - 30} size={24} color={C.text} anchor="start" weight={700} opacity={1 - shrink}>
            pool: 8,191 × 2 KiB+ buffers
          </HText>
          <HText x={POOL.x} y={POOL.y - 30} size={24} color={C.yellow} anchor="start" weight={800} opacity={shrink}>
            pool: 4,095 × 512 B = 2.0 MiB, one hugepage
          </HText>
          {Array.from({ length: cells }, (_, i) => {
            const c = i % POOL.cols;
            const row = Math.floor(i / POOL.cols);
            const keep = c < SMALL.cols && row < SMALL.rows;
            const xa = POOL.x + c * (POOL.cell + POOL.gap);
            const y = POOL.y + row * (POOL.cell + POOL.gap);
            const x = keep ? lerp(xa, SMALL.x + c * (POOL.cell + POOL.gap), shrink) : xa;
            const shade = rand();
            return (
              <rect key={i} x={x} y={y} width={POOL.cell} height={POOL.cell} rx={2} fill={keep && shrink > 0.5 ? C.yellow : shade > 0.5 ? "#26324f" : "#1e2842"} opacity={keep ? 1 : 1 - shrink} />
            );
          })}
          <rect x={SMALL.x - 16} y={POOL.y - 14} width={SMALL.cols * 12 + 22} height={SMALL.rows * 12 + 22} rx={10} fill="none" stroke={K.rx} strokeWidth={3} opacity={shrink} />
          <HText x={SMALL.x - 16 + (SMALL.cols * 12 + 22) / 2} y={POOL.y + SMALL.rows * 12 + 36} size={22} color={K.rx} weight={700} opacity={shrink}>
            hot in cache
          </HText>
        </g>
        <g opacity={fade(t, T[0] + 4.4)}>
          <HText x={900} y={POOL.y + 22} size={58} color={t < T[1] + 3.0 ? C.text : C.green} weight={800}>
            {l1d}
          </HText>
          <HText x={900} y={POOL.y + 76} size={22} color={C.muted} weight={600}>
            L1D misses / pkt
          </HText>
        </g>

        <LadderChart {...CHART} show={show} hi={hi} tx={0.55 + 0.45 * prog(t, T[0] + 4.4, 0.5)} host={0.55 + 0.45 * prog(t, T[1] + 3.0, 0.5)} cyc={prog(t, T[2] + 1.8, 0.6)} />
      </Stage>
      <Stat value="78.0" label="Mpps on one RX core" color={C.yellow} size={64} labelSize={22} style={{ position: "absolute", left: 90, top: 150, width: 400, ...appear(t, T[2] + 0.2) }} />
      <Stat value={countUp(t, T[2] + 1.8, 1.0, 25.3, 1, 72.3)} label="cycles / packet (was 72.3)" color={C.red} size={64} labelSize={22} style={{ position: "absolute", left: 520, top: 150, width: 400, ...appear(t, T[2] + 1.6) }} />
      <Stat value="3.61" label="instructions per cycle" color={C.cyan} size={64} labelSize={22} style={{ position: "absolute", left: 90, top: 352, width: 400, ...appear(t, T[2] + 3.2) }} />
      <Stat value="2.86×" label="vs stock DPDK (27.3)" color={C.yellow} size={64} labelSize={22} style={{ position: "absolute", left: 520, top: 352, width: 400, ...appear(t, T[2] + 4.6) }} />
    </>
  );
}

export const S05: SceneDef = {
  id: "S05",
  title: "Act 2 · Feed the Core (S3, Compact)",
  stage: 1,
  source: "rx-only · ARM64 PMU · n = 3 medians",
  dur: DUR,
  cues,
  C: Body,
};
