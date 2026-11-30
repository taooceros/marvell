import React from "react";
import { Arrow, C, Cue, K, SceneDef, Stage, clamp01, countUp, fade, lerp, lin, prog, useRealT, useT } from "../lib";
import { HText, MetaLine, Tag } from "./hrx";
import { Eye, Meter, Seg, SegStrip, Stopwatch, Zzz } from "./_Mrv285ScenesD";

// <cues>
const cues: Cue[] = [
  [0.60, 9.38, "At **1 Mpps**, spinning cpu40 still retires **19.98 G instr/s**. **R5**: `UMONITOR` the `prod_idx` line, then `UMWAIT` (wake on write) or `TPAUSE` (timed).", "At one million packets per second, a spinning core still retires twenty billion instructions per second. R five lets it sleep, with U M wait or T pause."], // 0
  [9.73, 19.75, "Sapphire Rapids gotcha: `CPU_CLK_UNHALTED` **keeps ticking** while waiting, and `UMWAIT` returns in **~0.16–0.20 µs**. So we count **instructions** and the **SMT sibling**.", "A Sapphire Rapids gotcha: the cycle counter keeps ticking while it waits, and U M wait returns within about two hundred nanoseconds. So we count instructions, and the sibling's work."], // 1
];
const DUR = 21.15; // <dur>
// </cues>

const T = cues.map((c) => c[0]);

// Overview lanes (schematic): time flows right to left past "now" at the right edge, driven by real time.
const LX0 = 270;
const LX1 = 1330;
const GAP = 212; // px between packet arrivals at 1 Mpps
const SPEED = 80; // px per real second
const WORK = 34; // px of packet work after each arrival
const SIBP = 34; // pitch of the sibling's work blocks
const LANE_BG = "#0d1428";

// R5 panels: one episode of each wait (frame px).
const PU = { x: 60, y: 414, w: 880, h: 446 }; // UMWAIT
const PT = { x: 980, y: 414, w: 880, h: 446 }; // TPAUSE
const SY = 596; // strip top
const SH = 84;
const CY = 708; // CPU_CLK_UNHALTED lane top
const CH = 28;
const U0 = PU.x + 30;
const U1 = PU.x + PU.w - 30;
const META = { x: 320, y: 484, w: 300, h: 52 }; // the armed prod_idx line
const WAKE = META.x + META.w / 2; // the card's write ends the UMWAIT band here
const P0 = PT.x + 30;
const P1 = PT.x + PT.w - 30;
const BAND = 250; // TPAUSE deadline (schematic length)
const B1 = P0 + 64;
const B2 = B1 + BAND + 14;
const B3 = B2 + BAND + 84;
const ARRIVE = B2 + 108; // a packet lands mid-deadline and waits for the timer
const PWAKE = B2 + BAND + 14; // first work after that deadline
const USEG: Seg[] = [
  { a: U0, b: U0 + 60, kind: "work" },
  { a: U0 + 64, b: U0 + 72, kind: "arm" },
  { a: U0 + 76, b: WAKE - 3, kind: "sleep" },
  { a: WAKE, b: WAKE + 66, kind: "work" },
  { a: WAKE + 70, b: WAKE + 78, kind: "arm" },
  { a: WAKE + 82, b: U1, kind: "sleep" },
];
const PSEG: Seg[] = [
  { a: P0, b: P0 + 60, kind: "work" },
  { a: B1, b: B1 + BAND, kind: "sleep" },
  { a: B1 + BAND + 3, b: B1 + BAND + 11, kind: "check" },
  { a: B2, b: B2 + BAND, kind: "sleep" },
  { a: B2 + BAND + 3, b: B2 + BAND + 11, kind: "check" },
  { a: PWAKE, b: PWAKE + 66, kind: "work" },
  { a: B3, b: P1, kind: "sleep" },
];
const USLEEP: [number, number][] = USEG.filter((s) => s.kind === "sleep").map((s) => [s.a, s.b]);
const PSLEEP: [number, number][] = PSEG.filter((s) => s.kind === "sleep").map((s) => [s.a, s.b]);

