import { Composition, Folder, staticFile } from "remotion";
import { loadFont } from "@remotion/fonts";
import { Video } from "./Video";
import { Scene } from "./Scene";
import { TOTAL_FRAMES, chapters } from "./timeline";

loadFont({
  family: "Vazirmatn",
  url: staticFile("fonts/Vazirmatn.ttf"),
  weight: "100 900",
});
loadFont({
  family: "CodeMono",
  url: staticFile("fonts/CodeMono.ttf"),
  weight: "100 900",
});

export const RemotionRoot: React.FC = () => {
  return (
    <>
      <Composition
        id="RUSQL-Farsi"
        component={Video}
        durationInFrames={TOTAL_FRAMES}
        fps={30}
        width={1920}
        height={1080}
      />
      <Folder name="Chapters">
        {chapters.map((c) => (
          <Composition
            key={c.id}
            id={`Chapter-${c.id}`}
            component={Scene}
            durationInFrames={c.duration}
            fps={30}
            width={1920}
            height={1080}
            defaultProps={{ index: c.index }}
          />
        ))}
      </Folder>
    </>
  );
};
