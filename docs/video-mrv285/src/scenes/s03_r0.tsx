import { Arrow, C, Cue, K, PacketStream, SceneDef, Stage, Stat, along, appear, lerp, pathD, pop, prog, useRealT, useT } from "../lib";
import type { Pt } from "../lib";
import { ByteRuler, CoreGauge, HText, PURE, STAMPS, Slot64 } from "./hrx";
import type { SlotState } from "./hrx";
import { Chip, Pop } from "./_Mrv285ScenesA";

// <cues>
const cues: Cue[] = [
  [0.60, 8.24, "**R0** (MRV-284's protocol): the card stamps a sequence number into all **4 beats** of each 64 B slot. The host polls, checks all four, then **resets** it.", "In R zero, the card stamps a sequence number into all four beats of each slot. The host polls, checks all four, then resets the slot."], // 0
  [8.59, 16.13, "With the card pushing **177.5 Mpps** into **4 rings**, that takes **99.3%** of cpu40: **21.8 cycles** and **3.2 stores** per packet.", "With the card pushing a hundred seventy-seven million packets per second, that takes ninety-nine percent of the core: twenty-two cycles per packet."], // 1
];
const DUR = 17.53; // <dur>
// </cues>

const T = cues.map((c) => c[0]);
/** Cue 0: the big 64 B slot; byte b sits at SL.x + b / 64 · SL.w. */
const SL = { x: 410, y: 320, w: 1100, h: 110 };
const bx = (b: number) => SL.x + (b / 64) * SL.w;
/** Beat i (16 B) lands at LAND[i]. */
const LAND = [0, 1, 2, 3].map((i) => T[0] + 0.5 + 0.75 * i);
/** Stamp labels: [text, x, beat index that completes the stamp]. */
const QLAB: [string, number, number][] = [
  ["q0", bx(2), 0],
  ["q1/q2", bx(32), 2],
  ["q3", bx(62), 3],
];
/** The host's per-packet routine, lit in turn. */
const ROUT = [
  { text: "poll q3", w: 250, color: K.host, at: T[0] + 4.2 },
  { text: "check q0, q1/q2", w: 380, color: K.host, at: T[0] + 5.1 },
  { text: "read packet", w: 290, color: K.slot, at: T[0] + 5.6 },
  { text: "reset", w: 200, color: K.write, at: T[0] + 6.2 },
];
const RY = 630;
const RH = 84;
const RGAP = 64;
const ROUT_X: number[] = [];
for (let i = 0, x = 960 - (ROUT.reduce((s, c) => s + c.w, 0) + RGAP * (ROUT.length - 1)) / 2; i < ROUT.length; x += ROUT[i].w + RGAP, i++) {
  ROUT_X.push(x + ROUT[i].w / 2);
}
/** Stamps the host reads while polling (step 0) and checking (step 1), as byte ranges. */
const LOOKS = [
  { a: 60, b: 64, step: 0 },
  { a: 0, b: 4, step: 1 },
  { a: 30, b: 34, step: 1 },
];
/** "every packet": from reset back to poll. */
const LOOP_Y = RY + RH / 2 + 60;
const LOOP: Pt[] = [
  [ROUT_X[3], RY + RH / 2 + 4],
  [ROUT_X[3], LOOP_Y],
  [ROUT_X[0], LOOP_Y],
  [ROUT_X[0], RY + RH / 2 + 16],
];
/** Cue 1: 4 rings of slots (the big slot shrinks into ring 0, slot 0) and the cpu40 gauge. */
const RG = { x: 340, y: 360, sw: 60, sh: 64, sg: 12, rs: 90, n: 10 };
const AHEAD = 6; // slots the card has filled ahead of the host (schematic)
const VISIT_S = 0.2; // real seconds per host visit (schematic pace)
const G = { x: 1150, y: 350, w: 240, h: 420 };

