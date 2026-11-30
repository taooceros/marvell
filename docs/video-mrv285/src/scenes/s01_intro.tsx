import { Arrow, C, Cue, K, Rich, SceneDef, STEP, Stage, Txt, appear, fade, lerp, pop, prog, useRealT, useT } from "../lib";
import { CoreGauge, HText, PURE, TB, Tag, Testbed } from "./hrx";
import { Bracket, Chip, Pop } from "./_Mrv285ScenesA";

// <cues>
const cues: Cue[] = [
  [0.60, 7.96, "One host core already runs stateful Maglev at **96.4 Mpps** (MRV-284). How much of that core does **receiving** cost?", "One host core already runs stateful Maglev at ninety-six point four million packets per second. How much of that core does receiving cost?"], // 0
  [8.31, 15.93, "Five single-variable steps, **R1 → R5**. The first three cut pure receive from **99.3%** of the core to **32.2%**: **3.1×** less.", "Five single-variable steps. The first three cut pure receive from ninety-nine percent of the core to thirty-two: three point one times less."], // 1
];
const DUR = 17.33; // <dur>
// </cues>

const T = cues.map((c) => c[0]);
const TB_DY = 500;
/** cpu40 box inside the Testbed (s = 1, dx = 0) in frame px: the cue-1 gauge grows out of it. */
const CPU = { x: TB.host.x + 370, y: TB_DY - TB.h / 2 + 50, w: 230, h: TB.h - 70 };
/** The big cpu40 gauge of cue 1 (CoreGauge inner padding is 8 px at this width). */
const G = { x: 760, y: 360, w: 400, h: 460 };
const levelY = (pct: number) => G.y + 8 + (G.h - 16) * (1 - pct / 100);
/** Step chips R1..R5. */
const CH = { y: 245, w: 150, h: 76, gap: 70, x0: 445 };
const chipCx = (i: number) => CH.x0 + CH.w / 2 + i * (CH.w + CH.gap);
const TAG_W = 9 * 0.58 * 50 + 50 * 1.3; // Tag width of "3.1× less" at size 50

