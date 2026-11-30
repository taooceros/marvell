import { C, Cue, K, SceneDef, Stage, Stat, appear, countUp, fade, prog, rng, useRealT, useT } from "../lib";
import { HText, LineState, LineTile } from "./rx";

// <cues>
const cues: Cue[] = [
  [0.60, 9.14, "Stock DPDK: **72.3 cycles**, **196 instructions**, **4 cache lines** per packet, and it **writes**: a 128 B CQE wipe plus `rte_mbuf` fields.", "Stock D P D K spends seventy-two cycles and one ninety-six instructions per packet. It touches four cache lines, and dirties them with writes."], // 0
  [9.49, 15.91, "And its pool of **8,191 × 2 KiB+** buffers dwarfs the core's caches: **2.75 L1D misses** per packet.", "And its pool of over eight thousand buffers dwarfs the core's caches: two point seven five L one misses per packet."], // 1
];
const DUR = 17.31; // <dur>
// </cues>

const T = cues.map((c) => c[0]);
const TX0 = 150; // tile column x
const TW = 400;
const POOL = { x: 80, y: 690, cols: 96, rows: 12, cell: 10, gap: 2 }; // 1,152 cells ≈ 8,191 buffers / 7

function Body() {
  const t = useT();
  const r = useRealT();
  const wr = prog(t, T[0] + 4.6, 0.5); // CQE wipe
  const wm = prog(t, T[0] + 5.6, 0.5); // mbuf fields
  const st = (k: number): LineState => (k > 0.5 ? "write" : "read");
  const tiles: { label: string; sub: string; color: string; at: number; state: LineState }[] = [
    { label: "CQE line 0", sub: wr > 0.5 ? "zeroed" : "w0–w7 parse info", color: K.cqe, at: 0.4, state: st(wr) },
    { label: "CQE line 1", sub: wr > 0.5 ? "zeroed" : "w8 length · w9 pointer", color: K.cqe, at: 1.0, state: st(wr) },
    { label: "rte_mbuf", sub: wm > 0.5 ? "fields written" : "128 B struct", color: K.mbuf, at: 1.6, state: st(wm) },
    { label: "payload", sub: "64 B frame", color: K.pay, at: 2.2, state: "read" },
  ];
  const pool = fade(t, T[1] + 0.1);
  const rand = rng(283);
  const cells = POOL.cols * POOL.rows;
  // a few "touched" buffers flicker across the whole pool: cold lines, L1D misses
  const hot = new Set<number>();
  const tick = Math.floor(r * 9);
  const pick = rng(1000 + tick);
  for (let i = 0; i < 14; i++) hot.add(Math.floor(pick() * cells));
  return (
    <>
      <Stage>
        <HText x={TX0} y={150} size={26} color={C.muted} anchor="start" weight={700} opacity={fade(t, 0.3)}>
          per packet, stock DPDK
        </HText>
        {/* 128 B CQE bracket */}
        <g opacity={fade(t, T[0] + 1.0)}>
          <path d={`M${TX0 - 18} 196 L${TX0 - 34} 196 L${TX0 - 34} 396 L${TX0 - 18} 396`} fill="none" stroke={K.cqe} strokeWidth={3} />
          <HText x={TX0 - 48} y={296} size={20} color={K.cqe} anchor="end" weight={800}>
            128 B
          </HText>
          <HText x={TX0 - 48} y={322} size={20} color={K.cqe} anchor="end" weight={800}>
            CQE
          </HText>
        </g>
        {tiles.map((s, i) => (
          <LineTile key={s.label} x={TX0} y={196 + i * 110} w={TW} h={92} label={s.label} sub={s.sub} color={s.color} state={s.state} k={prog(t, T[0] + s.at, 0.45)} />
        ))}
        <HText x={TX0 + TW + 34} y={196 + 1.5 * 110 + 46} size={64} color={C.text} anchor="start" weight={800} opacity={prog(t, T[0] + 2.6, 0.5)}>
          4
        </HText>
        <HText x={TX0 + TW + 34} y={196 + 1.5 * 110 + 100} size={24} color={C.muted} anchor="start" weight={600} opacity={prog(t, T[0] + 2.6, 0.5)}>
          cache lines
        </HText>
        <g opacity={prog(t, T[0] + 4.6, 0.5)}>
          <HText x={1030} y={470} size={30} color={K.write} anchor="start" weight={800}>
            + writes on every packet
          </HText>
          <HText x={1030} y={520} size={26} color={C.text} anchor="start" weight={500} opacity={wr}>
            · wipe the whole 128 B CQE
          </HText>
          <HText x={1030} y={562} size={26} color={C.text} anchor="start" weight={500} opacity={wm}>
            · fill rte_mbuf fields
          </HText>
          <HText x={1030} y={604} size={26} color={C.muted} anchor="start" weight={500} opacity={wm}>
            → clean lines turn dirty
          </HText>
        </g>

        {/* the buffer pool vs the core's caches */}
        <g opacity={pool}>
          <HText x={POOL.x} y={POOL.y - 26} size={24} color={C.text} anchor="start" weight={700}>
            RX buffer pool: 8,191 buffers × 2 KiB+ (over 16 MiB)
          </HText>
          {Array.from({ length: cells }, (_, i) => {
            const cx = POOL.x + (i % POOL.cols) * (POOL.cell + POOL.gap);
            const cy = POOL.y + Math.floor(i / POOL.cols) * (POOL.cell + POOL.gap);
            const on = hot.has(i);
            const shade = rand();
            return (
              <rect key={i} x={cx} y={cy} width={POOL.cell} height={POOL.cell} rx={2} fill={on ? C.red : shade > 0.5 ? "#26324f" : "#1e2842"} opacity={prog(t, T[1] + 0.1 + (i % POOL.cols) * 0.008, 0.3)} />
            );
          })}
          <rect x={1300} y={POOL.y + 34} width={86} height={58} rx={8} fill="#12324a" stroke={K.rx} strokeWidth={3} />
          <HText x={1343} y={POOL.y + 124} size={22} color={K.rx} weight={700}>
            core's caches
          </HText>
        </g>
        <HText x={1700} y={POOL.y + 52} size={64} color={C.red} weight={800} opacity={prog(t, T[1] + 2.2, 0.5)}>
          {countUp(t, T[1] + 2.2, 1.0, 2.75, 2)}
        </HText>
        <HText x={1700} y={POOL.y + 112} size={24} color={C.muted} weight={600} opacity={prog(t, T[1] + 2.2, 0.5)}>
          L1D misses / packet
        </HText>
      </Stage>
      <Stat value={countUp(t, T[0] + 0.8, 1.0, 72.3, 1)} label="cycles / packet" color={C.red} size={66} labelSize={22} style={{ position: "absolute", left: 990, top: 170, width: 280, ...appear(t, T[0] + 0.6) }} />
      <Stat value={countUp(t, T[0] + 1.6, 1.0, 196)} label="instructions / packet" color={C.text} size={66} labelSize={22} style={{ position: "absolute", left: 1290, top: 170, width: 280, ...appear(t, T[0] + 1.4) }} />
      <Stat value="2.0" label="GHz ARM core" color={C.muted} size={66} labelSize={22} style={{ position: "absolute", left: 1590, top: 170, width: 280, ...appear(t, T[0] + 2.2) }} />
    </>
  );
}

export const S03: SceneDef = {
  id: "S03",
  title: "Act 2 · Where 72 Cycles Go",
  stage: 1,
  source: "S0 = stock DPDK · rx-only · ARM64 PMU",
  dur: DUR,
  cues,
  C: Body,
};
