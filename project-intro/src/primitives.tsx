import React from "react";
import { interpolate, useCurrentFrame, Easing } from "remotion";

export const C = {
  bg: "#0b111b",
  panel: "#151f2d",
  line: "#2b394b",
  text: "#f3f0e9",
  muted: "#9aa8b9",
  accent: "#fb936f",
  mint: "#9bd7c5",
  blue: "#a9bdf4",
};
export type SceneVisualProps = { duration: number };

export const Reveal: React.FC<{
  children: React.ReactNode;
  delay?: number;
  style?: React.CSSProperties;
}> = ({ children, delay = 0, style }) => {
  const frame = useCurrentFrame();
  return (
    <div
      style={{
        opacity: interpolate(frame, [delay, delay + 22], [0, 1], {
          extrapolateLeft: "clamp",
          extrapolateRight: "clamp",
        }),
        translate: `0px ${interpolate(frame, [delay, delay + 26], [24, 0], { extrapolateLeft: "clamp", extrapolateRight: "clamp", easing: Easing.bezier(0.16, 1, 0.3, 1) })}px`,
        ...style,
      }}
    >
      {children}
    </div>
  );
};
export const Card: React.FC<{
  children: React.ReactNode;
  style?: React.CSSProperties;
  delay?: number;
}> = ({ children, style, delay = 0 }) => (
  <Reveal
    delay={delay}
    style={{
      background: C.panel,
      border: `1px solid ${C.line}`,
      borderRadius: 20,
      padding: 32,
      ...style,
    }}
  >
    {children}
  </Reveal>
);
export const Label: React.FC<{ children: React.ReactNode; color?: string }> = ({
  children,
  color = C.muted,
}) => (
  <div
    style={{
      fontSize: 24,
      fontWeight: 500,
      color,
      letterSpacing: 2,
      direction: "ltr",
    }}
  >
    {children}
  </div>
);
export const Pill: React.FC<{ children: React.ReactNode; color?: string }> = ({
  children,
  color = C.mint,
}) => (
  <span
    style={{
      display: "inline-flex",
      alignItems: "center",
      padding: "10px 22px",
      fontSize: 28,
      lineHeight: 1.4,
      border: `1px solid ${color}55`,
      background: `${color}0d`,
      borderRadius: 100,
      color,
      whiteSpace: "nowrap",
    }}
  >
    {children}
  </span>
);
export const Mono: React.FC<{
  children: React.ReactNode;
  style?: React.CSSProperties;
}> = ({ children, style }) => (
  <div dir="ltr" style={{ fontFamily: "CodeMono, monospace", ...style }}>
    {children}
  </div>
);
const keywords =
  /\b(SELECT|FROM|WHERE|ORDER BY|LIMIT|OFFSET|CREATE TABLE|INSERT INTO|VALUES|PRIMARY KEY|INTEGER|TEXT|BOOLEAN|TRUE|FALSE|BEGIN|COMMIT|UPDATE|SET|AS|NOT NULL|BLOB|DEFAULT|GROUP BY|HAVING|JOIN|let|mut|use|fn)\b/g;
export const Code: React.FC<{
  lines: string[];
  size?: number;
  highlight?: number;
  style?: React.CSSProperties;
}> = ({ lines, size = 30, highlight = -1, style }) => (
  <Mono style={{ fontSize: size, lineHeight: 1.85, ...style }}>
    {lines.map((line, i) => (
      <div
        key={i}
        style={{
          display: "flex",
          background: highlight === i ? "#fb936f12" : "transparent",
          borderLeft: `3px solid ${highlight === i ? C.accent : "transparent"}`,
          paddingLeft: 18,
          marginLeft: -18,
        }}
      >
        <span
          style={{
            fontSize: size * 0.7,
            color: "#54657b",
            width: 42,
            flexShrink: 0,
            paddingTop: 7,
            userSelect: "none",
          }}
        >
          {String(i + 1).padStart(2, "0")}
        </span>
        <span style={{ whiteSpace: "pre", color: C.text }}>
          {line.split(keywords).map((part, j) => (
            <span
              key={j}
              style={{
                color:
                  /^(SELECT|FROM|WHERE|ORDER BY|LIMIT|OFFSET|CREATE TABLE|INSERT INTO|VALUES|PRIMARY KEY|INTEGER|TEXT|BOOLEAN|TRUE|FALSE|BEGIN|COMMIT|UPDATE|SET|AS|NOT NULL|BLOB|DEFAULT|GROUP BY|HAVING|JOIN|let|mut|use|fn)$/.test(
                    part,
                  )
                    ? C.accent
                    : part.startsWith("//")
                      ? C.muted
                      : undefined,
              }}
            >
              {part || " "}
            </span>
          ))}
        </span>
      </div>
    ))}
  </Mono>
);
export const DbGlyph: React.FC<{ size?: number; color?: string }> = ({
  size = 150,
  color = C.accent,
}) => (
  <svg width={size} height={size} viewBox="0 0 160 160" fill="none">
    <path
      d="M28 44v72c0 15 104 15 104 0V44"
      fill={`${color}12`}
      stroke={color}
      strokeWidth="4"
    />
    <ellipse
      cx="80"
      cy="44"
      rx="52"
      ry="17"
      fill={C.bg}
      stroke={color}
      strokeWidth="4"
    />
    <path
      d="M28 79c0 23 104 23 104 0M28 114c0 23 104 23 104 0"
      stroke={color}
      strokeWidth="4"
    />
    <circle cx="112" cy="102" r="5" fill={color} />
  </svg>
);
