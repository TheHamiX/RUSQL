import React from "react";
import { interpolate, useCurrentFrame } from "remotion";
import { C, Card, Label, Mono, Reveal, SceneVisualProps } from "../primitives";
export const ArchitectureScene: React.FC<SceneVisualProps> = ({ duration }) => {
  const frame = useCurrentFrame();
  const nodes = [
    ["Lexer", "توکن‌سازی"],
    ["Parser", "ساخت AST"],
    ["Validate", "بررسی نام‌ها"],
    ["Executor", "اجرای پرس‌وجو"],
    ["Results", "ردیف‌های خروجی"],
  ];
  const step = Math.min(
    4,
    Math.floor(Math.max(0, frame - 45) / ((duration - 60) / 5)),
  );
  return (
    <div>
      <Reveal>
        <Mono
          style={{
            fontSize: 34,
            color: C.mint,
            borderLeft: `4px solid ${C.mint}`,
            paddingLeft: 24,
          }}
        >
          SELECT name FROM users WHERE active = TRUE;
        </Mono>
      </Reveal>
      <div
        style={{
          display: "flex",
          gap: 18,
          alignItems: "center",
          marginTop: 52,
        }}
      >
        {nodes.map((x, i) => (
          <React.Fragment key={x[0]}>
            <Card
              delay={10 + i * 8}
              style={{
                width: 285,
                height: 175,
                padding: 24,
                borderColor: step === i ? C.accent : C.line,
                background: step === i ? "#251f20" : C.panel,
              }}
            >
              <Mono
                style={{
                  fontSize: 37,
                  color: step === i ? C.accent : C.text,
                  fontWeight: 700,
                }}
              >
                {x[0]}
              </Mono>
              <div
                dir="rtl"
                style={{ fontSize: 29, marginTop: 24, color: C.muted }}
              >
                {x[1]}
              </div>
            </Card>
            {i < 4 ? (
              <span
                style={{ color: step === i ? C.accent : C.line, fontSize: 40 }}
              >
                →
              </span>
            ) : null}
          </React.Fragment>
        ))}
      </div>
      <div
        style={{
          display: "flex",
          gap: 30,
          marginTop: 40,
          justifyContent: "center",
        }}
      >
        <Card delay={45} style={{ width: 600, padding: "22px 30px" }}>
          <Label color={C.blue}>EXPRESSION EVALUATOR</Label>
          <div dir="rtl" style={{ fontSize: 31, marginTop: 13 }}>
            عبارت‌ها، تابع‌ها و منطق NULL
          </div>
        </Card>
        <Card delay={50} style={{ width: 600, padding: "22px 30px" }}>
          <Label color={C.mint}>CATALOG + INDEXES</Label>
          <div dir="rtl" style={{ fontSize: 31, marginTop: 13 }}>
            طرح جدول‌ها، ردیف‌ها و ایندکس‌ها
          </div>
        </Card>
      </div>
      <div style={{ height: 3, background: C.line, marginTop: 28 }}>
        <div
          style={{
            height: "100%",
            width: `${interpolate(frame, [0, duration], [0, 100], { extrapolateRight: "clamp" })}%`,
            background: C.accent,
          }}
        />
      </div>
    </div>
  );
};
