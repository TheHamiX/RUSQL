import { interpolate, useCurrentFrame } from "remotion";
import { C, Card, Mono, type SceneVisualProps } from "../primitives";

export const PerformanceScene: React.FC<SceneVisualProps> = ({ duration }) => {
  const frame = useCurrentFrame();
  const active = Math.min(2, Math.floor(frame / (duration / 3)));
  const colors = [C.accent, C.mint, C.blue];
  return (
    <div style={{ width: "100%", height: "100%" }}>
      <div style={{ display: "flex", gap: 24, height: 455 }}>
        {[0, 1, 2].map((index) => (
          <Card
            key={index}
            delay={index * 8}
            style={{
              width: 544,
              padding: "24px 28px",
              boxSizing: "border-box",
              borderColor: active === index ? colors[index] : C.line,
              background: active === index ? "#1b2836" : C.panel,
            }}
          >
            <Mono
              style={{
                fontSize: 36,
                color: colors[index],
                textAlign: "center",
                marginBottom: 20,
              }}
            >
              {["BTreeMap", "Hash join", "Top-k"][index]}
            </Mono>
            {index === 0 ? (
              <>
                <div
                  style={{
                    position: "relative",
                    height: 190,
                    marginBottom: 10,
                  }}
                >
                  <svg
                    width="488"
                    height="180"
                    viewBox="0 0 488 180"
                    style={{ position: "absolute", inset: 0 }}
                  >
                    <path
                      d="M244 42 L84 122 M244 42 L244 122 M244 42 L404 122"
                      stroke={C.line}
                      strokeWidth="3"
                      fill="none"
                    />
                    <path
                      d="M244 42 L244 122"
                      stroke={C.accent}
                      strokeWidth="4"
                      fill="none"
                      strokeDasharray="100"
                      strokeDashoffset={interpolate(frame, [25, 75], [100, 0], {
                        extrapolateLeft: "clamp",
                        extrapolateRight: "clamp",
                      })}
                    />
                  </svg>
                  <Mono
                    style={{
                      position: "absolute",
                      top: 0,
                      left: 172,
                      width: 144,
                      textAlign: "center",
                      fontSize: 42,
                      background: C.bg,
                      border: `2px solid ${C.accent}`,
                      borderRadius: 10,
                    }}
                  >
                    42
                  </Mono>
                  {[12, 42, 90].map((value, n) => (
                    <Mono
                      key={value}
                      style={{
                        position: "absolute",
                        top: 118,
                        left: n * 160 + 22,
                        width: 124,
                        textAlign: "center",
                        fontSize: 38,
                        background: value === 42 ? "#493126" : C.bg,
                        border: `2px solid ${value === 42 ? C.accent : C.line}`,
                        borderRadius: 10,
                      }}
                    >
                      {value}
                    </Mono>
                  ))}
                </div>
                <div
                  dir="rtl"
                  style={{ fontSize: 34, lineHeight: 1.6, textAlign: "center" }}
                >
                  انتخاب کاندیدهای برابری
                  <br />و بازهٔ تک‌ستونی
                </div>
              </>
            ) : index === 1 ? (
              <>
                <div
                  style={{
                    height: 190,
                    display: "flex",
                    justifyContent: "space-between",
                    alignItems: "center",
                    marginBottom: 10,
                  }}
                >
                  <div
                    style={{
                      display: "flex",
                      flexDirection: "column",
                      gap: 12,
                    }}
                  >
                    {["id: 1", "id: 2"].map((row) => (
                      <Mono
                        key={row}
                        style={{
                          fontSize: 34,
                          padding: "8px 18px",
                          background: C.bg,
                          border: `2px solid ${C.line}`,
                          borderRadius: 10,
                        }}
                      >
                        {row}
                      </Mono>
                    ))}
                  </div>
                  <div style={{ fontSize: 55, color: C.mint }}>→</div>
                  <div
                    style={{
                      display: "flex",
                      flexDirection: "column",
                      gap: 12,
                    }}
                  >
                    {["1 → A", "2 → B"].map((row) => (
                      <Mono
                        key={row}
                        style={{
                          fontSize: 34,
                          padding: "8px 18px",
                          background: "#1d3834",
                          border: `2px solid ${C.mint}`,
                          borderRadius: 10,
                        }}
                      >
                        {row}
                      </Mono>
                    ))}
                  </div>
                </div>
                <div
                  dir="rtl"
                  style={{ fontSize: 34, lineHeight: 1.6, textAlign: "center" }}
                >
                  اتصال‌های برابری واجد شرط
                  <br />
                  با حفظ ردیف‌های تکراری
                </div>
              </>
            ) : (
              <>
                <div
                  style={{
                    height: 190,
                    display: "flex",
                    gap: 12,
                    alignItems: "flex-end",
                    justifyContent: "center",
                    paddingBottom: 17,
                    boxSizing: "border-box",
                    marginBottom: 10,
                  }}
                >
                  {[65, 120, 90, 145, 78, 165].map((height, n) => (
                    <div
                      key={n}
                      style={{
                        width: 52,
                        height: interpolate(
                          frame,
                          [25 + n * 5, 55 + n * 5],
                          [0, height],
                          {
                            extrapolateLeft: "clamp",
                            extrapolateRight: "clamp",
                          },
                        ),
                        background: n === 3 || n === 5 ? C.blue : C.line,
                        borderRadius: "7px 7px 0 0",
                      }}
                    />
                  ))}
                </div>
                <div
                  dir="rtl"
                  style={{ fontSize: 34, lineHeight: 1.6, textAlign: "center" }}
                >
                  نگهداری بهترین گزینه‌ها
                  <br />
                  <span
                    dir="ltr"
                    style={{ fontFamily: "CodeMono", fontSize: 30 }}
                  >
                    OFFSET + LIMIT
                  </span>
                </div>
              </>
            )}
          </Card>
        ))}
      </div>
      <div
        dir="rtl"
        style={{
          fontSize: 33,
          color: C.muted,
          textAlign: "center",
          marginTop: 26,
        }}
      >
        مجموعهٔ کاندیدها دوباره با شرط کامل پرس‌وجو بررسی می‌شود.
      </div>
    </div>
  );
};
