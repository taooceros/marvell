import { Arrow, C, Cue, K, SceneDef, Stage, clamp01, countUp, fade, lerp, pop, prog, useT } from "../lib";
import { HText, Tag } from "./hrx";

// <cues>
const cues: Cue[] = [
  [0.60, 10.02, "**324 runs**: **27.39 B** packets in the **309** clean ones, **12.37 B** hard-verified; **0** bad, torn, misrouted or lost. PMU **100%** non-multiplexed.", "Three hundred twenty-four runs: twenty-seven point four billion packets, twelve point four billion fully verified, with zero bad, torn, misrouted or lost."], // 0
  [10.37, 19.87, "Pure RX **99.3% → 32.2%** · 80 Mpps headroom **2.66×** · CPU-bound **+12.1%** · sibling back to **97.9%**. Independent audit: **PASS**.", "Pure receive: ninety-nine to thirty-two percent. Headroom at eighty million: two point six six times. Saturated: plus twelve percent. Independent audit: pass."], // 1
];
const DUR = 21.27; // <dur>
// </cues>

const T = cues.map((c) => c[0]);

// The ledger (cue 0) compacts into a header strip that the results (cue 1) build on.
const CARD_W = 560;
const CARDS = [
  { x: 60, value: 324, dec: 0, unit: "", label: "runs", sub: ["267 main + 57 stage-0 gates"], color: C.text },
  { x: 680, value: 27.39, dec: 2, unit: " B", label: "packets", sub: ["309 clean runs"], color: K.slot },
  { x: 1300, value: 12.37, dec: 2, unit: " B", label: "hard-verified", sub: ["11.51 B end-to-end", "+ 0.87 B byte-by-byte"], color: C.green },
];
const ZEROS = ["bad", "torn", "misrouted", "lost"];
const ZERO_BG = "#0f2a24";
const TILE_Y = 372;
const TILE_H = 262;
const TILES = [
  { x: 60, w: 480, title: "Pure RX", value: "99.3% → 32.2%", size: 52, color: K.r3, steps: "cpu40 busy · R0 → R3" },
  { x: 560, w: 420, title: "80 Mpps headroom", value: "2.66×", size: 60, color: K.free, steps: "free time · R0 → R4" },
  { x: 1000, w: 420, title: "CPU-bound", value: "+12.1%", size: 60, color: K.r4, steps: "throughput · R0 → R4" },
  { x: 1440, w: 420, title: "Idle sibling", value: "97.9%", size: 60, color: K.sib, steps: "cpu104 · R5" },
];

/** Each tile's bar: cpu40 busy shrinking, free headroom growing, R4 throughput gain, sibling share filling. */
function TileBar({ i, m, x, y, w }: { i: number; m: number; x: number; y: number; w: number }) {
  const seg = (a: number, b: number, fill: string, op = 1) => <rect x={x + 3 + a * (w - 6)} y={y + 3} width={Math.max(0, (b - a) * (w - 6))} height={28} rx={5} fill={fill} opacity={op} />;
  const busy = i === 0 ? lerp(0.993, 0.322, m) : lerp(0.8872, 0.6994, m);
  return (
    <g>
      <rect x={x} y={y} width={w} height={34} rx={8} fill="#0d1428" stroke={C.line} strokeWidth={2} />
      {i < 2 && seg(0, busy, K.busy)}
      {i < 2 && seg(busy, 1, K.free, i === 0 ? 0.55 : 0.95)}
      {i === 2 && seg(0, 0.8, K.r0)}
      {i === 2 && seg(0.8, 0.8 + 0.8 * 0.121 * m, K.r4)}
      {i === 3 && seg(0, 0.979 * m, K.sib)}
    </g>
  );
}

