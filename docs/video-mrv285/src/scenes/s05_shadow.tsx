import { C, Cue, K, SceneDef, Stage, lerp, prog, useT } from "../lib";
import { HBar, HText, Tag, mix } from "./hrx";

// <cues>
const cues: Cue[] = [
  [0.60, 9.84, "Why so large? R0 retires only **34.4 instr**/packet (IPC **1.56**). Add **31** of `jhash` or **34** of byte checks: still **21.8 cycles**. It **waits**.", "Why so big? R zero retires just thirty-four instructions per packet. Add thirty more, and it still takes twenty-two cycles. It is waiting on L three, not working."], // 0
  [10.19, 18.07, "With app work on the same core, that wait gets overlapped. R2's real saving: **−11.8 instr**/packet, **+3.9%** (133.95 → 139.18 Mpps).", "With real app work on the same core, that wait gets overlapped. Then R two saves twelve instructions per packet: three point nine percent more throughput."], // 1
];
const DUR = 19.47; // <dur>
// </cues>

const T = cues.map((c) => c[0]);

// one per-packet time bar = 21.8 cycles (schematic widths): R0's own work chunk, then the wait on L3
const BX = 380;
const BW = 1000;
const BH = 84;
const ROW = [250, 420, 590]; // R0, + jhash, + byte checks (stage-0 gate runs)
const WORK = 0.2;
const BRY = 196; // "21.8 cycles" dimension line
const APP = (1 - WORK) / 3; // cue 1: three app-work rounds fill the former wait
const BRX = 1576; // throughput bracket

/**
 * One per-packet time bar at row top y: hatched wait (L3) under R0's orange work chunk. `chunk` (share of the bar)
 * slides in from the bar's right end as `slide` goes 0 → 1; `apps[j]` slides app-work round j into the wait.
 */
function TimeBar({ id, y, k, chunk = 0, slide = 0, apps = [] }: { id: string; y: number; k: number; chunk?: number; slide?: number; apps?: number[] }) {
  if (k <= 0) return null;
  return (
    <g opacity={k}>
      <clipPath id={id}>
        <rect x={BX} y={y} width={BW} height={BH} rx={12} />
      </clipPath>
      <rect x={BX} y={y} width={BW} height={BH} rx={12} fill="url(#hatch)" />
      <g clipPath={`url(#${id})`}>
        <rect x={BX} y={y} width={WORK * BW} height={BH} fill={K.busy} />
        {chunk > 0 && slide > 0 && <rect x={lerp(BX + BW, BX + WORK * BW, slide)} y={y} width={chunk * BW} height={BH} fill={C.yellow} stroke={C.bg} strokeWidth={3} />}
        {apps.map((a, j) => a > 0 && <rect key={j} x={lerp(BX + BW + 10, BX + (WORK + j * APP) * BW, a)} y={y} width={APP * BW} height={BH} fill={C.yellow} stroke={C.bg} strokeWidth={3} />)}
      </g>
      <rect x={BX} y={y} width={BW} height={BH} rx={12} fill="none" stroke={C.line} strokeWidth={2.5} />
    </g>
  );
}

