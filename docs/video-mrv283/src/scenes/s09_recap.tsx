import { C, Card, Cue, K, SceneDef, Stat, appear, countUp, fade, prog, useT } from "../lib";

// <cues>
const cues: Cue[] = [
  [0.60, 9.56, "**157 runs**, **12.48 B packets** checked: zero bad or torn, zero buffer leaks, zero end-to-end loss; **3.93 B** single-flow packets in order.", "All one hundred fifty-seven runs, twelve point four eight billion packets, were checked: no bad packets, no buffer leaks, no end-to-end loss, and no reordering."], // 0
  [9.91, 20.31, "RX core **27.3 → 78.0**, single flow **30.6 → 68.9**, multiflow **84.8 → 94.7 Mpps**. Strip, pipeline, fit in cache, then split.", "One core: twenty-seven to seventy-eight. One flow: thirty-one to sixty-nine. Many flows: eighty-five to ninety-five. Strip, pipeline, fit in cache, then split."], // 1
];
const DUR = 21.71; // <dur>
// </cues>

const T = cues.map((c) => c[0]);
const STATS: { v: (t: number) => string; label: string; color: string; at: number }[] = [
  { v: (t) => countUp(t, T[0] + 0.5, 1.0, 157), label: "runs (40 gate + 39 configs × 3)", color: C.text, at: 0.3 },
  { v: (t) => countUp(t, T[0] + 1.2, 1.4, 12475403312), label: "packets checked one by one", color: C.yellow, at: 1.0 },
  { v: () => "0", label: "bad, torn or misrouted packets", color: C.green, at: 2.4 },
  { v: () => "0", label: "NPA buffer leaks", color: C.green, at: 3.4 },
  { v: () => "0", label: "lost packets end to end (113 runs)", color: C.green, at: 4.4 },
  { v: () => "3.93 B", label: "single-flow packets, 0 out of order", color: C.cyan, at: 5.6 },
];
const WINS: { title: string; from: string; to: string; gain: string; color: string; at: number }[] = [
  { title: "one RX core (rx-only)", from: "27.3", to: "78.0", gain: "2.86×", color: K.rx, at: 0.4 },
  { title: "one in-order flow (S4)", from: "30.6", to: "68.9", gain: "2.25×", color: C.green, at: 2.6 },
  { title: "many flows (CQE comp.)", from: "84.8", to: "94.7", gain: "+11.7%", color: C.orange, at: 5.0 },
];
const MOTTO = ["strip", "pipeline", "fit in cache", "split"];

function Body() {
  const t = useT();
  return (
    <>
      {STATS.map((s, i) => (
        <Stat
          key={s.label}
          value={s.v(t)}
          label={s.label}
          color={s.color}
          size={i === 1 ? 52 : 58}
          labelSize={21}
          style={{ position: "absolute", left: 80 + (i % 3) * 600, top: 130 + Math.floor(i / 3) * 176, width: 560, height: 150, boxSizing: "border-box", padding: "18px 24px", ...appear(t, T[0] + s.at) }}
        />
      ))}
      {WINS.map((w, i) => (
        <Card key={w.title} x={80 + i * 600} y={500} w={560} h={250} border={w.color} title={w.title} style={appear(t, T[1] + w.at)}>
          <div style={{ display: "flex", alignItems: "baseline", gap: 18, marginTop: 6 }}>
            <span style={{ fontSize: 50, fontWeight: 800, color: C.muted }}>{w.from}</span>
            <span style={{ fontSize: 40, color: C.muted }}>→</span>
            <span style={{ fontSize: 76, fontWeight: 800, color: w.color }}>{w.to}</span>
            <span style={{ fontSize: 26, color: C.muted }}>Mpps</span>
          </div>
          <div
            style={{
              marginTop: 12,
              display: "inline-block",
              fontSize: 30,
              fontWeight: 800,
              color: C.bg,
              background: w.color,
              borderRadius: 999,
              padding: "4px 20px",
              opacity: prog(t, T[1] + w.at + 1.0, 0.4),
            }}
          >
            {w.gain}
          </div>
        </Card>
      ))}
      <div style={{ position: "absolute", left: 0, top: 790, width: 1920, display: "flex", justifyContent: "center", gap: 26, opacity: fade(t, T[1] + 7.2) }}>
        {MOTTO.map((m, i) => (
          <div key={m} style={{ display: "flex", alignItems: "center", gap: 26, ...appear(t, T[1] + 7.2 + i * 0.5) }}>
            {i > 0 && <span style={{ fontSize: 34, color: C.dim }}>›</span>}
            <span style={{ fontSize: 34, fontWeight: 800, color: C.yellow, border: `2px solid ${C.yellow}`, borderRadius: 999, padding: "4px 22px" }}>{m}</span>
          </div>
        ))}
      </div>
    </>
  );
}

export const S09: SceneDef = {
  id: "S09",
  title: "Recap · Verified Packet by Packet",
  stage: 4,
  source: "157 runs · 40 stage-0 + 39 configs × 3",
  dur: DUR,
  cues,
  C: Body,
};
