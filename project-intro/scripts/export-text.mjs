import {readFileSync,writeFileSync,mkdirSync} from 'node:fs';
const content=JSON.parse(readFileSync('src/content.json','utf8'));
const voices=JSON.parse(readFileSync('src/voiceover.json','utf8'));
mkdirSync('out',{recursive:true});
const stamp=ms=>{const t=Math.round(ms);return `${String(Math.floor(t/3600000)).padStart(2,'0')}:${String(Math.floor(t/60000)%60).padStart(2,'0')}:${String(Math.floor(t/1000)%60).padStart(2,'0')},${String(t%1000).padStart(3,'0')}`;};
let offsetFrames=0;const subtitles=[];const chapters=[];
for(const scene of content){
 const voice=voices.find(v=>v.id===scene.id);
 if(!voice)throw new Error(`Missing narration: ${scene.id}`);
 chapters.push({id:scene.id,title:scene.title,startSeconds:offsetFrames/30,audioSeconds:voice.durationInSeconds});
 const audioStartMs=(offsetFrames+24)/30*1000;
 for(const caption of voice.captions){subtitles.push(`${subtitles.length+1}\n${stamp(audioStartMs+caption.startMs)} --> ${stamp(audioStartMs+caption.endMs)}\n${caption.text}\n`);}
 offsetFrames+=Math.ceil(voice.durationInSeconds*30)+54-14;
}
offsetFrames+=14;
writeFileSync('out/rusql-intro-fa.srt',subtitles.join('\n'));
writeFileSync('out/chapters.json',JSON.stringify({fps:30,width:1920,height:1080,durationFrames:offsetFrames,durationSeconds:offsetFrames/30,chapters},null,2)+'\n');
writeFileSync('out/transcript-fa.md','# معرفی فارسی rusql\n\n'+content.map(s=>`## ${s.title}\n\n${s.narration}`).join('\n\n')+'\n');
console.log(`${chapters.length} chapters; ${subtitles.length} subtitle cues; ${offsetFrames} frames; ${(offsetFrames/30).toFixed(2)} seconds`);
