import React from "react";
import type { Caption } from "@remotion/captions";
import { useCurrentFrame } from "remotion";
import { C } from "./primitives";

export const Captions: React.FC<{
  captions: Caption[];
  offsetFrames: number;
}> = ({ captions, offsetFrames }) => {
  const frame = useCurrentFrame();
  const ms = ((frame - offsetFrames) / 30) * 1000;
  const current = captions.find((x) => ms >= x.startMs && ms < x.endMs);
  return (
    <div
      dir="rtl"
      style={{
        position: "absolute",
        bottom: 70,
        left: 170,
        right: 170,
        height: 118,
        display: "flex",
        alignItems: "center",
        justifyContent: "center",
        textAlign: "center",
        fontSize: 35,
        lineHeight: 1.75,
        color: C.text,
      }}
    >
      <div
        style={{
          maxWidth: 1500,
          borderTop: `1px solid ${C.line}`,
          paddingTop: 15,
          minWidth: 850,
        }}
      >
        {current?.text ?? "\u00a0"}
      </div>
    </div>
  );
};
