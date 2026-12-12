import { interpolate, useCurrentFrame } from "remotion";
import { C, Card, Mono, Pill, type SceneVisualProps } from "../primitives";

export const SqlScene: React.FC<SceneVisualProps> = ({ duration }) => {
  const frame = useCurrentFrame();
  const active = Math.min(2, Math.floor(frame / (duration / 3)));
  const groups = [
    {
      title: "ساختار",
      tag: "SCHEMA",
      color: C.accent,
      lines: [
        "CREATE / DROP TABLE",
        "ALTER TABLE",
        "PRIMARY KEY / UNIQUE",
        "NOT NULL / DEFAULT",
      ],
      note: "تعریف جدول، قید و ایندکس",
    },
    {
      title: "تغییر داده",
      tag: "DATA",
      color: C.mint,
      lines: ["INSERT VALUES", "UPDATE / DELETE", "BEGIN / COMMIT", "ROLLBACK"],
      note: "از درج چندردیفی تا تراکنش",
    },
    {
      title: "پرس‌وجو",
      tag: "QUERY",
      color: C.blue,
      lines: [
        "WHERE / JOIN",
        "GROUP BY / HAVING",
        "ORDER BY / LIMIT",
        "COUNT / SUM / AVG",
      ],
      note: "فیلتر، اتصال و تحلیل داده",
    },
  ];
  return (
    <div style={{ width: "100%", height: "100%", position: "relative" }}>
      <div
        style={{
          display: "flex",
          flexDirection: "row-reverse",
          gap: 24,
          height: 440,
        }}
      >
        {groups.map((group, index) => (
          <Card
            key={group.tag}
            delay={index * 7}
            style={{
              flex: 1,
              padding: "26px 30px",
              boxSizing: "border-box",
              borderColor: active === index ? group.color : C.line,
              background: active === index ? "#1b2836" : C.panel,
            }}
          >
            <div
              style={{
                display: "flex",
                justifyContent: "space-between",
                alignItems: "center",
                marginBottom: 18,
              }}
            >
              <Mono style={{ color: group.color, fontSize: 25 }}>
                {group.tag}
              </Mono>
              <div dir="rtl" style={{ fontSize: 48, fontWeight: 700 }}>
                {group.title}
              </div>
            </div>
            <div style={{ height: 2, background: C.line, marginBottom: 20 }} />
            {group.lines.map((line, lineIndex) => (
              <Mono
                key={line}
                style={{
                  fontSize: 29,
                  color: lineIndex === 0 ? group.color : C.text,
                  lineHeight: 1.85,
                  whiteSpace: "nowrap",
                  opacity: interpolate(
                    frame,
                    [
                      12 + index * 7 + lineIndex * 7,
                      26 + index * 7 + lineIndex * 7,
                    ],
                    [0, 1],
                    { extrapolateLeft: "clamp", extrapolateRight: "clamp" },
                  ),
                }}
              >
                {line}
              </Mono>
            ))}
            <div
              dir="rtl"
              style={{ fontSize: 32, marginTop: 17, color: C.muted }}
            >
              {group.note}
            </div>
          </Card>
        ))}
      </div>
      <div
        style={{
          display: "flex",
          justifyContent: "center",
          gap: 17,
          alignItems: "center",
          marginTop: 25,
        }}
      >
        {["INTEGER", "REAL", "TEXT", "BOOLEAN", "BLOB", "NULL"].map((type) => (
          <Pill key={type} color={type === "BLOB" ? C.accent : C.muted}>
            {type}
          </Pill>
        ))}
      </div>
    </div>
  );
};