function Body() {
  const t = useT();
  const k1 = prog(t, T[1], 0.6); // 0 = full ledger, 1 = header strip
  const cIn = [T[0] + 0.1, T[0] + 1.9, T[0] + 4.1];
  const tIn = [T[1] + 0.4, T[1] + 2.8, T[1] + 5.2, T[1] + 6.3];
  const cy = lerp(140, 128, k1);
  const ch = lerp(320, 132, k1);
  const zy = lerp(512, 280, k1);
  const zh = lerp(124, 64, k1);
  const sk = prog(t, T[1] + 7.4, 0.3);
  return (
    <Stage>
      {CARDS.map((c, i) => {
        // the ledger's empty form shows from the start; each entry lights up as its count arrives
        const k = prog(t, cIn[i], 0.45);
        const form = fade(t, T[0] - 0.2);
        if (form <= 0) return null;
        const cx = c.x + CARD_W / 2;
        return (
          <g key={c.label} opacity={form * lerp(0.35, 1, k)}>
            {i > 0 && <Arrow x1={c.x - 54} y1={cy + ch / 2} x2={c.x - 8} y2={cy + ch / 2} color={C.muted} w={4} k={prog(t, cIn[i] - 0.1, 0.4)} />}
            <rect x={c.x} y={cy} width={CARD_W} height={ch} rx={20} fill={C.panel} stroke={c.color} strokeOpacity={0.65} strokeWidth={2.5} />
            <HText x={cx} y={cy + lerp(102, 50, k1)} size={lerp(104, 56, k1)} color={c.color} weight={800} halo={C.panel} opacity={k}>
              {countUp(t, cIn[i], 1.2, c.value, c.dec) + c.unit}
            </HText>
            <HText x={cx} y={cy + lerp(194, 104, k1)} size={lerp(36, 26, k1)} weight={700} halo={C.panel}>
              {c.label}
            </HText>
            {c.sub.map((s, j) => (
              <HText key={s} x={cx} y={cy + lerp(250, 130, k1) + 34 * j} size={24} color={C.muted} weight={600} halo={C.panel} opacity={prog(t, cIn[i] + 0.7, 0.4) * (1 - prog(t, T[1], 0.5))}>
                {s}
              </HText>
            ))}
          </g>
        );
      })}

      {ZEROS.map((z, i) => {
        const s = pop(t, T[0] + 6.3 + 0.35 * i, 0.5);
        if (s <= 0) return null;
        const x = 60 + 460 * i;
        const mx = x + 210;
        const my = zy + zh / 2;
        return (
          <g key={z} transform={`translate(${mx},${my}) scale(${s}) translate(${-mx},${-my})`}>
            <rect x={x} y={zy} width={420} height={zh} rx={zh / 2} fill={ZERO_BG} stroke={K.ok} strokeWidth={3} />
            <HText x={x + lerp(80, 52, k1)} y={my} size={lerp(80, 44, k1)} color={K.ok} weight={800} halo={ZERO_BG}>
              0
            </HText>
            <HText x={x + lerp(138, 94, k1)} y={my} size={lerp(34, 26, k1)} anchor="start" weight={700} halo={ZERO_BG}>
              {z}
            </HText>
            <path d={`M ${x + lerp(362, 370, k1)} ${my} l 9 10 l 17 -20`} fill="none" stroke={K.ok} strokeWidth={5} strokeLinecap="round" strokeLinejoin="round" />
          </g>
        );
      })}

      <Tag x={960} y={716} text="PMU 100% non-multiplexed · 4 domains" color={K.slot} size={26} opacity={fade(t, T[0] + 7.8, T[1])} />
      <text x={960} y={852} fontSize={22} fill={C.muted} fontStyle="italic" textAnchor="middle" dominantBaseline="central" opacity={0.9 * prog(t, T[0] + 2.8, 0.5)}>
        15 stage-0 boundary probes excluded: 9 NIX0 ingress overload · 5 link CRC · 1 generator discard
      </text>

      {TILES.map((tile, i) => {
        const k = prog(t, tIn[i], 0.5);
        if (k <= 0) return null;
        const y = TILE_Y + (1 - k) * 30;
        return (
          <g key={tile.title} opacity={k}>
            <rect x={tile.x} y={y} width={tile.w} height={TILE_H} rx={20} fill={C.panel} stroke={tile.color} strokeWidth={3} />
            <HText x={tile.x + 24} y={y + 42} size={28} color={tile.color} weight={800} anchor="start" halo={C.panel}>
              {tile.title}
            </HText>
            <HText x={tile.x + 24} y={y + 110} size={tile.size} weight={800} anchor="start" halo={C.panel}>
              {tile.value}
            </HText>
            <TileBar i={i} m={prog(t, tIn[i] + 0.35, 1.0)} x={tile.x + 24} y={y + 166} w={tile.w - 48} />
            <HText x={tile.x + 24} y={y + 228} size={20} color={C.muted} weight={600} anchor="start" halo={C.panel}>
              {tile.steps}
            </HText>
          </g>
        );
      })}

      {sk > 0 && (
        <g transform={`translate(960,744) rotate(-4) scale(${lerp(1.5, 1, sk)})`} opacity={clamp01(sk * 1.6)}>
          <rect x={-360} y={-75} width={720} height={150} rx={20} fill={C.green} opacity={0.35 * (1 - prog(t, T[1] + 7.7, 0.7))} filter="url(#softglow)" />
          <rect x={-350} y={-65} width={700} height={130} rx={16} fill="rgba(67,197,158,0.12)" stroke={C.green} strokeWidth={6} />
          <rect x={-338} y={-53} width={676} height={106} rx={10} fill="none" stroke={C.green} strokeWidth={2} opacity={0.8} />
          <text x={0} y={-24} fontSize={28} fontWeight={700} fill={C.green} textAnchor="middle" dominantBaseline="central">
            Independent audit (carbon-4):
          </text>
          <text x={0} y={24} fontSize={60} fontWeight={800} fill={C.green} textAnchor="middle" dominantBaseline="central" letterSpacing={12}>
            PASS
          </text>
        </g>
      )}
    </Stage>
  );
}

export const S11: SceneDef = {
  id: "S11",
  title: "Recap · Verified, Packet by Packet",
  stage: 4,
  source: "324 runs · logs/mrv285-2026-11-30",
  dur: DUR,
  cues,
  C: Body,
};
