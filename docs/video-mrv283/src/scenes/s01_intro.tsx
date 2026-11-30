import { C, Cue, K, SceneDef, Stage, Txt, Rich, fade, prog, lerp, useRealT, useT } from "../lib";
import { CoreBox, HText, LADDER, SeqStream, Tag, rampTravel } from "./rx";

// <cues>
const cues: Cue[] = [
  [0.60, 6.36, "Can **one ARM core** receive packets fast enough that a **single in-order flow** stops being the bottleneck?", "Can one A R M core receive packets fast enough that a single, in-order flow stops being the bottleneck?"], // 0
  [6.71, 14.59, "Five single-variable steps took one CN106 RX core from **27.3 to 78.0 Mpps**: **2.86×**, on the same silicon.", "Five single-variable steps took one receive core from twenty-seven point three to seventy-eight million packets per second. Two point eight six times."], // 1
];
const DUR = 15.99; // <dur>
// </cues>

const T = cues.map((c) => c[0]);
const WIRE_Y = 440;
const CHIP = { x: 960, w: 400, h: 184 };
const BAR = { x0: 200, x1: 1720, y: 668, h: 58 };
const bx = (v: number) => BAR.x0 + (v / 90) * (BAR.x1 - BAR.x0);

function Body() {
  const t = useT();
  const r = useRealT();
  // meter: 0 -> 27.3 (S0), then -> 78.0 through the five steps
  const v = lerp(0, LADDER[0].mpps, prog(t, T[1] + 0.3, 0.9)) + (LADDER[5].mpps - LADDER[0].mpps) * prog(t, T[1] + 1.9, 4.2);
  const meter = fade(t, T[1], 1e9, 0.5);
  const travel = rampTravel(r, 150, 430, T[1] + 1.9, T[1] + 6.1) + 1700; // wire already full at t = 0
  const out = CHIP.x + CHIP.w / 2;
  return (
    <>
      <Stage>
        <defs>
          <linearGradient id="meterFill" x1="0" x2="1" y1="0" y2="0">
            <stop offset="0" stopColor={C.dim} />
            <stop offset="0.45" stopColor={C.cyan} />
            <stop offset="1" stopColor={C.yellow} />
          </linearGradient>
        </defs>
        {/* wire + in-order packet stream through one RX core */}
        <line x1={60} y1={WIRE_Y} x2={1860} y2={WIRE_Y} stroke={C.line} strokeWidth={4} opacity={fade(t, 0.2)} />
        <SeqStream
          x0={60}
          x1={1860}
          y={WIRE_Y}
          travel={travel}
          gap={74}
          size={44}
          numberFrom={out + 4}
          colorAt={(_i, x) => (x > out ? C.green : K.pay)}
          opacity={fade(t, 0.3)}
        />
        <CoreBox x={CHIP.x} y={WIRE_Y} w={CHIP.w} h={CHIP.h} label="ARM RX core" sub="CN106 · Neoverse-N2 · 2.0 GHz" size={38} subSize={23} glow={0.6 + 0.4 * Math.sin(r * 3)} opacity={fade(t, 0.2)} />
        <HText x={330} y={WIRE_Y - 66} size={24} color={C.muted} opacity={fade(t, 0.6)}>
          64 B packets in
        </HText>
        <HText x={1590} y={WIRE_Y - 66} size={24} color={C.green} opacity={fade(t, 0.9)}>
          one flow, strictly in order
        </HText>

        {/* the meter: one RX core, rx-only Mpps */}
        <g opacity={meter}>
          <rect x={BAR.x0} y={BAR.y} width={BAR.x1 - BAR.x0} height={BAR.h} rx={BAR.h / 2} fill="#121a30" stroke={C.line} strokeWidth={2.5} />
          {v > 0.3 && <rect x={BAR.x0} y={BAR.y} width={bx(v) - BAR.x0} height={BAR.h} rx={BAR.h / 2} fill="url(#meterFill)" />}
          {LADDER.map((s, i) => {
            const on = v >= s.mpps - 0.05;
            const x = bx(s.mpps);
            const up = s.id === "S2d" ? 34 : 0;
            return (
              <g key={s.id} opacity={on ? 1 : 0}>
                <line x1={x} y1={BAR.y - 14 - up} x2={x} y2={BAR.y + BAR.h} stroke={i === 5 ? C.yellow : C.text} strokeWidth={3} opacity={0.85} />
                <HText x={x} y={BAR.y - 32 - up} size={24} color={i === 5 ? C.yellow : C.text} weight={800}>
                  {s.id}
                </HText>
              </g>
            );
          })}
          <HText x={bx(LADDER[0].mpps)} y={BAR.y + BAR.h + 40} size={36} color={C.text} weight={800} opacity={prog(t, T[1] + 0.9, 0.5)}>
            27.3
          </HText>
          <HText x={bx(LADDER[5].mpps)} y={BAR.y + BAR.h + 42} size={44} color={C.yellow} weight={800} opacity={prog(t, T[1] + 6.0, 0.5)}>
            78.0 Mpps
          </HText>
          <HText x={BAR.x0} y={BAR.y + BAR.h + 100} size={22} color={C.muted} anchor="start" weight={500}>
            Mpps · one RX core · rx-only · n = 3 medians
          </HText>
          <Tag x={1790} y={BAR.y + BAR.h + 42} text="2.86×" color={C.yellow} size={44} solid opacity={prog(t, T[1] + 6.4, 0.4)} />
        </g>
      </Stage>
      <Txt x={0} y={150} w={1920} size={60} weight={800} align="center" style={{ opacity: fade(t, T[0], T[1]) }}>
        <Rich text="How fast can **one ARM core** receive?" />
      </Txt>
      <Txt x={0} y={150} w={1920} size={52} weight={800} align="center" style={{ opacity: fade(t, T[1] + 0.3) }}>
        <Rich text="Five single-variable steps, **same silicon**" accent={C.cyan} />
      </Txt>
    </>
  );
}

export const S01: SceneDef = {
  id: "S01",
  title: "MRV-283 · Making One RX Core Faster",
  stage: undefined,
  source: "CN106 DirectPush · 64 B raw Ethernet Maglev",
  dur: DUR,
  cues,
  C: Body,
};
