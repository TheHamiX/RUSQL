import React from "react";
import { useCurrentFrame } from "remotion";
import { C, Card, Code, Label, SceneVisualProps } from "../primitives";
export const InterfacesScene: React.FC<SceneVisualProps> = ({ duration }) => {
  const frame = useCurrentFrame();
  const phase = Math.min(2, Math.floor(frame / (duration / 3)));
  const items = [
    {
      n: "01",
      name: "کتابخانهٔ Rust",
      tag: "EMBEDDED API",
      lines: [
        "let mut db = Database::new();",
        "db.execute_sql(",
        '  "SELECT 2 + 3 AS answer"',
        ")?;",
      ],
      note: "داخل برنامهٔ شما اجرا می‌شود",
    },
    {
      n: "02",
      name: "پوستهٔ تعاملی",
      tag: "INTERACTIVE SHELL",
      lines: ["$ cargo run --release", "rusql> SELECT 2 + 3;", "", "5"],
      note: "مناسب آزمایش و کاوش SQL",
    },
    {
      n: "03",
      name: "اجرای اسکریپت",
      tag: "FILES / STDIN",
      lines: [
        "$ rusql -f examples/demo.sql",
        "",
        "",
        '$ rusql -e "SELECT 2+3;"',
      ],
      note: "اجرای فایل یا ورودی استاندارد",
    },
  ];
  return (
    <div style={{ display: "flex", gap: 24, height: 530 }}>
      {items.map((x, i) => (
        <Card
          key={x.n}
          delay={i * 10}
          style={{
            flex: 1,
            padding: 30,
            borderColor: phase === i ? C.accent : C.line,
          }}
        >
          <Label color={phase === i ? C.accent : C.muted}>{x.tag}</Label>
          <div
            dir="rtl"
            style={{ fontSize: 44, fontWeight: 700, margin: "26px 0" }}
          >
            {x.name}
          </div>
          <div
            style={{
              borderTop: `1px solid ${C.line}`,
              paddingTop: 30,
              height: 250,
            }}
          >
            <Code lines={x.lines} size={i === 0 ? 24 : 25} />
          </div>
          <div dir="rtl" style={{ fontSize: 28, color: C.muted, marginTop: 8 }}>
            {x.note}
          </div>
        </Card>
      ))}
    </div>
  );
};