function Cursor({ x, k }: { x: number; k: number }) {
  if (k <= 0) return null;
  return <line x1={x} y1={SY - 8} x2={x} y2={SY + SH + 8} stroke={C.text} strokeWidth={3} strokeLinecap="round" opacity={k} />;
}

/** CPU_CLK_UNHALTED lane under a strip: ticks (red under sleep) and a counting head that never pauses. */
function Counter({ x0, x1, sl, rt, k }: { x0: number; x1: number; sl: [number, number][]; rt: number; k: number }) {
  if (k <= 0) return null;
  const span = x1 - x0;
  const head = x0 + ((rt * 0.55) % 1) * span;
  const ticks: React.ReactNode[] = [];
  for (let x = x0 + 6; x < x1 - 4; x += 8) {
    const z = sl.some(([a, b]) => x >= a && x <= b);
    const lit = Math.max(0, 1 - ((head - x + span) % span) / 180);
    ticks.push(<rect key={x} x={x} y={CY + 4} width={3} height={CH - 8} rx={1} fill={z ? K.bad : C.muted} opacity={0.5 + 0.5 * lit} />);
  }
  return (
    <g opacity={k}>
      <rect x={x0} y={CY} width={span} height={CH} rx={6} fill={LANE_BG} stroke={C.line} strokeWidth={1.5} />
      {ticks}
      <rect x={head - 3} y={CY - 4} width={6} height={CH + 8} rx={3} fill={C.text} />
    </g>
  );
}

/**
 * Top: cpu40 spinning between sparse packets, its throttled SMT sibling and the instructions it burns. Big while it is
 * the whole story, compact (f = 1) once the R5 panels need the room; both lanes fall asleep / recover at `A`.
 */
