import { C, Cue, K, SceneDef, Stage, countUp, fade, prog, useT } from "../lib";
import { CHART, HText, LadderChart, LineState, LineTile, Tag } from "./rx";

// <cues>
const cues: Cue[] = [
  [0.60, 6.98, "**S1**: bypass `rte_mbuf`. Free buffers straight to the **NPA**: 15 pointers per LMT line, up to **240** per store.", "Step one bypasses the em-buf, and frees buffers straight to the hardware pool, up to two hundred forty per store."], // 0
  [7.33, 14.17, "Instructions per packet: **196 → 90**. Throughput: **27.3 → 46.5 Mpps**, **+70%**.", "Instructions per packet drop from one ninety-six to ninety, and throughput jumps seventy percent, to forty-six point five."], // 1
  [14.52, 21.66, "**S2**: read only **CQE line 1**. Its 64 B already hold the buffer pointer and length. **S2d**: **58.3 Mpps**.", "Step two reads only the second half of each completion entry. It already holds the buffer pointer and length. Fifty-eight point three."], // 2
  [22.01, 30.37, "**S2l** counts arrivals with one atomic `LDADDA` and writes **nothing** back: **61.5 Mpps**, but **+400 ns** when idle.", "Variant L counts arrivals with one atomic load-add and writes nothing back: sixty-one point five, but four hundred nanoseconds slower when idle."], // 3
];
const DUR = 31.77; // <dur>
// </cues>

const T = cues.map((c) => c[0]);
const TX0 = 120;
const TW = 380;
// CQE line 1 words: w8 and w9 carry everything RX needs
const WORDS = ["w8", "w9", "w10", "w11", "w12", "w13", "w14", "w15"];
const WORD_X = [120, 288, 456, 534, 612, 690, 768, 846];

