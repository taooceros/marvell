// Shared MRV-285 vocabulary: verified data constants + reusable SVG pieces (draw inside <Stage>).
// Every number below is recomputed by data/verify_facts.py (provenance: data/FACTS.md).
import React from "react";
import { C, FONT, K, MONO, clamp01, lerp } from "../lib";

// ---------------------------------------------------------------- verified data (n = 3 medians)
/** Pure RX sink, card-synthesized, R2 protocol unless noted: busy % of cpu40 and active cycles / packet (FACTS §2–§6). */
export const PURE = {
  r0: { busy: 99.29, cyc: 21.81, mpps: 177.5 },
  r1: { busy: 99.25, cyc: 21.77 },
  r2: { busy: 45.41, cyc: 10.13, mpps: 174.71 },
  ring8: { busy: 46.99, cyc: 10.46 },
  ring1x4: { busy: 37.71, cyc: 8.42 },
  ring1: { busy: 32.17, cyc: 7.17, mpps: 174.71 },
};
/** Fixed-rate end-to-end Maglev busy % (A2_p40/60/80), index 0..2 = 40 / 60 / 80 Mpps (FACTS §7). */
export const FIXED = {
  rates: [40, 60, 80],
  r0: [57.49, 73.48, 88.72],
  r1: [57.62, 73.99, 88.46],
  r2: [52.69, 65.41, 78.08],
  r4: [46.23, 58.05, 69.94],
};

// ---------------------------------------------------------------- motion helpers
/**
 * Distance travelled at real time r when the speed ramps linearly from v0 to v1 over [ra, rb]
 * (closed-form integral, so a packet stream can speed up without jumping).
 */
export function rampTravel(r: number, v0: number, v1: number, ra: number, rb: number): number {
  if (r <= ra) return v0 * r;
  if (r <= rb) {
    const u = r - ra;
    return v0 * ra + v0 * u + ((v1 - v0) * u * u) / (2 * (rb - ra));
  }
  return v0 * ra + ((v0 + v1) / 2) * (rb - ra) + v1 * (r - rb);
}

/** Blend two #rrggbb colours. */
export function mix(a: string, b: string, k: number): string {
  const rgb = (s: string) => [1, 3, 5].map((i) => parseInt(s.slice(i, i + 2), 16));
  const [x, y] = [rgb(a), rgb(b)];
  return `#${x.map((v, i) => Math.round(lerp(v, y[i], clamp01(k))).toString(16).padStart(2, "0")).join("")}`;
}

// ---------------------------------------------------------------- text helpers
/** SVG text with a dark halo so it stays readable over lines and bars. */
export function HText({
  x,
  y,
  children,
  size = 26,
  color = C.text,
  weight = 600,
  anchor = "middle",
  opacity = 1,
  mono = false,
  halo = C.bg,
}: {
  x: number;
  y: number;
  children: React.ReactNode;
  size?: number;
  color?: string;
  weight?: number;
  anchor?: "start" | "middle" | "end";
  opacity?: number;
  mono?: boolean;
  halo?: string;
}) {
  if (opacity <= 0) return null;
  return (
    <text
      x={x}
      y={y}
      fontSize={size}
      fill={color}
      fontWeight={weight}
      textAnchor={anchor}
      dominantBaseline="central"
      fontFamily={mono ? MONO : FONT}
      opacity={opacity}
      stroke={halo}
      strokeWidth={size / 4}
      strokeLinejoin="round"
      paintOrder="stroke"
    >
      {children}
    </text>
  );
}

