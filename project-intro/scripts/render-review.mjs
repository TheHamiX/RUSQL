import { bundle } from "@remotion/bundler";
import { getCompositions, openBrowser, renderStill } from "@remotion/renderer";
import { mkdirSync } from "node:fs";
import { resolve } from "node:path";

mkdirSync("out/review", { recursive: true });
const serveUrl = await bundle({ entryPoint: resolve("src/index.ts") });
const browser = await openBrowser("chrome");
try {
  const comps = await getCompositions(serveUrl, { puppeteerInstance: browser });
  const selected = process.argv.slice(2);
  const chapters = comps.filter((c) => c.id.startsWith("Chapter-") && (!selected.length || selected.includes(c.id.replace("Chapter-", ""))));
  for (let i = 0; i < chapters.length; i += 2) {
    await Promise.all(
      chapters.slice(i, i + 2).map(async (composition) => {
        await renderStill({
          serveUrl,
          composition,
          output: `out/review/${composition.id}.png`,
          frame: Math.floor(composition.durationInFrames * 0.57),
          scale: 0.5,
          puppeteerInstance: browser,
        });
        console.log(composition.id);
      }),
    );
  }
} finally {
  await browser.close({ silent: true });
}
