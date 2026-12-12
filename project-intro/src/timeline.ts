import content from "./content.json";
import voiceover from "./voiceover.json";
export const FPS = 30;
export const AUDIO_START = 24;
export const CROSSFADE = 14;
export const chapters = content.map((scene, index) => {
  const voice = voiceover.find((v) => v.id === scene.id);
  const duration = voice
    ? Math.ceil(voice.durationInSeconds * FPS) + AUDIO_START + 30
    : scene.seconds * FPS;
  return { ...scene, index, voice, duration };
});
export const TOTAL_FRAMES =
  chapters.reduce((sum, c) => sum + c.duration, 0) -
  CROSSFADE * (chapters.length - 1);
