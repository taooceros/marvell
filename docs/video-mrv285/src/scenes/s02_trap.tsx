import { C, Cue, FONT, K, PacketStream, Rich, SceneDef, Stage, Txt, appear, lerp, prog, useRealT, useT } from "../lib";
import { CoreGauge, HBar, HText, Tag } from "./hrx";
import { Bracket } from "./_Mrv285ScenesA";

// <cues>
const cues: Cue[] = [
  [0.60, 10.34, "Mpps can't show RX savings: a 2nd host core adds nothing (**96.4 → 95.5**), and R0 **95.6** ≈ R4 **94.9 Mpps**. Busy time can: **99.4% → 90.5%**.", "Throughput can't show this. A second host core adds nothing, and R zero and R four both run near ninety-five million. Busy time can: ninety-nine percent versus ninety."], // 0
  [10.69, 19.55, "**Busy %** = share of cpu40's time in sweeps that found packets. Four axes: **pure RX · fixed rate · CPU-saturated · low load**.", "So we measure busy time: the share of the core spent on sweeps that found packets. Four axes: pure receive, fixed rate, saturated, and low load."], // 1
];
const DUR = 20.95; // <dur>
// </cues>

const T = cues.map((c) => c[0]);
/** Left half: four throughput bars on one shared scale (bar start, px per Mpps). */
const BX = 330;
const PX = 4.6;
const BARS = [
  { label: "1 host core", value: 96.4, color: K.host, y: 262, at: T[0] + 0.4 },
  { label: "2 host cores", value: 95.5, color: "#a9b8e8", y: 322, at: T[0] + 1.4 },
  { label: "R0", value: 95.6, color: K.r0, y: 462, at: T[0] + 3.0 },
  { label: "R4", value: 94.9, color: K.r4, y: 522, at: T[0] + 4.0 },
];
/** Right half: cpu40 busy gauge (CoreGauge inner padding is 8 px at this width). */
const G = { x: 1240, y: 262, w: 300, h: 520 };
const levelY = (pct: number) => G.y + 8 + (G.h - 16) * (1 - pct / 100);
const BUSY_R0 = 99.43;
const BUSY_R4 = 90.51;
/** Cue 1: schematic timeline of cpu40's time; segments are [found packets?, width px] and sum to S.w. */
const S = { x: 330, y: 200, w: 1470, h: 62 };
const SEGS: [boolean, number][] = [
  [true, 150], [false, 48], [true, 96], [false, 120], [true, 210], [false, 36], [true, 72],
  [false, 156], [true, 120], [false, 60], [true, 180], [false, 84], [true, 60], [false, 78],
];
const SEG_X: number[] = [];
for (let i = 0, x = S.x; i < SEGS.length; x += SEGS[i][1], i++) SEG_X.push(x);
/** The four measurement axes (cards appear one by one). Each card ends in a packet train showing its offered load
 * (schematic): `keep` = % of slots carrying a packet; `work` alternates packets with app-compute blocks. */
const CARD = { y: 450, w: 420, h: 330, gap: 40 };
const AXES: { title: string; color: string; at: number; lines: [string, string][]; keep: number; work?: boolean }[] = [
  {
    title: "Pure RX",
    color: C.cyan,
    at: T[1] + 4.5,
    lines: [["card-synthesized", "174.7–177.5 Mpps"], ["real 100 GbE wire", "≈ 99 Mpps"]],
    keep: 100,
  },
  { title: "Fixed rate", color: C.yellow, at: T[1] + 5.9, lines: [["Maglev at", "40 / 60 / 80 Mpps"]], keep: 55 },
  { title: "CPU-saturated", color: C.orange, at: T[1] + 6.7, lines: [["Maglev +", "app compute"]], keep: 100, work: true },
  { title: "Low load", color: C.purple, at: T[1] + 7.5, lines: [["1–20 Mpps, W = 1", "sleep + SMT sibling"]], keep: 12 },
];

