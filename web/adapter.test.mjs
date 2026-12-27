import {test} from 'node:test'
import assert from 'node:assert/strict'
import {open} from './adapter.js'

function fixture() {
  const nodes = new Map(), calls = []
  const host = {
    paths:['files/voice/VOICE.PAK'], files:[{size:2733869056}],
    saves:[['luca/game/system.luca', Uint8Array.of(1)], ['other/save', Uint8Array.of(3)]],
    readAt(id, pos, buffer) { calls.push([id,pos,buffer.length]); buffer.fill(7); return buffer.length },
    write(key, bytes) { calls.push([key,...bytes]) },
    remove(key) { calls.push([key]) },
  }
  const FS = {
    mkdir(){}, mkdirTree(){},
    create(name) { const node={stream_ops:{}}; nodes.set(name,node); return node },
    writeFile(name,data) { nodes.set(name,data) },
    readdir(name) {
      return [...new Set([...nodes.keys()].filter(f=>f.startsWith(name+'/'))
        .map(f=>f.slice(name.length+1).split('/')[0]))]
    },
    stat(name) { return {mode:!nodes.has(name)} }, isDir(mode){return mode},
    readFile(name){return nodes.get(name)},
  }
  const module = {
    installMovie(){},
    instance:()=>({FS}),
    openSession:(_, {flush})=>({flush,step:now=>calls.push(now),pause(){}}),
    renderAudio:out=>calls.push(out.length),
    pauseAudio:value=>calls.push(value),
  }
  return {host, module, nodes, calls, run:()=>{const session=open(module,null,host); calls.shift(); return session}}
}
test('granted PAK keeps 64-bit offsets and clips EOF',()=>{
  const {run,calls,nodes}=fixture()
  run()
  assert.deepEqual(calls,[])
  const {read}=nodes.get('/game/files/voice/VOICE.PAK').stream_ops
  const dst=new Uint8Array(5)
  assert.equal(read(null,dst,1,4,2733869054),2)
  assert.deepEqual(calls,[[0,2733869054,2]])
  assert.deepEqual([...dst],[0,7,7,0,0])
})
test('persistent writes are isolated, including deletion',()=>{
  const {run,calls,nodes}=fixture()
  const session=run()
  session.flush()
  assert.deepEqual(calls,[])
  nodes.set('/user/luca/game/system.luca',Uint8Array.of(2))
  session.flush()
  session.flush()
  nodes.delete('/user/luca/game/system.luca')
  session.flush()
  assert.deepEqual(calls,[['luca/game/system.luca',2],['luca/game/system.luca']])
})
test('paused time is excluded and silent PCM pull is bounded',()=>{
  const {run,calls}=fixture()
  const session=run()
  session.step(3)
  session.step(23)
  session.pause(1)
  session.step(3000)
  session.pause(0)
  session.step(4000)
  session.step(5000)
  assert.deepEqual(calls,[0,0,20,1920,true,false,20,0,120,9600])
})
test('parent paths cannot escape game or save roots',()=>{
  for (const path of ['../outside','/absolute','dir/../a','C:/file','a\\b']) {
    const {host,run}=fixture()
    host.paths[0]=path
    assert.throws(run,/Invalid LUCA/)
  }
})
