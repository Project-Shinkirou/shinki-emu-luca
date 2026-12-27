import * as core from './core.js'
import {open} from './adapter.js'

onmessage = async ({data:files}) => {
  try {
    await core.default({module_or_path:await (await fetch('core_bg.wasm')).arrayBuffer()})
    const m = core.instance()
    const reader = new FileReaderSync()
    const clip = await (await fetch('short.webm')).blob()
    const header = new Uint8Array(34)
    header.set([77,86,84,0,128,0,72,0,128,0,72,0])
    header[20]=24
    new DataView(header.buffer).setUint32(30,clip.size,true)
    const pad = new Uint8Array(64)
    files.push(new Blob([pad,header,clip,pad]))
    let bytes=0
    open({...core,openSession:()=>({})},null,{
      paths:['1.webm','2.webm','files/image/BGMOVIE.PAK','test.pak'],files,saves:[],
      readAt(id,offset,out) {
        if(id===3 && (offset<64 || offset+out.length>files[2].size-64)) throw Error('Escaped entry')
        bytes+=out.length
        out.set(new Uint8Array(reader.readAsArrayBuffer(files[id].slice(offset,offset+out.length))))
        return out.length
      }
    })
    const tick=m._luca_movie_probe
    if(tick(1,0)<0 || tick(3,0)!==0) throw Error('Cancel during open')
    for (const cmd of [1,2,5,4,4]) {
      let frames=0,pcm=0,elapsed=0
      bytes=0
      if(tick(cmd,0)<0)throw Error('Open failed')
      const start=performance.now()
      for (;;) {
        await new Promise(r=>setTimeout(r,10))
        const now=performance.now()-start
        if(now>60000) throw Error('Timeout '+[cmd,frames,pcm])
        const delta=Math.min(100,now-elapsed)
        elapsed+=delta
        const frame=tick(0,elapsed)
        if(frame===-2)throw Error('MovieStage error '+[cmd,frames,pcm])
        if(frame===-1)break
        frames=frame
        const block=new Float32Array(Math.floor(delta*48)*2)
        core.renderAudio(block)
        if(block.some(x=>Number.isFinite(x)&&x!==0))pcm++
        if(cmd!==4 && frames>=(cmd===5?20:150) && (cmd===2 || cmd===5 || pcm)){
          if(tick(3,elapsed)!==0)throw Error('Skip failed')
          break
        }
      }
      postMessage({cmd,frames,pcm,bytes})
      if(cmd===4 ? frames!==24 : frames<(cmd===5?20:150))throw Error('Missing frames')
      if(cmd!==2 && cmd!==5 && pcm<10)throw Error('Missing audio')
    }
    for(let ms=0; ; ms+=10) {
      const state=tick(6,ms)
      if(state===1)break
      if(state<0||ms>8000)throw Error('Title loop failed')
      await new Promise(r=>setTimeout(r,10))
    }
    postMessage('pass')
  } catch(e) {postMessage({error:String(e),stack:e.stack})}
}