function Overview({ t, rt, A, f }: { t: number; rt: number; A: number; f: number }) {
  const L40 = { y: lerp(320, 168, f), h: lerp(120, 66, f) };
  const L104 = { y: lerp(560, 284, f), h: lerp(84, 46, f) };
  const m40 = L40.y + L40.h / 2;
  const m104 = L104.y + L104.h / 2;
  const now = rt * SPEED + 160;
  // right-to-left sweep: a gap at x starts morphing later the further left it sits
  const sweep = (a: number, xc: number) => prog(t, a + ((LX1 - xc) / (LX1 - LX0)) * 0.8, 0.5);
  const segs: Seg[] = [];
  const pk: { k: number; x: number; age: number }[] = [];
  const top = Math.floor(now / GAP);
  for (let k = top; k > top - 8; k--) {
    const x = LX1 - (now - k * GAP);
    if (x + GAP < LX0) break;
    const xn = k === top ? LX1 : x + GAP;
    segs.push({ a: x, b: x + WORK, kind: "work" }, { a: x + WORK + 3, b: xn - 3, kind: "spin", m: sweep(A, (x + xn) / 2) });
    pk.push({ k, x, age: now - k * GAP });
  }
  const sib: React.ReactNode[] = [];
  const top2 = Math.floor(now / SIBP);
  for (let j = top2; j > top2 - 40; j--) {
    const x = LX1 - (now - j * SIBP);
    if (x + SIBP < LX0) break;
    const u = sweep(A + 0.2, x + SIBP / 2);
    const bw = lerp(20, SIBP - 3, u);
    const a = Math.max(LX0, x);
    const b = Math.min(LX1, x + bw);
    if (b - a > 0.5) sib.push(<rect key={`b${j}`} x={a} y={L104.y + 7} width={b - a} height={L104.h - 14} rx={4} fill={K.sib} opacity={lerp(0.45, 0.9, u)} />);
    const ga = Math.max(LX0, x + bw + 1);
    const gb = Math.min(LX1, x + SIBP - 1);
    if (gb - ga > 0.5 && u < 1) sib.push(<rect key={`g${j}`} x={ga} y={L104.y + 7} width={gb - ga} height={L104.h - 14} rx={2} fill={K.busy} opacity={0.4 * (1 - u)} />);
  }
  return (
    <>
      <g opacity={fade(t, T[0] - 0.2)}>
        <Tag x={125} y={m40 - 54} text="schematic" color={C.muted} size={20} />
        <HText x={60} y={m40 - 9} size={lerp(38, 32, f)} color={K.host} anchor="start" weight={800} mono>
          cpu40
        </HText>
        <Tag x={113} y={m40 + 33} text="1 Mpps" color={K.slot} size={22} />
        <rect x={LX0} y={L40.y} width={LX1 - LX0} height={L40.h} rx={10} fill={LANE_BG} />
        <SegStrip segs={segs} y={L40.y} h={L40.h} lo={LX0} hi={LX1} />
        <rect x={LX0} y={L40.y} width={70} height={L40.h} fill="url(#s09fade)" />
        <rect x={LX0} y={L40.y} width={LX1 - LX0} height={L40.h} rx={10} fill="none" stroke={C.line} strokeWidth={2} />
        {pk.map(({ k, x, age }) => {
          if (x < LX0 || x > LX1) return null;
          const d = clamp01(age / 40);
          const y = lerp(L40.y - 38, L40.y - 16, 1 - (1 - d) * (1 - d));
          return (
            <g key={`p${k}`} opacity={clamp01((x - LX0) / 60) * clamp01(age / 8)}>
              <line x1={x} y1={y + 9} x2={x} y2={L40.y} stroke={K.slot} strokeWidth={2.5} />
              <rect x={x - 9} y={y - 9} width={18} height={18} rx={4} fill={K.slot} />
            </g>
          );
        })}
      </g>
      <g opacity={fade(t, T[0] + 0.3)}>
        <HText x={60} y={m104 - 9} size={lerp(32, 28, f)} color={K.sib} anchor="start" weight={800} mono>
          cpu104
        </HText>
        <HText x={60} y={m104 + 23} size={20} color={C.muted} anchor="start" weight={600}>
          SMT sibling
        </HText>
        <rect x={LX0} y={L104.y} width={LX1 - LX0} height={L104.h} rx={10} fill={LANE_BG} />
        {sib}
        <rect x={LX0} y={L104.y} width={70} height={L104.h} fill="url(#s09fade)" />
        <rect x={LX0} y={L104.y} width={LX1 - LX0} height={L104.h} rx={10} fill="none" stroke={C.line} strokeWidth={2} />
        <Tag x={LX0 + 82} y={m104} text="throttled" color={K.sib} size={22} opacity={1 - prog(t, A + 0.4, 0.5)} />
      </g>
      <g opacity={fade(t, T[0] + 2.4, T[1] + 7.0)}>
        <HText x={1600} y={m40 - 3} size={lerp(120, 100, f)} color={K.busy} weight={800}>
          {countUp(t, T[0] + 2.5, 1.2, 19.98, 2)}
        </HText>
        <HText x={1600} y={m40 + lerp(80, 63, f)} size={28} weight={700}>
          G instructions/s
        </HText>
        <Tag x={1600} y={m40 + lerp(128, 109, f)} text="spinning" color={K.busy} size={22} />
      </g>
    </>
  );
}

