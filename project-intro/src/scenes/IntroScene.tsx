import React from "react";
import { interpolate, useCurrentFrame } from "remotion";
import {
  C,
  DbGlyph,
  Label,
  Pill,
  Reveal,
  Mono,
  SceneVisualProps,
} from "../primitives";

export const IntroScene: React.FC<SceneVisualProps> = ({ duration }) => {
  const frame = useCurrentFrame();
  return (
    <div
      style={{ display: "flex", alignItems: "center", height: 540, gap: 100 }}
    >
      <div
        style={{
          width: 590,
          height: 500,
          position: "relative",
          display: "flex",
          alignItems: "center",
          justifyContent: "center",
        }}
      >
        {[420, 330, 230].map((s, i) => (
          <div
            key={s}
            style={{
              position: "absolute",
              height: s,
              width: s,
              borderRadius: "50%",
              border: `1px solid ${i === 0 ? "#fb936f44" : "#2b394b"}`,
              scale: interpolate(frame, [0, duration], [0.94, 1.05]),
              rotate: `${frame * 0.035}deg`,
            }}
          />
        ))}
        <Reveal delay={8}>
          <DbGlyph size={250} />
        </Reveal>
        <div
          style={{
            position: "absolute",
            left: 10,
            top: 60,
            background: C.panel,
            padding: "16px 24px",
            border: `1px solid ${C.line}`,
            borderRadius: 12,
          }}
        >
          <Mono style={{ fontSize: 27, color: C.mint }}>SELECT 2 + 3;</Mono>
        </div>
        <div
          style={{
            position: "absolute",
            right: 10,
            bottom: 50,
            background: C.accent,
            padding: "8px 30px",
            borderRadius: 12,
          }}
        >
          <Mono style={{ fontSize: 46, fontWeight: 800, color: C.bg }}>
            = 5
          </Mono>
        </div>
      </div>
      <div dir="rtl" style={{ flex: 1 }}>
        <Reveal delay={10}>
          <Label color={C.accent}>FROM SQL TO RESULTS</Label>
        </Reveal>
        <Reveal delay={18}>
          <div
            dir="ltr"
            style={{
              fontSize: 170,
              lineHeight: 1.12,
              fontWeight: 850,
              letterSpacing: -7,
              textAlign: "right",
            }}
          >
            rusql<span style={{ color: C.accent }}>.</span>
          </div>
        </Reveal>
        <Reveal delay={30}>
          <div style={{ fontSize: 48, lineHeight: 1.8, marginTop: 18 }}>
            یک موتور SQL؛
            <br />
            <span style={{ color: C.mint }}>از صفر با Rust</span>
          </div>
        </Reveal>
        <Reveal delay={42} style={{ display: "flex", gap: 16, marginTop: 34 }}>
          <Pill>بدون وابستگی خارجی</Pill>
          <Pill color={C.blue}>Safe Rust</Pill>
          <Pill color={C.accent}>v0.2.0</Pill>
        </Reveal>
      </div>
    </div>
  );
};
