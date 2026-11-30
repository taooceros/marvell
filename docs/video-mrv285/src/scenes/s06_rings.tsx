import { C, Cue, K, SceneDef, Stage, lerp, prog, useRealT, useT } from "../lib";
import { BarChart, BarDef, CoreGauge, HBar, HText, PURE, TB, Tag, Testbed } from "./hrx";

// <cues>
const cues: Cue[] = [
  [0.60, 7.48, "**R3**: fewer rings to sweep. 8 rings **47.0%** → 4 rings **45.4%** → 1 ring **37.7%** → 1 ring, 1 writer **32.2%**.", "R three sweeps fewer rings: from eight rings at forty-seven percent, down to one ring with a single writer, at thirty-two."], // 0
  [7.83, 15.89, "That is **7.2 cycles = 1.84 ns** per packet at **174.7 Mpps**: about **18.4%** of one core per **100 Mpps**.", "That is seven point two cycles, one point eight four nanoseconds per packet: about eighteen percent of a core per hundred million packets per second."], // 1
  [16.24, 24.06, "On the real **100 GbE** wire (**98.8–99.0 Mpps** from mercury, 4 rings): R2 cuts busy **74.5% → 33.4%**.", "And on the real hundred-gig wire, at about ninety-nine million packets per second, R two cuts busy time from seventy-five to thirty-three percent."], // 2
];
const DUR = 25.46; // <dur>
// </cues>

const T = cues.map((c) => c[0]);

// card-synthesized sweeps under R2, fewest rings last
const BARS: BarDef[] = [
  { label: "8 rings", value: PURE.ring8.busy, text: "47.0%", color: K.r2 },
  { label: "4 rings", value: PURE.r2.busy, text: "45.4%", color: K.r2 },
  { label: "1 ring", sub: "4 writers", value: PURE.ring1x4.busy, text: "37.7%", color: K.r3 },
  { label: "1 ring", sub: "1 writer", value: PURE.ring1.busy, text: "32.2%", color: K.r3 },
];
// ring-stack icon above each bar: rx_zone rings swept by cpu40, writers = CN106 cores feeding them
const ICONS = [
  { rings: 8, writers: 8 },
  { rings: 4, writers: 4 },
  { rings: 1, writers: 4 },
  { rings: 1, writers: 1 },
];
const GROW = [1.0, 2.2, 3.4, 4.6]; // bar i grows at T[0] + GROW[i]
const Y0 = 770; // chart axis
const Y1 = 330; // 100 %
const ICON_Y = 425;
// cue 2: the real wire
const TB_S = 0.85;
const TB_DX = 960 - ((TB.gen.x + TB.host.x + TB.host.w) * TB_S) / 2;
const TB_DY = 310;
const HB_X = 520;
const HB_LEN = 1100;
const HB_Y = [574, 690];

/** Ring-stack icon centred at (cx, cy): `rings` rx_zone rings (cyan) fed by `writers` CN106 cores (teal arrows from the left). */
function RingStack({ cx, cy, rings, writers, s, k }: { cx: number; cy: number; rings: number; writers: number; s: number; k: number }) {
  if (k <= 0) return null;
  const rh = rings > 4 ? 11 : rings > 1 ? 18 : 28;
  const gap = rings > 4 ? 6 : 9;
  const top = -(rings * rh + (rings - 1) * gap) / 2;
  const ringY = Array.from({ length: rings }, (_, i) => top + i * (rh + gap) + rh / 2);
  return (
    <g transform={`translate(${cx},${cy}) scale(${s})`} opacity={k}>
      {Array.from({ length: writers }, (_, j) => {
        const hy = rings > 1 ? ringY[j] : 0;
        const ty = rings > 1 ? ringY[j] : writers > 1 ? -42 + (j * 84) / (writers - 1) : 0;
        const a = Math.atan2(hy - ty, 58);
        return (
          <g key={j}>
            <rect x={-108} y={ty - 4} width={8} height={8} rx={2} fill={K.card} />
            <line x1={-100} y1={ty} x2={-50} y2={ty + (hy - ty) * (50 / 58)} stroke={K.card} strokeWidth={2.5} />
            <polygon points={`-42,${hy} ${-42 - 10 * Math.cos(a - 0.5)},${hy - 10 * Math.sin(a - 0.5)} ${-42 - 10 * Math.cos(a + 0.5)},${hy - 10 * Math.sin(a + 0.5)}`} fill={K.card} />
          </g>
        );
      })}
      {ringY.map((y, i) => (
        <g key={i}>
          <rect x={-36} y={y - rh / 2} width={136} height={rh} rx={4} fill="#101831" stroke={K.slot} strokeWidth={2} />
          {Array.from({ length: 7 }, (_, j) => (
            <line key={j} x1={-36 + (j + 1) * 17} y1={y - rh / 2 + 2} x2={-36 + (j + 1) * 17} y2={y + rh / 2 - 2} stroke={K.slot} strokeWidth={1} opacity={0.45} />
          ))}
        </g>
      ))}
    </g>
  );
}