/** UMWAIT: UMONITOR arms the prod_idx line (eye); the band sleeps until the card writes it, then wakes. */
function UmwaitPanel({ t, rt, R5, cut }: { t: number; rt: number; R5: number; cut: number }) {
  const k = fade(t, R5 + 0.5);
  if (k <= 0) return null;
  const s = R5 + 0.9;
  const tw = s + 1.1; // the band reaches the card's write
  const x = t < tw + 0.15 ? lerp(U0, WAKE - 3, lin(t, s, 1.1)) : lerp(WAKE - 3, U1, lin(t, tw + 0.15, 0.9));
  const pulse = prog(t, tw - 0.25, 0.12) * (1 - prog(t, tw + 0.2, 0.8));
  return (
    <g opacity={k}>
      <HText x={U0} y={452} size={32} color={K.sleep} anchor="start" weight={800} mono>
        UMWAIT
      </HText>
      <HText x={U0 + 136} y={454} size={24} color={C.muted} anchor="start" weight={600}>
        wake on write
      </HText>
      <Tag x={159} y={510} text="UMONITOR" color={K.meta} size={22} mono />
      <Eye x={270} y={510} open={prog(t, R5 + 0.7, 0.35)} />
      <MetaLine x={META.x} y={META.y} w={META.w} h={META.h} value="n" pulse={pulse} />
      <Tag x={846} y={510} text="card" color={K.card} size={22} />
      <Arrow x1={804} y1={510} x2={META.x + META.w + 12} y2={510} color={K.card} w={4} k={prog(t, tw - 0.5, 0.3)} />
      <Arrow x1={WAKE} y1={META.y + META.h + 4} x2={WAKE} y2={SY - 4} color={K.meta} w={4} k={prog(t, tw - 0.2, 0.3)} />
      <rect x={U0} y={SY} width={U1 - U0} height={SH} rx={10} fill={LANE_BG} stroke={C.line} strokeWidth={2} />
      <SegStrip segs={USEG.map((g) => (g.kind === "sleep" ? { ...g, cut } : g))} y={SY} h={SH} lo={U0} hi={x} />
      <Cursor x={x} k={fade(t, s, tw + 1.0, 0.15)} />
      <Zzz x={300} y={SY - 14} rt={rt} k={clamp01((x - 300) / 40) * (1 - cut)} />
    </g>
  );
}

/** TPAUSE: fixed-length sleeps on a timer; a packet that lands mid-deadline waits for it to expire. */
function TpausePanel({ t, rt, R5 }: { t: number; rt: number; R5: number }) {
  const k = fade(t, R5 + 0.8);
  if (k <= 0) return null;
  const s = R5 + 1.2;
  const d = 2.0;
  const x = lerp(P0, P1, lin(t, s, d));
  const band = [B1, B2, B3].find((b) => x >= b && x <= b + BAND);
  const turn = t > s + d ? (P1 - B3) / BAND + (t - s - d) * 0.8 : band !== undefined ? (x - band) / BAND : 0;
  const arr = clamp01((x - ARRIVE) / 34);
  return (
    <g opacity={k}>
      <HText x={P0} y={452} size={32} color={K.sleep} anchor="start" weight={800} mono>
        TPAUSE
      </HText>
      <HText x={P0 + 136} y={454} size={24} color={C.muted} anchor="start" weight={600}>
        timed
      </HText>
      <Stopwatch x={1038} y={512} turn={turn} />
      <Tag x={1162} y={510} text="1 µs / 5 µs" color={K.sleep} size={24} />
      <rect x={P0} y={SY} width={P1 - P0} height={SH} rx={10} fill={LANE_BG} stroke={C.line} strokeWidth={2} />
      <SegStrip segs={PSEG} y={SY} h={SH} lo={P0} hi={x} />
      <Cursor x={x} k={fade(t, s, s + d - 0.1, 0.15)} />
      {arr > 0 && (
        <g>
          {x > ARRIVE + 14 && <line x1={ARRIVE + 12} y1={SY - 16} x2={Math.min(x, PWAKE)} y2={SY - 16} stroke={K.slot} strokeWidth={2.5} strokeDasharray="6 6" />}
          <rect x={ARRIVE - 9} y={lerp(SY - 52, SY - 25, 1 - (1 - arr) * (1 - arr))} width={18} height={18} rx={4} fill={K.slot} opacity={arr} />
          <Arrow x1={PWAKE + 3} y1={SY - 16} x2={PWAKE + 3} y2={SY + 4} color={K.slot} w={3} head={10} k={clamp01((x - PWAKE) / 20)} />
        </g>
      )}
      <Zzz x={1290} y={SY - 14} rt={rt} k={clamp01((x - 1290) / 40)} />
    </g>
  );
}

