import { C, Cue, K, SceneDef, Stage, clamp01, fade, lerp, lin, prog, useT } from "../lib";
import { CoreGauge, HText, Tag, mix } from "./hrx";
import { MiniStrip } from "./_Mrv285ScenesD";

// <cues>
const cues: Cue[] = [
  [0.60, 9.20, "**UMWAIT C0.2**: p50 **+0 µs** (mean ≈ **+20 ns**), instructions **÷17.5** at W = 1; sibling cpu104 **86.7% → 92.6%** at 1 Mpps.", "U M wait adds no measurable latency, about twenty nanoseconds, cuts instructions seventeen-fold, and lifts the sibling from eighty-seven to ninety-three percent."], // 0
  [9.55, 18.03, "**TPAUSE C0.2, 1 µs**: **+0.40–0.50 µs**, instructions **÷94.3**; sibling back to **97.9%** at 1 Mpps, **92.5%** at 10 Mpps.", "T pause for one microsecond costs about half a microsecond, but cuts instructions ninety-four times, and the sibling gets back ninety-eight percent of its speed."], // 1
];
const DUR = 19.43; // <dur>
// </cues>

const T = cues.map((c) => c[0]);

// One column per way to wait; each new column starts as a copy of "spin" and morphs to its own value.
const CW = 460;
const COLS: { x: number; title: string; color: string; mode: "spin" | "umwait" | "tpause" }[] = [
  { x: 430, title: "spin", color: K.busy, mode: "spin" },
  { x: 915, title: "UMWAIT C0.2", color: K.sleep, mode: "umwait" },
  { x: 1400, title: "TPAUSE C0.2 · 1 µs", color: K.sleep, mode: "tpause" },
];
const PANEL = "#10172b";
const BAR = 400; // px of the longest bar in a cell
const LAT_MAX = 5; // µs at BAR px
const LAT_TXT = ["4.55 µs", "4.55 µs", "4.95 µs"];
const INS = [22.57, 1.29, 0.24]; // G instructions/s retired by cpu40 at W = 1
const INS_TXT = ["22.57 G/s", "1.29 G/s", "0.24 G/s"];
const SIB = [86.7, 92.6, 97.9]; // cpu104 share of its solo rate, cpu40 at 1 Mpps
const SIB_TXT = ["86.7%", "92.6%", "97.9%"];
const GY = 630; // sibling gauge top
const GH = 212;
const Y925 = GY + 6 + (GH - 12) * (1 - 0.925); // 92.5% level inside the gauge (CoreGauge pads 6 px at w = 150)

