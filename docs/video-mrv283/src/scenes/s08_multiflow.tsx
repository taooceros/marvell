import { C, Cue, K, SceneDef, Stage, clamp01, fade, lerp, prog, useT } from "../lib";
import { HText, Tag } from "./rx";

// <cues>
const cues: Cue[] = [
  [0.60, 8.58, "Many flows: **4 RX + 4 TX** reach **84.2 Mpps**, the old **84.8** plateau that took **16 RX**. Even **8 RX** stay at **84.7**.", "With many flows, four receive cores reach eighty-four point two, the old plateau that took sixteen. Even eight stay at eighty-four point seven."], // 0
  [8.93, 17.61, "The other end: mercury's ConnectX-5 writes one **64 B CQE per packet**. Compress them (8 per write, `W = 3072`): 4 + 4 reach **91.8–92.3**.", "So look at the other end. The generator's ConnectX five writes one completion per packet. Compress eight per write, and four plus four reach about ninety-two."], // 1
  [17.96, 26.62, "**8 RX + 4 TX: 94.72 Mpps** (**189.4 Mpps** RX + TX), **0 drops**. The 84.8 wall sat on the generator, not the CN106.", "Eight plus four reach ninety-four point seven two, one eighty-nine point four both ways, with zero drops. The wall was the generator, not the card."], // 2
];
const DUR = 28.02; // <dur>
// </cues>

const T = cues.map((c) => c[0]);
const CH = { x0: 150, x1: 1170, y0: 690, y1: 190, max: 100 };
const sy = (v: number) => CH.y0 - (v / CH.max) * (CH.y0 - CH.y1);
type Bar = { cfg: string; sub: string; v: number; txt: string; color: string; at: number };

