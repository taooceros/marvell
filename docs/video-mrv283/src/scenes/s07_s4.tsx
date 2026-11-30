import { C, Cue, K, SceneDef, Stage, fade, prog, lerp, ease, clamp01, useT } from "../lib";
import { CoreBox, HText, Tag } from "./rx";

// <cues>
const cues: Cue[] = [
  [0.60, 8.62, "**S4** spreads one queue over cores: a **dispatcher** reads CQEs, numbers packets, deals **13-packet batches** to **3 workers**.", "S four spreads one queue over cores: a dispatcher reads completions, numbers the packets, and deals batches of thirteen to three workers."], // 0
  [8.97, 16.23, "Each worker writes into **pre-assigned host slots** `rx_zone[seq]`: order is fixed by **address**, not by timing.", "Each worker writes its packets into pre-assigned host slots, by sequence number. Order is fixed by address, not by timing."], // 1
  [16.58, 23.50, "**68.91 Mpps**: **99.3%** of the one-TX-core ceiling (**69.43**), with **zero** packets out of order.", "The result: sixty-eight point nine one. Ninety-nine point three percent of the one transmit core ceiling, with zero reordering."], // 2
  [23.85, 30.81, "Workers idle at **~34%**: the single TX core is now the ceiling. The hand-off adds **+300 ns** when idle.", "Workers idle at about a third, so the transmit core is now the ceiling. The hand-off costs three hundred nanoseconds when idle."], // 3
];
const DUR = 32.21; // <dur>
// </cues>

const T = cues.map((c) => c[0]);
const R0 = { x: 370, y: 420 };
const WK = [250, 420, 590].map((y, i) => ({ x: 760, y, color: [C.green, C.yellow, C.pink][i] }));
const GRID = { x: 1120, y: 172, slot: 48, gap: 6, rows: 6, per: 13 };
// Schematic pipeline timing (script seconds): batch b leaves R0 at B0 + P·b; worker b % 3 starts writing
// after a worker-specific delay, so batches can finish out of time order. The host still reads by address.
const B0 = T[0] + 1.4;
const P = 0.9; // dispatch period
const FLY = 0.55; // R0 -> worker
const DELAY = [1.15, 0.2, 0.55]; // worker-specific start delay
const FILL = 0.9; // time to write 13 slots
const DH = 0.06; // host read pitch per slot
const NB = 40; // batches simulated (covers the scene)

const fillAt = (b: number, j: number) => B0 + P * b + FLY + DELAY[b % 3] + (FILL * j) / GRID.per;

/** Host read time of every slot: strictly in sequence order, never before the slot is written. */
const READ: number[] = (() => {
  const h: number[] = [];
  let prev = -1e9;
  for (let b = 0; b < NB; b++) {
    for (let j = 0; j < GRID.per; j++) {
      prev = Math.max(fillAt(b, j) + 0.05, prev + DH);
      h.push(prev);
    }
  }
  return h;
})();

