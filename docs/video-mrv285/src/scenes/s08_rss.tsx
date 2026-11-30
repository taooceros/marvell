import { Arrow, C, Cue, Edge, FONT, K, MONO, SceneDef, STEP, Stage, along, clamp01, fade, lerp, pop, prog, rng, useRealT, useT, type Pt } from "../lib";
import { BarChart, ByteRuler, CoreBox, HBar, HText, Slot64, Tag, mix, type BarDef } from "./hrx";

// <cues>
const cues: Cue[] = [
  [0.60, 8.20, "The CN106 **NIX** already computes a **32-bit Toeplitz RSS hash** per packet. **R4** ships it in the 4 bytes R2 freed: `[60..64)`.", "The card's network unit already computes a thirty-two-bit R S S hash for every packet. R four ships it in the four bytes that R two freed."], // 0
  [8.55, 17.71, "The flow table finds the bucket by that hash and checks the exact key: hits skip the **21-step `jhash`**. **118.4 → 84.2 instr**/packet.", "The host's flow table finds the bucket by that hash and checks the exact key, so every hit skips the software hash: from one eighteen to eighty-four instructions per packet."], // 1
  [18.06, 26.94, "CPU-bound (+4 hash rounds of app work): **68.87 → 77.18 Mpps**, **+12.1%**, **0** misrouted. SYN flood, nearly all misses: **+5.6%**.", "With the core saturated by app work, throughput rises twelve point one percent, with zero misrouted packets. Under a SYN flood, five point six."], // 2
];
const DUR = 28.34; // <dur>
// </cues>

const T = cues.map((c) => c[0]);

// ---------------------------------------------------------------- layout (frame px)
const OY0 = 140; // the CN106 row sits this much lower in cue 0 and moves up when the host appears (cue 1)
const CARD = { x: 60, y: 140, w: 1800, h: 190 };
const ROW = 250; // pipeline centre y from cue 1 on
const TUP = { x: 110, w: 210, h: 84 }; // 5-tuple chip
const NIX = { x: 420, w: 400, h: 124 };
const CQE = { x: 910, w: 380, h: 84 };
const HF = { x: 924, w: 186 }; // the CQE's hash field
const RXC = { cx: 1520, w: 270, h: 100 }; // card RX core
const SL0 = { x: 164, y: 580, w: 1400, h: 120 }; // cue-0 slot: bytes [60..64) sit right under the RX core
const SL1 = { x: 100, y: 410, w: 800, h: 64 }; // cue-1 slot in host rx_zone
const HOST = { x: 60, y: 360, w: 1800, h: 516 };
const JH = { x: 100, y: 548, w: 470, h: 66 }; // software jhash box
const GRID = { x: 1000, y: 590, cols: 32, rows: 8, p: 26, c: 22 }; // 256 buckets
const PICK = 8; // bucket (row 0) picked by the hash
const ZB = { x: 1240, y: 388, w: 590, h: 172 }; // zoomed bucket: 4 ways
const MATCH = 2; // way holding the flow's key
const INSTR = [
  { label: "R0", value: 118.4, text: "118.4", color: STEP[0] },
  { label: "R2", value: 105.5, text: "105.5", color: STEP[2] },
  { label: "R4", value: 84.2, text: "84.2", color: STEP[4] },
];
const PA = { x: 90, y: 410, w: 850, h: 456 }; // cue-2 panels
const PB = { x: 980, y: 410, w: 850, h: 456 };
const BARS_A: BarDef[] = [
  { label: "R0", value: 68.87, text: "68.87", color: STEP[0] },
  { label: "R1", value: 68.84, text: "68.84", color: STEP[1] },
  { label: "R2", value: 70.4, text: "70.40", color: STEP[2] },
  { label: "R4", value: 77.18, text: "77.18", color: STEP[4] },
];
const BARS_B: BarDef[] = [
  { label: "R0", value: 67.96, text: "67.96", color: STEP[0] },
  { label: "R2", value: 71.17, text: "71.17", color: STEP[2] },
  { label: "R4", value: 71.75, text: "71.75", color: STEP[4] },
];