function Body() {
  const t = useT();
  const bars: Bar[] = [
    { cfg: "16 RX + 4 TX", sub: "MRV-282", v: 84.83, txt: "84.8", color: C.dim, at: T[0] + 0.4 },
    { cfg: "4 RX + 4 TX", sub: "CQE comp. off", v: 84.2, txt: "84.2", color: "#3a86c8", at: T[0] + 1.6 },
    { cfg: "8 RX + 4 TX", sub: "CQE comp. off", v: 84.66, txt: "84.7", color: "#3a86c8", at: T[0] + 4.8 },
    { cfg: "4 RX + 4 TX", sub: "CQE comp. on", v: 91.83, txt: "91.8–92.3", color: C.green, at: T[1] + 5.2 },
    { cfg: "8 RX + 4 TX", sub: "CQE comp. on", v: 94.72, txt: "94.72", color: C.yellow, at: T[2] + 0.5 },
  ];
  const slot = (CH.x1 - CH.x0) / bars.length;
  const bw = slot * 0.6;
  const wall = fade(t, T[0] + 1.0) * (1 - 0.55 * prog(t, T[2] + 1.6, 0.6));
  const mech = fade(t, T[1] + 0.4);
  const comp = prog(t, T[1] + 3.0, 0.8);
  return (
    <Stage>
      {/* axes */}
      <g opacity={fade(t, 0.2)}>
        {[0, 20, 40, 60, 80, 100].map((v) => (
          <g key={v}>
            <line x1={CH.x0} y1={sy(v)} x2={CH.x1} y2={sy(v)} stroke={C.line} strokeWidth={1.5} opacity={v ? 0.5 : 0} />
            <text x={CH.x0 - 14} y={sy(v)} fontSize={22} fill={C.muted} textAnchor="end" dominantBaseline="central" fontFamily="Inter">
              {v}
            </text>
          </g>
        ))}
        <text x={CH.x0 - 14} y={CH.y1 - 40} fontSize={22} fill={C.muted} fontFamily="Inter">
          Mpps, full duplex · many flows · H = 4
        </text>
        <line x1={CH.x0} y1={CH.y0} x2={CH.x1} y2={CH.y0} stroke={C.dim} strokeWidth={2.5} />
      </g>
      {bars.map((b, i) => {
        const k = prog(t, b.at, 1.0);
        const cx = CH.x0 + slot * (i + 0.5);
        const top = lerp(CH.y0, sy(b.v), k);
        return (
          <g key={i}>
            {k > 0 && <rect x={cx - bw / 2} y={top} width={bw} height={CH.y0 - top} rx={8} fill={b.color} opacity={0.93} />}
            {k > 0.8 && (
              <HText x={cx} y={top - 24} size={i === 4 ? 36 : 28} color={i === 4 ? C.yellow : C.text} weight={800} opacity={clamp01((k - 0.8) / 0.2)}>
                {b.txt}
              </HText>
            )}
            <text x={cx} y={CH.y0 + 30} fontSize={23} fontWeight={800} fill={C.text} textAnchor="middle" dominantBaseline="central" fontFamily="Inter" opacity={k > 0 ? 1 : 0.3}>
              {b.cfg}
            </text>
            <text x={cx} y={CH.y0 + 60} fontSize={19} fill={i >= 3 ? C.green : C.muted} textAnchor="middle" dominantBaseline="central" fontFamily="Inter" opacity={k > 0 ? 1 : 0.3}>
              {b.sub}
            </text>
          </g>
        );
      })}
      {/* the 84.8 plateau */}
      <g opacity={wall}>
        <line x1={CH.x0} y1={sy(84.83)} x2={CH.x1 + 20} y2={sy(84.83)} stroke={C.red} strokeWidth={4} strokeDasharray="14 9" />
        <HText x={CH.x1 + 30} y={sy(84.83)} size={24} color={C.red} anchor="start" weight={800}>
          84.8 wall
        </HText>
      </g>
      <Tag x={CH.x0 + slot} y={sy(60)} text="16 → 4 RX cores: 4× fewer" color={K.rx} size={24} solid opacity={prog(t, T[0] + 3.2, 0.4) * (1 - prog(t, T[1] + 4.6, 0.4))} />

      {/* the generator's RX completions */}
      <g opacity={mech}>
        <HText x={1290} y={200} size={26} color={C.text} anchor="start" weight={800}>
          mercury ConnectX-5 RX completions
        </HText>
        <HText x={1290} y={236} size={21} color={C.muted} anchor="start" weight={500}>
          what its NIC writes over PCIe for every 8 packets
        </HText>
        <HText x={1290} y={318} size={23} color={C.red} anchor="start" weight={700}>
          compression off: 8 × 64 B CQEs
        </HText>
        {Array.from({ length: 8 }, (_, i) => (
          <rect key={i} x={1290 + i * 70} y={340} width={62} height={46} rx={6} fill="#3a1218" stroke={C.red} strokeWidth={2.5} opacity={prog(t, T[1] + 0.8 + i * 0.08, 0.3)} />
        ))}
        <g opacity={comp}>
          <HText x={1290} y={430} size={23} color={C.green} anchor="start" weight={700}>
            compression on: 1 × 64 B write
          </HText>
          <rect x={1290} y={452} width={62} height={46} rx={6} fill="#123a2f" stroke={C.green} strokeWidth={2.5} />
          {Array.from({ length: 8 }, (_, i) => (
            <line key={i} x1={1290 + 4 + i * 7.5} y1={458} x2={1290 + 4 + i * 7.5} y2={492} stroke={C.green} strokeWidth={4} opacity={i ? 0.9 : 0} />
          ))}
          <HText x={1374} y={475} size={21} color={C.muted} anchor="start" weight={500}>
            8 mini-CQEs, window W = 3072
          </HText>
        </g>
        <HText x={1290} y={560} size={20} color={C.muted} anchor="start" weight={500} opacity={comp}>
          (needs the deeper window: at W = 1536, 4 + 4 fall to 71.8)
        </HText>
      </g>

      {/* cue 2: the payoff */}
      <g opacity={fade(t, T[2] + 1.8)}>
        <Tag x={1560} y={650} text="189.4 Mpps RX + TX" color={C.yellow} size={30} solid />
        <Tag x={1560} y={720} text="0 drops" color={C.green} size={26} />
        <HText x={1560} y={790} size={24} color={C.text} weight={700} opacity={prog(t, T[2] + 4.2, 0.5)}>
          the wall was on the generator side
        </HText>
      </g>
    </Stage>
  );
}

export const S08: SceneDef = {
  id: "S08",
  title: "Act 4 · Multiflow: Breaking 84.8",
  stage: 3,
  source: "split_N_4 · H = 4 · mercury ConnectX-5",
  dur: DUR,
  cues,
  C: Body,
};