function Body() {
  const t = useT();
  const r = useRealT();
  const out0 = 1 - prog(t, T[1], 0.5);
  // cue 0: the four beats land with their stamps, then poll -> check -> read -> reset
  const beats = LAND.reduce((s, a) => s + prog(t, a, 0.45), 0);
  const lit = ROUT.map((s, i) => prog(t, s.at, 0.25) * (i < ROUT.length - 1 ? 1 - 0.75 * prog(t, ROUT[i + 1].at, 0.25) : 1));
  const reading = t >= ROUT[2].at && t < ROUT[3].at + 0.3;
  const resetK = prog(t, ROUT[3].at, 0.3) * (1 - prog(t, T[1], 0.4));
  const chipsK = prog(t, T[0] + 3.9, 0.4) * out0;
  const loopK = prog(t, T[0] + 6.8, 0.5) * out0;
  const wx = SL.x + SL.w + 62;
  const wy = SL.y + SL.h / 2;
  // cue 1: the slot shrinks into ring 0; the host sweeps 4 rings
  const m = prog(t, T[1] + 0.1, 0.9);
  const sx = lerp(SL.x, RG.x, m);
  const sy = lerp(SL.y, RG.y, m);
  const sw = lerp(SL.w, RG.sw, m);
  const sh = lerp(SL.h, RG.sh, m);
  const visit = Math.floor((r - T[1] - 1.4) / VISIT_S); // negative until the sweep starts
  const curQ = visit % 4;
  const curJ = Math.floor(visit / 4) % RG.n;
  const fill = prog(t, T[1] + 3.6, 1.2);
  return (
    <>
      <Stage>
        {/* cue 0: the 64 B slot */}
        <g opacity={prog(t, T[0] + 0.1, 0.5) * out0}>
          <HText x={SL.x - 30} y={SL.y + 38} size={38} color={K.slot} anchor="end" weight={800}>
            64 B
          </HText>
          <HText x={SL.x - 30} y={SL.y + 80} size={28} color={C.muted} anchor="end" weight={600}>
            slot
          </HText>
          <ByteRuler x={SL.x} y={SL.y + SL.h + 30} w={SL.w} size={22} />
        </g>
        {[0, 1, 2, 3].map((q) => {
          const done = visit < 0 ? 0 : Math.max(0, Math.floor((visit - q + 3) / 4));
          return Array.from({ length: RG.n }, (_, j) => {
            if (q === 0 && j === 0 && m < 1) return null;
            const d = (((j - done) % RG.n) + RG.n) % RG.n;
            const state: SlotState = done > 0 && d === RG.n - 1 ? "reset" : d < AHEAD ? "full" : "empty";
            return (
              <Slot64
                key={`${q}-${j}`}
                x={RG.x + j * (RG.sw + RG.sg)}
                y={RG.y + q * RG.rs}
                w={RG.sw}
                h={RG.sh}
                beats={4}
                stamps={state === "empty" ? 0 : 1}
                ticks={0}
                state={state}
                k={prog(t, T[1] + 0.35 + 0.08 * q + 0.02 * j, 0.3)}
              />
            );
          });
        })}
        {visit >= 0 && (
          <g>
            <rect x={RG.x + curJ * (RG.sw + RG.sg) - 7} y={RG.y + curQ * RG.rs - 7} width={RG.sw + 14} height={RG.sh + 14} rx={12} fill="none" stroke={K.host} strokeWidth={10} opacity={0.5} filter="url(#softglow)" />
            <rect x={RG.x + curJ * (RG.sw + RG.sg) - 7} y={RG.y + curQ * RG.rs - 7} width={RG.sw + 14} height={RG.sh + 14} rx={12} fill="none" stroke={K.host} strokeWidth={4} />
          </g>
        )}
        {m < 1 && (
          <>
            <Slot64 x={sx} y={sy} w={sw} h={sh} beats={beats} stamps={1} ticks={1 - m} state={reading ? "read" : "full"} k={prog(t, T[0] + 0.1, 0.5)} />
            {resetK > 0 && <Slot64 x={sx} y={sy} w={sw} h={sh} beats={beats} stamps={1} ticks={1 - m} state="reset" k={resetK} />}
          </>
        )}
        {LAND.map((a, i) => {
          const p = prog(t, a, 0.45);
          if (p <= 0 || p >= 1) return null;
          return (
            <g key={i} opacity={Math.min(1, p * 4) * (1 - p * p)} transform={`translate(0 ${-110 * (1 - p)})`}>
              <rect x={bx(16 * i) + 1.5} y={SL.y + 1.5} width={SL.w / 4 - 3} height={SL.h - 3} rx={6} fill={K.slot} opacity={0.5} />
              {STAMPS.filter(([a0]) => Math.floor(a0 / 16) === i).map(([a0, b0]) => (
                <rect key={a0} x={bx(a0)} y={SL.y + 3} width={Math.max(2, bx(b0) - bx(a0))} height={SL.h - 6} rx={3} fill={K.stamp} />
              ))}
            </g>
          );
        })}
        {QLAB.map(([text, x, beat]) => (
          <HText key={text} x={x} y={SL.y - 30} size={28} color={K.stamp} weight={800} mono opacity={prog(t, LAND[beat] + 0.4, 0.3) * out0}>
            {text}
          </HText>
        ))}
        <HText x={960} y={SL.y + SL.h + 76} size={26} color={C.muted} weight={600} opacity={prog(t, LAND[3] + 0.5, 0.4) * out0}>
          4 beats × 16 B
        </HText>
        {LOOKS.map(({ a, b, step }) => {
          const k = prog(t, ROUT[step].at, 0.25) * (1 - prog(t, ROUT[step + 1].at, 0.25));
          if (k <= 0) return null;
          return (
            <g key={a} opacity={k}>
              <rect x={bx(a) - 9} y={SL.y - 9} width={bx(b) - bx(a) + 18} height={SL.h + 18} rx={10} fill="none" stroke={K.host} strokeWidth={10} opacity={0.5} filter="url(#softglow)" />
              <rect x={bx(a) - 9} y={SL.y - 9} width={bx(b) - bx(a) + 18} height={SL.h + 18} rx={10} fill="none" stroke={K.host} strokeWidth={4} />
            </g>
          );
        })}
        <g opacity={out0}>
          <Pop cx={wx} cy={wy} s={pop(t, ROUT[3].at + 0.1, 0.4)}>
            <rect x={wx - 31} y={wy - 31} width={62} height={62} rx={14} fill={K.write} />
            <text x={wx} y={wy + 2} fontSize={40} fontWeight={800} fill={C.text} textAnchor="middle" dominantBaseline="central">
              W
            </text>
          </Pop>
        </g>

        {/* cue 0: the host's routine, once per packet */}
        <g opacity={chipsK}>
          <HText x={ROUT_X[0] - ROUT[0].w / 2 - 26} y={RY} size={30} color={K.host} anchor="end" weight={800} mono>
            cpu40
          </HText>
          {ROUT.slice(1).map((s, i) => (
            <Arrow key={s.text} x1={ROUT_X[i] + ROUT[i].w / 2 + 10} y1={RY} x2={ROUT_X[i + 1] - s.w / 2 - 10} y2={RY} color={C.muted} w={3} head={12} />
          ))}
          {ROUT.map((s, i) => (
            <Chip key={s.text} x={ROUT_X[i]} y={RY} w={s.w} h={RH} rx={20} text={s.text} color={s.color} lit={lit[i]} size={30} />
          ))}
        </g>
        <g opacity={loopK}>
          <path d={pathD(LOOP)} fill="none" stroke={C.muted} strokeWidth={3} strokeLinejoin="round" />
          <polygon points={`${ROUT_X[0] - 10},${RY + RH / 2 + 20} ${ROUT_X[0] + 10},${RY + RH / 2 + 20} ${ROUT_X[0]},${RY + RH / 2 + 4}`} fill={C.muted} />
          <circle cx={along(LOOP, (r * 0.45) % 1)[0]} cy={along(LOOP, (r * 0.45) % 1)[1]} r={9} fill={K.host} filter="url(#glow)" />
          <HText x={(ROUT_X[0] + ROUT_X[3]) / 2} y={LOOP_Y + 32} size={26} color={C.muted} weight={700}>
            every packet
          </HText>
        </g>

        {/* cue 1: the card fills 4 rings, cpu40 sweeps them */}
        <g opacity={prog(t, T[1] + 0.3, 0.5)}>
          <HText x={70} y={250} size={52} color={K.card} anchor="start" weight={800}>
            177.5 Mpps
          </HText>
          <HText x={70} y={300} size={28} color={C.muted} anchor="start" weight={600}>
            from the card
          </HText>
          {[0, 1, 2, 3].map((q) => (
            <PacketStream key={q} pts={[[70, RG.y + q * RG.rs + RG.sh / 2], [RG.x - 16, RG.y + q * RG.rs + RG.sh / 2]]} travel={r * 180 + q * 13} gap={38} size={14} color={K.card} />
          ))}
        </g>
        <HText x={RG.x + (RG.n * (RG.sw + RG.sg) - RG.sg) / 2} y={RG.y + 3 * RG.rs + RG.sh + 40} size={30} weight={800} opacity={prog(t, T[1] + 1.3, 0.4)}>
          4 rings
        </HText>
        <CoreGauge x={G.x} y={G.y} w={G.w} h={G.h} pct={PURE.r0.busy * fill} num={fill > 0} numText={`${(99.3 * fill).toFixed(1)}%`} k={prog(t, T[1] + 3.2, 0.4)} />
      </Stage>
      <Stat value="21.8" label="cycles / packet" color={C.yellow} style={{ position: "absolute", left: 1460, top: 360, width: 400, boxSizing: "border-box", ...appear(t, T[1] + 5.6) }} />
      <Stat value="3.2" label="stores / packet" color={K.write} style={{ position: "absolute", left: 1460, top: 580, width: 400, boxSizing: "border-box", ...appear(t, T[1] + 6.2) }} />
    </>
  );
}

export const S03: SceneDef = {
  id: "S03",
  title: "Act 2 · R0: The 4-Beat Baseline",
  stage: 1,
  source: "rx-sink · card-synthesized · 4 rings · 3.90 GHz",
  dur: DUR,
  cues,
  C: Body,
};
