// Private SVG helpers for S01–S03 (scene agent Mrv285ScenesA). Draw inside <Stage>.
import React from "react";
import { C, FONT, MONO, clamp01 } from "../lib";
import { HText, mix } from "./hrx";

/** Scale children about (cx, cy) by s (drive with pop() for an overshooting entrance). */
export function Pop({ cx, cy, s, children }: { cx: number; cy: number; s: number; children: React.ReactNode }) {
  if (s <= 0) return null;
  return <g transform={`translate(${cx} ${cy}) scale(${s}) translate(${-cx} ${-cy})`}>{children}</g>;
}

/** Rounded chip centred at (x, y). `lit` 0..1 fills it with `color` (text turns dark) and adds a soft glow. */
export function Chip({
  x,
  y,
  w,
  h = 76,
  rx,
  text,
  color,
  lit = 0,
  size = 30,
  mono = false,
  opacity = 1,
}: {
  x: number;
  y: number;
  w: number;
  h?: number;
  rx?: number;
  text: string;
  color: string;
  lit?: number;
  size?: number;
  mono?: boolean;
  opacity?: number;
}) {
  if (opacity <= 0) return null;
  const L = clamp01(lit);
  const r = rx ?? h / 2;
  return (
    <g opacity={opacity}>
      {L > 0 && <rect x={x - w / 2 - 8} y={y - h / 2 - 8} width={w + 16} height={h + 16} rx={r + 8} fill={color} opacity={0.35 * L} filter="url(#softglow)" />}
      <rect x={x - w / 2} y={y - h / 2} width={w} height={h} rx={r} fill={mix("#101831", color, 0.9 * L)} stroke={color} strokeWidth={3} />
      <text x={x} y={y + 1} fontSize={size} fontWeight={800} fill={mix(color, C.bg, L)} textAnchor="middle" dominantBaseline="central" fontFamily={mono ? MONO : FONT}>
        {text}
      </text>
    </g>
  );
}

/** Square bracket from x0 to x1 at y; its ends point toward the bracketed items (`dir` 1 = down, -1 = up), label on the far side. */
export function Bracket({
  x0,
  x1,
  y,
  dir = 1,
  label,
  color = C.muted,
  size = 26,
  opacity = 1,
}: {
  x0: number;
  x1: number;
  y: number;
  dir?: 1 | -1;
  label?: string;
  color?: string;
  size?: number;
  opacity?: number;
}) {
  if (opacity <= 0) return null;
  const e = 14 * dir;
  return (
    <g opacity={opacity}>
      <path d={`M${x0} ${y + e} L${x0} ${y} L${x1} ${y} L${x1} ${y + e}`} fill="none" stroke={color} strokeWidth={3} strokeLinejoin="round" strokeLinecap="round" />
      {label && (
        <HText x={(x0 + x1) / 2} y={y - dir * (size * 0.95)} size={size} color={color} weight={800}>
          {label}
        </HText>
      )}
    </g>
  );
}
