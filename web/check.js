import init from './pkg/shinki_emu_manager_web.js'
import { latest, install, local } from './catalog.js'
import { mount } from './storage.js'

export async function start() {
  await init()
  const source = {id:'local', url:local}
  const [entries] = await latest(source)
  const entry = entries.find(e => e.plugin_id === 'shinki.emu.luca')
  if (!entry) throw Error('LUCA absent from Manager catalog')
  const core = await install(source, entry)
  console.log('Package accepted', core.spec.version)
  const files = [...document.querySelector('input').files]
  const paths = files.map(f => f.webkitRelativePath.split('/').slice(1).join('/'))
  const probe = new Worker('probe.js', {type:'module'})
  try {
    const hits = await new Promise((resolve, reject) => {
      probe.onerror = e => reject(Error(e.message))
      probe.onmessage = ({data}) => {
        if (data.error) return reject(Error(data.error))
        if ('result' in data) return resolve(data.result)
        if ('directory' in data) {
          const prefix = data.directory ? data.directory + '/' : ''
          const children = new Map()
          paths.forEach((path,i) => {
            if (!path.startsWith(prefix)) return
            const [name, child] = path.slice(prefix.length).split('/')
            children.set(name, child ? null : files[i])
          })
          probe.postMessage({rows:[...children]})
        }
      }
      probe.postMessage({runtime:new URL('pkg/shinki_emu_manager_web_bg.wasm', location.href).href})
    })
    if (!JSON.stringify(hits).includes(core.spec.family_id)) throw Error('LUCA family not detected')
    console.log('Manager detected',core.spec.family_id)
  } finally { probe.terminate() }
  const storage = await mount({id:'luca-check'}, files.map((file,i)=>({file,path:paths[i]})), core.spec.userFiles)
  window.restored = storage.saves.some(([name])=>name.endsWith('/system.luca'))
  console.log('Restored settings', window.restored)
  const canvas = document.querySelector('canvas').transferControlToOffscreen()
  const output = new OffscreenCanvas(960,540)
  const worker = window.worker = new Worker('worker.js',{type:'module'})
  worker.onerror = e => {window.failure = e.message || 'Worker error'}
  // Clocked nullaudiodevice at 48 kHz, with bounded in-flight requests.
  let timer, pending = 0
  const {port1,port2} = new MessageChannel()
  port1.onmessage = ({data}) => {
    pending--
    if (data.some(x=>Number.isFinite(x) && x!==0)) window.pcm = true
  }
  window.writes = Promise.resolve()
  worker.onmessage = ({data}) => {
    if (data.type === 'started') {
      window.started = true
      timer = setInterval(()=>{if(pending<4){port1.postMessage(960);pending++}},20)
    }
    if (data.type === 'persist') {
      window.writes = window.writes.then(async()=>{
        await storage.persist(data.path,data.bytes)
        if (data.path.endsWith('/system.luca')) window.saved = true
      }).catch(e=>{window.failure=String(e)})
    }
    if (data.type === 'closed' || data.type === 'error') {
      clearInterval(timer)
      window.finished = true
      if (data.type === 'error') window.failure = data.message
    }
    if (data.type !== 'performance') console.log(data.type, data.message ?? '')
  }
  window.sendKey = code => {
    for (const kind of [4,5]) setTimeout(()=>worker.postMessage({type:'input',kind,x:0,y:0,code}),120*(kind-4))
  }
  worker.postMessage({type:'start', ...core, files, paths, saves:storage.saves,
    settings:{headless_audio_device:'nullaudiodevice'}, display:{passes:[],period:0},
    width:960,height:540,canvas,output,audioPort:port2,sampleRate:48000},[canvas,output,port2])
}
