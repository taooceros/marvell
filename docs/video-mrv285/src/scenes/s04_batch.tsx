import { Arrow, C, Cue, K, SceneDef, Stage, clamp01, countUp, fade, lerp, pop, prog, useT } from "../lib";
import { BarChart, BarDef, ByteRuler, CoreBox, CoreGauge, HText, MetaLine, PURE, Slot64, Tag } from "./hrx";

// <cues>
const cues: Cue[] = [
  [0.60, 7.72, "**R1**: sequence numbers only grow, so a stale slot never matches again. No reset: stores **3.2 → 0.2** per packet, yet busy stays **99.25%**.", "R one drops the reset, since sequence numbers only grow: almost no stores. Yet the core stays ninety-nine percent busy."], // 0
  [8.07, 17.21, "**R2** (Ensō-style): the card writes up to **64 untouched frames**, `dmb oshst`, then **one 64 B `prod_idx` line**. The host reads one index.", "R two, like Enso: the card writes up to sixty-four untouched frames, a store barrier, then one producer index. The host reads it once, and walks the slots."], // 1
  [17.56, 25.02, "No per-packet poll, check or reset: busy **99.3% → 45.4%**, **21.8 → 10.1 cycles** per packet.", "No per-packet poll, check or reset: forty-five percent busy instead of ninety-nine, ten cycles per packet instead of twenty-two."], // 2
  [25.37, 33.55, "The barrier keeps frames ahead of the index: **0 torn** in **7.83 B** verified R2–R5 packets. Price: **+0.1 µs** at W = 1 (p50 4.45 → 4.55).", "The barrier keeps the frames ahead of the index: zero torn in seven point eight billion verified packets, for a tenth of a microsecond of latency."], // 3
];
const DUR = 34.95; // <dur>
// </cues>

const T = cues.map((c) => c[0]);

// cue 0: one R1 slot, zoomed (64 B to scale), with the ring-lap loop drawn around it
const BIG = { x: 150, y: 330, w: 760, h: 100 };
const LR = 70;
const LOOP_CY = BIG.y + BIG.h / 2 + LR;
// cues 1–3: the ring strip = 8 drawn slots of one burst, the dmb oshst barrier, the prod_idx line
const N = 8;
const SW = 104;
const SG = 12;
const slotX = (i: number) => 90 + i * (SW + SG);
const STRIP_END = slotX(N - 1) + SW;
const S_MID = (slotX(0) + STRIP_END) / 2;
const BARX = STRIP_END + 60;
const MX = BARX + 60;
const MW = 300;
// host core cpu40 (right) and the CN106 writer (cue 1, under the strip)
const G = { x: 1620, y: 240, w: 220, h: 500 };
const CARD = { x: 760, y: 680, w: 320, h: 104 };
const CARD_TOP = CARD.y - CARD.h / 2;
const FLY = 0.45; // flight time card -> rx_zone
const launch = (i: number) => T[1] + 1.2 + i * 0.28; // burst frame i leaves the card
const WALK = 1.6; // host cursor: slot 0 -> slot 7

const BARS: BarDef[] = [
  { label: "R0", value: PURE.r0.busy, text: "99.3%", color: K.r0 },
  { label: "R1", value: PURE.r1.busy, text: "99.25%", color: K.r1 },
  { label: "R2", value: PURE.r2.busy, text: "45.4%", color: K.r2 },
];

/** Point at fraction u along the lap loop (clockwise: right arc, bottom run, left arc back into the slot). */
function lapPt(u: number): [number, number] {
  const arc = Math.PI * LR;
  const d = clamp01(u) * (2 * arc + BIG.w);
  const xr = BIG.x + BIG.w;
  if (d < arc) return [xr + LR * Math.sin(d / LR), LOOP_CY - LR * Math.cos(d / LR)];
  if (d < arc + BIG.w) return [xr - (d - arc), LOOP_CY + LR];
  const th = (d - arc - BIG.w) / LR;
  return [BIG.x - LR * Math.sin(th), LOOP_CY + LR * Math.cos(th)];
}