function Body() {
  const t = useT();
  const r = useRealT();
  const out0 = 1 - prog(t, T[1], 0.5);
  // cue 0, left: throughput is flat
  const flat = prog(t, T[0] + 5.0, 0.5) * out0;
  const flatX = BX + 95.5 * PX;
  // cue 0, right: busy time is not (R0 99.4% -> R4 90.5%)
  const gk = prog(t, T[0] + 6.3, 0.5);
  const drop = prog(t, T[0] + 7.6, 1.2);
  const ghost = prog(t, T[0] + 7.8, 0.4) * out0;
  const freed = prog(t, T[0] + 8.8, 0.4) * out0;
  const y0 = levelY(BUSY_R0);
  const y4 = levelY(BUSY_R4);
  // cue 1: the gauge lies down into cpu40's timeline
  const m = prog(t, T[1] + 0.05, 0.7);
  const gx = lerp(G.x, S.x, m);
  const gy = lerp(G.y, S.y, m);
  const gw = lerp(G.w, S.w, m);
  const gh = lerp(G.h, S.h, m);
  const sk = prog(t, T[1] + 0.6, 0.4);
  const phK = prog(t, T[1] + 0.8, 0.4);
  const phx = S.x + (((((r - T[1] - 0.8) * 240) % S.w) + S.w) % S.w);
  return (
    <>
      <Stage>
        {/* cue 0: two halves */}
        <g opacity={prog(t, T[0] + 0.1, 0.5) * out0}>
          <line x1={980} y1={150} x2={980} y2={830} stroke={C.line} strokeWidth={2} />
          <HText x={100} y={172} size={32} color={C.text} anchor="start" weight={800}>
            throughput · Mpps
          </HText>
          <HText x={1040} y={172} size={32} color={K.busy} anchor="start" weight={800}>
            busy time
          </HText>
        </g>
        <Tag x={100 + (7 * 0.58 * 22 + 22 * 1.3) / 2} y={230} text="MRV-284" color={C.muted} size={22} opacity={prog(t, T[0] + 0.3, 0.4) * out0} />
        <Tag x={100 + (7 * 0.58 * 22 + 22 * 1.3) / 2} y={430} text="MRV-285" color={C.muted} size={22} opacity={prog(t, T[0] + 2.9, 0.4) * out0} />
        {BARS.map((b) => (
          <HBar key={b.label} x={BX} y={b.y} len={b.value * PX} k={prog(t, b.at, 0.8)} color={b.color} label={b.label} value={b.value.toFixed(1)} labelSize={28} valueSize={34} opacity={prog(t, b.at - 0.1, 0.3) * out0} />
        ))}
        <g opacity={flat}>
          <line x1={flatX} y1={244} x2={flatX} y2={588} stroke={C.red} strokeWidth={3} strokeDasharray="9 8" />
          <Tag x={flatX} y={624} text="≈ flat" color={C.red} size={32} />
        </g>

        {/* the gauge: busy time sees the difference */}
        {gk > 0 && (
          <CoreGauge
            x={gx}
            y={gy}
            w={gw}
            h={gh}
            pct={lerp(BUSY_R0, BUSY_R4, drop)}
            label=""
            num={false}
            k={gk * (1 - prog(t, T[1] + 0.6, 0.4))}
          />
        )}
        {/* the gauge's own number, drawn here so it can fade out while the gauge morphs (CoreGauge halo width) */}
        <text
          x={gx + gw / 2}
          y={gy + gh / 2}
          fontSize={72}
          fontWeight={800}
          fontFamily={FONT}
          fill={C.text}
          textAnchor="middle"
          dominantBaseline="central"
          stroke={C.bg}
          strokeWidth={12}
          strokeLinejoin="round"
          paintOrder="stroke"
          opacity={gk * out0}
        >
          {`${lerp(99.4, 90.5, drop).toFixed(1)}%`}
        </text>
        <HText x={G.x + G.w / 2} y={G.y - 28} size={28} color={K.host} weight={800} mono opacity={gk * (1 - prog(t, T[1], 0.25))}>
          cpu40
        </HText>
        <HText x={S.x - 66} y={S.y + S.h / 2} size={28} color={K.host} weight={800} mono opacity={prog(t, T[1] + 0.6, 0.3)}>
          cpu40
        </HText>
        <g opacity={gk * out0}>
          <line x1={G.x + G.w + 2} y1={y0} x2={G.x + G.w + 18} y2={y0 - 14} stroke={K.r0} strokeWidth={2.5} />
          <HText x={G.x + G.w + 26} y={y0 - 14} size={32} color={K.r0} anchor="start" weight={800}>
            R0
          </HText>
        </g>
        <g opacity={ghost}>
          <line x1={G.x - 14} y1={y0} x2={G.x + G.w + 2} y2={y0} stroke={C.text} strokeWidth={3} strokeDasharray="9 7" opacity={0.8} />
          <HText x={G.x + G.w + 82} y={y0 - 16} size={44} color={C.text} anchor="start" weight={800}>
            99.4%
          </HText>
        </g>
        <g opacity={freed}>
          <rect x={G.x + 8} y={y0} width={G.w - 16} height={y4 - y0} rx={4} fill={K.free} opacity={0.75} />
          <line x1={G.x + G.w + 2} y1={y4} x2={G.x + G.w + 18} y2={y4 + 20} stroke={K.r4} strokeWidth={2.5} />
          <HText x={G.x + G.w + 26} y={y4 + 22} size={32} color={K.r4} anchor="start" weight={800}>
            R4
          </HText>
          <Tag x={1705} y={470} text="busy time sees it" color={C.green} size={26} />
        </g>

        {/* cue 1: cpu40's time, sweep by sweep (schematic) */}
        <g opacity={sk}>
          {SEGS.map(([found, w], i) => {
            const x = SEG_X[i];
            const on = phK > 0 && phx >= x && phx < x + w;
            return found ? (
              <g key={i}>
                {on && <rect x={x} y={S.y - 4} width={w} height={S.h + 8} rx={8} fill={K.busy} opacity={0.6 * phK} filter="url(#softglow)" />}
                <rect x={x + 1.5} y={S.y} width={w - 3} height={S.h} rx={6} fill={K.busy} opacity={on ? 1 : 0.8} />
              </g>
            ) : (
              <g key={i}>
                <rect x={x + 1.5} y={S.y} width={w - 3} height={S.h} rx={6} fill="#1a2238" stroke={C.line} strokeWidth={1.5} />
                {Array.from({ length: Math.floor((w - 6) / 12) }, (_, j) => (
                  <line key={j} x1={x + 9 + j * 12} y1={S.y + 16} x2={x + 9 + j * 12} y2={S.y + S.h - 16} stroke={C.muted} strokeWidth={2} opacity={on ? 0.95 : 0.45} />
                ))}
              </g>
            );
          })}
        </g>
        <g opacity={phK}>
          <line x1={phx} y1={S.y - 14} x2={phx} y2={S.y + S.h + 10} stroke={C.text} strokeWidth={3} />
          <polygon points={`${phx - 10},${S.y - 28} ${phx + 10},${S.y - 28} ${phx},${S.y - 12}`} fill={C.text} />
        </g>
        <g opacity={prog(t, T[1] + 2.2, 0.4)}>
          <line x1={SEG_X[4] + SEGS[4][1] / 2} y1={176} x2={SEG_X[4] + SEGS[4][1] / 2} y2={S.y - 4} stroke={K.busy} strokeWidth={2.5} />
          <HText x={SEG_X[4] + SEGS[4][1] / 2} y={158} size={26} color={K.busy} weight={800}>
            sweeps that found packets
          </HText>
        </g>
        <g opacity={prog(t, T[1] + 2.7, 0.4)}>
          <line x1={SEG_X[11] + SEGS[11][1] / 2} y1={176} x2={SEG_X[11] + SEGS[11][1] / 2} y2={S.y - 4} stroke={C.muted} strokeWidth={2.5} />
          <HText x={SEG_X[11] + SEGS[11][1] / 2} y={158} size={26} color={C.muted} weight={800}>
            empty polls
          </HText>
        </g>
        <Bracket x0={S.x} x1={S.x + S.w} y={S.y + S.h + 22} dir={-1} label="wall time" color={C.muted} size={24} opacity={prog(t, T[1] + 1.3, 0.4)} />
        <Tag x={S.x + S.w - 62} y={S.y + S.h + 45} text="schematic" color={C.muted} size={20} opacity={prog(t, T[1] + 1.3, 0.4)} />

        {/* cue 1: the four axes */}
        {AXES.map((a, i) => {
          const k = prog(t, a.at, 0.5);
          if (k <= 0) return null;
          const x = 60 + i * (CARD.w + CARD.gap);
          return (
            <g key={a.title} opacity={k} transform={`translate(0 ${(1 - k) * 24})`}>
              <rect x={x} y={CARD.y} width={CARD.w} height={CARD.h} rx={18} fill={C.panel} stroke={a.color} strokeWidth={2.5} />
              <circle cx={x + 50} cy={CARD.y + 52} r={28} fill={a.color} />
              <HText x={x + 50} y={CARD.y + 53} size={32} color={C.bg} halo={a.color} weight={800}>
                {String(i + 1)}
              </HText>
              <HText x={x + 94} y={CARD.y + 52} size={34} color={a.color} halo={C.panel} anchor="start" weight={800}>
                {a.title}
              </HText>
              {a.lines.map(([small, big], j) => (
                <g key={small}>
                  <HText x={x + 30} y={CARD.y + 116 + j * 88} size={24} color={C.muted} halo={C.panel} anchor="start" weight={600}>
                    {small}
                  </HText>
                  <HText x={x + 30} y={CARD.y + 154 + j * 88} size={32} color={C.text} halo={C.panel} anchor="start" weight={800}>
                    {big}
                  </HText>
                </g>
              ))}
              <PacketStream
                pts={[
                  [x + 30, CARD.y + CARD.h - 40],
                  [x + CARD.w - 30, CARD.y + CARD.h - 40],
                ]}
                travel={r * 90}
                gap={24}
                size={14}
                colorAt={(n) => ((Math.imul(n + 31 * i, 2654435761) >>> 16) % 100 < a.keep ? (a.work && n % 2 ? K.busy : K.data) : null)}
                opacity={prog(t, a.at + 0.3, 0.5)}
              />
            </g>
          );
        })}
        <Tag x={S.x + S.w - 62} y={CARD.y + CARD.h + 28} text="schematic" color={C.muted} size={20} opacity={prog(t, AXES[0].at + 0.5, 0.4)} />
      </Stage>
      <Txt x={S.x} y={334} w={S.w} size={38} weight={700} align="center" style={appear(t, T[1] + 0.55)}>
        <Rich text="**busy %** = found-packet sweeps / wall time" accent={K.busy} />
      </Txt>
    </>
  );
}

export const S02: SceneDef = {
  id: "S02",
  title: "Act 1 · The Measurement Trap",
  stage: 0,
  source: "MRV-284 H = 1 vs 2 · MRV-285 full-rate Maglev",
  dur: DUR,
  cues,
  C: Body,
};
