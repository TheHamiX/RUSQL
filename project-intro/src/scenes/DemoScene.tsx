import React from "react";
import { useCurrentFrame, interpolate } from "remotion";
import {
  C,
  Card,
  Code,
  Label,
  Mono,
  Pill,
  Reveal,
  SceneVisualProps,
} from "../primitives";
export const DemoScene: React.FC<SceneVisualProps> = ({ duration }) => {
  const frame = useCurrentFrame();
  const phase = Math.min(
    3,
    Math.floor(Math.max(0, frame - 24) / ((duration - 54) / 4)),
  );
  const lines = [
    [
      "CREATE TABLE users (",
      "  id INTEGER PRIMARY KEY,",
      "  name TEXT NOT NULL,",
      "  team TEXT",
      ");",
    ],
    [
      "BEGIN;",
      "INSERT INTO users VALUES",
      "  (1, 'Ada', 'engine'),",
      "  (2, 'Grace', 'engine'),",
      "  (3, 'Linus', 'tools');",
      "COMMIT;",
    ],
    ["SELECT name FROM users", "WHERE team = 'engine'", "ORDER BY name;"],
    [
      "SELECT team, COUNT(*) AS members",
      "FROM users",
      "GROUP BY team",
      "ORDER BY members DESC, team;",
    ],
  ][phase];
  return (
    <div style={{ display: "flex", gap: 36, height: 540 }}>
      <Card style={{ width: 1080, padding: 38 }}>
        <Label color={C.accent}>
          {
            [
              "01 / DEFINE THE SCHEMA",
              "02 / INSERT + COMMIT",
              "03 / FILTER + ORDER",
              "04 / GROUP + COUNT",
            ][phase]
          }
        </Label>
        <div style={{ marginTop: 30 }}>
          <Code
            lines={lines}
            size={32}
            highlight={phase === 2 ? 1 : phase === 3 ? 2 : -1}
          />
        </div>
      </Card>
      <div style={{ flex: 1 }}>
        <Card style={{ height: 352 }}>
          <Label color={C.mint}>RESULT</Label>
          <Mono style={{ fontSize: 30, marginTop: 32, color: C.muted }}>
            {phase === 3 ? "team    members" : "name"}
          </Mono>
          <div style={{ height: 1, background: C.line, margin: "18px 0" }} />
          <Mono
            style={{
              fontSize: phase === 3 ? 28 : 48,
              color: C.mint,
              whiteSpace: "pre",
              lineHeight: 1.8,
              opacity: interpolate(
                frame,
                [duration * 0.45, duration * 0.51],
                [0, 1],
                { extrapolateLeft: "clamp", extrapolateRight: "clamp" },
              ),
            }}
          >
            {phase === 3 ? "engine  2\ntools   1" : "Ada\nGrace"}
          </Mono>
        </Card>
        <Reveal delay={20} style={{ marginTop: 28, direction: "rtl" }}>
          <Pill color={C.blue}>
            {
              [
                "جدول و محدودیت‌ها",
                "ثبت سه کاربر",
                "کاربران تیم موتور",
                "شمارش اعضای تیم‌ها",
              ][phase]
            }
          </Pill>
          <div
            style={{
              fontSize: 28,
              lineHeight: 1.8,
              color: C.muted,
              marginTop: 14,
            }}
          >
            نمونهٔ قابل اجرا از مستندات پروژه
          </div>
        </Reveal>
      </div>
    </div>
  );
};
