import { interpolate, useCurrentFrame } from "remotion";
import {
  C,
  Card,
  Code,
  Mono,
  Pill,
  Reveal,
  type SceneVisualProps,
} from "../primitives";

export const BindingsScene: React.FC<SceneVisualProps> = ({ duration }) => {
  const frame = useCurrentFrame();
  const changingId = frame < duration * 0.55 ? "1" : "2";
  return (
    <div style={{ display: "flex", gap: 28, width: "100%", height: "100%" }}>
      <Card
        style={{ width: 1000, padding: "24px 30px", boxSizing: "border-box" }}
      >
        <div
          dir="rtl"
          style={{ fontSize: 42, fontWeight: 700, marginBottom: 18 }}
        >
          SQL ثابت، مقدارهای متغیر
        </div>
        <Code
          size={29}
          highlight={frame > duration * 0.4 ? 3 : 1}
          lines={[
            "let stmt = db.prepare(",
            '  "INSERT INTO files VALUES (?1, ?2)")?;',
            "db.execute_prepared(&stmt, &[",
            `  Value::Integer(${changingId}), Value::Blob(vec![0,255])`,
            "])?;",
          ]}
        />
        <div dir="rtl" style={{ fontSize: 31, color: C.muted, marginTop: 18 }}>
          مقدارها جدا از متن SQL به موتور ارسال می‌شوند.
        </div>
      </Card>
      <div
        style={{
          width: 652,
          display: "flex",
          flexDirection: "column",
          gap: 22,
        }}
      >
        <Card
          delay={10}
          style={{ padding: "22px 30px", boxSizing: "border-box", height: 282 }}
        >
          <div
            dir="rtl"
            style={{ fontSize: 39, fontWeight: 700, marginBottom: 18 }}
          >
            ورودی‌های نوع‌دار
          </div>
          <div
            style={{
              display: "flex",
              gap: 18,
              alignItems: "center",
              marginBottom: 18,
            }}
          >
            <Pill color={C.mint}>?1</Pill>
            <Mono style={{ fontSize: 37, color: C.mint }}>INTEGER</Mono>
            <Mono style={{ fontSize: 48, marginLeft: "auto", color: C.mint }}>
              {changingId}
            </Mono>
          </div>
          <div style={{ display: "flex", gap: 18, alignItems: "center" }}>
            <Pill color={C.accent}>?2</Pill>
            <Mono style={{ fontSize: 37, color: C.accent }}>BLOB</Mono>
            <Mono
              style={{
                fontSize: 42,
                marginLeft: "auto",
                color: C.accent,
                opacity: interpolate(frame, [18, 40], [0, 1], {
                  extrapolateLeft: "clamp",
                  extrapolateRight: "clamp",
                }),
              }}
            >
              00 FF
            </Mono>
          </div>
        </Card>
        <Card
          delay={20}
          style={{
            padding: "22px 30px",
            boxSizing: "border-box",
            height: 236,
            borderColor: C.blue,
          }}
        >
          <div
            dir="rtl"
            style={{ fontSize: 38, fontWeight: 700, color: C.blue }}
          >
            آماده‌سازی و استفادهٔ مجدد
          </div>
          <Reveal
            delay={30}
            style={{
              display: "flex",
              justifyContent: "space-between",
              alignItems: "center",
              marginTop: 15,
            }}
          >
            <Mono style={{ fontSize: 56, color: C.blue }}>32</Mono>
            <div dir="rtl" style={{ fontSize: 32, color: C.muted }}>
              ظرفیت پیش‌فرض کَش
            </div>
          </Reveal>
          <div dir="rtl" style={{ fontSize: 31, marginTop: 5 }}>
            ذخیرهٔ نحو و فرادادهٔ پرس‌وجو
          </div>
        </Card>
      </div>
    </div>
  );
};