function Check({ x, y, s }: { x: number; y: number; s: number }) {
  if (s <= 0) return null;
  return (
    <g transform={`translate(${x},${y}) scale(${s})`}>
      <circle r={26} fill={K.ok} />
      <path d="M -12 1 L -4 10 L 13 -9" fill="none" stroke={C.bg} strokeWidth={6} strokeLinecap="round" strokeLinejoin="round" />
    </g>
  );
}

function Body() {
  const t = useT();
  // the strip sits mid-band for cues 0–1, then lifts to make room for the chart (cue 2) and the safety facts (cue 3)
  const up = prog(t, T[2], 0.8);
  const sy = lerp(BIG.y, 210, up);
  const sh = lerp(BIG.h, 84, up);
  const mid = sy + sh / 2;

  // ---- cue 0: R1 drops the reset; the next lap of the same slot carries seq n + 2048
  const out0 = 1 - prog(t, T[1], 0.5);
  const strike = prog(t, T[0] + 0.5, 0.4);
  const hatch = (1 - prog(t, T[0] + 0.9, 0.5)) * out0;
  const loopK = prog(t, T[0] + 1.2, 0.4) * out0;
  const [dotX, dotY] = lapPt(prog(t, T[0] + 1.6, 1.6));
  const dotK = fade(t, T[0] + 1.5, T[0] + 3.1, 0.2);
  const rewrite = prog(t, T[0] + 3.2, 0.4);
  const rewriteK = t < T[1] ? 0.45 * (1 - prog(t, T[0] + 3.7, 0.5)) : 0;
  const seqA = (1 - prog(t, T[0] + 3.2, 0.25)) * out0;
  const seqB = prog(t, T[0] + 3.45, 0.3) * out0;
  const cd0 = fade(t, T[0] + 3.8, T[1]);
  const gPulse = Math.sin(Math.PI * clamp01((t - T[0] - 5.3) / 1.2));

  // ---- cue 1: burst -> barrier -> prod_idx; the host reads the index once and walks the slots
  const m = prog(t, T[1], 0.8);
  const ringK = prog(t, T[1] + 0.3, 0.5);
  const cardK = fade(t, T[1] + 0.5, T[2]);
  const barA = T[1] + 4.0;
  const barF = prog(t, barA, FLY);
  const barGrow = prog(t, barA + FLY - 0.05, 0.35);
  const metaA = T[1] + 5.0;
  const metaF = prog(t, metaA, FLY);
  const pw = clamp01((t - metaA - 0.6) / 1.2);
  const walkA = T[1] + 7.3;
  const walkU = clamp01((t - walkA) / WALK);
  const curK = fade(t, walkA - 0.3, T[3], 0.3);
  const curX = slotX(0) + SW / 2 + walkU * (N - 1) * (SW + SG);
  const curY = sy + sh + 10;

  // ---- cue 2: busy % chart, cpu40 drops to 45.4 %, cycles / packet count-down
  const show = [prog(t, T[2] + 0.8, 0.7), prog(t, T[2] + 1.3, 0.7), prog(t, T[2] + 2.4, 0.8)];
  const pct = lerp(PURE.r1.busy, PURE.r2.busy, prog(t, T[2] + 2.6, 1.0));
  const cyc = fade(t, T[2] + 4.2, T[3]);

  // ---- cue 3: replay the write order (frames, barrier, index), then the safety record and the price
  const sweep = (t - T[3] - 0.4) / 1.6;
  const sweepX = lerp(slotX(0), MX + MW, sweep);
  const flash = (x: number) => (sweep > -0.1 && sweep < 1.2 ? Math.exp(-(((x - sweepX) / 80) ** 2)) : 0);
  const c3 = (a: number) => prog(t, T[3] + a, 0.5);
  const barTop = sy - 30;
  const barBot = sy + sh + 30;
  const barH = (barBot - barTop) * barGrow;

  return (
    <Stage>
      {/* step badge */}
      <Tag x={205} y={170} text="R1 · no reset" color={K.r1} size={26} opacity={out0} />
      <Tag x={266} y={170} text="R2 · batched prod_idx" color={K.r2} size={26} opacity={fade(t, T[1] + 0.5, T[2])} />

      {/* cue 0: one lap of the ring brings the same slot back with seq n + 2048 */}
      <g opacity={loopK}>
        <path
          d={`M ${BIG.x + BIG.w} ${LOOP_CY - LR} A ${LR} ${LR} 0 0 1 ${BIG.x + BIG.w} ${LOOP_CY + LR} L ${BIG.x} ${LOOP_CY + LR} A ${LR} ${LR} 0 0 1 ${BIG.x} ${LOOP_CY - LR}`}
          fill="none"
          stroke={C.muted}
          strokeWidth={3}
          strokeDasharray="10 9"
          opacity={0.8}
        />
        <polygon points={`${BIG.x - 2},${LOOP_CY - LR} ${BIG.x - 18},${LOOP_CY - LR - 9} ${BIG.x - 18},${LOOP_CY - LR + 9}`} fill={C.muted} />
        <HText x={BIG.x + BIG.w / 2} y={LOOP_CY + LR} size={26} weight={700}>
          2048 slots per ring
        </HText>
      </g>
      {dotK > 0 && (
        <g opacity={dotK}>
          <circle cx={dotX} cy={dotY} r={20} fill={K.card} opacity={0.3} />
          <circle cx={dotX} cy={dotY} r={10} fill={K.card} />
        </g>
      )}
      <HText x={BIG.x} y={BIG.y - 34} size={30} color={K.stamp} anchor="start" mono weight={800} opacity={seqA}>
        seq n
      </HText>
      <HText x={BIG.x} y={BIG.y - 34} size={30} color={K.stamp} anchor="start" mono weight={800} opacity={seqB}>
        seq n + 2048
      </HText>
      <g opacity={out0 * (1 - 0.4 * strike)}>
        <Tag x={850} y={BIG.y - 34} text="reset" color={K.write} size={26} />
        {strike > 0 && <line x1={786} y1={BIG.y - 34} x2={786 + 128 * strike} y2={BIG.y - 34} stroke={C.text} strokeWidth={4} strokeLinecap="round" />}
      </g>
      <ByteRuler x={BIG.x} y={BIG.y + BIG.h + 22} w={BIG.w} size={20} k={out0} />

      {/* the ring strip: slot 0 is the zoomed R1 slot shrinking into place */}
      {Array.from({ length: N }, (_, i) => {
        const x = i === 0 ? lerp(BIG.x, slotX(0), m) : slotX(i);
        const w = i === 0 ? lerp(BIG.w, SW, m) : SW;
        const landT = launch(i) + FLY;
        const landed = prog(t, landT - 0.05, 0.3);
        const beats = i === 0 ? Math.max(4 * (1 - m), 4 * landed) : 4 * landed;
        const read = t >= walkA + (i / (N - 1)) * WALK - 0.03;
        const fl = Math.max(flash(slotX(i) + SW / 2), t >= landT - 0.05 ? 1 - prog(t, landT + 0.1, 0.6) : 0);
        return (
          <g key={i}>
            {fl > 0.02 && <rect x={x - 8} y={sy - 8} width={w + 16} height={sh + 16} rx={14} fill={K.slot} opacity={0.55 * fl} filter="url(#softglow)" />}
            <Slot64 x={x} y={sy} w={w} h={sh} beats={beats} stamps={i === 0 ? 1 - m : 0} tail={i === 0 && m < 0.5 ? "none" : "free"} state={read ? "read" : "full"} k={i === 0 ? 1 : ringK} />
          </g>
        );
      })}
      <Slot64 x={BIG.x} y={BIG.y} w={BIG.w} h={BIG.h} stamps={1} state="reset" k={hatch} />
      {rewriteK > 0 && rewrite > 0 && <rect x={BIG.x} y={BIG.y} width={BIG.w * rewrite} height={BIG.h} rx={8} fill={K.slot} opacity={rewriteK} />}

      {/* cue 0: stores per packet fall, busy does not */}
      <g opacity={cd0}>
        <HText x={142} y={636} size={28} color={C.muted} anchor="start">
          stores / packet
        </HText>
        <HText x={290} y={716} size={96} color={C.yellow} weight={800} anchor="start">
          {countUp(t, T[0] + 4.0, 1.2, 0.2, 1, 3.2)}
        </HText>
        <HText x={274} y={716} size={44} color={C.muted} weight={700} anchor="end" opacity={prog(t, T[0] + 5.2, 0.4)}>
          3.2 →
        </HText>
      </g>
      <Tag x={1395} y={640} text="stores weren't the bottleneck" color={C.yellow} size={24} opacity={fade(t, T[0] + 5.5, T[1])} />

      {/* cue 1: the CN106 writes a burst of untouched frames, then dmb oshst, then one prod_idx line */}
      <CoreBox x={CARD.x} y={CARD.y} w={CARD.w} h={CARD.h} label="CN106" sub="PEM0 WC stores" color={K.card} opacity={cardK} />
      {Array.from({ length: N }, (_, i) => {
        const f = prog(t, launch(i), FLY);
        if (f <= 0 || f >= 1) return null;
        const x = lerp(CARD.x, slotX(i) + SW / 2, f);
        const y = lerp(CARD_TOP, sy + sh, f);
        return <rect key={i} x={x - 10} y={y - 10} width={20} height={20} rx={4} fill={K.slot} />;
      })}
      {barF > 0 && barF < 1 && (
        <rect
          x={lerp(CARD.x, BARX, barF) - 10}
          y={lerp(CARD_TOP, barBot, barF) - 10}
          width={20}
          height={20}
          fill={C.yellow}
          transform={`rotate(45 ${lerp(CARD.x, BARX, barF)} ${lerp(CARD_TOP, barBot, barF)})`}
        />
      )}
      {metaF > 0 && metaF < 1 && (
        <rect x={lerp(CARD.x, MX + MW / 2, metaF) - 12} y={lerp(CARD_TOP, sy + sh, metaF) - 12} width={24} height={24} rx={5} fill={K.meta} />
      )}
      <g opacity={prog(t, T[1] + 2.4, 0.5)}>
        <path d={`M ${slotX(0)} ${sy - 10} V ${sy - 24} H ${STRIP_END} V ${sy - 10}`} fill="none" stroke={K.slot} strokeWidth={2.5} opacity={0.8} />
        <Tag x={S_MID} y={sy - 24} text="up to 64 per burst" color={K.slot} size={24} />
      </g>
      {barGrow > 0 && (
        <g>
          <rect x={BARX - 16} y={barBot - barH - 6} width={32} height={barH + 12} rx={12} fill={C.yellow} opacity={0.18 + 0.45 * flash(BARX)} />
          <rect x={BARX - 6} y={barBot - barH} width={12} height={barH} rx={5} fill={C.yellow} />
        </g>
      )}
      <HText x={BARX} y={barTop - 24} size={26} color={C.yellow} mono weight={800} opacity={prog(t, barA + FLY + 0.2, 0.4)}>
        dmb oshst
      </HText>
      <MetaLine
        x={MX}
        y={sy}
        w={MW}
        h={sh}
        value="n + 64"
        size={26}
        pulse={Math.max(pw > 0 && pw < 1 ? Math.sin(Math.PI * pw * 2) ** 2 : 0, flash(MX + MW / 2))}
        k={prog(t, metaA + FLY - 0.05, 0.3)}
      />
      <Arrow x1={MX + MW + 10} y1={mid} x2={G.x - 10} y2={mid} color={K.host} w={4} head={16} k={prog(t, T[1] + 6.6, 0.5)} />
      <HText x={(MX + MW + G.x) / 2} y={mid - 30} size={24} color={K.host} weight={700} opacity={prog(t, T[1] + 6.9, 0.4)}>
        read once
      </HText>
      {curK > 0 && <polygon points={`${curX},${curY} ${curX - 13},${curY + 22} ${curX + 13},${curY + 22}`} fill={K.host} opacity={curK} />}
      <Tag x={S_MID} y={sy + sh + 66} text="no per-packet check" color={K.r2} size={24} opacity={fade(t, T[1] + 8.7, T[3])} />

      {/* host core */}
      {gPulse > 0 && <rect x={G.x - 14} y={G.y - 14} width={G.w + 28} height={G.h + 28} rx={24} fill={K.busy} opacity={0.4 * gPulse} filter="url(#softglow)" />}
      <CoreGauge x={G.x} y={G.y} w={G.w} h={G.h} pct={pct} num={false} />
      <HText x={G.x + G.w / 2} y={G.y + G.h / 2} size={46} weight={800} opacity={1 - prog(t, T[2] + 2.4, 0.3)}>
        99.25%
      </HText>
      <HText x={G.x + G.w / 2} y={G.y + G.h / 2} size={46} weight={800} opacity={prog(t, T[2] + 3.5, 0.4)}>
        45.4%
      </HText>
      <HText x={G.x + G.w / 2} y={G.y + G.h + 32} size={28} color={K.busy} weight={800}>
        busy
      </HText>

      {/* cue 2: the result */}
      <BarChart x0={200} x1={1040} y0={800} y1={480} bars={BARS} show={show} hi={2} dim={prog(t, T[2] + 3.4, 0.5)} ticks={[50, 100]} unit="%" barW={150} valueSize={34} labelSize={28} k={fade(t, T[2] + 0.3, T[3])} />
      <g opacity={cyc}>
        <HText x={1340} y={520} size={28} color={C.muted}>
          cycles / packet
        </HText>
        <HText x={1316} y={612} size={96} color={C.yellow} weight={800} anchor="start">
          {countUp(t, T[2] + 4.6, 1.2, 10.1, 1, 21.8)}
        </HText>
        <HText x={1300} y={612} size={44} color={C.muted} weight={700} anchor="end" opacity={prog(t, T[2] + 5.8, 0.4)}>
          21.8 →
        </HText>
      </g>

      {/* cue 3: frames -> dmb oshst -> prod_idx, verified */}
      <Arrow x1={slotX(0)} y1={sy + sh + 40} x2={MX + MW} y2={sy + sh + 40} color={C.muted} w={3} head={14} k={prog(t, T[3] + 0.4, 1.6)} />
      <HText x={slotX(0)} y={sy + sh + 66} size={22} color={C.muted} anchor="start" weight={600} opacity={c3(0.6)}>
        write order
      </HText>
      <Arrow x1={STRIP_END + 8} y1={mid} x2={BARX - 12} y2={mid} color={C.text} w={3} head={12} k={prog(t, T[3] + 1.2, 0.3)} />
      <Arrow x1={BARX + 12} y1={mid} x2={MX - 6} y2={mid} color={C.text} w={3} head={12} k={prog(t, T[3] + 1.6, 0.3)} />
      <Check x={MX + MW / 2} y={sy - 44} s={pop(t, T[3] + 2.4)} />
      <HText x={110} y={500} size={140} color={K.ok} weight={800} anchor="start" opacity={c3(3.0)}>
        0 torn
      </HText>
      <HText x={118} y={616} size={36} anchor="start" opacity={c3(3.6)}>
        7.83 B verified R2–R5 packets
      </HText>
      <HText x={900} y={470} size={28} color={C.muted} anchor="start" weight={600} opacity={c3(4.6)}>
        dmb 174.71 vs dsb 174.61 Mpps
      </HText>
      <HText x={900} y={526} size={28} color={C.muted} anchor="start" weight={600} opacity={c3(5.2)}>
        1 extra line per 64 packets (65/64 writes)
      </HText>
      <Tag x={1200} y={626} text="+0.1 µs at W = 1 · p50 4.45 → 4.55 µs" color={K.bad} size={26} opacity={c3(6.4)} />
    </Stage>
  );
}

export const S04: SceneDef = {
  id: "S04",
  title: "Act 2 · R1, R2: Stop Writing, Batch the Index",
  stage: 1,
  source: "rx-sink · 4 rings · n = 3 medians",
  dur: DUR,
  cues,
  C: Body,
};