/** Rounded tag (SVG) centred at (x, y); width from the text length unless `w` is given. */
export function Tag({
  x,
  y,
  text,
  color = C.yellow,
  size = 22,
  solid = false,
  opacity = 1,
  w,
  mono = false,
}: {
  x: number;
  y: number;
  text: string;
  color?: string;
  size?: number;
  solid?: boolean;
  opacity?: number;
  w?: number;
  mono?: boolean;
}) {
  if (opacity <= 0) return null;
  const width = w ?? text.length * size * (mono ? 0.62 : 0.58) + size * 1.3;
  const h = size * 1.7;
  return (
    <g opacity={opacity}>
      <rect
        x={x - width / 2}
        y={y - h / 2}
        width={width}
        height={h}
        rx={h / 2}
        fill={solid ? color : "rgba(11,16,32,0.85)"}
        stroke={color}
        strokeWidth={2.5}
      />
      <text
        x={x}
        y={y + 1}
        fontSize={size}
        fontWeight={800}
        fill={solid ? C.bg : color}
        textAnchor="middle"
        dominantBaseline="central"
        fontFamily={mono ? MONO : FONT}
      >
        {text}
      </text>
    </g>
  );
}

// ---------------------------------------------------------------- actors
/** A CPU core / device box centred at (x, y). `heat` (0..1) blends the border to red (bottleneck). */
export function CoreBox({
  x,
  y,
  w = 220,
  h = 110,
  label,
  sub,
  color = K.host,
  heat = 0,
  glow = 0,
  opacity = 1,
  size = 30,
  subSize = 21,
  dim = false,
}: {
  x: number;
  y: number;
  w?: number;
  h?: number;
  label: string;
  sub?: string;
  color?: string;
  heat?: number;
  glow?: number;
  opacity?: number;
  size?: number;
  subSize?: number;
  dim?: boolean;
}) {
  if (opacity <= 0) return null;
  const stroke = heat > 0 ? mix(color, C.red, heat) : color;
  const pins = 5;
  return (
    <g opacity={opacity * (dim ? 0.35 : 1)} fontFamily={FONT}>
      {glow > 0 && (
        <rect x={x - w / 2 - 10} y={y - h / 2 - 10} width={w + 20} height={h + 20} rx={22} fill={stroke} opacity={0.22 * glow} filter="url(#softglow)" />
      )}
      {Array.from({ length: pins }, (_, i) => {
        const px = x - w / 2 + ((i + 1) * w) / (pins + 1);
        return (
          <g key={i}>
            <line x1={px} y1={y - h / 2 - 9} x2={px} y2={y - h / 2} stroke={stroke} strokeWidth={3} opacity={0.6} />
            <line x1={px} y1={y + h / 2} x2={px} y2={y + h / 2 + 9} stroke={stroke} strokeWidth={3} opacity={0.6} />
          </g>
        );
      })}
      <rect x={x - w / 2} y={y - h / 2} width={w} height={h} rx={16} fill="#0f1730" stroke={stroke} strokeWidth={3.5} />
      <text x={x} y={sub ? y - h * 0.14 : y} fontSize={size} fontWeight={800} fill={C.text} textAnchor="middle" dominantBaseline="central">
        {label}
      </text>
      {sub && (
        <text x={x} y={y + h * 0.24} fontSize={subSize} fill={C.muted} textAnchor="middle" dominantBaseline="central">
          {sub}
        </text>
      )}
    </g>
  );
}

/**
 * Host core busy gauge (SVG), top-left at (x, y). Busy time fills up from the bottom in `color`; the rest is
 * free headroom (faint green). The big number is drawn centred in the gauge unless `num` is false.
 * `label` sits above the gauge (y - 26). Animate by passing an interpolated `pct`.
 */