/** Yellow "hash" token riding a polyline while 0 < k < 1 (gone on arrival). */
function HashToken({ pts, k }: { pts: Pt[]; k: number }) {
  if (k <= 0 || k >= 1) return null;
  const [x, y] = along(pts, k);
  return (
    <g>
      <rect x={x - 48} y={y - 22} width={96} height={44} rx={22} fill={K.hash} opacity={0.3} filter="url(#softglow)" />
      <rect x={x - 38} y={y - 16} width={76} height={32} rx={16} fill={K.hash} />
      <text x={x} y={y + 1} fontSize={22} fontWeight={800} fill={C.bg} textAnchor="middle" dominantBaseline="central" fontFamily={MONO}>
        hash
      </text>
    </g>
  );
}

type Box = { x: number; y: number; w: number; h: number };
/** Cue-2 result panel: title, flow-table hit-rate gauge (green = hits, red = misses), Mpps bars. */
function Panel(props: { p: Box; title: string; sub: string; subColor: string; hit: number; hitK: number; bars: BarDef[]; show: number[]; hi: number; k: number }) {
  const { p, k } = props;
  if (k <= 0) return null;
  return (
    <g opacity={k}>
      <rect x={p.x} y={p.y} width={p.w} height={p.h} rx={18} fill={C.panel} stroke={C.line} strokeWidth={2} />
      <HText x={p.x + 28} y={p.y + 38} size={28} anchor="start" weight={800} halo={C.panel}>
        {props.title}
      </HText>
      <HText x={p.x + 28} y={p.y + 80} size={22} anchor="start" color={props.subColor} weight={600} halo={C.panel}>
        {props.sub}
      </HText>
      <rect x={p.x + 250} y={p.y + 73} width={160} height={14} rx={7} fill={K.bad} opacity={0.45 * props.hitK} />
      {props.hitK > 0 && <rect x={p.x + 250} y={p.y + 73} width={Math.max(3, 160 * props.hit * props.hitK)} height={14} rx={7} fill={K.free} />}
      <HText x={p.x + 28} y={p.y + 142} size={22} color={C.muted} anchor="start" weight={600} halo={C.panel}>
        Mpps
      </HText>
      <BarChart x0={p.x + 70} x1={p.x + p.w - 40} y0={p.y + 390} y1={p.y + 170} max={80} bars={props.bars} show={props.show} hi={props.hi} barW={110} valueSize={30} labelSize={24} />
    </g>
  );
}

