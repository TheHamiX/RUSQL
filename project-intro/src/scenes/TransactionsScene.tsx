import { interpolate, useCurrentFrame } from "remotion";
import { C, Card, DbGlyph, Mono, type SceneVisualProps } from "../primitives";

export const TransactionsScene: React.FC<SceneVisualProps> = ({ duration }) => {
  const frame = useCurrentFrame();
  const active = Math.min(3, Math.floor(frame / (duration * 0.2)));
  const steps = [
    {
      name: "Committed",
      title: "وضعیت ثبت‌شده",
      note: "دادهٔ معتبر قبلی",
      color: C.blue,
    },
    {
      name: "Snapshot",
      title: "نسخهٔ تراکنش",
      note: "کپی هنگام نخستین نوشتن",
      color: C.accent,
    },
    {
      name: "Temporary file",
      title: "فایل موقت",
      note: "نوشتن و همگام‌سازی",
      color: C.accent,
    },
    {
      name: "COMMIT",
      title: "ثبت تغییرات",
      note: "جایگزینی فایل و انتشار",
      color: C.mint,
    },
  ];
  return (
    <div style={{ width: "100%", height: "100%", position: "relative" }}>
      <svg
        width="1680"
        height="355"
        viewBox="0 0 1680 355"
        style={{ position: "absolute", top: 0, left: 0 }}
      >
        <path d="M190 140 H1490" fill="none" stroke={C.line} strokeWidth="4" />
        <path
          d="M190 140 H1490"
          fill="none"
          stroke={C.mint}
          strokeWidth="4"
          strokeDasharray="1300"
          strokeDashoffset={interpolate(
            frame,
            [25, duration * 0.65],
            [1300, 0],
            { extrapolateLeft: "clamp", extrapolateRight: "clamp" },
          )}
        />
        <path
          d="M623 242 V324 H190 V256"
          fill="none"
          stroke={C.blue}
          strokeWidth="3"
          strokeDasharray="10 9"
          opacity={interpolate(
            frame,
            [duration * 0.65, duration * 0.73],
            [0, 1],
            { extrapolateLeft: "clamp", extrapolateRight: "clamp" },
          )}
        />
        <path
          d="M179 270 L190 256 L201 270"
          fill="none"
          stroke={C.blue}
          strokeWidth="3"
          opacity={interpolate(
            frame,
            [duration * 0.65, duration * 0.73],
            [0, 1],
            { extrapolateLeft: "clamp", extrapolateRight: "clamp" },
          )}
        />
      </svg>
      <div
        style={{
          display: "flex",
          gap: 56,
          position: "relative",
          paddingTop: 12,
        }}
      >
        {steps.map((step, index) => (
          <Card
            key={step.name}
            delay={index * 8}
            style={{
              width: 378,
              height: 258,
              boxSizing: "border-box",
              padding: "20px 20px",
              textAlign: "center",
              borderColor: active >= index ? step.color : C.line,
            }}
          >
            <Mono style={{ fontSize: 29, color: step.color, marginBottom: 10 }}>
              {step.name}
            </Mono>
            <div
              style={{
                height: 66,
                display: "flex",
                justifyContent: "center",
                alignItems: "center",
              }}
            >
              <DbGlyph size={64} color={step.color} />
            </div>
            <div
              dir="rtl"
              style={{ fontSize: 38, fontWeight: 700, marginTop: 13 }}
            >
              {step.title}
            </div>
            <div
              dir="rtl"
              style={{
                fontSize: 28,
                color: C.muted,
                marginTop: 5,
                whiteSpace: "nowrap",
              }}
            >
              {step.note}
            </div>
          </Card>
        ))}
      </div>
      <div
        style={{
          position: "absolute",
          left: 255,
          top: 292,
          padding: "4px 22px",
          color: C.blue,
          background: C.bg,
          fontSize: 30,
          opacity: interpolate(
            frame,
            [duration * 0.65, duration * 0.73],
            [0, 1],
            { extrapolateLeft: "clamp", extrapolateRight: "clamp" },
          ),
        }}
      >
        <span dir="rtl">بازگشت به وضعیت قبلی</span>
        <span dir="ltr" style={{ fontFamily: "CodeMono", marginLeft: 20 }}>
          ROLLBACK
        </span>
      </div>
      <div
        style={{
          display: "flex",
          gap: 26,
          position: "absolute",
          top: 380,
          width: "100%",
        }}
      >
        <Card
          delay={35}
          style={{
            flex: 1,
            padding: "17px 28px",
            height: 141,
            boxSizing: "border-box",
          }}
        >
          <Mono style={{ fontSize: 32, color: C.mint }}>execute_atomic</Mono>
          <div dir="rtl" style={{ fontSize: 33, marginTop: 5 }}>
            کل دسته اجرا می‌شود یا هیچ تغییری ثبت نمی‌شود.
          </div>
        </Card>
        <Card
          delay={43}
          style={{
            flex: 1,
            padding: "17px 28px",
            height: 141,
            boxSizing: "border-box",
          }}
        >
          <Mono style={{ fontSize: 32, color: C.blue }}>
            Exclusive file lock
          </Mono>
          <div dir="rtl" style={{ fontSize: 33, marginTop: 5 }}>
            یک اتصال انحصاری به فایل در طول عمر اتصال
          </div>
        </Card>
      </div>
    </div>
  );
};