export function CoreGauge({
  x,
  y,
  w = 200,
  h = 300,
  pct,
  label = "cpu40",
  color = K.busy,
  num = true,
  numText,
  numSize,
  free = true,
  k = 1,
}: {
  x: number;
  y: number;
  w?: number;
  h?: number;
  pct: number;
  label?: string;
  color?: string;
  num?: boolean;
  numText?: string;
  numSize?: number;
  free?: boolean;
  k?: number;
}) {
  if (k <= 0) return null;
  const pad = Math.max(4, Math.min(8, w * 0.04));
  const ih = Math.max(0, h - 2 * pad);
  const iw = Math.max(0, w - 2 * pad);
  const fh = ih * clamp01(pct / 100);
  const ns = numSize ?? Math.max(22, Math.min(w * 0.24, 72));
  return (
    <g opacity={k} fontFamily={FONT}>
      {label && (
        <text x={x + w / 2} y={y - 26} fontSize={Math.max(20, Math.min(28, w * 0.16))} fontWeight={800} fill={K.host} textAnchor="middle" dominantBaseline="central" fontFamily={MONO}>
          {label}
        </text>
      )}
      <rect x={x} y={y} width={w} height={h} rx={16} fill="#0f1730" stroke={K.host} strokeWidth={3} />
      {free && ih - fh > 1 && <rect x={x + pad} y={y + pad} width={iw} height={ih - fh} rx={10} fill={K.free} opacity={0.1} />}
      {fh > 0.5 && <rect x={x + pad} y={y + pad + ih - fh} width={iw} height={fh} rx={10} fill={color} opacity={0.9} />}
      {num && (
        <text
          x={x + w / 2}
          y={y + h / 2}
          fontSize={ns}
          fontWeight={800}
          fill={C.text}
          textAnchor="middle"
          dominantBaseline="central"
          stroke={C.bg}
          strokeWidth={ns / 6}
          strokeLinejoin="round"
          paintOrder="stroke"
        >
          {numText ?? `${pct.toFixed(1)}%`}
        </text>
      )}
    </g>
  );
}

// ---------------------------------------------------------------- the 64 B rx_zone slot
/** Byte ranges of R0's four sequence stamps, one per 16 B beat (mrv283 stamp_raw_rx_cell_words). */
export const STAMPS: [number, number][] = [
  [0, 4],
  [30, 32],
  [32, 34],
  [60, 64],
];
export type SlotState = "empty" | "full" | "read" | "reset";
/**
 * One 64 B rx_zone slot (SVG), top-left (x, y), drawn as 4 × 16 B beats; byte b sits at x + b / 64 · w.
 * - `beats` 0..4: how many beats have landed (fractional = the next one fading in).
 * - `stamps` 0..1: opacity of R0's sequence stamps (q0 [0,4), q1/q2 [30,34), q3 [60,64)), in K.stamp.
 * - `tail`: what bytes [60..64) carry when there are no stamps: "none" (frame bytes), "free" (dashed, unused),
 *   "hash" (R4 RSS hash, K.hash).
 * - `state`: "read" glows cyan, "reset" overlays red hatching (a host write-back).
 * - `ticks` 0..1 shows the 16/32/48 B beat boundaries.
 */
