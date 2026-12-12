import React from "react";
import { TransitionSeries, linearTiming } from "@remotion/transitions";
import { fade } from "@remotion/transitions/fade";
import { Scene } from "./Scene";
import { chapters, CROSSFADE } from "./timeline";

export const Video: React.FC = () => (
  <TransitionSeries>
    {chapters.map((chapter, index) => (
      <React.Fragment key={chapter.id}>
        {index > 0 ? (
          <TransitionSeries.Transition
            presentation={fade()}
            timing={linearTiming({ durationInFrames: CROSSFADE })}
          />
        ) : null}
        <TransitionSeries.Sequence
          durationInFrames={chapter.duration}
          name={chapter.title}
        >
          <Scene index={index} />
        </TransitionSeries.Sequence>
      </React.Fragment>
    ))}
  </TransitionSeries>
);
