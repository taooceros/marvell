import { C, Cue, K, SceneDef, Stage, fade, prog, useRealT, useT } from "../lib";
import { CoreBox, HBar, HText, SeqStream, Tag } from "./rx";

// <cues>
const cues: Cue[] = [
  [0.60, 8.98, "**DirectPush**: an ARM **RX core** pushes each packet to the host, a **host core** runs Maglev, an ARM **TX core** replies.", "In DirectPush, an A R M receive core pushes each packet to the host, a host core runs Maglev, and an A R M transmit core replies."], // 0
  [9.33, 17.37, "One core per stage: host **76.7 Mpps**, TX **69.4 Mpps**, but RX only **27.3 Mpps**: **2.5–2.8×** slower.", "One core per stage: the host runs seventy-six point seven, transmit sixty-nine point four, but receive only twenty-seven point three."], // 1
  [17.72, 24.64, "A single flow hashes to **one RX queue**, so one RX core capped in-order traffic at **30.6 Mpps** end to end.", "And a single flow hashes to one receive queue, so that one slow core capped in-order traffic at thirty point six, end to end."], // 2
];
const DUR = 26.04; // <dur>
// </cues>

const T = cues.map((c) => c[0]);
const TOP = 250; // request lane
const BOT = 480; // reply lane
const PX = 12.2; // px per Mpps in the capacity rows
const BX = 560; // capacity bar start

function Body() {
  const t = useT();
  const r = useRealT();
  const a0 = (d: number) => fade(t, T[0] + d);
  const heat = prog(t, T[1] + 4.2, 0.8);
  const q = prog(t, T[2] + 0.3, 0.6);
  const travel = r * 170;
  return (
    <Stage>
      {/* outlines */}
      <g opacity={a0(0)}>
        <rect x={440} y={160} width={650} height={410} rx={26} fill="rgba(45,212,191,0.04)" stroke={K.card} strokeWidth={2.5} strokeDasharray="12 9" />
        <HText x={458} y={140} size={24} color={K.card} anchor="start" weight={800}>
          CN106 DPU
        </HText>
        <rect x={1250} y={160} width={610} height={410} rx={26} fill="rgba(124,147,214,0.05)" stroke={K.host} strokeWidth={2.5} strokeDasharray="12 9" />
        <HText x={1268} y={140} size={24} color={K.host} anchor="start" weight={800}>
          saturn · host
        </HText>
      </g>

      {/* lanes + packet streams (boxes drawn on top hide the packets inside them) */}
      <g opacity={a0(0.4)}>
        <line x1={310} y1={TOP} x2={1420} y2={TOP} stroke={C.line} strokeWidth={4} />
        <line x1={310} y1={BOT} x2={1420} y2={BOT} stroke={C.line} strokeWidth={4} />
        <SeqStream x0={310} x1={1420} y={TOP} travel={travel} gap={70} size={30} color={K.pay} />
        <g transform={`translate(${310 + 1420} 0) scale(-1 1)`}>
          <SeqStream x0={310} x1={1420} y={BOT} travel={travel + 35} gap={70} size={30} color={C.green} />
        </g>
        <HText x={1170} y={TOP - 30} size={22} color={K.wc} weight={700}>
          PEM0 WC
        </HText>
        <HText x={1170} y={BOT + 32} size={22} color={K.host} weight={700}>
          MOVDIR64B
        </HText>
        <HText x={1170} y={(TOP + BOT) / 2} size={21} color={C.muted} weight={600}>
          PCIe Gen5 x4
        </HText>
      </g>

      {/* NIX0 with its RX queues */}
      <g opacity={a0(0.2)}>
        <rect x={480} y={190} width={120} height={350} rx={16} fill="#0f1730" stroke={K.card} strokeWidth={3} />
        <HText x={540} y={522} size={22} color={K.card} weight={800}>
          NIX0
        </HText>
        {[0, 1, 2, 3].map((i) => {
          const y = TOP + i * 62 - 22;
          const on = i === 0;
          return (
            <g key={i} opacity={on ? 1 : 1 - 0.6 * q}>
              <rect x={498} y={y} width={84} height={44} rx={8} fill={on ? "#12324a" : "#141b2e"} stroke={on ? K.rx : C.dim} strokeWidth={on ? 3 + 2 * q : 2} />
              <text x={540} y={y + 23} fontSize={20} fontWeight={700} fill={on ? C.text : C.muted} textAnchor="middle" dominantBaseline="central" fontFamily="Inter">
                RQ{i}
              </text>
            </g>
          );
        })}
      </g>

      <CoreBox x={190} y={(TOP + BOT) / 2} w={240} h={330} label="" color={K.gen} opacity={a0(0)} />
      <g opacity={a0(0)}>
        <HText x={190} y={(TOP + BOT) / 2 - 40} size={32} weight={800} halo="#0f1730">
          mercury
        </HText>
        <HText x={190} y={(TOP + BOT) / 2 + 8} size={22} color={C.muted} weight={600} halo="#0f1730">
          ConnectX-5
        </HText>
        <HText x={190} y={(TOP + BOT) / 2 + 44} size={20} color={C.muted} weight={500} halo="#0f1730">
          generator + checker
        </HText>
      </g>
      <CoreBox x={820} y={TOP} w={260} h={110} label="RX core" sub="1 ARM core" color={K.rx} heat={heat} glow={heat} opacity={a0(0.8)} />
      <CoreBox x={820} y={BOT} w={260} h={110} label="TX core" sub="1 ARM core" color={K.tx} opacity={a0(2.6)} />
      <CoreBox x={1560} y={(TOP + BOT) / 2} w={280} h={330} label="host core" sub="stateful Maglev" color={K.host} opacity={a0(1.7)} size={32} />

      {/* cue 1: one core per stage */}
      <g opacity={fade(t, T[1] + 0.2)}>
        <HText x={BX - 16} y={622} size={22} color={C.muted} anchor="end" weight={600}>
          one core per stage, Mpps
        </HText>
        <HBar x={BX} y={642} len={76.69 * PX} k={prog(t, T[1] + 0.6, 0.9)} color={K.host} label="host core" value="76.7" h={44} />
        <HBar x={BX} y={700} len={69.43 * PX} k={prog(t, T[1] + 2.2, 0.9)} color={K.tx} label="TX core" value="69.4" h={44} />
        <HBar x={BX} y={758} len={27.26 * PX} k={prog(t, T[1] + 3.8, 0.9)} color={C.red} label="RX core" value="27.3" h={44} />
        <Tag x={BX + 27.26 * PX + 230} y={780} text="2.5–2.8× slower" color={C.red} size={24} opacity={prog(t, T[1] + 5.0, 0.4)} />
      </g>

      {/* cue 2: one flow -> one queue -> one RX core */}
      <g opacity={q}>
        <Tag x={880} y={TOP - 92} text="1 flow → RQ0 → 1 RX core" color={K.rx} size={22} />
        <HBar x={BX} y={826} len={30.56 * PX} k={prog(t, T[2] + 2.6, 0.9)} color={C.red} label="1 flow, end to end" value="30.6" h={44} dash />
        <Tag x={BX + 30.56 * PX + 250} y={848} text="capped by the RX core" color={C.red} size={22} opacity={prog(t, T[2] + 3.6, 0.4)} />
      </g>
    </Stage>
  );
}

export const S02: SceneDef = {
  id: "S02",
  title: "Act 1 · The Puzzle",
  stage: 0,
  source: "per-core ceilings: MRV-282 · RX baseline: S0",
  dur: DUR,
  cues,
  C: Body,
};