export function Slot64({
  x,
  y,
  w = 512,
  h = 56,
  beats = 4,
  stamps = 0,
  tail = "none",
  state = "full",
  label,
  labelSize,
  ticks = 1,
  k = 1,
}: {
  x: number;
  y: number;
  w?: number;
  h?: number;
  beats?: number;
  stamps?: number;
  tail?: "none" | "free" | "hash";
  state?: SlotState;
  label?: string;
  labelSize?: number;
  ticks?: number;
  k?: number;
}) {
  if (k <= 0) return null;
  const bx = (b: number) => x + (b / 64) * w;
  const ls = labelSize ?? Math.max(16, Math.min(24, h * 0.42));
  const glow = state === "read";
  return (
    <g opacity={k} fontFamily={FONT}>
      <rect x={x} y={y} width={w} height={h} rx={8} fill="#101831" stroke={glow ? K.slot : C.line} strokeWidth={glow ? 3 : 2} />
      {state !== "empty" &&
        [0, 1, 2, 3].map((i) => {
          const f = clamp01(beats - i);
          if (f <= 0) return null;
          return <rect key={i} x={bx(16 * i) + 1.5} y={y + 1.5} width={w / 4 - 3} height={Math.max(0, h - 3)} rx={6} fill={K.slot} opacity={(glow ? 0.34 : 0.2) * f} />;
        })}
      {ticks > 0 &&
        [16, 32, 48].map((b) => (
          <line key={b} x1={bx(b)} y1={y + 4} x2={bx(b)} y2={y + h - 4} stroke={C.muted} strokeWidth={1.5} strokeDasharray="4 5" opacity={0.6 * ticks} />
        ))}
      {stamps > 0 &&
        STAMPS.map(([a, b], i) => (
          <rect key={i} x={bx(a)} y={y + 3} width={Math.max(2, bx(b) - bx(a))} height={Math.max(0, h - 6)} rx={3} fill={K.stamp} opacity={stamps * clamp01(beats - Math.floor(a / 16))} />
        ))}
      {tail === "free" && (
        <rect x={bx(60) + 1} y={y + 4} width={Math.max(0, bx(64) - bx(60) - 4)} height={Math.max(0, h - 8)} rx={3} fill="none" stroke={C.muted} strokeWidth={1.5} strokeDasharray="3 3" />
      )}
      {tail === "hash" && <rect x={bx(60)} y={y + 3} width={Math.max(2, bx(64) - bx(60) - 2)} height={Math.max(0, h - 6)} rx={3} fill={K.hash} />}
      {state === "reset" && <rect x={x} y={y} width={w} height={h} rx={8} fill="url(#hatchRed)" opacity={0.75} />}
      {label && (
        <text x={x + 14} y={y + h / 2 + 1} fontSize={ls} fontWeight={700} fill={C.text} dominantBaseline="central" stroke="#101831" strokeWidth={ls / 5} paintOrder="stroke" fontFamily={MONO}>
          {label}
        </text>
      )}
    </g>
  );
}

/** Byte ruler under a Slot64: tick labels at the given byte offsets (default 0 / 16 / 32 / 48 / 64). */
export function ByteRuler({ x, y, w, marks = [0, 16, 32, 48, 64], size = 18, k = 1 }: { x: number; y: number; w: number; marks?: number[]; size?: number; k?: number }) {
  if (k <= 0) return null;
  return (
    <g opacity={k} fontFamily={MONO}>
      {marks.map((b) => (
        <text key={b} x={x + (b / 64) * w} y={y} fontSize={size} fill={C.muted} textAnchor="middle" dominantBaseline="central">
          {b}
        </text>
      ))}
    </g>
  );
}

/** R2's 64 B producer-index line (SVG), top-left (x, y): "prod_idx = <value>", K.meta outline, optional pulse 0..1. */
export function MetaLine({ x, y, w = 300, h = 56, value, pulse = 0, k = 1, size }: { x: number; y: number; w?: number; h?: number; value: string; pulse?: number; k?: number; size?: number }) {
  if (k <= 0) return null;
  const fs = size ?? Math.max(16, Math.min(24, h * 0.42));
  return (
    <g opacity={k} fontFamily={MONO}>
      {pulse > 0 && <rect x={x - 8} y={y - 8} width={w + 16} height={h + 16} rx={14} fill={K.meta} opacity={0.25 * pulse} filter="url(#softglow)" />}
      <rect x={x} y={y} width={w} height={h} rx={8} fill="#0f2233" stroke={K.meta} strokeWidth={3} />
      <text x={x + w / 2} y={y + h / 2 + 1} fontSize={fs} fontWeight={700} fill={K.meta} textAnchor="middle" dominantBaseline="central">
        prod_idx = {value}
      </text>
    </g>
  );
}

// ---------------------------------------------------------------- the testbed path
/** Fixed geometry of the Testbed drawing (frame px at s = 1, before dx/dy). */
export const TB = {
  gen: { x: 70, w: 270 },
  card: { x: 560, w: 420 },
  host: { x: 1200, w: 640 },
  h: 190,
};
/**
 * mercury ⇄ 100 GbE ⇄ CN106 ⇄ PCIe Gen5 x4 ⇄ saturn (rx_zone in L3 + cpu40), as one row centred at y = 0 of a
 * group translated to (dx, dy) and scaled by s. `fwd` / `back` (px travelled, drive with real time) animate packets on
 * the forward path and, when `back` is given, on the reply path (MOVDIR64B back to the card, then to mercury).
 * `k` fades the whole drawing; `hostSub` overrides the text under cpu40.
 */
