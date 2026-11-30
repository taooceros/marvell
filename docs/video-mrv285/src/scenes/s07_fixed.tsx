import { Arrow, C, Cue, Edge, FONT, K, SceneDef, STEP, Stage, clamp01, lerp, lin, pop, prog, rng, useRealT, useT } from "../lib";
import { BarChart, FIXED, HText, Tag, Testbed, mix, type BarDef } from "./hrx";

// <cues>
const cues: Cue[] = [
  [0.60, 9.20, "Full stateful Maglev, end to end: mercury offers **40 / 60 / 80 Mpps** over 100 GbE, and cpu40 answers every packet.", "Now full stateful Maglev, end to end. Mercury offers forty, sixty and eighty million packets per second, and one host core answers every one."], // 0
  [9.55, 18.91, "**R0 → R4** frees **11.3 / 15.4 / 18.8 points** of the core. At 80 Mpps, free headroom grows **2.66×**: **11.3% → 30.1%**.", "R zero to R four frees eleven, fifteen and nineteen points of the core. At eighty million, headroom grows two point six six times, from eleven to thirty percent."], // 1
  [19.26, 26.14, "Rings matter end to end too: at **40 Mpps**, **8 rings 72.3% → 1 ring 33.6%** of the core (**−38.7 points**, R2).", "Rings matter here too: at forty million, going from eight rings to one cuts busy time from seventy-two to thirty-four percent."], // 2
];
const DUR = 27.54; // <dur>
// </cues>

const T = cues.map((c) => c[0]);

// ---------------------------------------------------------------- layout (frame px)
const TB0 = 410; // Testbed centre y in cue 0; it slides up to TB1 to make room for the charts
const TB1 = 237;
const AX = { x0: 230, x1: 1680, y0: 770, y1: 450 }; // shared cpu40 busy % axis (y1 = 100 %)
const sy = (v: number) => AX.y0 - (v / 100) * (AX.y0 - AX.y1);
const GX = [480, 960, 1440]; // 40 / 60 / 80 Mpps group centres
const BW = 92; // bar width
const PITCH = 106; // bar pitch inside a group
const bx = (g: number, j: number) => GX[g] + (j - 1.5) * PITCH;
const CHIP_Y = 680; // cue-0 rate chips; they become the group labels at LAB_Y
const LAB_Y = AX.y0 + 54;
const LIT = [3.0, 3.8, 4.6]; // chip i lights at T[0] + LIT[i] ("forty, sixty and eighty")
const RATES = ["40 Mpps", "60 Mpps", "80 Mpps"];
/** Poisson arrival tape under each chip: offsets (px) on a looping 1200 px tape, mean gap shrinking with the rate. */
const STRIP_Y = CHIP_Y + 66;
const STRIP_W = 300;
const TAPE = 1200;
const ARRIVALS = FIXED.rates.map((rate, i) => {
  const rnd = rng(285 + i);
  const mean = 1500 / rate; // 37.5 / 25 / 18.75 px between arrivals
  const xs: number[] = [];
  for (let x = -mean * Math.log(1 - rnd()); x < TAPE; x += -mean * Math.log(1 - rnd())) xs.push(x);
  return xs;
});
/** Bars per rate group (FIXED medians); value labels only on R0 and R4. */
const SERIES: { name: string; color: string; v: number[]; text?: string[] }[] = [
  { name: "R0", color: STEP[0], v: FIXED.r0, text: ["57.49", "73.48", "88.72"] },
  { name: "R1", color: STEP[1], v: FIXED.r1 },
  { name: "R2", color: STEP[2], v: FIXED.r2 },
  { name: "R4", color: STEP[4], v: FIXED.r4, text: ["46.23", "58.05", "69.94"] },
];
const DELTA = ["−11.3 pts", "−15.4 pts", "−18.8 pts"];
/** Ring count at 40 Mpps (R2, W = 1536): bar j grows at T[2] + RING_AT[j] and the Testbed's rx_zone follows. */
const RING_AT = [0.5, 1.2, 1.9, 2.6];
const RINGS: BarDef[] = [
  { label: "8 rings", value: 72.3, text: "72.3%", color: K.r2 },
  { label: "4 rings", value: 52.9, text: "52.9%", color: mix(K.r2, K.r3, 0.33) },
  { label: "1 ring", sub: "(S4, 1 + 3 cores)", value: 45.8, text: "45.8%", color: mix(K.r2, K.r3, 0.67) },
  { label: "1 ring", value: 33.6, text: "33.6%", color: K.r3 },
];
const RC = { x0: 270, x1: 1590, barW: 150 }; // ring chart: bar centres 435 / 765 / 1095 / 1425
const RSLOT = (RC.x1 - RC.x0) / RINGS.length;
const RDX = 1535; // x of the ring delta arrow

