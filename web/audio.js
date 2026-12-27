let audioPaused = false
export function pauseAudio(value) {
  audioPaused = value
}
export function renderAudio(out) {
  if (audioPaused) return out.fill(0)
  const m = instance()
  for (let i = 0; i < out.length; i += 16384) {
    const count = Math.min(16384, out.length - i)
    const p = m._malloc(count * 4)
    if (!p) throw Error('PCM allocation failed')
    try {
      m._luca_pcm(p, count / 2)
      out.set(new Float32Array(m.HEAPU8.buffer, p, count), i)
    } finally { m._free(p) }
  }
}