export function Testbed({
  dx = 0,
  dy = 470,
  s = 1,
  k = 1,
  fwd,
  back,
  rings = 4,
  hostSub = "busy % = ?",
  linkLabels = true,
}: {
  dx?: number;
  dy?: number;
  s?: number;
  k?: number;
  fwd?: number;
  back?: number;
  rings?: number;
  hostSub?: string;
  linkLabels?: boolean;
}) {
  if (k <= 0) return null;
  const { gen, card, host, h } = TB;
  const top = -h / 2;
  const fy = back !== undefined ? -28 : 0; // forward lane (upper) when a reply lane is shown
  const by = 28;
  const lanes = (x0: number, x1: number, y: number, travel: number | undefined, color: string, dir: 1 | -1) => {
    if (travel === undefined) return null;
    const gap = 46;
    const len = x1 - x0;
    const off = ((travel % gap) + gap) % gap;
    const out: React.ReactNode[] = [];
    for (let d = off; d < len; d += gap) {
      const px = dir === 1 ? x0 + d : x1 - d;
      const edge = clamp01(Math.min(d, len - d) / 24);
      out.push(<rect key={d} x={px - 9} y={y - 9} width={18} height={18} rx={4} fill={color} opacity={0.9 * edge} />);
    }
    return <g>{out}</g>;
  };
  const ringX = host.x + 30;
  const ringW = 300;
  const nR = Math.max(1, Math.min(8, rings));
  const rh = Math.max(4, Math.min(24, (h - 84) / nR - 6));
  return (
    <g transform={`translate(${dx},${dy}) scale(${s})`} opacity={k} fontFamily={FONT}>
      {/* links */}
      <line x1={gen.x + gen.w} y1={fy} x2={card.x} y2={fy} stroke={C.line} strokeWidth={6} />
      <line x1={card.x + card.w} y1={fy} x2={host.x} y2={fy} stroke={C.line} strokeWidth={6} />
      {back !== undefined && (
        <>
          <line x1={gen.x + gen.w} y1={by} x2={card.x} y2={by} stroke={C.line} strokeWidth={6} />
          <line x1={card.x + card.w} y1={by} x2={host.x} y2={by} stroke={C.line} strokeWidth={6} />
        </>
      )}
      {lanes(gen.x + gen.w, card.x, fy, fwd, K.slot, 1)}
      {lanes(card.x + card.w, host.x, fy, fwd, K.card, 1)}
      {lanes(card.x + card.w, host.x, by, back, K.host, -1)}
      {lanes(gen.x + gen.w, card.x, by, back, C.green, -1)}
      {linkLabels && (
        <>
          <text x={(gen.x + gen.w + card.x) / 2} y={top - 6} fontSize={22} fontWeight={700} fill={C.muted} textAnchor="middle">
            100 GbE
          </text>
          <text x={(card.x + card.w + host.x) / 2} y={top - 6} fontSize={22} fontWeight={700} fill={C.muted} textAnchor="middle">
            PCIe Gen5 x4
          </text>
        </>
      )}
      {/* mercury */}
      <rect x={gen.x} y={top} width={gen.w} height={h} rx={18} fill="#111a2e" stroke={K.gen} strokeWidth={3} />
      <text x={gen.x + gen.w / 2} y={-22} fontSize={34} fontWeight={800} fill={C.text} textAnchor="middle" dominantBaseline="central">
        mercury
      </text>
      <text x={gen.x + gen.w / 2} y={24} fontSize={21} fill={C.muted} textAnchor="middle" dominantBaseline="central">
        ConnectX-5 · 64 B
      </text>
      {/* CN106 */}
      <rect x={card.x} y={top} width={card.w} height={h} rx={18} fill="#0e1f2a" stroke={K.card} strokeWidth={3} />
      <text x={card.x + card.w / 2} y={-40} fontSize={34} fontWeight={800} fill={C.text} textAnchor="middle" dominantBaseline="central">
        CN106 DPU
      </text>
      <text x={card.x + card.w / 2} y={6} fontSize={21} fill={C.muted} textAnchor="middle" dominantBaseline="central">
        NIX0 → ARM RX cores
      </text>
      <text x={card.x + card.w / 2} y={40} fontSize={21} fill={K.card} textAnchor="middle" dominantBaseline="central" fontFamily={MONO}>
        PEM0 WC stores
      </text>
      {/* saturn */}
      <rect x={host.x} y={top} width={host.w} height={h} rx={18} fill="#121a33" stroke={K.host} strokeWidth={3} />
      <text x={host.x + host.w / 2} y={top + 24} fontSize={22} fontWeight={800} fill={K.host} textAnchor="middle" dominantBaseline="central">
        saturn (Sapphire Rapids)
      </text>
      {Array.from({ length: nR }, (_, i) => {
        const yy = top + 48 + i * (rh + 6);
        return (
          <g key={i}>
            <rect x={ringX} y={yy} width={ringW} height={rh} rx={5} fill="#101831" stroke={K.slot} strokeWidth={1.8} />
            {Array.from({ length: 9 }, (_, j) => (
              <line key={j} x1={ringX + ((j + 1) * ringW) / 10} y1={yy + 3} x2={ringX + ((j + 1) * ringW) / 10} y2={yy + rh - 3} stroke={K.slot} strokeWidth={1} opacity={0.45} />
            ))}
          </g>
        );
      })}
      <text x={ringX + ringW / 2} y={-top - 13} fontSize={19} fill={C.muted} textAnchor="middle" dominantBaseline="central" fontFamily={MONO}>
        rx_zone · {nR} ring{nR > 1 ? "s" : ""} · L3
      </text>
      <rect x={host.x + 370} y={top + 50} width={230} height={h - 70} rx={14} fill="#0f1730" stroke={K.host} strokeWidth={3} />
      <text x={host.x + 485} y={-6} fontSize={34} fontWeight={800} fill={C.text} textAnchor="middle" dominantBaseline="central" fontFamily={MONO}>
        cpu40
      </text>
      <text x={host.x + 485} y={36} fontSize={20} fill={C.muted} textAnchor="middle" dominantBaseline="central">
        {hostSub}
      </text>
    </g>
  );
}