/** Distance travelled at real time r when the speed (px/s) is piecewise linear through [time, speed] knots. */
function travelPL(r: number, knots: [number, number][]): number {
  let d = 0;
  let t0 = 0;
  let v0 = knots[0][1];
  for (const [t1, v1] of knots) {
    if (r <= t1) {
      const u = r - t0;
      const vr = t1 > t0 ? v0 + ((v1 - v0) * u) / (t1 - t0) : v1;
      return d + ((v0 + vr) / 2) * u;
    }
    d += ((v0 + v1) / 2) * (t1 - t0);
    t0 = t1;
    v0 = v1;
  }
  return d + v0 * (r - t0);
}

function CheckMark({ x, y, r = 15, color = C.green }: { x: number; y: number; r?: number; color?: string }) {
  return (
    <g>
      <circle cx={x} cy={y} r={r} fill="none" stroke={color} strokeWidth={3} />
      <path
        d={`M${x - r * 0.45} ${y + r * 0.02} L${x - r * 0.1} ${y + r * 0.38} L${x + r * 0.5} ${y - r * 0.36}`}
        fill="none"
        stroke={color}
        strokeWidth={3.5}
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </g>
  );
}

function Body() {
  const t = useT();
  const r = useRealT();

  // ---- testbed: enters (cue 0), slides up and dims for the rate chart (cue 1), brightens for the ring sweep (cue 2)
  const up = prog(t, T[1], 0.8);
  const tbK = prog(t, T[0], 0.6) * (lerp(1, 0.6, up) + 0.4 * prog(t, T[2], 0.5));
  const tbY = lerp(TB0, TB1, up);
  // packet speed (px/s) follows the offered rate: 40 -> 60 -> 80 Mpps, back to 40 Mpps for the ring sweep
  const travel = travelPL(r, [
    [T[0] + LIT[0], 80],
    [T[0] + LIT[0] + 0.4, 120],
    [T[0] + LIT[1], 120],
    [T[0] + LIT[1] + 0.4, 180],
    [T[0] + LIT[2], 180],
    [T[0] + LIT[2] + 0.4, 240],
    [T[2] + 0.3, 240],
    [T[2] + 1.3, 120],
  ]);
  const ringT = RING_AT.map((d) => T[2] + d);
  const rings = t < ringT[0] ? 4 : t < ringT[1] ? 8 : t < ringT[2] ? 4 : 1;
  const ringPulse = Math.max(0, ...ringT.slice(0, 3).map((a) => (t >= a ? 1 - lin(t, a, 0.8) : 0)));

  // ---- cue 0: offered load (Poisson) and the reply check at mercury
  const side0 = prog(t, T[0] + 0.8, 0.5) * (1 - prog(t, T[1], 0.5));
  const check = prog(t, T[0] + 6.2, 0.5) * (1 - prog(t, T[1], 0.5));
  const mv = prog(t, T[1] + 0.1, 0.8); // rate chips -> group labels

  // ---- cue 1: busy % per offered rate, R0 -> R4, headroom at 80 Mpps
  const out2 = 1 - prog(t, T[2], 0.5);
  const axK = prog(t, T[1] + 0.4, 0.5);
  const dk = GX.map((_, g) => prog(t, T[1] + 1.8 + 0.6 * g, 0.5)); // R0 -> R4 drop, one group at a time
  const dimEarly = 1 - 0.5 * prog(t, T[1] + 4.4, 0.5); // 40 / 60 Mpps step back for the 80 Mpps headroom
  const headK = prog(t, T[1] + 4.6, 0.6);
  const free0 = prog(t, T[1] + 5.0, 0.5);
  const free4 = prog(t, T[1] + 5.6, 0.5);
  const mult = pop(t, T[1] + 6.3, 0.5);
  const foot = prog(t, T[1] + 7.0, 0.6);
  const yTop = sy(100);

  // ---- cue 2: ring count at 40 Mpps (R2, W = 1536)
  const ringK = prog(t, T[2] + 0.5, 0.5);
  const ringShow = ringT.map((a) => prog(t, a, 0.6));
  const ringD = prog(t, T[2] + 3.6, 0.5);
  const y8 = sy(72.3);
  const y1r = sy(33.6);

  return (
    <Stage>
      <g fontFamily={FONT}>
        {/* shared busy % axis (cues 1-2) */}
        <g opacity={axK}>
          {[0, 50, 100].map((v) => (
            <g key={v}>
              <line x1={AX.x0 - 8} y1={sy(v)} x2={AX.x1} y2={sy(v)} stroke={v ? C.line : C.muted} strokeWidth={v ? 1.5 : 2} strokeDasharray={v ? "4 8" : undefined} />
              <text x={AX.x0 - 16} y={sy(v)} fontSize={21} fill={C.muted} textAnchor="end" dominantBaseline="central">
                {v}%
              </text>
            </g>
          ))}
          <HText x={AX.x0} y={yTop - 44} size={24} color={K.host} anchor="start" mono>
            cpu40 busy %
          </HText>
        </g>
        <Tag x={530} y={yTop - 44} text="W = 2048" color={C.muted} size={22} opacity={axK * out2} />
        <Tag x={612} y={yTop - 44} text="R2 · 40 Mpps · W = 1536" color={K.r2} size={22} opacity={prog(t, T[2] + 0.5, 0.5)} />

        {/* cue 1: R0 R1 R2 R4 per offered rate */}
        <g opacity={out2}>
          {GX.map((gx, g) => (
            <g key={g} opacity={g < 2 ? dimEarly : 1}>
              {SERIES.map((s, j) => {
                const k = prog(t, T[1] + 0.5 + 0.5 * g + 0.1 * j, 0.6);
                const x = bx(g, j);
                const top = sy(s.v[g] * k);
                const vk = clamp01((k - 0.85) / 0.15);
                return (
                  <g key={j}>
                    {AX.y0 - top > 0.5 && <rect x={x - BW / 2} y={top} width={BW} height={AX.y0 - top} rx={8} fill={s.color} opacity={0.92} />}
                    {s.text && vk > 0 && (
                      <text x={x} y={top + 24} fontSize={26} fontWeight={800} fill={C.bg} textAnchor="middle" dominantBaseline="central" opacity={vk}>
                        {s.text[g]}
                      </text>
                    )}
                    <text x={x} y={AX.y0 + 20} fontSize={22} fontWeight={800} fill={s.color} textAnchor="middle" dominantBaseline="central" opacity={prog(t, T[1] + 0.8 + 0.4 * g, 0.4)}>
                      {s.name}
                    </text>
                  </g>
                );
              })}
            </g>
          ))}

          {/* 80 Mpps: free headroom above R0 and R4 */}
          {[0, 3].map((j) => {
            const x = bx(2, j);
            const top = sy(SERIES[j].v[2]);
            const hh = (top - yTop) * headK;
            return hh > 0.5 ? (
              <rect key={j} x={x - BW / 2} y={top - hh} width={BW} height={hh} rx={6} fill={K.free} fillOpacity={0.25} stroke={K.free} strokeWidth={2.5} strokeDasharray="7 5" />
            ) : null;
          })}

          {/* R0 -> R4 drop per group */}
          {GX.map((gx, g) => {
            const y0r = sy(FIXED.r0[g]);
            const y4r = sy(FIXED.r4[g]);
            const lineK = g === 2 ? 1 - prog(t, T[1] + 4.4, 0.4) : 1;
            return (
              <g key={g} opacity={g < 2 ? dimEarly : 1}>
                <g opacity={lineK}>
                  <Edge x1={bx(g, 0) + BW / 2 + 4} y1={y0r} x2={bx(g, 3) + BW / 2} y2={y0r} k={dk[g]} color={C.yellow} w={2} dash="6 6" />
                  <Arrow x1={bx(g, 3)} y1={y0r} x2={bx(g, 3)} y2={y4r - 4} k={dk[g]} color={C.yellow} w={3} head={11} />
                </g>
                <Tag x={gx} y={sy(Math.max(FIXED.r0[g], FIXED.r1[g])) - 30} text={DELTA[g]} color={C.yellow} size={22} opacity={dk[g]} />
              </g>
            );
          })}

          <HText x={bx(2, 0)} y={yTop - 30} size={26} color={K.free} weight={800} opacity={free0}>
            11.3% free
          </HText>
          <HText x={bx(2, 3)} y={yTop - 30} size={26} color={K.free} weight={800} opacity={free4}>
            30.1% free
          </HText>
          <Arrow x1={bx(2, 0) + 84} y1={yTop - 30} x2={bx(2, 3) - 84} y2={yTop - 30} color={K.free} w={3} head={12} k={free4} />
          {mult > 0 && (
            <g transform={`translate(1755 ${(yTop + sy(FIXED.r4[2])) / 2}) scale(${mult})`}>
              <Tag x={0} y={0} text="2.66×" color={K.free} size={44} solid />
            </g>
          )}
          <text x={955} y={858} fontSize={21} fill={C.muted} fontStyle="italic" textAnchor="middle" dominantBaseline="central" opacity={foot}>
            80 Mpps: card RX cores ≈ 92% busy · p99 0.94 → 3.06 ms (R0 → R4) · p50 21.6–22.4 µs · 0 lost
          </text>
        </g>

        {/* cue 2: ring count at 40 Mpps */}
        <BarChart x0={RC.x0} x1={RC.x1} y0={AX.y0} y1={AX.y1} max={100} bars={RINGS} show={ringShow} hi={ringD > 0.5 ? 3 : -1} k={ringK} barW={RC.barW} valueSize={34} labelSize={26} subSize={21} />
        <g opacity={ringD}>
          <Edge x1={RC.x0 + RSLOT / 2 + RC.barW / 2 + 6} y1={y8} x2={RDX} y2={y8} k={ringD} color={C.yellow} w={2} dash="6 6" />
          <Edge x1={RC.x1 - RSLOT / 2 + RC.barW / 2 + 6} y1={y1r} x2={RDX} y2={y1r} k={prog(t, T[2] + 3.9, 0.4)} color={C.yellow} w={2} dash="6 6" />
          <Arrow x1={RDX} y1={y8} x2={RDX} y2={y1r - 3} color={C.yellow} w={3.5} head={13} k={prog(t, T[2] + 3.9, 0.5)} />
          <Tag x={1700} y={(y8 + y1r) / 2} text="−38.7 pts" color={C.yellow} size={40} solid opacity={prog(t, T[2] + 4.3, 0.4)} />
        </g>

        {/* the end-to-end rig: lanes run at the offered rate; rx_zone follows the ring count in cue 2 */}
        <Testbed dy={tbY} k={tbK} fwd={travel} back={travel} rings={rings} hostSub="stateful Maglev" />
        {ringPulse > 0 && <rect x={1218} y={tbY - 58} width={324} height={124} rx={12} fill="none" stroke={K.slot} strokeWidth={4} opacity={ringPulse} filter="url(#glow)" />}

        {/* cue 0: mercury offers Poisson traffic at 40 / 60 / 80 Mpps and checks every reply */}
        <g opacity={side0}>
          <Edge x1={205} y1={tbY + 102} x2={205} y2={CHIP_Y - 26} color={C.muted} w={2} dash="5 7" />
          <Tag x={205} y={CHIP_Y} text="Poisson" color={C.muted} size={24} />
          <Edge x1={274} y1={CHIP_Y} x2={GX[0] - 124} y2={CHIP_Y} color={C.muted} w={2} dash="5 7" />
        </g>
        <g opacity={check}>
          <CheckMark x={88} y={tbY - 135} />
          <HText x={114} y={tbY - 135} size={24} color={C.green} anchor="start" weight={700}>
            every reply verified
          </HText>
        </g>
        {ARRIVALS.map((xs, i) => {
          const lit = prog(t, T[0] + LIT[i], 0.35);
          const x0 = GX[i] - STRIP_W / 2;
          const shift = r * 70;
          return (
            <g key={i} opacity={prog(t, T[0] + 0.8 + 0.15 * i, 0.5) * (1 - prog(t, T[1], 0.4))}>
              <line x1={x0} y1={STRIP_Y + 18} x2={x0 + STRIP_W} y2={STRIP_Y + 18} stroke={C.line} strokeWidth={2} />
              {lit > 0 &&
                xs.map((p, j) => {
                  const x = (((p + shift) % TAPE) + TAPE) % TAPE;
                  if (x > STRIP_W) return null;
                  return (
                    <line key={j} x1={x0 + x} y1={STRIP_Y - 14} x2={x0 + x} y2={STRIP_Y + 12} stroke={C.yellow} strokeWidth={3} strokeLinecap="round" opacity={lit * clamp01(Math.min(x, STRIP_W - x) / 24)} />
                  );
                })}
            </g>
          );
        })}
        <text x={GX[2] + STRIP_W / 2 + 24} y={STRIP_Y + 2} fontSize={20} fill={C.muted} fontStyle="italic" dominantBaseline="central" opacity={prog(t, T[0] + 1.4, 0.5) * (1 - prog(t, T[1], 0.4))}>
          schematic
        </text>

        {/* rate chips (cue 0) that slide down to become the group labels (cue 1) */}
        {RATES.map((txt, i) => {
          const show = prog(t, T[0] + 0.8 + 0.15 * i, 0.5);
          const lit = prog(t, T[0] + LIT[i], 0.35);
          const solid = lit * (i < 2 ? 1 - prog(t, T[0] + LIT[i + 1], 0.35) : 1) * (1 - mv);
          const y = lerp(CHIP_Y, LAB_Y, mv);
          const w = 230;
          const h = 66;
          const ink = mix(mix(mix(C.muted, C.yellow, lit), C.bg, solid), C.text, mv);
          return (
            <g key={i} opacity={show * out2}>
              <g opacity={1 - mv}>
                {solid > 0.01 && (
                  <rect x={GX[i] - w / 2 - 10} y={y - h / 2 - 10} width={w + 20} height={h + 20} rx={(h + 20) / 2} fill={C.yellow} opacity={0.3 * solid} filter="url(#softglow)" />
                )}
                <rect x={GX[i] - w / 2} y={y - h / 2} width={w} height={h} rx={h / 2} fill="#111a2e" stroke={mix(C.dim, C.yellow, lit)} strokeWidth={3} />
                <rect x={GX[i] - w / 2} y={y - h / 2} width={w} height={h} rx={h / 2} fill={C.yellow} opacity={solid} />
              </g>
              <text x={GX[i]} y={y + 1} fontSize={lerp(36, 26, mv)} fontWeight={800} fill={ink} textAnchor="middle" dominantBaseline="central">
                {txt}
              </text>
            </g>
          );
        })}
      </g>
    </Stage>
  );
}

export const S07: SceneDef = {
  id: "S07",
  title: "Act 3 · Maglev at Fixed Rates",
  stage: 2,
  source: "split_4_4 · H = 1 · W = 2048 · Poisson · Cached",
  dur: DUR,
  cues,
  C: Body,
};
