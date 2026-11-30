// Private helpers for S09–S11 (agent Mrv285ScenesD): R5 time strips, eye / stopwatch glyphs, level meter.
// SVG only: draw inside <Stage>.
import React from "react";
import { C, FONT, K, clamp01 } from "../lib";

export type SegKind = "work" | "spin" | "sleep" | "check" | "arm";
/**
 * One stretch of a core's time strip, frame px [a, b]. `m` (spin only) morphs the spin ticks into a sleep band;
 * `cut` (sleep only) splits the band into short slivers separated by cyan re-arms (UMWAIT returning early).
 */
export type Seg = { a: number; b: number; kind: SegKind; m?: number; cut?: number };

const SLIVER = 38; // px pitch of one UMWAIT sliver + its re-arm gap

/**
 * Content of a cpu time strip at y..y+h (no background): orange work blocks and spin ticks, purple sleep bands,
 * thin orange timer checks and cyan UMONITOR re-arms. Clipped to [lo, hi]; pass the playhead as `hi` to sweep it in.
 */
export function SegStrip({ segs, y, h, lo, hi }: { segs: Seg[]; y: number; h: number; lo: number; hi: number }) {
  const out: React.ReactNode[] = [];
  const box = (key: string, a: number, b: number, inset: number, fill: string, opacity = 1, rx = 5) => {
    const x0 = Math.max(lo, a);
    const x1 = Math.min(hi, b);
    if (x1 - x0 <= 0.5 || opacity <= 0) return;
    out.push(<rect key={key} x={x0} y={y + inset} width={x1 - x0} height={Math.max(0, h - 2 * inset)} rx={rx} fill={fill} opacity={opacity} />);
  };
  segs.forEach((s, i) => {
    if (s.kind === "work") box(`w${i}`, s.a, s.b, 6, K.busy);
    else if (s.kind === "check") box(`c${i}`, s.a, s.b, 3, K.busy, 1, 2);
    else if (s.kind === "arm") box(`a${i}`, s.a, s.b, 3, K.meta, 1, 2);
    else if (s.kind === "spin") {
      const m = clamp01(s.m ?? 0);
      box(`s${i}`, s.a, s.b, 6, K.sleep, 0.85 * m, 6);
      if (m < 1) for (let x = s.a + 3; x + 4 <= s.b; x += 9) box(`s${i}-${x}`, x, x + 4, 11, K.busy, 0.9 * (1 - m), 1.5);
    } else {
      const cut = clamp01(s.cut ?? 0);
      if (cut <= 0) box(`z${i}`, s.a, s.b, 6, K.sleep, 0.85, 6);
      else
        for (let x = s.a; x < s.b; x += SLIVER) {
          const gap = 11 * cut;
          box(`z${i}-${x}`, x, Math.min(s.b, x + SLIVER - gap), 6, K.sleep, 0.85, 4);
          if (x + SLIVER < s.b) box(`r${i}-${x}`, x + SLIVER - gap / 2 - 1.5, x + SLIVER - gap / 2 + 1.5, 3, K.meta, cut, 1);
        }
    }
  });
  return <g>{out}</g>;
}

/** Static mini time strip (column headers): spin / UMWAIT / TPAUSE pattern over w px, revealed left to right by `k`. */
export function MiniStrip({ x, y, w, h = 32, mode, k = 1 }: { x: number; y: number; w: number; h?: number; mode: "spin" | "umwait" | "tpause"; k?: number }) {
  const f = (a: number, b: number, kind: SegKind): Seg => ({ a: x + a * w, b: x + b * w, kind });
  const segs: Seg[] =
    mode === "spin"
      ? [f(0, 0.08, "work"), f(0.09, 0.46, "spin"), f(0.47, 0.55, "work"), f(0.56, 0.93, "spin"), f(0.94, 1, "work")]
      : mode === "umwait"
        ? [f(0, 0.08, "work"), f(0.09, 0.1, "arm"), f(0.11, 0.46, "sleep"), f(0.47, 0.55, "work"), f(0.56, 0.57, "arm"), f(0.58, 0.93, "sleep"), f(0.94, 1, "work")]
        : [f(0, 0.08, "work"), f(0.09, 0.355, "sleep"), f(0.36, 0.37, "check"), f(0.375, 0.64, "sleep"), f(0.645, 0.655, "check"), f(0.66, 0.74, "work"), f(0.75, 1, "sleep")];
  return (
    <g>
      <rect x={x} y={y} width={w} height={h} rx={7} fill="#0d1428" stroke={C.line} strokeWidth={1.5} />
      <SegStrip segs={segs} y={y} h={h} lo={x} hi={x + w * clamp01(k)} />
    </g>
  );
}