// ---------------------------------------------------------------- charts
export type BarDef = { label: string; sub?: string; value: number; text: string; color: string };
/**
 * Vertical bar chart (SVG) inside [x0, x1] × [y1 (top), y0 (bottom, the axis)]. `show[i]` (0..1) grows bar i; its
 * value text appears only once the bar is > 85 % grown (no intermediate numbers). `hi` = highlighted bar (glow);
 * `dim` (0..1) fades every bar except `hi`. Category label at y0 + 34, optional sub-label at y0 + 64.
 */
export function BarChart({
  x0,
  x1,
  y0,
  y1,
  max = 100,
  bars,
  show,
  hi = -1,
  dim = 0,
  ticks = [],
  unit = "",
  barW,
  valueSize = 30,
  labelSize = 24,
  subSize = 19,
  k = 1,
}: {
  x0: number;
  x1: number;
  y0: number;
  y1: number;
  max?: number;
  bars: BarDef[];
  show: number[];
  hi?: number;
  dim?: number;
  ticks?: number[];
  unit?: string;
  barW?: number;
  valueSize?: number;
  labelSize?: number;
  subSize?: number;
  k?: number;
}) {
  if (k <= 0) return null;
  const n = bars.length;
  const slot = (x1 - x0) / Math.max(1, n);
  const bw = barW ?? slot * 0.58;
  const sy = (v: number) => y0 - (clamp01(v / max) * (y0 - y1));
  return (
    <g opacity={k} fontFamily={FONT}>
      {ticks.map((t) => (
        <g key={t}>
          <line x1={x0 - 8} y1={sy(t)} x2={x1} y2={sy(t)} stroke={C.line} strokeWidth={1.5} strokeDasharray="4 8" opacity={0.7} />
          <text x={x0 - 16} y={sy(t)} fontSize={20} fill={C.muted} textAnchor="end" dominantBaseline="central">
            {t}
            {unit}
          </text>
        </g>
      ))}
      <line x1={x0 - 8} y1={y0} x2={x1} y2={y0} stroke={C.muted} strokeWidth={2} />
      {bars.map((b, i) => {
        const g = clamp01(show[i] ?? 0);
        const cx = x0 + slot * (i + 0.5);
        const top = sy(b.value * g);
        const op = hi >= 0 && i !== hi ? 1 - 0.6 * clamp01(dim) : 1;
        const vk = clamp01((g - 0.85) / 0.15);
        return (
          <g key={i} opacity={op}>
            {i === hi && g > 0 && <rect x={cx - bw / 2 - 6} y={top - 6} width={bw + 12} height={y0 - top + 6} rx={12} fill={b.color} opacity={0.25} filter="url(#softglow)" />}
            {g > 0 && y0 - top > 0.5 && <rect x={cx - bw / 2} y={top} width={bw} height={y0 - top} rx={8} fill={b.color} opacity={0.92} />}
            {vk > 0 && (
              <text x={cx} y={top - valueSize * 0.75} fontSize={valueSize} fontWeight={800} fill={i === hi ? C.yellow : C.text} textAnchor="middle" dominantBaseline="central" opacity={vk} stroke={C.bg} strokeWidth={valueSize / 5} paintOrder="stroke">
                {b.text}
              </text>
            )}
            <text x={cx} y={y0 + 34} fontSize={labelSize} fontWeight={800} fill={C.text} textAnchor="middle" dominantBaseline="central">
              {b.label}
            </text>
            {b.sub && (
              <text x={cx} y={y0 + 64} fontSize={subSize} fill={C.muted} textAnchor="middle" dominantBaseline="central">
                {b.sub}
              </text>
            )}
          </g>
        );
      })}
    </g>
  );
}

