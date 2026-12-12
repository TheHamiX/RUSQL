import { interpolate, useCurrentFrame } from "remotion";
import { C, Card, Mono, type SceneVisualProps } from "../primitives";

export const LimitsScene: React.FC<SceneVisualProps> = ({ duration }) => {
  const frame = useCurrentFrame();
  const limits = [
    {
      value: "100,000",
      title: "ردیف در هر مرحله",
      note: "منبع یا خروجی مرحلهٔ اتصال",
      color: C.accent,
    },
    {
      value: "64 MiB",
      title: "حجم مقدارها",
      note: "بودجهٔ داده در هر مرحلهٔ منبع",
      color: C.mint,
    },
    {
      value: "1,000,000",
      title: "جفت ردیف",
      note: "بودجهٔ تلاش اتصال در هر SELECT",
      color: C.blue,
    },
  ];
  return (
    <div style={{ width: "100%", height: "100%" }}>
      <div style={{ display: "flex", gap: 24, height: 365 }}>
        {limits.map((limit, index) => (
          <Card
            key={limit.value}
            delay={index * 10}
            style={{
              flex: 1,
              padding: "30px 24px",
              boxSizing: "border-box",
              textAlign: "center",
              borderTop: `4px solid ${limit.color}`,
            }}
          >
            <Mono
              style={{
                fontSize: index === 2 ? 70 : 80,
                color: limit.color,
                fontWeight: 700,
                letterSpacing: -3,
                marginBottom: 16,
              }}
            >
              {limit.value}
            </Mono>
            <div
              dir="rtl"
              style={{ fontSize: 45, fontWeight: 700, marginBottom: 12 }}
            >
              {limit.title}
            </div>
            <div
              dir="rtl"
              style={{ fontSize: 30, color: C.muted, whiteSpace: "nowrap" }}
            >
              {limit.note}
            </div>
            <div
              style={{
                height: 10,
                background: C.line,
                borderRadius: 4,
                marginTop: 36,
                overflow: "hidden",
              }}
            >
              <div
                style={{
                  height: "100%",
                  width: `${interpolate(frame, [20 + index * 12, duration * 0.52], [0, 100], { extrapolateLeft: "clamp", extrapolateRight: "clamp" })}%`,
                  background: limit.color,
                }}
              />
            </div>
          </Card>
        ))}
      </div>
      <div
        style={{
          display: "flex",
          alignItems: "center",
          gap: 24,
          padding: "25px 30px",
          marginTop: 24,
          border: `1px solid ${C.line}`,
          borderRadius: 18,
          height: 140,
          boxSizing: "border-box",
        }}
      >
        <Mono style={{ fontSize: 38, color: C.muted, whiteSpace: "nowrap" }}>
          QueryLimits
        </Mono>
        <div
          dir="rtl"
          style={{
            fontSize: 34,
            color: C.text,
            lineHeight: 1.7,
            marginLeft: "auto",
          }}
        >
          این پیش‌فرض‌ها قابل تنظیم‌اند.
          <br />
          <span style={{ color: C.muted }}>
            بودجه‌ها سقف کل حافظه یا زمان اجرای برنامه نیستند.
          </span>
        </div>
      </div>
    </div>
  );
};
