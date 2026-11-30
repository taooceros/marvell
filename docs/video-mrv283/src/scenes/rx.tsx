// Shared MRV-283 vocabulary: verified data constants + reusable SVG pieces (draw inside <Stage>).
// Every number below is recomputed by data/verify_facts.py (provenance: data/FACTS.md).
import React from "react";
import { C, FONT, K, MONO, clamp01, lerp } from "../lib";

// ---------------------------------------------------------------- data
export type Step = { id: string; name: string; mpps: number; txt: string; cyc: string; l1r: number };
/** One ARM RX core, rx-only (A1_rxonly), n = 3 medians. */
export const LADDER: Step[] = [
  { id: "S0", name: "DPDK", mpps: 27.26, txt: "27.3", cyc: "72.3", l1r: 2.75 },
  { id: "S1", name: "no mbuf", mpps: 46.47, txt: "46.5", cyc: "42.4", l1r: 2.17 },
  { id: "S2d", name: "CQE line 1", mpps: 58.25, txt: "58.3", cyc: "33.8", l1r: 1.88 },
  { id: "S2l", name: "+LDADDA", mpps: 61.55, txt: "61.5", cyc: "32.0", l1r: 1.94 },
  { id: "S3", name: "+pipeline", mpps: 69.53, txt: "69.5", cyc: "28.3", l1r: 0.71 },
  { id: "Pool", name: "2 MiB pool", mpps: 78.0, txt: "78.0", cyc: "25.3", l1r: 0.4 },
];
/** Per-core ceilings (MRV-282): one host core, one ARM TX core. */
export const CEIL = { host: 76.69, tx: 69.43 };
/** Ladder chart placement shared by S04 and S05 so the bars stay put across the cut. */
export const CHART = { x0: 1020, x1: 1700, y0: 700, y1: 210 };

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
}: {
  x: number;
  y: number;
  text: string;
  color?: string;
  size?: number;
  solid?: boolean;
  opacity?: number;
  w?: number;
}) {
  if (opacity <= 0) return null;
  const width = w ?? text.length * size * 0.58 + size * 1.3;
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
        fontFamily={FONT}
      >
        {text}
      </text>
    </g>
  );
}

// ---------------------------------------------------------------- actors
/** Blend two #rrggbb colours. */
export function mix(a: string, b: string, k: number): string {
  const rgb = (s: string) => [1, 3, 5].map((i) => parseInt(s.slice(i, i + 2), 16));
  const [x, y] = [rgb(a), rgb(b)];
  return `#${x.map((v, i) => Math.round(lerp(v, y[i], clamp01(k))).toString(16).padStart(2, "0")).join("")}`;
}