function Body() {
  const t = useT();
  const busy = prog(t, T[3] + 0.4, 0.5);
  const result = fade(t, T[2] + 0.2);
  const slotX = (j: number) => GRID.x + j * (GRID.slot + GRID.gap);
  const rowY = (r: number) => GRID.y + r * (GRID.slot + 14);
  let readIdx = -1;
  for (let i = 0; i < READ.length && READ[i] <= t; i++) readIdx = i;
  return (
    <Stage>
      {/* RQ0 -> dispatcher */}
      <g opacity={fade(t, 0.2)}>
        <rect x={80} y={330} width={120} height={180} rx={14} fill="#0f1730" stroke={K.card} strokeWidth={3} />
        <HText x={140} y={400} size={28} color={C.text} weight={800} halo="#0f1730">
          RQ0
        </HText>
        <HText x={140} y={440} size={20} color={C.muted} weight={600} halo="#0f1730">
          1 flow
        </HText>
        <line x1={200} y1={R0.y} x2={250} y2={R0.y} stroke={C.muted} strokeWidth={4} />
        <polygon points={`250,${R0.y - 9} 264,${R0.y} 250,${R0.y + 9}`} fill={C.muted} />
      </g>
      <CoreBox x={R0.x} y={R0.y} w={210} h={120} label="R0" sub="dispatcher" color={K.rx} opacity={fade(t, 0.4)} size={34} />
      {WK.map((w, i) => (
        <g key={i}>
          <line x1={R0.x + 105} y1={R0.y} x2={w.x - 105} y2={w.y} stroke={C.line} strokeWidth={3} opacity={fade(t, 1.0 + 0.3 * i)} />
          <line x1={w.x + 105} y1={w.y} x2={GRID.x - 90} y2={w.y} stroke={w.color} strokeWidth={3} strokeDasharray="8 7" opacity={0.7 * fade(t, T[1] + 0.2)} />
          <CoreBox x={w.x} y={w.y} w={210} h={100} label={`R${i + 1}`} sub="worker · own WC" color={w.color} opacity={fade(t, 1.0 + 0.3 * i)} size={30} subSize={19} />
        </g>
      ))}

      {/* batches in flight: R0 -> worker */}
      {Array.from({ length: NB }, (_, b) => {
        const k = clamp01((t - (B0 + P * b)) / FLY);
        if (k <= 0 || k >= 1) return null;
        const w = WK[b % 3];
        const x = lerp(R0.x + 170, w.x - 170, ease(k));
        const y = lerp(R0.y, w.y, ease(k));
        return (
          <g key={b}>
            <rect x={x - 58} y={y - 19} width={116} height={38} rx={10} fill={w.color} />
            <text x={x} y={y + 1} fontSize={19} fontWeight={800} fill={C.bg} textAnchor="middle" dominantBaseline="central" fontFamily="Inter">
              {`${13 * b + 1}–${13 * b + 13}`}
            </text>
          </g>
        );
      })}

      {/* host rx_zone ring: slot index = sequence number */}
      <g opacity={fade(t, T[0] + 0.8)}>
        <HText x={GRID.x} y={GRID.y - 30} size={24} color={C.text} anchor="start" weight={800}>
          host rx_zone[seq]
        </HText>
        {Array.from({ length: GRID.rows }, (_, r) => {
          // ring row r shows the newest batch b ≡ r (mod rows) that has started writing
          let b = r;
          while (b + GRID.rows < NB && fillAt(b + GRID.rows, 0) <= t) b += GRID.rows;
          const w = WK[b % 3];
          return (
            <g key={r}>
              <HText x={GRID.x - 14} y={rowY(r) + GRID.slot / 2} size={19} color={C.muted} anchor="end" weight={600} mono>
                {`${13 * b + 1}–${13 * b + 13}`}
              </HText>
              {Array.from({ length: GRID.per }, (_, j) => {
                const filled = fillAt(b, j) <= t;
                const read = READ[b * GRID.per + j] <= t;
                return (
                  <g key={j}>
                    <rect x={slotX(j)} y={rowY(r)} width={GRID.slot} height={GRID.slot} rx={7} fill="#121a30" stroke={C.line} strokeWidth={2} />
                    {filled && <rect x={slotX(j)} y={rowY(r)} width={GRID.slot} height={GRID.slot} rx={7} fill={w.color} opacity={read ? 0.3 : 1} stroke={read ? K.host : w.color} strokeWidth={2.5} />}
                  </g>
                );
              })}
            </g>
          );
        })}
        {readIdx >= 0 && (
          <rect x={slotX(readIdx % GRID.per) - 5} y={rowY(Math.floor(readIdx / GRID.per) % GRID.rows) - 5} width={GRID.slot + 10} height={GRID.slot + 10} rx={10} fill="none" stroke="#fff" strokeWidth={4} />
        )}
        <g opacity={fade(t, T[1] + 1.0)}>
          <rect x={GRID.x} y={566} width={22} height={22} rx={5} fill={C.yellow} />
          <HText x={GRID.x + 34} y={577} size={20} color={C.muted} anchor="start" weight={600}>
            written by a worker
          </HText>
          <rect x={GRID.x + 270} y={566} width={22} height={22} rx={5} fill={C.yellow} opacity={0.3} stroke={K.host} strokeWidth={2.5} />
          <HText x={GRID.x + 304} y={577} size={20} color={C.muted} anchor="start" weight={600}>
            read by the host, in order
          </HText>
        </g>
      </g>
      <CoreBox x={1290} y={680} w={250} h={84} label="host core" sub="reads seq 1, 2, 3, …" color={K.host} opacity={fade(t, T[1] + 1.0)} size={26} subSize={19} />
      <g opacity={fade(t, T[1] + 1.4)}>
        <line x1={1415} y1={680} x2={1540} y2={680} stroke={C.muted} strokeWidth={4} />
        <polygon points="1540,671 1554,680 1540,689" fill={C.muted} />
      </g>
      <CoreBox x={1670} y={680} w={210} h={84} label="TX core" sub="1 ARM core" color={K.tx} opacity={fade(t, T[1] + 1.4)} size={26} subSize={19} />

      {/* cue 2: result vs the one-TX-core ceiling */}
      <g opacity={result}>
        <HText x={100} y={760} size={76} color={C.yellow} anchor="start" weight={800}>
          68.91 Mpps
        </HText>
        <rect x={100} y={818} width={760} height={30} rx={15} fill="#121a30" stroke={C.line} strokeWidth={2} />
        <rect x={100} y={818} width={760 * 0.993 * prog(t, T[2] + 0.8, 1.2)} height={30} rx={15} fill={C.yellow} />
        <line x1={860} y1={806} x2={860} y2={860} stroke={K.tx} strokeWidth={4} />
        <HText x={880} y={833} size={22} color={K.tx} anchor="start" weight={800}>
          1 TX core 69.43
        </HText>
        <Tag x={640} y={760} text="99.3%" color={C.yellow} size={30} solid opacity={prog(t, T[2] + 2.0, 0.4)} />
        <Tag x={1290} y={800} text="0 out of order · 1.13 B packets" color={C.green} size={24} opacity={prog(t, T[2] + 3.4, 0.4) * (1 - busy)} />
      </g>

      {/* cue 3: who is busy now */}
      <g opacity={busy}>
        <Tag x={R0.x} y={R0.y + 92} text="82% busy" color={K.rx} size={21} />
        {WK.map((w, i) => (
          <Tag key={i} x={w.x} y={w.y + 82} text="~34% busy" color={w.color} size={21} />
        ))}
        <Tag x={1670} y={754} text="85% busy" color={K.tx} size={21} />
        <Tag x={1440} y={824} text="+300 ns idle latency · W = 1 p50: 4.45 → 4.75 µs" color={C.red} size={21} />
      </g>
    </Stage>
  );
}

export const S07: SceneDef = {
  id: "S07",
  title: "Act 3 · S4: In Order, Across Cores",
  stage: 2,
  source: "split_1d3w_1 · H = 1 · W = 1024 · ooo = 0",
  dur: DUR,
  cues,
  C: Body,
};