/** Horizontal bar row: label on the left (right-aligned at x - 16), bar from x, value text at the bar end. */
export function HBar({
  x,
  y,
  len,
  k = 1,
  h = 46,
  color,
  label,
  value,
  labelSize = 26,
  valueSize = 32,
  opacity = 1,
  dash = false,
}: {
  x: number;
  y: number;
  len: number;
  k?: number;
  h?: number;
  color: string;
  label: string;
  value: string;
  labelSize?: number;
  valueSize?: number;
  opacity?: number;
  dash?: boolean;
}) {
  if (opacity <= 0) return null;
  const L = len * clamp01(k);
  return (
    <g opacity={opacity} fontFamily={FONT}>
      <text x={x - 16} y={y + h / 2} fontSize={labelSize} fill={C.text} fontWeight={600} textAnchor="end" dominantBaseline="central">
        {label}
      </text>
      {L > 0 && (
        <rect x={x} y={y} width={L} height={h} rx={10} fill={dash ? "none" : color} stroke={color} strokeWidth={dash ? 3 : 0} strokeDasharray={dash ? "10 7" : undefined} opacity={0.92} />
      )}
      {k > 0.85 && (
        <text x={x + L + 16} y={y + h / 2} fontSize={valueSize} fontWeight={800} fill={color} dominantBaseline="central" opacity={clamp01((k - 0.85) / 0.15)}>
          {value}
        </text>
      )}
    </g>
  );
}
