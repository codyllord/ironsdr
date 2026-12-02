const fs=require('fs'),vm=require('vm');
const ctx={console,Math,Float32Array,Object};vm.createContext(ctx);
vm.runInContext(fs.readFileSync(process.argv[2]||__dirname+'/static/cw.js','utf8')+';this.CwDecoder=CwDecoder;',ctx);
const M={A:".-",B:"-...",C:"-.-.",D:"-..",E:".",F:"..-.",G:"--.",H:"....",I:"..",J:".---",K:"-.-",L:".-..",M:"--",N:"-.",O:"---",P:".--.",Q:"--.-",R:".-.",S:"...",T:"-",U:"..-",V:"...-",W:".--",X:"-..-",Y:"-.--",Z:"--..",0:"-----",1:".----",2:"..---",3:"...--",4:"....-",5:".....",6:"-....",7:"--...",8:"---..",9:"----."};
function gen(text,wpm,f,snrDb,rate=48000,jitter=0,lg=3,wg=7){
  const dit=1.2/wpm, out=[]; let ph=0;
  const amp=0.3, nAmp=amp/Math.sqrt(2)/Math.pow(10,snrDb/20)*Math.sqrt(24000/500); // SNR in 500 Hz
  const seg=(on,dur)=>{dur*=1+jitter*(Math.random()*2-1);const n=Math.round(dur*rate);for(let i=0;i<n;i++){ph+=2*Math.PI*f/rate;let g=0;for(let j=0;j<6;j++)g+=Math.random();g=(g-3)*Math.SQRT2;out.push((on?amp*Math.sin(ph):0)+nAmp*g*0.2);}};
  seg(false,1);
  for(const w of text.split(' ')){for(const ch of w){const c=M[ch];for(let i=0;i<c.length;i++){seg(true,c[i]=='.'?dit:3*dit);if(i<c.length-1)seg(false,dit);}seg(false,lg*dit);}seg(false,(wg-lg)*dit);}
  seg(false,1);
  return Int16Array.from(out,v=>Math.max(-32767,Math.min(32767,v*32768)));
}
const txt="CQ CQ DE N0CALL N0CALL K VVV W1AW QST 73 TU";
for(const [wpm,f,snr,jit,lg,wg] of [[20,700,10,0.1,5,9],[20,700,20,0],[35,700,20,0],[12,760,15,0.1],[25,650,10,0.1],[30,700,6,0.05],[18,700,-99,0],[20,700,0,0.1],[20,700,-3,0.1],[40,720,15,0.05]]){
  let s="";const d=ctx.CwDecoder.create(t=>s+=t);
  const pcm=gen(snr<-50?"":txt,wpm,f,snr<-50?20:snr,48000,jit,lg,wg); if(snr<-50) pcm.forEach((v,i)=>{pcm[i]=Math.round((Math.random()-.5)*2000)});
  for(let i=0;i<pcm.length;i+=2400)d.push(pcm.subarray(i,i+2400),48000);
  console.log(`${wpm}wpm ${f}Hz snr${snr} jit${jit}${lg?` gaps ${lg}/${wg}`:''}: [${s.trim()}] est ${d.wpm}wpm pitch ${d.pitch}`);
}