/** Eye glyph centred at (x, y): UMONITOR watching a line. `open` 0..1 lifts the lid. */
export function Eye({ x, y, r = 26, open = 1, color = K.meta, k = 1 }: { x: number; y: number; r?: number; open?: number; color?: string; k?: number }) {
  if (k <= 0) return null;
  const ry = r * 0.62 * Math.max(0.08, clamp01(open));
  const ir = Math.min(r * 0.36, ry * 0.92);
  return (
    <g opacity={k}>
      <path d={`M ${x - r} ${y} Q ${x} ${y - 2 * ry} ${x + r} ${y} Q ${x} ${y + 2 * ry} ${x - r} ${y} Z`} fill="#0f2233" stroke={color} strokeWidth={3} strokeLinejoin="round" />
      <circle cx={x + r * 0.14} cy={y} r={ir} fill={color} />
      <circle cx={x + r * 0.2} cy={y} r={ir * 0.42} fill={C.bg} />
    </g>
  );
}

/** Stopwatch glyph centred at (x, y); `turn` (0..1, wraps) is the hand position. */
export function Stopwatch({ x, y, r = 22, turn = 0, color = K.sleep, k = 1 }: { x: number; y: number; r?: number; turn?: number; color?: string; k?: number }) {
  if (k <= 0) return null;
  const a = turn * 2 * Math.PI - Math.PI / 2;
  return (
    <g opacity={k}>
      <rect x={x - 6} y={y - r - 9} width={12} height={7} rx={2} fill={color} />
      <circle cx={x} cy={y} r={r} fill="#171235" stroke={color} strokeWidth={3.5} />
      {[0, 1, 2, 3].map((q) => {
        const b = (q * Math.PI) / 2;
        return <line key={q} x1={x + Math.cos(b) * r * 0.66} y1={y + Math.sin(b) * r * 0.66} x2={x + Math.cos(b) * r * 0.88} y2={y + Math.sin(b) * r * 0.88} stroke={color} strokeWidth={2.5} />;
      })}
      <line x1={x} y1={y} x2={x + Math.cos(a) * r * 0.74} y2={y + Math.sin(a) * r * 0.74} stroke={C.text} strokeWidth={3} strokeLinecap="round" />
      <circle cx={x} cy={y} r={3.5} fill={C.text} />
    </g>
  );
}

/** Three "z" rising and fading up-right from (x, y), looping on real time `rt`. */
export function Zzz({ x, y, rt, k = 1, color = "#d9c7ff" }: { x: number; y: number; rt: number; k?: number; color?: string }) {
  if (k <= 0) return null;
  return (
    <g opacity={k} fontFamily={FONT} fontWeight={800}>
      {[0, 1, 2].map((i) => {
        const u = (rt / 2.4 + i / 3) % 1;
        return (
          <text key={i} x={x + u * 30} y={y - u * 40} fontSize={20 + u * 10} fill={color} opacity={Math.sin(Math.PI * u)} textAnchor="middle" dominantBaseline="central">
            z
          </text>
        );
      })}
    </g>
  );
}

/** Horizontal level meter: label above the track (y - 20), track y..y+h, `level` 0..1 fills it; ten segment marks. */
export function Meter({ x, y, w, h = 28, level, color, label, size = 24, k = 1 }: { x: number; y: number; w: number; h?: number; level: number; color: string; label: string; size?: number; k?: number }) {
  if (k <= 0) return null;
  const L = (w - 6) * clamp01(level);
  return (
    <g opacity={k} fontFamily={FONT}>
      <text x={x} y={y - 20} fontSize={size} fontWeight={700} fill={C.text} dominantBaseline="central">
        {label}
      </text>
      <rect x={x} y={y} width={w} height={h} rx={8} fill="#0d1428" stroke={C.line} strokeWidth={2} />
      {L > 0.5 && <rect x={x + 3} y={y + 3} width={L} height={h - 6} rx={5} fill={color} />}
      {Array.from({ length: 9 }, (_, i) => (
        <line key={i} x1={x + 3 + ((i + 1) * (w - 6)) / 10} y1={y + 3} x2={x + 3 + ((i + 1) * (w - 6)) / 10} y2={y + h - 3} stroke="#0d1428" strokeWidth={3} />
      ))}
    </g>
  );
}