function Body() {
  const t = useT();
  const cin = [T[0], T[0] + 0.4, T[1]];
  const tl = [T[0] + 0.6, T[0] + 1.3, T[1] + 0.6]; // latency beats
  const ti = [T[0] + 3.5, T[0] + 4.3, T[1] + 3.4]; // instruction beats
  const ts = [T[0] + 5.6, T[0] + 6.2, T[1] + 5.3]; // sibling beats
  const rowX1 = lerp(1375, 1860, fade(t, T[1]));
  return (
    <Stage>
      <g opacity={fade(t, T[0] + 0.3)}>
        <HText x={60} y={268} size={30} anchor="start" weight={800}>
          latency p50
        </HText>
        <HText x={60} y={304} size={22} color={C.muted} anchor="start" weight={600}>
          W = 1
        </HText>
      </g>
      <g opacity={fade(t, ti[0] - 0.2)}>
        <HText x={60} y={456} size={30} anchor="start" weight={800}>
          instructions
        </HText>
        <HText x={60} y={492} size={22} color={C.muted} anchor="start" weight={600}>
          retired by cpu40 · W = 1
        </HText>
      </g>
      <g opacity={fade(t, ts[0] - 0.3)}>
        <HText x={60} y={652} size={30} anchor="start" weight={800}>
          sibling cpu104
        </HText>
        <HText x={60} y={690} size={22} color={C.muted} anchor="start" weight={600}>
          kept at 1 Mpps
        </HText>
        <HText x={60} y={722} size={22} color={C.muted} anchor="start" weight={600}>
          of its solo 912.64 Mops/s
        </HText>
      </g>

      {/* the TPAUSE slot waits, dashed, until cue 1 fills it */}
      <rect x={COLS[2].x} y={128} width={CW} height={742} rx={18} fill="none" stroke={K.sleep} strokeOpacity={0.4} strokeWidth={2} strokeDasharray="12 10" opacity={fade(t, T[0] + 0.8, T[1])} />
      {COLS.map((c, i) => {
        const k = fade(t, cin[i]);
        if (k <= 0) return null;
        const lx = c.x + 30;
        // a value appears only once its bar / gauge has (almost) reached it
        const show = (done: number) => clamp01((done - 0.85) / 0.15);
        const g = prog(t, tl[i], 0.6);
        const ext = i === 2 ? prog(t, tl[i] + 0.8, 0.6) : 0;
        const gi = prog(t, ti[i], i === 0 ? 0.6 : 0.3);
        const sh = i === 0 ? 0 : prog(t, ti[i] + 0.35, 0.9);
        const gs = prog(t, ts[i], 0.7);
        const up = i === 0 ? 0 : prog(t, ts[i] + 0.8, 0.9);
        return (
          <g key={c.mode} opacity={k}>
            <rect x={c.x} y={128} width={CW} height={742} rx={18} fill={PANEL} stroke={c.color} strokeOpacity={0.45} strokeWidth={2} />
            <HText x={c.x + CW / 2} y={164} size={30} color={c.color} weight={800} halo={PANEL}>
              {c.title}
            </HText>
            <MiniStrip x={lx} y={194} w={BAR} mode={c.mode} k={lin(t, cin[i] + 0.2, 0.9)} />

            {/* latency p50, W = 1 */}
            <HText x={lx} y={268} size={52} weight={800} anchor="start" halo={PANEL} opacity={show(i === 2 ? ext : g)}>
              {LAT_TXT[i]}
            </HText>
            {g > 0 && <rect x={lx} y={300} width={(BAR * 4.55 * g) / LAT_MAX} height={20} rx={6} fill={K.host} />}
            {ext > 0 && <rect x={lx + (BAR * 4.55) / LAT_MAX} y={300} width={(BAR * 0.4 * ext) / LAT_MAX} height={20} rx={4} fill={K.bad} />}
            {i === 1 && <Tag x={lx + 129} y={348} text="+0 · mean ≈ +20 ns" color={K.ok} size={22} opacity={prog(t, tl[1] + 1.0, 0.4)} />}
            {i === 2 && <Tag x={lx + 66} y={348} text="+0.40 µs" color={K.bad} size={22} opacity={prog(t, tl[2] + 1.5, 0.4)} />}
            {i === 2 && (
              <HText x={lx} y={386} size={22} color={C.muted} anchor="start" weight={600} halo={PANEL} opacity={prog(t, tl[2] + 2.2, 0.5)}>
                1 Mpps p50 4.65 → 5.15 µs (+0.50)
              </HText>
            )}

            {/* instructions retired, W = 1 */}
            <HText x={lx} y={456} size={52} weight={800} anchor="start" halo={PANEL} opacity={show(i === 0 ? gi : sh)}>
              {INS_TXT[i]}
            </HText>
            {i > 0 && <Tag x={lx + 322} y={456} text={i === 1 ? "÷17.5" : "÷94.3"} color={C.yellow} size={26} opacity={prog(t, ti[i] + 1.35, 0.4)} />}
            {gi > 0 && (
              <rect
                x={lx}
                y={490}
                width={Math.max(4, i === 0 ? BAR * gi : lerp(BAR, (BAR * INS[i]) / INS[0], sh))}
                height={30}
                rx={6}
                fill={i === 0 ? K.busy : mix(K.busy, K.sleep, sh)}
                opacity={i === 0 ? 1 : gi}
              />
            )}

            {/* the SMT sibling's share */}
            <CoreGauge x={lx + 4} y={GY} w={150} h={GH} pct={lerp(SIB[0] * gs, SIB[i], up)} label="cpu104" color={K.sib} num={false} free={false} k={fade(t, ts[i] - 0.3)} />
            <HText x={lx + 186} y={736} size={60} color={K.sib} weight={800} anchor="start" halo={PANEL} opacity={show(i === 0 ? gs : up)}>
              {SIB_TXT[i]}
            </HText>
            {i === 2 && (
              <g opacity={prog(t, ts[2] + 2.0, 0.5)}>
                <line x1={lx + 4} y1={Y925} x2={lx + 176} y2={Y925} stroke={C.text} strokeWidth={2.5} strokeDasharray="6 5" />
                <HText x={lx + 186} y={640} size={22} color={C.muted} anchor="start" weight={600} halo={PANEL}>
                  10 Mpps:
                </HText>
                <HText x={lx + 186} y={668} size={22} anchor="start" weight={700} halo={PANEL}>
                  sibling 92.5%
                </HText>
              </g>
            )}
          </g>
        );
      })}

      <g stroke={C.line} strokeWidth={1.5} strokeDasharray="6 8" opacity={0.8 * fade(t, T[0] + 0.3)}>
        <line x1={60} y1={412} x2={rowX1} y2={412} />
        <line x1={60} y1={566} x2={rowX1} y2={566} />
      </g>
    </Stage>
  );
}

export const S10: SceneDef = {
  id: "S10",
  title: "Act 4 · UMWAIT vs TPAUSE",
  stage: 3,
  source: "W = 1 closed loop · 1 / 10 Mpps · cpu104 = sibling",
  dur: DUR,
  cues,
  C: Body,
};
