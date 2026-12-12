import { interpolate, useCurrentFrame } from "remotion";
import { C, Card, Mono, type SceneVisualProps } from "../primitives";

export const RoadmapScene: React.FC<SceneVisualProps> = ({ duration }) => {
  const frame = useCurrentFrame();
  return (
    <div style={{ width: "100%", height: "100%" }}>
      <div
        style={{
          display: "flex",
          flexDirection: "row-reverse",
          gap: 28,
          height: 440,
        }}
      >
        <Card
          style={{
            width: 730,
            padding: "25px 32px",
            boxSizing: "border-box",
            borderColor: C.mint,
          }}
        >
          <div
            dir="rtl"
            style={{
              fontSize: 40,
              color: C.mint,
              fontWeight: 700,
              marginBottom: 16,
            }}
          >
            امکانات فعلی
          </div>
          {[
            ["SQL engine", "پارسر و اجرای مستقل SQL"],
            ["Transactions", "تراکنش، ایندکس و پارامتر"],
            ["Local persistence", "ذخیره در یک فایل محلی"],
          ].map(([name, text], index) => (
            <div
              key={name}
              style={{
                borderTop: `1px solid ${C.line}`,
                paddingTop: 10,
                marginTop: index === 0 ? 0 : 8,
                opacity: interpolate(
                  frame,
                  [10 + index * 10, 28 + index * 10],
                  [0, 1],
                  { extrapolateLeft: "clamp", extrapolateRight: "clamp" },
                ),
              }}
            >
              <Mono style={{ fontSize: 27, color: C.mint }}>{name}</Mono>
              <div
                dir="rtl"
                style={{ fontSize: 31, lineHeight: 1.5, marginTop: 3 }}
              >
                {text}
              </div>
            </div>
          ))}
        </Card>
        <Card
          delay={15}
          style={{ width: 922, padding: "25px 32px", boxSizing: "border-box" }}
        >
          <div
            dir="rtl"
            style={{
              fontSize: 40,
              color: C.accent,
              fontWeight: 700,
              marginBottom: 16,
            }}
          >
            مسیر توسعه؛ هنوز پیاده‌سازی نشده
          </div>
          {[
            ["UNION / CTE / Subquery", "ترکیب پرس‌وجوها و گسترش دستور زبان"],
            ["FOREIGN KEY / CHECK", "قیدهای رابطه‌ای و اعتبارسنجی گسترده‌تر"],
            [
              "Pager / Journal / WAL",
              "بازیابی پس از خرابی و ذخیره‌سازی پیشرفته",
            ],
          ].map(([name, text], index) => (
            <div
              key={name}
              style={{
                borderTop: `1px solid ${C.line}`,
                paddingTop: 10,
                marginTop: index === 0 ? 0 : 8,
                opacity: interpolate(
                  frame,
                  [30 + index * 12, 50 + index * 12],
                  [0, 1],
                  { extrapolateLeft: "clamp", extrapolateRight: "clamp" },
                ),
              }}
            >
              <Mono style={{ fontSize: 27, color: C.accent }}>{name}</Mono>
              <div
                dir="rtl"
                style={{ fontSize: 31, lineHeight: 1.5, marginTop: 3 }}
              >
                {text}
              </div>
            </div>
          ))}
        </Card>
      </div>
      <div
        dir="rtl"
        style={{
          fontSize: 33,
          color: C.muted,
          marginTop: 27,
          textAlign: "center",
          opacity: interpolate(
            frame,
            [duration * 0.3, duration * 0.35],
            [0, 1],
            { extrapolateLeft: "clamp", extrapolateRight: "clamp" },
          ),
        }}
      >
        داده‌ها در حافظه‌اند؛ نوشتن فایل کامل انجام می‌شود و فرمت فایل با SQLite
        سازگار نیست.
      </div>
    </div>
  );
};