function Body() {
  const t = useT();
  const rt = useRealT();
  const R5 = T[0] + 5.2; // "R5 lets it sleep": the overview shrinks to the top, the panels come in
  const A = T[1] + 8.3; // the overview core sleeps, meters react
  const cK = fade(t, T[1] + 0.3);
  const cut = prog(t, T[1] + 4.4, 0.9);
  const mIn = prog(t, T[1] + 7.5, 0.6);
  return (
    <Stage>
      <defs>
        <linearGradient id="s09fade" x1="0" x2="1" y1="0" y2="0">
          <stop offset="0" stopColor={LANE_BG} stopOpacity={1} />
          <stop offset="1" stopColor={LANE_BG} stopOpacity={0} />
        </linearGradient>
      </defs>
      <Overview t={t} rt={rt} A={A} f={prog(t, R5 - 0.3, 0.8)} />

      {/* R5: two ways to wait */}
      <g opacity={fade(t, R5 + 0.4)}>
        <rect x={PU.x} y={PU.y} width={PU.w} height={PU.h} rx={18} fill="#10162b" stroke={K.sleep} strokeOpacity={0.5} strokeWidth={2} />
        <rect x={PT.x} y={PT.y} width={PT.w} height={PT.h} rx={18} fill="#10162b" stroke={K.sleep} strokeOpacity={0.5} strokeWidth={2} />
      </g>
      <UmwaitPanel t={t} rt={rt} R5={R5} cut={cut} />
      <TpausePanel t={t} rt={rt} R5={R5} />
      <g opacity={fade(t, R5 + 2.9)}>
        <path d="M 500 412 L 500 388 L 1420 388 L 1420 412" fill="none" stroke={K.sleep} strokeWidth={2.5} strokeOpacity={0.7} />
        <Tag x={960} y={388} text="C0.1 / C0.2" color={K.sleep} size={24} />
      </g>

      {/* gotcha: the cycle counter never stops, UMWAIT returns early */}
      <Counter x0={U0} x1={U1} sl={USLEEP} rt={rt} k={cK} />
      <Counter x0={P0} x1={P1} sl={PSLEEP} rt={rt + 0.6} k={cK} />
      <g opacity={cK}>
        <HText x={U0} y={CY + CH + 28} size={22} anchor="start" weight={700} mono>
          CPU_CLK_UNHALTED
        </HText>
        <HText x={P0} y={CY + CH + 28} size={22} anchor="start" weight={700} mono>
          CPU_CLK_UNHALTED
        </HText>
      </g>
      <Tag x={U1 - 98} y={CY + CH + 28} text="unhalted 100%" color={K.bad} size={22} opacity={prog(t, T[1] + 2.2, 0.4)} />
      <Tag x={P1 - 98} y={CY + CH + 28} text="unhalted 100%" color={K.bad} size={22} opacity={prog(t, T[1] + 2.4, 0.4)} />
      <HText x={U0} y={CY + CH + 84} size={26} anchor="start" weight={700} opacity={prog(t, T[1] + 5.0, 0.5)}>
        returns in <tspan fill={K.sleep}>~0.16–0.20 µs</tspan> · <tspan fill={K.meta}>CF = 0</tspan>
      </HText>

      {/* so measure what sleeping actually saves */}
      {mIn > 0 && (
        <g opacity={mIn} transform={`translate(${(1 - mIn) * 90},0)`}>
          <Meter x={1390} y={208} w={460} label="instructions retired" level={lerp(1, 0.06, prog(t, A, 1.0))} color={K.busy} />
          <Meter x={1390} y={310} w={460} label="SMT sibling cpu104" level={lerp(0.867, 0.979, prog(t, A + 0.2, 1.0))} color={K.sib} />
        </g>
      )}
      <Tag x={1620} y={142} text="measure these instead" color={C.yellow} size={22} opacity={prog(t, T[1] + 8.4, 0.4)} />
    </Stage>
  );
}

export const S09: SceneDef = {
  id: "S09",
  title: "Act 4 · R5: Let the Idle Core Sleep",
  stage: 3,
  source: "split_1_4 · 1 ring · H = 1 · low load",
  dur: DUR,
  cues,
  C: Body,
};