function Body() {
  const t = useT();
  const s1 = prog(t, T[0] + 0.3, 0.5); // mbuf bypassed
  const s2 = prog(t, T[2] + 0.4, 0.5); // line 0 skipped
  const s2l = prog(t, T[3] + 0.4, 0.5); // zero CQE writes
  const cqeSub = s2l > 0.5 ? "read only · 0 B written" : s2 > 0.5 ? "16 B cleared" : s1 > 0.5 ? "1 word cleared" : "zeroed";
  const tiles: { label: string; sub: string; color: string; state: LineState; strike: number }[] = [
    { label: "CQE line 0", sub: s2 > 0.5 ? "skipped" : cqeSub, color: K.cqe, state: s2 > 0.5 ? "skip" : "write", strike: s2 },
    { label: "CQE line 1", sub: cqeSub, color: K.cqe, state: s2l > 0.5 ? "read" : "write", strike: 0 },
    { label: "rte_mbuf", sub: s1 > 0.5 ? "bypassed" : "fields written", color: K.mbuf, state: s1 > 0.5 ? "skip" : "write", strike: s1 },
    { label: "payload", sub: "64 B frame", color: K.pay, state: "read", strike: 0 },
  ];
  const npa = fade(t, T[0] + 1.2, T[2]);
  const words = fade(t, T[2] + 0.8);
  const show = [1, prog(t, T[1] + 2.4, 1.0), prog(t, T[2] + 4.6, 1.0), prog(t, T[3] + 3.6, 1.0), 0, 0];
  const hi = t >= T[3] + 3.6 ? 3 : t >= T[2] + 4.6 ? 2 : t >= T[1] + 2.4 ? 1 : 0;
  return (
    <Stage>
      <HText x={TX0} y={140} size={26} color={C.muted} anchor="start" weight={700}>
        per packet
      </HText>
      {tiles.map((s, i) => (
        <LineTile key={s.label} x={TX0} y={170 + i * 92} w={TW} h={80} label={s.label} sub={s.sub} color={s.color} state={s.state} strike={s.strike} />
      ))}

      {/* instructions per packet: S0 -> S1 */}
      <g opacity={fade(t, T[1] + 0.2, T[2])}>
        <HText x={740} y={250} size={24} color={C.muted} weight={600}>
          instructions / packet
        </HText>
        <HText x={740} y={318} size={78} color={C.yellow} weight={800}>
          {countUp(t, T[1] + 0.6, 1.4, 90.4, 0, 196.2)}
        </HText>
        <HText x={740} y={384} size={24} color={C.muted} weight={600}>
          was 196 with rte_mbuf
        </HText>
      </g>

      {/* S1 mechanism: NPA batch free through one LMT line */}
      <g opacity={npa}>
        <HText x={TX0} y={600} size={26} color={K.npa} anchor="start" weight={800}>
          free straight to the NPA hardware pool
        </HText>
        {Array.from({ length: 16 }, (_, i) => {
          const x = TX0 + i * 50;
          const on = prog(t, T[0] + 1.6 + i * 0.12, 0.3);
          return (
            <g key={i} opacity={on}>
              <rect x={x} y={636} width={44} height={56} rx={7} fill={i === 0 ? "#1d2640" : "#123a2f"} stroke={i === 0 ? C.muted : K.npa} strokeWidth={2.5} />
              <text x={x + 22} y={665} fontSize={16} fontWeight={800} fill={i === 0 ? C.muted : K.npa} textAnchor="middle" dominantBaseline="central" fontFamily="Inter">
                {i === 0 ? "hdr" : `p${i}`}
              </text>
            </g>
          );
        })}
        <HText x={TX0} y={724} size={22} color={C.muted} anchor="start" weight={500}>
          one 128 B LMT line = 1 header + 15 buffer pointers
        </HText>
        <HText x={TX0} y={778} size={30} color={C.text} anchor="start" weight={800} opacity={prog(t, T[0] + 3.6, 0.5)}>
          × 16 lines → up to 240 frees in one store
        </HText>
      </g>

      {/* S2 mechanism: CQE line 1 words */}
      <g opacity={words}>
        <HText x={TX0} y={600} size={26} color={K.cqe} anchor="start" weight={800}>
          CQE line 1 already holds what RX needs
        </HText>
        {WORDS.map((w, i) => {
          const key = i < 2;
          const x = WORD_X[i];
          const width = key ? 160 : 70;
          return (
            <g key={w} opacity={key ? 1 : 0.4}>
              <rect x={x} y={636} width={width} height={70} rx={8} fill={key ? "#2a1f4a" : "#141b2e"} stroke={key ? K.cqe : C.dim} strokeWidth={key ? 3 : 2} />
              <text x={x + width / 2} y={660} fontSize={18} fontWeight={800} fill={key ? C.text : C.muted} textAnchor="middle" dominantBaseline="central" fontFamily="JetBrains Mono">
                {w}
              </text>
              {key && (
                <text x={x + width / 2} y={688} fontSize={17} fill={C.muted} textAnchor="middle" dominantBaseline="central" fontFamily="Inter">
                  {i === 0 ? "1 segment · 60 B" : "buffer pointer"}
                </text>
              )}
            </g>
          );
        })}
        <g opacity={prog(t, T[3] + 0.6, 0.5)}>
          <rect x={TX0} y={742} width={300} height={64} rx={12} fill="#10263a" stroke={K.rx} strokeWidth={3} />
          <text x={TX0 + 150} y={775} fontSize={24} fontWeight={800} fill={K.rx} textAnchor="middle" dominantBaseline="central" fontFamily="JetBrains Mono">
            LDADDA
          </text>
          <HText x={TX0 + 324} y={762} size={24} color={C.text} anchor="start" weight={600}>
            one atomic read: how many new CQEs
          </HText>
          <HText x={TX0 + 324} y={794} size={22} color={C.muted} anchor="start" weight={500}>
            then read them, write nothing back
          </HText>
        </g>
      </g>

      <LadderChart {...CHART} show={show} hi={hi} tx={0.55} host={0.55} />
      <Tag x={CHART.x0 + (CHART.x1 - CHART.x0) * (1.5 / 6)} y={378} text="+70%" color={C.yellow} size={30} solid opacity={prog(t, T[1] + 3.6, 0.4) * (1 - prog(t, T[2], 0.5))} />
      <g opacity={prog(t, T[3] + 5.0, 0.4)}>
        <Tag x={1360} y={822} text="+400 ns idle latency · W = 1 p50: 4.45 → 4.85 µs" color={C.red} size={23} />
        <HText x={1360} y={866} size={20} color={C.muted} weight={500}>
          peek vs LDADDA, measured on the compact-pool builds
        </HText>
      </g>
    </Stage>
  );
}

export const S04: SceneDef = {
  id: "S04",
  title: "Act 2 · Strip the Software (S1, S2)",
  stage: 1,
  source: "rx-only · 1 RX core · n = 3 medians",
  dur: DUR,
  cues,
  C: Body,
};
