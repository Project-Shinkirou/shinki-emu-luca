function pathUnder(root, relative) {
  if (typeof relative !== 'string' || /[\\:\0]/.test(relative) ||
      relative.split('/').some(p => !p || p === '.' || p === '..'))
    throw Error('Invalid LUCA relative path')
  return root + '/' + relative
}

export function open(module, query, host) {
  if (!Array.isArray(host.paths) || host.paths.length !== host.files?.length)
    throw Error('LUCA requires a matching file grant')
  if (host.audioPort && host.sampleRate !== 48000)
    throw Error('LUCA requires 48 kHz stereo PCM')
  module.pauseAudio(false)
  const { FS } = module.instance()
  FS.mkdir('/game')
  FS.mkdir('/user')
  host.paths.forEach((relative, id) => {
    const name = pathUnder('/game', relative)
    FS.mkdirTree(name.slice(0, name.lastIndexOf('/')))
    const node = FS.create(name, 0o444)
    const size = host.files[id].size
    node.usedBytes = size
    node.stream_ops = {
      llseek: node.stream_ops.llseek,
      read(stream, dst, offset, length, pos) {
        const n = Math.min(length, size - pos)
        return n <= 0 ? 0 : host.readAt(id, pos, dst.subarray(offset, offset + n))
      },
    }
  })
  const saved = new Map([...host.saves].filter(([path]) => path.startsWith('luca/')))
  for (const [relative, bytes] of saved) {
    const name = pathUnder('/user', relative)
    FS.mkdirTree(name.slice(0, name.lastIndexOf('/')))
    FS.writeFile(name, bytes)
  }
  function flush() {
    const missing = new Set(saved.keys())
    function visit(dir) {
      for (const part of FS.readdir(dir)) {
        if (part === '.' || part === '..') continue
        const name = dir + '/' + part
        if (FS.isDir(FS.stat(name).mode)) { visit(name); continue }
        const key = name.slice(6)
        missing.delete(key)
        const previous = saved.get(key)
        const bytes = FS.readFile(name)
        if (previous?.length === bytes.length && bytes.every((v,i) => v === previous[i])) continue
        host.write(key, bytes)
        saved.set(key, bytes)
      }
    }
    visit('/user')
    for (const key of missing) {
      host.remove(key)
      saved.delete(key)
    }
  }
  module.installMovie(module.instance(), host, module.AudioResampler, name => {
    const range = /^range\/(\d+)\/(\d+)\/(.+)$/u.exec(name)
    if (!range) throw Error('Invalid LUCA movie reference')
    return {path:range[3], offset:Number(range[1]), length:Number(range[2])}
  })
  const session = module.openSession(host, {flush, periodic:true})
  const step = session.step
  const pause = session.pause
  let paused = false
  session.pause = mask => {
    pause(mask)
    paused = Boolean(mask)
    module.pauseAudio(paused)
    last = undefined
  }
  let last, elapsed = 0
  const silent = new Float32Array(9600)
  session.step = now => {
    if (paused) return
    const delta = Math.max(0, Math.min(100, now - (last ?? now)))
    last = now
    elapsed += delta
    step(elapsed)
    if (!host.audioPort) module.renderAudio(silent.subarray(0, Math.floor(delta * 48) * 2))
  }
  return session
}