function Body() {
  const t = useT();
  const out1 = 1 - prog(t, T[1], 0.5); // cue-0-only content leaves at the boundary
  // ---- cue 0: the gate runs add work into the wait; the bar (21.8 cycles) and 177.5 Mpps do not move
  const rowA = prog(t, T[0] - 0.3, 0.5);
  const rowB = prog(t, T[0] + 4.2, 0.6);
  const rowC = prog(t, T[0] + 5.8, 0.6);
  const yB = lerp(ROW[0], ROW[1], rowB);
  const yC = lerp(ROW[0], ROW[2], rowC);
  const same = prog(t, T[0] + 7.2, 0.5);
  const inf = prog(t, T[0] + 7.8, 0.4);
  const brBot = ROW[0] + BH + (ROW[1] - ROW[0]) * rowB + (ROW[2] - ROW[1]) * rowC;
  const thrY = (ROW[0] + brBot) / 2;
  const cy = BH / 2;
  // ---- cue 1: app work (ar = 3) overlaps the wait; R2 saves instructions, gains throughput
  const apps = [0, 1, 2].map((j) => prog(t, T[1] + 0.6 + j * 0.45, 0.7));
  const thrA = prog(t, T[1] + 5.4, 0.5);
  const thrB = prog(t, T[1] + 6.0, 0.5);

  return (
    <Stage>
      <Tag x={300} y={BRY} text="schematic" color={C.muted} size={20} opacity={rowA} />
      {/* one packet = 21.8 cycles (cue 0), then the app-work label takes the same spot */}
      <g opacity={prog(t, T[0] - 0.2, 0.5) * out1}>
        <line x1={BX} y1={BRY} x2={BX + BW} y2={BRY} stroke={C.muted} strokeWidth={3} />
        <line x1={BX} y1={BRY - 14} x2={BX} y2={BRY + 14} stroke={C.muted} strokeWidth={3} />
        <line x1={BX + BW} y1={BRY - 14} x2={BX + BW} y2={BRY + 14} stroke={C.muted} strokeWidth={3} />
        <HText x={BX + BW / 2} y={BRY} size={44} weight={800} color={mix(C.text, C.yellow, same)}>
          21.8 cycles
        </HText>
      </g>
      <HText x={BX + BW / 2} y={BRY} size={36} weight={800} color={C.yellow} opacity={prog(t, T[1] + 0.5, 0.5)}>
        app work: ar = 3
      </HText>
      <g opacity={same * out1}>
        <line x1={BX} y1={BRY + 16} x2={BX} y2={ROW[2] + BH + 6} stroke={C.text} strokeWidth={2} strokeDasharray="6 8" opacity={0.55} />
        <line x1={BX + BW} y1={BRY + 16} x2={BX + BW} y2={ROW[2] + BH + 6} stroke={C.text} strokeWidth={2} strokeDasharray="6 8" opacity={0.55} />
      </g>

      {/* rows: R0, then two copies peel off and take extra work into the wait */}
      <HText x={364} y={ROW[0] + cy} size={32} weight={800} anchor="end" opacity={rowA}>
        R0
      </HText>
      <TimeBar id="s05-r0" y={ROW[0]} k={rowA} apps={apps} />
      <TimeBar id="s05-jh" y={yB} k={Math.min(1, rowB * 3) * out1} chunk={0.18} slide={prog(t, T[0] + 4.7, 0.8)} />
      <TimeBar id="s05-bc" y={yC} k={Math.min(1, rowC * 3) * out1} chunk={0.2} slide={prog(t, T[0] + 6.3, 0.8)} />

      {/* cue 0 labels */}
      <g opacity={out1}>
        <HText x={BX + (WORK / 2) * BW} y={ROW[0] + BH + 28} size={26} color={K.busy} weight={700} opacity={prog(t, T[0] + 1.0, 0.5)}>
          34.4 instructions
        </HText>
        <HText x={940} y={ROW[0] + cy} size={28} weight={700} opacity={prog(t, T[0] + 1.6, 0.5)}>
          waiting on L3 (DDIO)
        </HText>
        <Tag x={1160} y={ROW[0] + cy} text="[INF]" color={K.inf} size={22} opacity={inf} />
        {inf > 0 && <rect x={BX + WORK * BW - 4} y={ROW[0] - 4} width={(1 - WORK) * BW + 8} height={BH + 8} rx={14} fill="none" stroke={K.inf} strokeWidth={3} opacity={0.8 * inf} />}
        <HText x={BX + (WORK + 0.09) * BW} y={yB + BH + 28} size={26} color={C.yellow} weight={700} opacity={prog(t, T[0] + 5.3, 0.4)}>
          +31 instr (jhash)
        </HText>
        <HText x={BX + (WORK + 0.1) * BW} y={yC + BH + 28} size={26} color={C.yellow} weight={700} opacity={prog(t, T[0] + 6.9, 0.4)}>
          +34 instr (byte checks)
        </HText>
        <HText x={BX + BW + 24} y={ROW[0] + cy} size={28} weight={700} anchor="start" opacity={prog(t, T[0] + 1.3, 0.5)}>
          IPC 1.56
        </HText>
        <HText x={BX + BW + 24} y={yB + cy} size={28} color={C.yellow} weight={700} anchor="start" opacity={prog(t, T[0] + 5.5, 0.4)}>
          IPC 2.98
        </HText>
        <HText x={BX + BW + 24} y={yC + cy} size={28} color={C.yellow} weight={700} anchor="start" opacity={prog(t, T[0] + 7.1, 0.4)}>
          IPC 3.11
        </HText>
        <HText x={BX} y={790} size={22} color={C.muted} anchor="start" weight={500} opacity={prog(t, T[0] + 1.0, 0.5)}>
          stage-0 gate runs, n = 1
        </HText>
      </g>

      {/* throughput stays: every row runs at 177.5 Mpps */}
      <g opacity={prog(t, T[0] + 0.2, 0.5) * out1}>
        <line x1={BRX} y1={ROW[0]} x2={BRX} y2={brBot} stroke={C.muted} strokeWidth={3} />
        <line x1={BRX - 14} y1={ROW[0] + cy} x2={BRX} y2={ROW[0] + cy} stroke={C.muted} strokeWidth={3} />
        <line x1={BRX - 14} y1={yB + cy} x2={BRX} y2={yB + cy} stroke={C.muted} strokeWidth={3} opacity={rowB} />
        <line x1={BRX - 14} y1={yC + cy} x2={BRX} y2={yC + cy} stroke={C.muted} strokeWidth={3} opacity={rowC} />
        <HText x={1716} y={thrY - 20} size={60} weight={800}>
          177.5
        </HText>
        <HText x={1716} y={thrY + 34} size={26} color={C.muted} weight={600}>
          Mpps
        </HText>
      </g>

      {/* cue 1: overlapped, then R2's saving */}
      <Tag x={BX + (WORK + 1.5 * APP) * BW} y={ROW[0] + BH + 32} text="[INF] overlapped" color={K.inf} size={22} opacity={prog(t, T[1] + 2.4, 0.4)} />
      <HText x={BX} y={478} size={26} color={C.muted} anchor="start" weight={600} opacity={prog(t, T[1] + 3.1, 0.4)}>
        instructions / packet
      </HText>
      <HBar x={BX} y={510} len={BW} k={prog(t, T[1] + 3.4, 0.8)} h={60} color={K.r0} label="R0" value="130.3" labelSize={30} valueSize={36} opacity={prog(t, T[1] + 3.2, 0.3)} />
      <HBar x={BX} y={594} len={(BW * 118.48) / 130.32} k={prog(t, T[1] + 3.9, 0.8)} h={60} color={K.r2} label="R2" value="118.5" labelSize={30} valueSize={36} opacity={prog(t, T[1] + 3.7, 0.3)} />
      <Tag x={1478} y={624} text="−11.8" color={K.free} size={28} opacity={prog(t, T[1] + 4.9, 0.4)} />
      {/* throughput keeps its column: R0 → R2 with app work */}
      <HText x={1716} y={410} size={24} color={C.muted} weight={600} opacity={thrA}>
        throughput
      </HText>
      <HText x={1606} y={470} size={24} color={K.r0} weight={800} anchor="end" opacity={thrA}>
        R0
      </HText>
      <HText x={1716} y={470} size={52} weight={800} color={K.r0} opacity={thrA}>
        133.95
      </HText>
      <HText x={1716} y={530} size={40} color={C.muted} opacity={thrB}>
        ↓
      </HText>
      <HText x={1606} y={590} size={24} color={K.r2} weight={800} anchor="end" opacity={thrB}>
        R2
      </HText>
      <HText x={1716} y={590} size={52} weight={800} color={K.r2} opacity={thrB}>
        139.18
      </HText>
      <HText x={1716} y={642} size={26} color={C.muted} weight={600} opacity={thrB}>
        Mpps
      </HText>
      <Tag x={1716} y={712} text="+3.9%" color={C.yellow} size={30} solid opacity={prog(t, T[1] + 6.8, 0.4)} />
    </Stage>
  );
}

export const S05: SceneDef = {
  id: "S05",
  title: "Act 2 · The Caveat: A Latency Shadow",
  stage: 1,
  source: "stage-0 gates (n = 1) · ar = 3 saturated (n = 3)",
  dur: DUR,
  cues,
  C: Body,
};
