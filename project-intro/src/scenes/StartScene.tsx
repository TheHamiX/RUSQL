import React from "react";
import {
  C,
  Card,
  Code,
  Label,
  Pill,
  Reveal,
  DbGlyph,
  SceneVisualProps,
} from "../primitives";
export const StartScene: React.FC<SceneVisualProps> = () => (
  <div style={{ display: "flex", gap: 70, height: 540, alignItems: "center" }}>
    <Card style={{ width: 1060, padding: 38 }}>
      <Label color={C.mint}>BUILD. RUN. EXPLORE.</Label>
      <div style={{ marginTop: 28 }}>
        <Code
          size={29}
          lines={[
            "cargo build --release",
            "",
            'cargo run --release -- -e "SELECT 2+3;"',
            "",
            "cargo run --example prepared",
          ]}
        />
      </div>
    </Card>
    <div dir="rtl" style={{ flex: 1 }}>
      <Reveal>
        <DbGlyph size={140} />
      </Reveal>
      <Reveal delay={15}>
        <div style={{ fontSize: 51, fontWeight: 750, lineHeight: 1.65 }}>
          مسیر SQL را
          <br />
          خودتان دنبال کنید.
        </div>
      </Reveal>
      <Reveal delay={25} style={{ display: "flex", gap: 15, marginTop: 24 }}>
        <Pill color={C.accent}>Rust 1.89+</Pill>
        <Pill>GPL-3.0</Pill>
      </Reveal>
      <Reveal delay={35}>
        <div
          dir="ltr"
          style={{
            fontSize: 31,
            color: C.blue,
            marginTop: 30,
            textAlign: "right",
          }}
        >
          github.com/TheHamiX/RUSQL
        </div>
      </Reveal>
    </div>
  </div>
);
