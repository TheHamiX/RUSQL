import React from "react";
import {
  AbsoluteFill,
  Sequence,
  staticFile,
  useCurrentFrame,
  interpolate,
  Interactive,
} from "remotion";
import { Audio } from "@remotion/media";
import { C, Reveal, SceneVisualProps } from "./primitives";
import { chapters, AUDIO_START } from "./timeline";
import { Captions } from "./Captions";
import { IntroScene } from "./scenes/IntroScene";
import { IdentityScene } from "./scenes/IdentityScene";
import { InterfacesScene } from "./scenes/InterfacesScene";
import { DemoScene } from "./scenes/DemoScene";
import { ArchitectureScene } from "./scenes/ArchitectureScene";
import { SqlScene } from "./scenes/SqlScene";
import { BindingsScene } from "./scenes/BindingsScene";
import { PerformanceScene } from "./scenes/PerformanceScene";
import { TransactionsScene } from "./scenes/TransactionsScene";
import { LimitsScene } from "./scenes/LimitsScene";
import { RoadmapScene } from "./scenes/RoadmapScene";
import { StartScene } from "./scenes/StartScene";

const visuals: React.FC<SceneVisualProps>[] = [
  IntroScene,
  IdentityScene,
  InterfacesScene,
  DemoScene,
  ArchitectureScene,
  SqlScene,
  BindingsScene,
  PerformanceScene,
  TransactionsScene,
  LimitsScene,
  RoadmapScene,
  StartScene,
];
export const Scene: React.FC<{ index: number }> = ({ index }) => {
  const frame = useCurrentFrame();
  const chapter = chapters[index];
  const Visual = visuals[index];
  return (
    <AbsoluteFill
      style={{
        backgroundColor: C.bg,
        fontFamily: "Vazirmatn, sans-serif",
        color: C.text,
        overflow: "hidden",
      }}
    >
      <AbsoluteFill
        style={{
          backgroundImage:
            "linear-gradient(#ffffff03 1px, transparent 1px), linear-gradient(90deg,#ffffff03 1px,transparent 1px)",
          backgroundSize: "80px 80px",
        }}
      />
      <div
        style={{
          position: "absolute",
          right: -300,
          top: -400,
          width: 1000,
          height: 1000,
          borderRadius: "50%",
          background: "radial-gradient(circle,#fb936f0b,transparent 65%)",
        }}
      />
      <div
        style={{
          position: "absolute",
          left: 120,
          right: 120,
          top: 50,
          display: "flex",
          alignItems: "center",
          justifyContent: "space-between",
          borderBottom: `1px solid ${C.line}`,
          paddingBottom: 24,
        }}
      >
        <div
          dir="ltr"
          style={{ fontSize: 29, fontWeight: 800, letterSpacing: -1 }}
        >
          ru<span style={{ color: C.accent }}>sql</span>
          <span
            style={{
              color: C.muted,
              fontSize: 18,
              fontWeight: 400,
              marginLeft: 22,
              letterSpacing: 2,
            }}
          >
            ENGINE NOTES
          </span>
        </div>
        <div style={{ display: "flex", alignItems: "center", gap: 25 }}>
          <div
            style={{
              fontFamily: "CodeMono",
              fontSize: 19,
              color: C.muted,
              letterSpacing: 1.7,
            }}
          >
            {chapter.kicker}
          </div>
          <div dir="rtl" style={{ fontSize: 23, color: C.accent }}>
            معرفی پروژه
          </div>
        </div>
      </div>
      <Interactive.Div
        name="عنوان فارسی"
        dir="rtl"
        style={{
          position: "absolute",
          right: 120,
          top: 131,
          fontSize: 76,
          fontWeight: 750,
          lineHeight: 1.65,
          opacity: interpolate(frame, [0, 20], [0, 1], {
            extrapolateLeft: "clamp",
            extrapolateRight: "clamp",
          }),
        }}
      >
        {chapter.title}
      </Interactive.Div>
      <div
        style={{
          position: "absolute",
          left: 122,
          top: 145,
          fontFamily: "CodeMono",
          fontSize: 50,
          color: C.line,
          fontWeight: 400,
        }}
      >
        {String(index + 1).padStart(2, "0")}
        <span style={{ fontSize: 24, color: C.muted }}> / 12</span>
      </div>
      <div
        style={{
          position: "absolute",
          left: 120,
          top: 285,
          width: 1680,
          height: 540,
        }}
      >
        <Visual duration={chapter.duration} />
      </div>
      <Reveal
        delay={24}
        style={{
          position: "absolute",
          left: 120,
          right: 120,
          top: 850,
          direction: "rtl",
          fontSize: 27,
          color: C.muted,
          lineHeight: 1.6,
        }}
      >
        {chapter.summary}
      </Reveal>
      {chapter.voice ? (
        <>
          <Sequence from={AUDIO_START} layout="none">
            <Audio src={staticFile(chapter.voice.audio)} />
          </Sequence>
          <Captions
            captions={chapter.voice.captions}
            offsetFrames={AUDIO_START}
          />
        </>
      ) : null}
      <div
        style={{
          position: "absolute",
          left: 120,
          right: 120,
          bottom: 28,
          display: "flex",
          gap: 8,
          direction: "ltr",
        }}
      >
        {chapters.map((c, i) => (
          <div
            key={c.id}
            style={{
              height: 3,
              flex: 1,
              background: i < index ? C.accent : C.line,
              overflow: "hidden",
            }}
          >
            {i === index ? (
              <div
                style={{
                  height: "100%",
                  width: `${interpolate(frame, [0, chapter.duration], [0, 100], { extrapolateRight: "clamp" })}%`,
                  background: C.accent,
                }}
              />
            ) : null}
          </div>
        ))}
      </div>
    </AbsoluteFill>
  );
};