/** A CPU core / device box centred at (x, y). `heat` (0..1) blends the border to red (bottleneck). */
export function CoreBox({
  x,
  y,
  w = 220,
  h = 110,
  label,
  sub,
  color = K.rx,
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
 * Packets moving left→right along y from x0 to x1 (SVG). Packet idx sits at x0 + travel - idx·gap.
 * `numberFrom`: packets right of this x show their sequence number (idx + 1); `colorAt` overrides colour.
 */
export function SeqStream({
  x0,
  x1,
  y,
  travel,
  gap = 64,
  size = 40,
  color = K.pay,
  numberFrom = Infinity,
  colorAt,
  opacity = 1,
}: {
  x0: number;
  x1: number;
  y: number;
  travel: number;
  gap?: number;
  size?: number;
  color?: string;
  numberFrom?: number;
  colorAt?: (idx: number, x: number) => string;
  opacity?: number;
}) {
  if (opacity <= 0) return null;
  const out: React.ReactNode[] = [];
  const first = Math.floor(travel / gap);
  for (let idx = first; idx >= 0; idx--) {
    const x = x0 + travel - idx * gap;
    if (x > x1) continue;
    if (x < x0) break;
    const c = colorAt ? colorAt(idx, x) : color;
    const fadeIn = clamp01((x - x0) / 60) * clamp01((x1 - x) / 60);
    out.push(
      <g key={idx} opacity={fadeIn}>
        <rect x={x - size / 2} y={y - size / 2} width={size} height={size} rx={7} fill={c} opacity={0.9} />
        {x >= numberFrom && (
          <text x={x} y={y + 1} fontSize={size * 0.5} fontWeight={800} fill={C.bg} textAnchor="middle" dominantBaseline="central" fontFamily={FONT}>
            {idx + 1}
          </text>
        )}
      </g>,
    );
  }
  return <g opacity={opacity}>{out}</g>;
}

// ---------------------------------------------------------------- per-packet memory traffic
export type LineState = "idle" | "read" | "write" | "skip";
/**
 * One 64 B cache line touched per packet (SVG), top-left at (x, y). `state` picks the look:
 * read = solid outline, write = red hatched + "W", skip = dim dashed.
 */
export function LineTile({
  x,
  y,
  w = 300,
  h = 96,
  label,
  sub,
  color,
  state,
  k = 1,
  strike = 0,
}: {
  x: number;
  y: number;
  w?: number;
  h?: number;
  label: string;
  sub?: string;
  color: string;
  state: LineState;
  k?: number;
  strike?: number;
}) {
  if (k <= 0) return null;
  const skip = state === "skip";
  const write = state === "write";
  const stroke = skip ? C.dim : write ? K.write : state === "idle" ? C.line : color;
  const halo = write ? "#2a0d12" : "none";
  return (
    <g opacity={k * (skip ? 0.55 : 1)} fontFamily={FONT}>
      <rect x={x} y={y} width={w} height={h} rx={12} fill={write ? "url(#hatchRed)" : "#101831"} stroke={stroke} strokeWidth={3} strokeDasharray={skip ? "10 8" : undefined} />
      {state === "read" && <rect x={x} y={y} width={w} height={h} rx={12} fill={color} opacity={0.14} />}
      <text x={x + 18} y={y + (sub ? h * 0.36 : h / 2)} fontSize={26} fontWeight={700} fill={skip ? C.dim : C.text} dominantBaseline="central" stroke={halo} strokeWidth={write ? 6 : 0} paintOrder="stroke">
        {label}
      </text>
      {sub && (
        <text x={x + 18} y={y + h * 0.72} fontSize={20} fill={skip ? C.dim : write ? "#ffd6da" : C.muted} dominantBaseline="central" fontFamily={MONO} stroke={halo} strokeWidth={write ? 6 : 0} paintOrder="stroke">
          {sub}
        </text>
      )}
      {write && (
        <g>
          <circle cx={x + w - 26} cy={y + 26} r={16} fill={K.write} stroke="#fff" strokeWidth={2} />
          <text x={x + w - 26} y={y + 27} fontSize={18} fontWeight={800} fill="#fff" textAnchor="middle" dominantBaseline="central">
            W
          </text>
        </g>
      )}
      {strike > 0 && <line x1={x - 8} y1={y + h / 2} x2={x - 8 + (w + 16) * clamp01(strike)} y2={y + h / 2} stroke={C.red} strokeWidth={5} strokeLinecap="round" />}
    </g>
  );
}

// ---------------------------------------------------------------- ladder chart
/**
 * One-RX-core ladder (rx-only Mpps, 0–90) inside [x0, x1] × [y1 (top), y0 (bottom)].
 * show[i] grows bar i (0..1); `hi` = highlighted bar index; tx/host = opacity of the per-core ceiling lines;
 * cyc = opacity of the "cycles / packet" row under the bars.
 */
export function LadderChart({
  x0,
  x1,
  y0,
  y1,
  show,
  hi = -1,
  tx = 0,
  host = 0,
  cyc = 0,
  opacity = 1,
}: {
  x0: number;
  x1: number;
  y0: number;
  y1: number;
  show: number[];
  hi?: number;
  tx?: number;
  host?: number;
  cyc?: number;
  opacity?: number;
}) {
  if (opacity <= 0) return null;
  const max = 90;
  const sy = (v: number) => y0 - (v / max) * (y0 - y1);
  const n = LADDER.length;
  const slot = (x1 - x0) / n;
  const bw = slot * 0.62;
  const cols = [C.dim, "#3a86c8", "#2f9fd8", "#25b4e4", C.cyan, C.yellow];
  return (
    <g opacity={opacity} fontFamily={FONT}>
      {[0, 20, 40, 60, 80].map((v) => (
        <g key={v}>
          <line x1={x0} y1={sy(v)} x2={x1} y2={sy(v)} stroke={C.line} strokeWidth={1.5} opacity={v === 0 ? 0 : 0.55} />
          <text x={x0 - 12} y={sy(v)} fontSize={22} fill={C.muted} textAnchor="end" dominantBaseline="central">
            {v}
          </text>
        </g>
      ))}
      <text x={x0 - 12} y={y1 - 34} fontSize={22} fill={C.muted} textAnchor="start">
        Mpps · one RX core
      </text>
      {tx > 0 && (
        <g opacity={tx}>
          <line x1={x0} y1={sy(CEIL.tx)} x2={x1} y2={sy(CEIL.tx)} stroke={K.tx} strokeWidth={3} strokeDasharray="12 9" />
          <HText x={x1 + 10} y={sy(CEIL.tx) + 12} size={21} color={K.tx} anchor="start" weight={800}>
            TX core 69.4
          </HText>
        </g>
      )}
      {host > 0 && (
        <g opacity={host}>
          <line x1={x0} y1={sy(CEIL.host)} x2={x1} y2={sy(CEIL.host)} stroke={K.host} strokeWidth={3} strokeDasharray="4 7" />
          <HText x={x1 + 10} y={sy(CEIL.host) - 12} size={21} color={K.host} anchor="start" weight={800}>
            host core 76.7
          </HText>
        </g>
      )}
      {LADDER.map((s, i) => {
        const k = clamp01(show[i] ?? 0);
        const cx = x0 + slot * (i + 0.5);
        const top = lerp(y0, sy(s.mpps), k);
        const on = i === hi;
        const col = cols[i];
        return (
          <g key={s.id}>
            {k > 0 && (
              <>
                {on && <rect x={cx - bw / 2 - 8} y={top - 8} width={bw + 16} height={y0 - top + 8} rx={10} fill={col} opacity={0.25} filter="url(#softglow)" />}
                <rect x={cx - bw / 2} y={top} width={bw} height={y0 - top} rx={8} fill={col} opacity={on || hi < 0 ? 0.95 : 0.6} />
              </>
            )}
            {k > 0.8 && (
              <HText x={cx} y={top - 24} size={on ? 34 : 28} color={on ? C.yellow : C.text} weight={800} opacity={clamp01((k - 0.8) / 0.2)}>
                {s.txt}
              </HText>
            )}
            <text x={cx} y={y0 + 30} fontSize={26} fontWeight={800} fill={on ? C.yellow : C.text} textAnchor="middle" dominantBaseline="central" opacity={k > 0 ? 1 : 0.35}>
              {s.id}
            </text>
            <text x={cx} y={y0 + 60} fontSize={19} fill={C.muted} textAnchor="middle" dominantBaseline="central" opacity={k > 0 ? 1 : 0.35}>
              {s.name}
            </text>
            {cyc > 0 && (
              <text x={cx} y={y0 + 92} fontSize={22} fontWeight={700} fill={C.red} textAnchor="middle" dominantBaseline="central" fontFamily={MONO} opacity={cyc * (k > 0 ? 1 : 0.35)}>
                {s.cyc}
              </text>
            )}
          </g>
        );
      })}
      {cyc > 0 && (
        <text x={x0 - 12} y={y0 + 92} fontSize={20} fill={C.red} textAnchor="end" dominantBaseline="central" opacity={cyc}>
          cyc/pkt
        </text>
      )}
      <line x1={x0} y1={y0} x2={x1} y2={y0} stroke={C.dim} strokeWidth={2.5} />
    </g>
  );
}

// ---------------------------------------------------------------- horizontal bars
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
      {k > 0.5 && (
        <text x={x + L + 16} y={y + h / 2} fontSize={valueSize} fontWeight={800} fill={color} dominantBaseline="central" opacity={clamp01((k - 0.5) / 0.5)}>
          {value}
        </text>
      )}
    </g>
  );
}