function Body() {
  const t = useT();
  const r = useRealT();
  const out2 = 1 - prog(t, T[2], 0.5); // card-synthesized view leaves for the real wire
  // cue 1 squeezes the chart to the left to make room for the per-packet numbers
  const c = prog(t, T[1], 0.8);
  const x0 = lerp(260, 200, c);
  const x1 = lerp(1700, 1000, c);
  const slot = (x1 - x0) / BARS.length;
  const dim = prog(t, T[0] + 5.6, 0.5);
  const fill = prog(t, T[1] + 4.0, 1.0);
  const wire = prog(t, T[2] + 0.4, 0.6);

  return (
    <Stage>
      {/* cue 0: busy % falls with every ring the core no longer sweeps */}
      <g opacity={out2}>
        <HText x={x0 - 60} y={Y1 - 44} size={26} color={C.muted} anchor="start" weight={600}>
          cpu40 busy
        </HText>
        <BarChart x0={x0} x1={x1} y0={Y0} y1={Y1} bars={BARS} show={GROW.map((g) => prog(t, T[0] + g, 0.7))} hi={3} dim={dim} ticks={[50, 100]} unit="%" barW={slot * 0.5} valueSize={34} labelSize={26} subSize={22} />
        {ICONS.map((ic, i) => (
          <RingStack key={i} cx={x0 + slot * (i + 0.5)} cy={ICON_Y} rings={ic.rings} writers={ic.writers} s={lerp(1.25, 0.8, c)} k={prog(t, T[0] + GROW[i] - 0.2, 0.4) * (i === 3 ? 1 : 1 - 0.6 * dim)} />
        ))}
      </g>

      {/* cue 1: what one ring and one writer cost per packet */}
      <g opacity={out2}>
        <HText x={1090} y={290} size={84} weight={800} color={C.yellow} anchor="start" opacity={prog(t, T[1] + 0.5, 0.5)}>
          7.2 cycles
        </HText>
        <HText x={1094} y={380} size={48} weight={800} anchor="start" opacity={prog(t, T[1] + 1.8, 0.5)}>
          = 1.84 ns / packet
        </HText>
        <HText x={1094} y={450} size={30} color={C.muted} weight={600} anchor="start" opacity={prog(t, T[1] + 3.0, 0.5)}>
          at 174.7 Mpps
        </HText>
        <CoreGauge x={1640} y={270} w={180} h={360} pct={18.4 * fill} label="per 100 Mpps" num={false} k={prog(t, T[1] + 3.6, 0.4)} />
        <HText x={1730} y={450} size={44} weight={800} opacity={prog(t, T[1] + 5.0, 0.4)}>
          18.4%
        </HText>
        <HText x={1730} y={662} size={24} color={C.muted} weight={600} opacity={prog(t, T[1] + 3.6, 0.4)}>
          of one core
        </HText>
        <Tag x={1330} y={700} text="R0 99.3% → R3 32.2% · 3.1×" color={K.r3} size={28} opacity={prog(t, T[1] + 6.0, 0.4)} />
      </g>

      {/* cue 2: the real 100 GbE wire, 4 rings */}
      <Testbed dx={TB_DX} dy={TB_DY} s={TB_S} k={wire} fwd={r * 160} rings={4} hostSub="busy %" />
      <HText x={TB_DX + (TB.gen.x + TB.gen.w / 2) * TB_S} y={TB_DY + (TB.h / 2) * TB_S + 40} size={26} weight={700} opacity={prog(t, T[2] + 1.8, 0.5)}>
        mercury txonly · 98.8–99.0 Mpps
      </HText>
      <g opacity={prog(t, T[2] + 3.8, 0.4)}>
        <HText x={HB_X} y={HB_Y[0] - 40} size={26} color={C.muted} anchor="start" weight={600}>
          cpu40 busy · 4 rings
        </HText>
        <HText x={HB_X + HB_LEN} y={HB_Y[0] - 40} size={20} color={C.muted}>
          100%
        </HText>
        {HB_Y.map((y) => (
          <rect key={y} x={HB_X} y={y} width={HB_LEN} height={72} rx={10} fill={K.free} fillOpacity={0.1} stroke={K.free} strokeOpacity={0.35} strokeWidth={1.5} />
        ))}
      </g>
      <HBar x={HB_X} y={HB_Y[0]} len={HB_LEN * 0.7446} k={prog(t, T[2] + 4.2, 0.8)} h={72} color={K.r0} label="R0" value="74.5%" labelSize={34} valueSize={44} opacity={prog(t, T[2] + 4.0, 0.3)} />
      <HBar x={HB_X} y={HB_Y[1]} len={HB_LEN * 0.3342} k={prog(t, T[2] + 5.2, 0.8)} h={72} color={K.r2} label="R2" value="33.4%" labelSize={34} valueSize={44} opacity={prog(t, T[2] + 5.0, 0.3)} />
    </Stage>
  );
}

export const S06: SceneDef = {
  id: "S06",
  title: "Act 2 · R3: Fewer Rings",
  stage: 1,
  source: "rx-sink · R2 · card-synthesized / real wire",
  dur: DUR,
  cues,
  C: Body,
};