function Body() {
  const t = useT();
  const r = useRealT();

  // ---- CN106 row: centred in cue 0, moves up when the host appears (cue 1)
  const up = prog(t, T[1], 0.7);
  const oy = lerp(OY0, 0, up);
  const y = ROW + oy;
  const y0 = ROW + OY0; // the hero packet runs while the row is still low (cue 0)
  const tupK = prog(t, T[0] + 0.9, 0.6);
  const hashing = fade(t, T[0] + 1.4, T[0] + 2.2, 0.3);
  const toCqe = prog(t, T[0] + 2.3, 0.6);
  const field = prog(t, T[0] + 2.85, 0.3);
  const toCore = prog(t, T[0] + 3.6, 0.5);
  const toSlot = prog(t, T[0] + 4.3, 0.7);
  const tail = prog(t, T[0] + 5.0, 0.3);
  const bitsOn = prog(t, T[0] + 1.5, 0.3);
  const rnd = rng(Math.floor(r * (hashing > 0.05 ? 16 : 2.5)) * 7919 + 13); // NIX output bits: a new hash per packet
  const bits = Array.from({ length: 32 }, () => rnd() < 0.5);

  // ---- the slot crosses into host memory (cue 1); everything under the card makes way for the panels (cue 2)
  const m1 = prog(t, T[1], 0.9);
  const sl = { x: lerp(SL0.x, SL1.x, m1), y: lerp(SL0.y, SL1.y, m1), w: lerp(SL0.w, SL1.w, m1), h: lerp(SL0.h, SL1.h, m1) };
  const out2 = 1 - prog(t, T[2], 0.5);

  // ---- host lookup (cue 1): hash -> bucket -> exact key compare -> hit, jhash skipped
  const cell = { x: GRID.x + PICK * GRID.p + (GRID.p - GRID.c) / 2, y: GRID.y + (GRID.p - GRID.c) / 2 };
  const hashPath: Pt[] = [
    [SL1.x + SL1.w + 10, SL1.y + SL1.h / 2],
    [cell.x - 4, cell.y + GRID.c / 2],
  ];
  const gridK = prog(t, T[1] + 0.6, 0.5);
  const pickK = prog(t, T[1] + 2.2, 0.3);
  const zk = prog(t, T[1] + 2.6, 0.6);
  const zr = { x: lerp(cell.x, ZB.x, zk), y: lerp(cell.y, ZB.y, zk), w: lerp(GRID.c, ZB.w, zk), h: lerp(GRID.c, ZB.h, zk) };
  const scan = [3.5, 3.9, 4.3].map((d) => T[1] + d); // compare way 0, 1, 2
  const hitK = prog(t, T[1] + 4.5, 0.3);
  const strike = prog(t, T[1] + 5.0, 0.5);
  const amb = r > T[1] + 5.2 ? ((r - T[1] - 5.2) % 1.4) / 0.55 : -1; // later lookups: one hash dot every 1.4 s
  const flash = amb > 1 ? clamp01((1.6 - amb) / 0.6) : 0;
  const barK = INSTR.map((_, j) => prog(t, T[1] + 6.2 + 0.4 * j, 0.6));
  const drop = pop(t, T[1] + 7.8, 0.5);

  // ---- CPU-bound throughput (cue 2)
  const tagA = pop(t, T[2] + 3.0, 0.5);
  const tagB = pop(t, T[2] + 7.2, 0.5);

  return (
    <Stage>
      <g fontFamily={FONT}>
        {/* CN106: NIX hashes the 5-tuple into the CQE; the RX core packs it into the slot */}
        <g opacity={prog(t, T[0], 0.6)}>
          <rect x={CARD.x} y={CARD.y + oy} width={CARD.w} height={CARD.h} rx={20} fill="#0d1b24" stroke={K.card} strokeWidth={3} />
          <text x={CARD.x + 24} y={CARD.y + oy + 28} fontSize={26} fontWeight={800} fill={K.card} dominantBaseline="central">
            CN106 DPU
          </text>

          <rect x={TUP.x} y={y - TUP.h / 2} width={TUP.w} height={TUP.h} rx={12} fill="#101831" stroke={K.slot} strokeWidth={2.5} />
          {[1, 2, 3, 4].map((i) => (
            <line key={i} x1={TUP.x + (TUP.w * i) / 5} y1={y - TUP.h / 2 + 8} x2={TUP.x + (TUP.w * i) / 5} y2={y + TUP.h / 2 - 8} stroke={K.slot} strokeWidth={1.5} opacity={0.35} />
          ))}
          <HText x={TUP.x + TUP.w / 2} y={y} size={26} mono halo="#101831">
            5-tuple
          </HText>
          <Arrow x1={TUP.x + TUP.w + 8} y1={y} x2={NIX.x - 8} y2={y} color={C.muted} w={4} />

          {hashing > 0 && <rect x={NIX.x - 10} y={y - NIX.h / 2 - 10} width={NIX.w + 20} height={NIX.h + 20} rx={24} fill={K.hash} opacity={0.32 * hashing} filter="url(#softglow)" />}
          <rect x={NIX.x} y={y - NIX.h / 2} width={NIX.w} height={NIX.h} rx={16} fill="#0e1f2a" stroke={K.card} strokeWidth={3} />
          <text x={NIX.x + NIX.w / 2} y={y - 34} fontSize={34} fontWeight={800} fill={C.text} textAnchor="middle" dominantBaseline="central">
            NIX
          </text>
          <text x={NIX.x + NIX.w / 2} y={y + 6} fontSize={24} fontWeight={600} fill={K.hash} textAnchor="middle" dominantBaseline="central">
            RSS · 32-bit Toeplitz
          </text>
          {bits.map((b, i) => (
            <rect key={i} x={NIX.x + 41 + i * 10} y={y + 34} width={8} height={12} rx={2} fill={b && bitsOn > 0 ? K.hash : C.line} opacity={b && bitsOn > 0 ? 0.35 + 0.65 * bitsOn : 0.9} />
          ))}
          <Arrow x1={NIX.x + NIX.w + 8} y1={y} x2={CQE.x - 8} y2={y} color={C.muted} w={4} />

          <rect x={CQE.x} y={y - CQE.h / 2} width={CQE.w} height={CQE.h} rx={12} fill="#101831" stroke={K.card} strokeWidth={2.5} />
          <rect x={HF.x} y={y - 28} width={HF.w} height={56} rx={8} fill={K.hash} fillOpacity={field} stroke={K.hash} strokeWidth={2.5} strokeDasharray={field < 1 ? "6 5" : undefined} />
          <text x={HF.x + HF.w / 2} y={y + 1} fontSize={22} fontWeight={800} fill={mix(K.hash, C.bg, field)} textAnchor="middle" dominantBaseline="central" fontFamily={MONO}>
            hash
          </text>
          <text x={(HF.x + HF.w + CQE.x + CQE.w) / 2} y={y + 1} fontSize={28} fontWeight={800} fill={C.text} textAnchor="middle" dominantBaseline="central" fontFamily={MONO}>
            CQE
          </text>
          <Arrow x1={CQE.x + CQE.w + 8} y1={y} x2={RXC.cx - RXC.w / 2 - 10} y2={y} color={C.muted} w={4} />
          <CoreBox x={RXC.cx} y={y} w={RXC.w} h={RXC.h} label="RX core" sub="ARM" color={K.card} glow={fade(t, T[0] + 4.0, T[0] + 4.6, 0.25)} />
          <Arrow x1={RXC.cx} y1={y + RXC.h / 2 + 14} x2={RXC.cx} y2={SL0.y - 10} color={K.card} w={4} opacity={1 - up} />

          {/* hero packet (cue 0) */}
          {tupK > 0 && tupK < 1 && <rect x={lerp(TUP.x + TUP.w, NIX.x, tupK) - 11} y={y0 - 11} width={22} height={22} rx={5} fill={K.slot} />}
          <HashToken pts={[[NIX.x + NIX.w, y0], [HF.x + HF.w / 2, y0]]} k={toCqe} />
          <HashToken pts={[[CQE.x + CQE.w, y0], [RXC.cx - RXC.w / 2, y0]]} k={toCore} />
          <HashToken pts={[[RXC.cx, y0 + RXC.h / 2 + 10], [RXC.cx, SL0.y + SL0.h / 2]]} k={toSlot} />
        </g>

        {/* saturn: the slot lands in rx_zone and cpu40 looks the flow up */}
        <g opacity={prog(t, T[1] + 0.55, 0.5)}>
          <rect x={HOST.x} y={HOST.y} width={HOST.w} height={HOST.h} rx={20} fill="#0f1730" fillOpacity={0.55} stroke={K.host} strokeWidth={3} />
          <text x={HOST.x + 24} y={HOST.y + 26} fontSize={22} fontWeight={800} fill={K.host} dominantBaseline="central" fontFamily={MONO}>
            saturn · cpu40
          </text>
        </g>

        {/* the 64 B slot: frame bytes [0..60), R4's hash in [60..64) */}
        <g opacity={prog(t, T[0] + 0.4, 0.5) * out2}>
          {tail > 0 && (
            <rect x={sl.x + (sl.w * 60) / 64 - 12} y={sl.y - 12} width={(sl.w * 4) / 64 + 24} height={sl.h + 24} rx={14} fill={K.hash} opacity={0.45 * fade(t, T[0] + 5.0, T[0] + 5.8, 0.3)} filter="url(#softglow)" />
          )}
          <Slot64 x={sl.x} y={sl.y} w={sl.w} h={sl.h} tail={tail >= 1 ? "hash" : "free"} label="frame" ticks={0.5} />
          {tail > 0 && tail < 1 && <rect x={sl.x + (sl.w * 60) / 64} y={sl.y + 3} width={(sl.w * 4) / 64 - 2} height={sl.h - 6} rx={3} fill={K.hash} opacity={tail} />}
          <ByteRuler x={sl.x} y={sl.y + sl.h + 24} w={sl.w} marks={[0, 60, 64]} size={lerp(24, 22, m1)} />
        </g>
        <HText x={SL0.x + SL0.w + 26} y={SL0.y + SL0.h / 2} size={26} color={K.r2} anchor="start" weight={700} opacity={fade(t, T[0] + 3.3, T[1])}>
          freed by R2
        </HText>

        <g opacity={out2}>
          {/* software jhash: struck out for hits */}
          <g opacity={prog(t, T[1] + 1.0, 0.5) * (1 - 0.45 * strike)}>
            <rect x={JH.x} y={JH.y} width={JH.w} height={JH.h} rx={12} fill="#161c30" stroke={C.muted} strokeWidth={2.5} />
            <text x={JH.x + JH.w / 2} y={JH.y + JH.h / 2 + 1} fontSize={24} fontWeight={700} fill={C.text} textAnchor="middle" dominantBaseline="central" fontFamily={MONO}>
              jhash_3words · 21 steps
            </text>
          </g>
          <Edge x1={JH.x + 14} y1={JH.y + JH.h / 2} x2={JH.x + JH.w - 14} y2={JH.y + JH.h / 2} k={strike} color={C.red} w={5} />
          <Tag x={JH.x + JH.w + 124} y={JH.y + JH.h / 2} text="skipped on hit" color={K.free} size={22} opacity={prog(t, T[1] + 5.5, 0.4)} />

          {/* instructions per packet */}
          <g opacity={prog(t, T[1] + 6.0, 0.4)}>
            <text x={100} y={662} fontSize={24} fontWeight={600} fill={C.muted} dominantBaseline="central">
              instructions / packet
            </text>
            {INSTR.map((b, j) => (
              <HBar key={j} x={170} y={690 + 54 * j} len={(560 * b.value) / 118.4} k={barK[j]} h={42} color={b.color} label={b.label} value={b.text} />
            ))}
          </g>
          {drop > 0 && (
            <g transform={`translate(905 775) scale(${drop})`}>
              <Tag x={0} y={0} text="−34.2" color={C.yellow} size={40} solid />
            </g>
          )}

          {/* flow table: 256 buckets, the hash picks one */}
          <g opacity={gridK}>
            {Array.from({ length: GRID.cols * GRID.rows }, (_, i) => {
              const c = i % GRID.cols;
              const row = Math.floor(i / GRID.cols);
              const pick = c === PICK && row === 0;
              const lit = pick ? clamp01(pickK + 0.6 * flash) : 0;
              return (
                <rect
                  key={i}
                  x={GRID.x + c * GRID.p + (GRID.p - GRID.c) / 2}
                  y={GRID.y + row * GRID.p + (GRID.p - GRID.c) / 2}
                  width={GRID.c}
                  height={GRID.c}
                  rx={4}
                  fill={mix("#1c2848", K.hash, lit)}
                  stroke={mix("#3a4a74", K.hash, lit)}
                  strokeWidth={1.5}
                  opacity={prog(t, T[1] + 0.6 + c * 0.02, 0.4) * (pick ? 1 : 1 - 0.3 * zk)}
                />
              );
            })}
            <text x={GRID.x + (GRID.cols * GRID.p) / 2} y={GRID.y + GRID.rows * GRID.p + 30} fontSize={22} fontWeight={600} fill={C.muted} textAnchor="middle" dominantBaseline="central">
              flow table · 256 buckets × 4 ways × 16 B = 16 KiB
            </text>
          </g>
          <Arrow x1={hashPath[0][0]} y1={hashPath[0][1]} x2={hashPath[1][0]} y2={hashPath[1][1]} color={K.hash} w={4} head={14} k={prog(t, T[1] + 1.6, 0.6)} />
          {amb >= 0 && amb <= 1 && <circle cx={along(hashPath, amb)[0]} cy={along(hashPath, amb)[1]} r={9} fill={K.hash} />}

          {/* the picked bucket zooms open: 4 ways, exact 64-bit key compare */}
          {zk > 0 && (
            <g>
              <line x1={cell.x} y1={cell.y} x2={zr.x} y2={zr.y + zr.h} stroke={K.hash} strokeWidth={1.5} opacity={0.6 * zk} />
              <line x1={cell.x + GRID.c} y1={cell.y} x2={zr.x + zr.w} y2={zr.y + zr.h} stroke={K.hash} strokeWidth={1.5} opacity={0.6 * zk} />
              <rect x={zr.x} y={zr.y} width={zr.w} height={zr.h} rx={14} fill="#121a33" stroke={K.hash} strokeWidth={2.5} />
            </g>
          )}
          <g opacity={prog(t, T[1] + 3.1, 0.4)}>
            <text x={ZB.x + 20} y={ZB.y + 28} fontSize={24} fontWeight={800} fill={C.text} dominantBaseline="central">
              bucket · 4 ways
            </text>
            <text x={ZB.x + ZB.w - 20} y={ZB.y + 28} fontSize={22} fontWeight={600} fill={C.muted} textAnchor="end" dominantBaseline="central">
              exact 64-bit key compare
            </text>
            {[0, 1, 2, 3].map((i) => {
              const wx = ZB.x + 21 + i * 140;
              const wy = ZB.y + 50;
              const g = i === MATCH ? hitK : 0;
              const miss = i < MATCH ? fade(t, scan[i] + 0.15, scan[i] + 0.4, 0.1) : 0;
              return (
                <g key={i}>
                  {i === MATCH && flash > 0 && <rect x={wx - 8} y={wy - 8} width={144} height={72} rx={12} fill={K.free} opacity={0.4 * flash} filter="url(#softglow)" />}
                  <rect x={wx} y={wy} width={128} height={56} rx={8} fill={mix("#101831", K.free, g)} stroke={mix(mix(C.line, K.free, g), C.red, miss)} strokeWidth={2.5} />
                  <text x={wx + 44} y={wy + 29} fontSize={22} fontWeight={700} fill={mix(C.text, C.bg, g)} textAnchor="middle" dominantBaseline="central" fontFamily={MONO}>
                    key
                  </text>
                  <rect x={wx + 86} y={wy + 11} width={30} height={34} rx={5} fill={mix(C.line, C.bg, g)} />
                </g>
              );
            })}
            <rect
              x={ZB.x + 21 + 140 * (prog(t, scan[1], 0.25) + prog(t, scan[2], 0.25)) - 5}
              y={ZB.y + 45}
              width={138}
              height={66}
              rx={11}
              fill="none"
              stroke={K.hash}
              strokeWidth={3.5}
              opacity={prog(t, scan[0], 0.2) * (1 - hitK)}
            />
            {hitK > 0 && (
              <g transform={`translate(${ZB.x + 21 + MATCH * 140 + 64} ${ZB.y + 140}) scale(${pop(t, T[1] + 4.5, 0.4)})`}>
                <Tag x={0} y={0} text="hit" color={K.free} size={22} solid />
              </g>
            )}
          </g>
        </g>

        {/* cue 2: CPU-bound Maglev throughput */}
        <Panel
          p={PA}
          title="Cached + 4 app rounds"
          sub="hit rate > 99.9%"
          subColor={K.free}
          hit={0.999}
          hitK={prog(t, T[2] + 1.2, 0.8)}
          bars={BARS_A}
          show={BARS_A.map((_, j) => prog(t, T[2] + 0.9 + 0.25 * j, 0.6))}
          hi={tagA > 0 ? 3 : -1}
          k={prog(t, T[2] + 0.5, 0.5)}
        />
        <Panel
          p={PB}
          title="SYN flood + 2 app rounds"
          sub="hit rate < 0.2%"
          subColor={K.bad}
          hit={0.002}
          hitK={prog(t, T[2] + 5.8, 0.8)}
          bars={BARS_B}
          show={BARS_B.map((_, j) => prog(t, T[2] + 5.8 + 0.25 * j, 0.6))}
          hi={tagB > 0 ? 2 : -1}
          k={prog(t, T[2] + 0.8, 0.5) * lerp(0.55, 1, prog(t, T[2] + 5.4, 0.5))}
        />
        {tagA > 0 && (
          <g transform={`translate(${PA.x + PA.w - 120} ${PA.y + 46}) scale(${tagA})`}>
            <Tag x={0} y={0} text="+12.1%" color={C.yellow} size={44} solid />
          </g>
        )}
        <Tag x={PA.x + 520} y={PA.y + 80} text="0 misrouted" color={K.free} size={22} opacity={prog(t, T[2] + 4.6, 0.4)} />
        {tagB > 0 && (
          <g transform={`translate(${PB.x + PB.w - 120} ${PB.y + 46}) scale(${tagB})`}>
            <Tag x={0} y={0} text="+5.6%" color={C.yellow} size={44} solid />
          </g>
        )}
      </g>
    </Stage>
  );
}

export const S08: SceneDef = {
  id: "S08",
  title: "Act 3 · R4: Reuse the NIC's Hash",
  stage: 2,
  source: "split_8_4 · H = 1 · closed loop · CC = 1",
  dur: DUR,
  cues,
  C: Body,
};
