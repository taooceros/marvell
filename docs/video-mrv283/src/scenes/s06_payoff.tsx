import { C, Cue, K, SceneDef, Stage, fade, prog, useRealT, useT } from "../lib";
import { HBar, HText, SeqStream, Tag } from "./rx";

// <cues>
const cues: Cue[] = [
  [0.60, 7.16, "With the real host write over **PEM0 WC**, one RX core moves **70.98 Mpps**: more than one TX core's **69.43**.", "Even with the real write into host memory, one receive core moves seventy point nine eight. That beats one transmit core."], // 0
  [7.51, 14.61, "Single in-order flow, end to end: **30.56 → 66.10 Mpps** (**2.16×**), with **zero** packets out of order.", "And the single in-order flow climbs from thirty point six to sixty-six point one, end to end, with zero packets out of order."], // 1
];
const DUR = 16.01; // <dur>
// </cues>

const T = cues.map((c) => c[0]);
const BX = 600; // bar start
const PX = 14; // px per Mpps

function Body() {
  const t = useT();
  const r = useRealT();
  const txX = BX + 69.43 * PX;
  const e2e = fade(t, T[1] + 0.1);
  return (
    <Stage>
      {/* cue 0: one RX core including the real PEM0 WC store into host memory */}
      <g opacity={fade(t, 0.3)}>
        <HText x={120} y={168} size={28} color={C.text} anchor="start" weight={800}>
          one RX core, with the real write into host memory
        </HText>
        <HText x={120} y={206} size={22} color={C.muted} anchor="start" weight={500}>
          rx-only + PEM0 WC stores to the host ring (wc-sink), Mpps
        </HText>
        <HBar x={BX} y={250} len={25.1 * PX} k={prog(t, T[0] + 0.6, 0.8)} color={C.dim} label="stock DPDK" value="25.10" h={54} />
        <HBar x={BX} y={330} len={70.98 * PX} k={prog(t, T[0] + 1.6, 1.4)} color={C.yellow} label="all five steps" value="70.98" h={54} valueSize={40} />
        <g opacity={prog(t, T[0] + 3.2, 0.5)}>
          <line x1={txX} y1={232} x2={txX} y2={404} stroke={K.tx} strokeWidth={4} strokeDasharray="12 8" />
          <HText x={txX} y={440} size={24} color={K.tx} weight={800}>
            one TX core: 69.43
          </HText>
        </g>
        <Tag x={1745} y={296} text="RX now beats TX" color={C.green} size={26} opacity={prog(t, T[0] + 4.4, 0.4)} />
      </g>

      {/* cue 1: strict single flow, end to end */}
      <g opacity={e2e}>
        <HText x={120} y={530} size={28} color={C.text} anchor="start" weight={800}>
          one strictly in-order flow, end to end
        </HText>
        <HText x={120} y={568} size={22} color={C.muted} anchor="start" weight={500}>
          1 RX core + 1 host core + 1 TX core · W = 1024 · every packet checked, Mpps
        </HText>
        <HBar x={BX} y={606} len={30.56 * PX} k={prog(t, T[1] + 0.6, 0.8)} color={C.dim} label="stock DPDK" value="30.56" h={54} />
        <HBar x={BX} y={686} len={66.1 * PX} k={prog(t, T[1] + 1.6, 1.4)} color={C.cyan} label="all five steps, B = 128" value="66.10" h={54} valueSize={40} />
        <Tag x={1790} y={713} text="2.16×" color={C.yellow} size={34} solid opacity={prog(t, T[1] + 3.0, 0.4)} />
        <line x1={120} y1={812} x2={1580} y2={812} stroke={C.line} strokeWidth={3} />
        <SeqStream x0={120} x1={1580} y={812} travel={(r - T[1]) * 260 + 1400} gap={62} size={40} numberFrom={0} color={C.green} opacity={prog(t, T[1] + 3.6, 0.5)} />
        <Tag x={1730} y={812} text="0 out of order" color={C.green} size={26} opacity={prog(t, T[1] + 4.4, 0.4)} />
      </g>
    </Stage>
  );
}

export const S06: SceneDef = {
  id: "S06",
  title: "Act 2 · What One RX Core Now Buys",
  stage: 1,
  source: "wc-sink + split_1_1 · H = 1 · W = 1024",
  dur: DUR,
  cues,
  C: Body,
};
