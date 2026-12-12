import React from "react";
import {
  C,
  Card,
  Code,
  DbGlyph,
  Label,
  Pill,
  Reveal,
  SceneVisualProps,
} from "../primitives";
export const IdentityScene: React.FC<SceneVisualProps> = () => (
  <div style={{ display: "flex", gap: 36, height: 540 }}>
    <Card style={{ width: 900, padding: 38 }}>
      <Label color={C.mint}>MEMORY → LOCAL FILE</Label>
      <div
        style={{
          display: "flex",
          alignItems: "center",
          justifyContent: "space-around",
          height: 315,
        }}
      >
        <div>
          <DbGlyph size={170} />
          <div dir="rtl" style={{ fontSize: 37, textAlign: "center" }}>
            جدول‌ها در حافظه
          </div>
        </div>
        <span style={{ fontSize: 65, color: C.muted }}>→</span>
        <div
          style={{
            width: 230,
            border: `2px solid ${C.mint}`,
            borderRadius: 20,
            padding: 26,
          }}
        >
          <div
            dir="ltr"
            style={{ fontSize: 49, color: C.mint, fontWeight: 700 }}
          >
            RUSQL
          </div>
          <Code lines={["TABLE", "COL · IDX", "ROW", "ENDTABLE"]} size={23} />
        </div>
      </div>
      <div dir="rtl" style={{ fontSize: 30, color: C.muted }}>
        ذخیره‌سازی اختیاری در یک فایل محلی
      </div>
    </Card>
    <div
      dir="rtl"
      style={{ flex: 1, display: "flex", flexDirection: "column", gap: 24 }}
    >
      <Reveal delay={8}>
        <Pill>موتور رابطه‌ای تعبیه‌شده</Pill>
      </Reveal>
      <Reveal delay={16}>
        <div style={{ fontSize: 50, fontWeight: 700, lineHeight: 1.7 }}>
          کوچک، خوانا،
          <br />
          قابل بررسی
        </div>
      </Reveal>
      <Reveal delay={24}>
        <div style={{ fontSize: 34, lineHeight: 1.9, color: C.muted }}>
          برای شناخت ارتباط تجزیهٔ SQL، اجرای پرس‌وجو، ایندکس و تراکنش.
        </div>
      </Reveal>
      <Reveal delay={32}>
        <Pill color={C.accent}>تک‌پردازه · حافظه‌محور</Pill>
      </Reveal>
    </div>
  </div>
);