function Body() {
  const t = useT();
  const r = useRealT();
  // cue 0: the testbed at full rate, then "how much is receiving?"
  const out0 = 1 - prog(t, T[1], 0.5);
  const tb = fade(t, 0.1) * out0;
  const glow = prog(t, T[0] + 4.8, 0.5) * out0;
  const pulse = 0.6 + 0.4 * Math.sin(r * 4.2);
  const ask = prog(t, T[0] + 5.3, 0.4) * out0;
  // cue 1: the cpu40 box grows into a big busy gauge; R0 99.3% -> R3 32.2%
  const gk = prog(t, T[1], 0.3);
  const m = prog(t, T[1] + 0.05, 1.0);
  const gx = lerp(CPU.x, G.x, m);
  const gy = lerp(CPU.y, G.y, m);
  const gw = lerp(CPU.w, G.w, m);
  const gh = lerp(CPU.h, G.h, m);
  const drop = prog(t, T[1] + 1.9, 2.5);
  const busy = lerp(PURE.r0.busy, PURE.ring1.busy, drop);
  const shown = `${lerp(99.3, 32.2, drop).toFixed(1)}%`;
  const ladder = prog(t, T[1] + 1.75, 0.5);
  const ghost = prog(t, T[1] + 2.1, 0.4);
  const atR3 = prog(t, T[1] + 4.4, 0.4);
  const span = prog(t, T[1] + 5.3, 0.5);
  const less = pop(t, T[1] + 5.6, 0.5);
  const y99 = levelY(PURE.r0.busy);
  const y32 = levelY(PURE.ring1.busy);
  const tagX = G.x + G.w + 84 + TAG_W / 2;
  return (
    <>
      <Stage>
        <Testbed dy={TB_DY} k={tb} fwd={r * 160} back={r * 160} hostSub="stateful Maglev" />
        {glow > 0 && (
          <g opacity={glow}>
            <rect x={CPU.x - 10} y={CPU.y - 10} width={CPU.w + 20} height={CPU.h + 20} rx={22} fill="none" stroke={K.busy} strokeWidth={12} opacity={0.55 * pulse} filter="url(#softglow)" />
            <rect x={CPU.x - 6} y={CPU.y - 6} width={CPU.w + 12} height={CPU.h + 12} rx={18} fill="none" stroke={K.busy} strokeWidth={4} />
          </g>
        )}
        <Arrow x1={1480} y1={712} x2={1636} y2={596} color={K.busy} w={4} head={16} k={ask} opacity={out0} />

        {/* cue 1: step chips R1..R5, the first three bracketed */}
        {[1, 2, 3, 4, 5].map((s, i) => (
          <Pop key={s} cx={chipCx(i)} cy={CH.y} s={pop(t, T[1] + 0.5 + 0.16 * i, 0.45)}>
            <Chip x={chipCx(i)} y={CH.y} w={CH.w} h={CH.h} rx={18} text={`R${s}`} color={STEP[s]} size={40} lit={i < 3 ? ladder : 0} opacity={i < 3 ? 1 : 1 - 0.55 * ladder} />
          </Pop>
        ))}
        {[0, 1, 2, 3].map((i) => (
          <Arrow key={i} x1={chipCx(i) + CH.w / 2 + 12} y1={CH.y} x2={chipCx(i + 1) - CH.w / 2 - 12} y2={CH.y} color={C.muted} w={3} head={12} k={prog(t, T[1] + 0.62 + 0.16 * i, 0.3)} opacity={i < 2 ? 1 : 1 - 0.55 * ladder} />
        ))}
        <Bracket x0={chipCx(0) - CH.w / 2} x1={chipCx(2) + CH.w / 2} y={CH.y - CH.h / 2 - 18} dir={1} label="pure RX ladder" color={C.cyan} size={28} opacity={ladder} />

        {/* cue 1: the gauge */}
        {gk > 0 && <CoreGauge x={gx} y={gy} w={gw} h={gh} pct={busy} label="" numText={shown} k={gk} />}
        <HText x={gx + gw / 2} y={gy - 28} size={30} color={K.host} weight={800} mono opacity={prog(t, T[1] + 0.6, 0.4)}>
          cpu40
        </HText>
        <g opacity={ghost}>
          <line x1={G.x - 26} y1={y99} x2={G.x + G.w + 26} y2={y99} stroke={C.text} strokeWidth={3} strokeDasharray="10 8" opacity={0.75} />
          <HText x={G.x - 40} y={y99} size={44} color={C.text} anchor="end" weight={800}>
            99.3%
          </HText>
          <HText x={G.x - 196} y={y99} size={34} color={K.r0} anchor="end" weight={800}>
            R0
          </HText>
        </g>
        <HText x={G.x - 40} y={y32} size={34} color={K.r3} anchor="end" weight={800} opacity={atR3}>
          R3
        </HText>
        <Arrow x1={G.x + G.w + 52} y1={y99 + 8} x2={G.x + G.w + 52} y2={y32 - 6} color={C.yellow} w={5} head={18} k={span} />
        <Pop cx={tagX} cy={(y99 + y32) / 2} s={less}>
          <Tag x={tagX} y={(y99 + y32) / 2} text="3.1× less" color={C.yellow} size={50} solid />
        </Pop>
      </Stage>
      <Txt x={0} y={140} w={1920} size={58} weight={800} align="center" style={appear(t, T[0] + 0.2, T[1])}>
        <Rich text="One host core: **96.4 Mpps** of stateful Maglev" />
        <span
          style={{
            display: "inline-block",
            marginLeft: 26,
            padding: "2px 16px",
            border: `2px solid ${C.muted}`,
            borderRadius: 999,
            fontSize: 26,
            fontWeight: 800,
            color: C.muted,
            verticalAlign: "middle",
            opacity: prog(t, T[0] + 1.0, 0.5),
          }}
        >
          MRV-284
        </span>
      </Txt>
      <Txt x={0} y={690} w={1920} size={54} weight={800} align="center" style={appear(t, T[0] + 5.1, T[1])}>
        <Rich text="How much of it is just **receiving**?" />
      </Txt>
    </>
  );
}

export const S01: SceneDef = {
  id: "S01",
  title: "MRV-285 · How Low Can Host RX CPU Go?",
  stage: undefined,
  source: "saturn cpu40 · CN106 · mercury · 64 B Maglev",
  dur: DUR,
  cues,
  C: Body,
};
