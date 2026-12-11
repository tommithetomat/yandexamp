'use strict'
/* Visualizers, shared by the player (app.js) and the stream widget (overlay.js).
   Each of them feeds the spectrum in through feedLevels() and defines
   wavePoints(M): M + 1 samples of the waveform, -1…1. */

function hexA(hex, a) {
  const n = parseInt(String(hex).replace('#', ''), 16)
  return `rgba(${(n >> 16) & 255},${(n >> 8) & 255},${n & 255},${a})`
}
let C = {}
function readColors() {
  const cs = getComputedStyle(document.documentElement)
  for (const k of ['scr', 'scrInk', 'scrDim', 'v1', 'v2', 'v3', 'led', 'trace']) C[k] = cs.getPropertyValue('--' + k).trim()
}

let vizScale = 1 // extra canvas resolution when the page itself is scaled
const ORBIT = 7, SNOW = 9, LIGHTS = 10
const FULL_STAGE = [ORBIT, SNOW, LIGHTS] // on the stage these fill it, the rest sit under the cover
const LV = new Float32Array(64)
const RIDGE = [] // recent spectra for the "pulsar" ridgelines
const VS = new WeakMap() // per-canvas visualizer state (peaks, history…)
const vstate = (cv) => { let st = VS.get(cv); if (!st) VS.set(cv, (st = {})); return st }

function fit(c) {
  if (!c || !c.clientWidth) return null
  const d = (window.devicePixelRatio || 1) * vizScale
  const w = Math.round(c.clientWidth * d), h = Math.round(c.clientHeight * d)
  if (!w || !h) return null
  if (c.width !== w || c.height !== h) { c.width = w; c.height = h }
  return { c: c.getContext('2d'), w, h, d }
}
let ridgeTick = 0
// Feeds one frame of the spectrum (64 bands, 0…1): quick rise, slow fall
function feedLevels(raw) {
  if (++ridgeTick % 2 === 0) {
    RIDGE.push(Float32Array.from(LV))
    if (RIDGE.length > 26) RIDGE.shift()
  }
  for (let i = 0; i < 64; i++) {
    const v = raw[i]
    LV[i] += (v - LV[i]) * (v > LV[i] ? 0.84 : 0.33)
  }
}
function lvAt(f) {
  const x = Math.max(0, Math.min(1, f)) * 63, i = Math.floor(x), fr = x - i
  return LV[i] * (1 - fr) + LV[Math.min(63, i + 1)] * fr
}
function lvAtFreq(hz) { return lvAt(Math.log(Math.max(35, hz) / 35) / Math.log(16000 / 35)) }
function col(x) { return x > 0.78 ? C.v3 : x > 0.5 ? C.v2 : C.v1 }

function trace(c, pts, w, h, gain, mirror = false) {
  c.beginPath()
  const M = pts.length - 1
  for (let i = 0; i <= M; i++) {
    const y = h / 2 + (mirror ? 1 : -1) * pts[i] * h * gain
    i ? c.lineTo((i / M) * w, y) : c.moveTo(0, y)
  }
  c.stroke()
}

// Colour ramp for the spectrogram, rebuilt when the finish changes
let palKey = '', pal = null
function palette() {
  const key = C.scr + C.v1 + C.v2 + C.v3 + C.scrInk
  if (key === palKey) return pal
  const cv = document.createElement('canvas')
  cv.width = 256
  cv.height = 1
  const x = cv.getContext('2d')
  const gr = x.createLinearGradient(0, 0, 256, 0)
  gr.addColorStop(0, C.scr); gr.addColorStop(0.3, C.v1); gr.addColorStop(0.62, C.v2); gr.addColorStop(0.86, C.v3); gr.addColorStop(1, '#ffffff')
  x.fillStyle = gr
  x.fillRect(0, 0, 256, 1)
  pal = x.getImageData(0, 0, 256, 1).data
  palKey = key
  return pal
}
function rowAt(row, f) {
  const x = Math.max(0, Math.min(1, f)) * 63, i = Math.floor(x), fr = x - i
  return row[i] * (1 - fr) + row[Math.min(63, i + 1)] * fr
}
function smooth(c, pts) {
  c.moveTo(pts[0][0], pts[0][1])
  for (let i = 1; i < pts.length; i++) {
    const [x0, y0] = pts[i - 1], [x1, y1] = pts[i]
    c.quadraticCurveTo(x0, y0, (x0 + x1) / 2, (y0 + y1) / 2)
  }
  const [xl, yl] = pts[pts.length - 1]
  c.lineTo(xl, yl)
}

// Draws a lit-cell matrix (SPEC, LED). The unlit grid never changes, so it's
// drawn once into a bitmap and copied each frame; lit cells go straight into
// the context's own path. Building fresh Path2D objects with ~1500 shapes per
// frame piled up garbage that WebView2 held on to for hundreds of MB.
function matrix(c, st, w, h, cols, rows, fall, b1, b2, dim, shape) {
  if (!st.pk || st.pk.length !== cols) { st.pk = new Float32Array(cols); st.lit = new Float32Array(cols) }
  const key = [w, h, cols, rows, dim].join('|')
  if (st.gridKey !== key) {
    st.grid = st.grid || document.createElement('canvas')
    st.grid.width = w
    st.grid.height = h
    const g = st.grid.getContext('2d')
    g.fillStyle = dim
    g.beginPath()
    for (let k = 0; k < cols; k++) for (let ro = 0; ro < rows; ro++) shape(g, k, ro)
    g.fill()
    st.gridKey = key
  }
  c.drawImage(st.grid, 0, 0)
  for (let k = 0; k < cols; k++) {
    st.lit[k] = lvAt(k / (cols - 1)) * rows
    st.pk[k] = Math.max(st.lit[k], st.pk[k] - fall)
  }
  // colour bands by height: rows [0, ra) low, [ra, rb) mid, [rb, rows) hot
  const ra = Math.floor(rows * b1) + 1, rb = Math.floor(rows * b2) + 1
  ;[[0, ra, C.v1], [ra, rb, C.v2], [rb, rows, C.v3]].forEach(([from, to, fill]) => {
    c.beginPath()
    for (let k = 0; k < cols; k++) for (let ro = from; ro < to && ro < st.lit[k]; ro++) shape(c, k, ro)
    c.fillStyle = fill
    c.fill()
  })
  c.beginPath()
  for (let k = 0; k < cols; k++) {
    const pr = Math.floor(st.pk[k])
    if (pr > 0 && pr < rows) shape(c, k, pr)
  }
  c.fillStyle = C.scrInk
  c.fill()
}

function driftAt(drift, u) {
  const x = Math.max(0, Math.min(1, u)) * (drift.length - 1), i = Math.floor(x), f = x - i
  return drift[i] * (1 - f) + drift[Math.min(drift.length - 1, i + 1)] * f
}
// Fairy lights: the halos are drawn once per colour, not as a gradient per bulb per frame
const BULBS = ['#FF5A4A', '#FFD23F', '#4DE38A', '#5AB8FF', '#FF6FB5']
const GLOW = {}
function bulbGlow(color) {
  if (GLOW[color]) return GLOW[color]
  const cv = document.createElement('canvas')
  cv.width = cv.height = 64
  const x = cv.getContext('2d'), gr = x.createRadialGradient(32, 32, 0, 32, 32, 32)
  gr.addColorStop(0, color)
  gr.addColorStop(1, hexA(color, 0))
  x.fillStyle = gr
  x.fillRect(0, 0, 64, 64)
  return (GLOW[color] = cv)
}

const DRAW = [
  // OSC — oscilloscope on a dotted graticule
  (c, w, h, d) => {
    c.fillStyle = hexA(C.scrDim, 0.28)
    for (let gx = 1; gx < 10; gx++) { const x = Math.round((gx * w) / 10); for (let y = 0; y < h; y += 4 * d) c.fillRect(x, y, d, d) }
    for (let x = 0; x < w; x += 4 * d) c.fillRect(x, Math.round(h / 2), d, d)
    c.lineWidth = 2 * d
    c.strokeStyle = C.trace
    c.shadowColor = C.trace
    c.shadowBlur = 12 * d
    trace(c, wavePoints(300), w, h, 0.45)
  },
  // SPEC — dot-matrix spectrum with falling peaks
  (c, w, h, d, st) => {
    const step = 6 * d, r = 2.1 * d
    const cols = Math.floor(w / step), rows = Math.max(4, Math.floor((h - 6 * d) / step))
    const off = (w - cols * step) / 2 + step / 2
    const at = (k, ro) => [off + k * step, h - (ro + 0.5) * step - 3 * d]
    const dot = (g, [x, y]) => { g.moveTo(x + r, y); g.arc(x, y, r, 0, 6.2832) }
    matrix(c, st, w, h, cols, rows, 0.32, 0.5, 0.78, hexA(C.scrDim, 0.13), (g, k, ro) => dot(g, at(k, ro)))
  },
  // LED — segmented bar matrix
  (c, w, h, d, st) => {
    const compact = h < 60 * d
    const cols = compact ? 28 : 40, rows = compact ? 6 : Math.max(8, Math.min(16, Math.round(h / (9 * d)))), gap = (compact ? 2 : 3) * d
    const cw = (w - 16 * d) / cols, ch = (h - 12 * d) / rows
    const cell = (g, k, ro) => {
      const x = 8 * d + k * cw + gap / 2, y = h - 6 * d - (ro + 1) * ch + gap / 2
      g.roundRect ? g.roundRect(x, y, cw - gap, ch - gap, 1.5 * d) : g.rect(x, y, cw - gap, ch - gap)
    }
    matrix(c, st, w, h, cols, rows, 0.24, 0.45, 0.75, hexA(C.scrDim, 0.12), cell)
  },
  // PHOS — phosphor trace with afterglow, coloured by loudness
  (c, w, h, d) => {
    const pts = wavePoints(220), SEG = 11
    c.lineWidth = 1.8 * d
    for (let s0 = 0; s0 < 220; s0 += SEG) {
      let pk = 0
      for (let i = s0; i <= Math.min(220, s0 + SEG); i++) pk = Math.max(pk, Math.abs(pts[i]))
      const seg = pts.subarray(s0, Math.min(221, s0 + SEG + 1))
      const x0 = (s0 / 220) * w, sw = ((seg.length - 1) / 220) * w
      const colr = col(Math.min(1, pk * 1.6))
      c.save()
      c.translate(x0, 0)
      c.strokeStyle = colr; c.shadowColor = colr; c.shadowBlur = (6 + pk * 14) * d; c.globalAlpha = 1
      trace(c, seg, sw, h, 0.46)
      c.shadowBlur = 0; c.globalAlpha = 0.22
      trace(c, seg, sw, h, 0.46, true)
      c.restore()
    }
  },
  // AURA — three additive curtains of light riding the spectrum
  (c, w, h, d, st) => {
    const t = performance.now() / 1000, M = 40
    c.globalCompositeOperation = 'lighter'
    ;[[C.v1, 0, 1], [C.v2, 0.37, 0.82], [C.v3, 0.71, 0.62]].forEach(([k, ph, amp]) => {
      const pts = []
      for (let i = 0; i <= M; i++) {
        const u = i / M
        const v = lvAt(0.03 + ((u + ph * 0.15) % 1) * 0.78)
        const sway = 0.5 + 0.5 * Math.sin(u * 5.5 + t * (0.5 + ph) + ph * 7)
        pts.push([u * w, h - (0.06 + v * 0.78 * amp + sway * 0.1) * h])
      }
      const top = Math.min(...pts.map((p) => p[1]))
      const area = new Path2D()
      smooth(area, pts)
      area.lineTo(w, h); area.lineTo(0, h); area.closePath()
      const gr = c.createLinearGradient(0, top, 0, h)
      gr.addColorStop(0, hexA(k, 0.7)); gr.addColorStop(0.4, hexA(k, 0.22)); gr.addColorStop(1, hexA(k, 0))
      c.fillStyle = gr
      c.fill(area)
      const crest = new Path2D()
      smooth(crest, pts)
      c.strokeStyle = k; c.lineWidth = 1.4 * d; c.shadowColor = k; c.shadowBlur = 12 * d
      c.stroke(crest)
      c.shadowBlur = 0
      // curtain rays hanging from the crest
      // (one gradient per layer, moved into place, instead of one per ray)
      c.globalAlpha = 0.16
      const ray = c.createLinearGradient(0, 0, 0, h * 0.5)
      ray.addColorStop(0, k); ray.addColorStop(1, hexA(k, 0))
      c.fillStyle = ray
      for (let i = 0; i <= M; i += 2) {
        const [x, y] = pts[i]
        c.translate(x, y)
        c.fillRect(-d, 0, 2 * d, h * 0.5)
        c.translate(-x, -y)
      }
      c.globalAlpha = 1
    })
    c.globalCompositeOperation = 'source-over'
  },
  // PULSAR — stacked ridgelines of recent spectra (the famous pulsar plot)
  (c, w, h, d, st, bg) => {
    if (!RIDGE.length) return
    const L = Math.min(RIDGE.length, h < 60 * d ? 9 : h < 160 * d ? 15 : 24)
    const top = h * 0.14, gap = (h * 0.8) / L, amp = Math.max(gap * 3.2, h * 0.3)
    const x0 = w * 0.06, x1 = w * 0.94, M = Math.min(120, Math.floor((x1 - x0) / (3 * d)))
    c.lineJoin = 'round'
    for (let k = 0; k < L; k++) {
      const row = RIDGE[RIDGE.length - L + k]
      const base = top + (k + 1) * gap
      const line = new Path2D()
      line.moveTo(0, base); line.lineTo(x0, base)
      for (let i = 0; i <= M; i++) {
        const u = i / M, f = Math.abs(u - 0.5) * 2
        const env = Math.pow(Math.sin(Math.PI * u), 1.5)
        line.lineTo(x0 + u * (x1 - x0), base - rowAt(row, 0.04 + f * 0.7) * amp * env)
      }
      line.lineTo(w, base)
      const fill = new Path2D(line)
      fill.lineTo(w, h); fill.lineTo(0, h); fill.closePath()
      c.fillStyle = bg
      c.fill(fill)
      const front = k === L - 1
      c.strokeStyle = front ? C.trace : hexA(C.scrInk, 0.18 + 0.62 * (k / L))
      c.lineWidth = (front ? 1.8 : 1.2) * d
      if (front) { c.shadowColor = C.trace; c.shadowBlur = 10 * d }
      c.stroke(line)
      c.shadowBlur = 0
    }
  },
  // FALL — scrolling spectrogram, newest on top
  (c, w, h, d, st) => {
    const W = 128, H = 110
    if (!st.off) {
      st.off = document.createElement('canvas')
      st.off.width = W
      st.off.height = H
      st.ox = st.off.getContext('2d')
      st.ox.fillStyle = '#000'
      st.ox.fillRect(0, 0, W, H)
      st.row = st.ox.createImageData(W, 1)
      st.n = 0
    }
    {
      const P = palette(), px = st.row.data
      st.ox.drawImage(st.off, 0, 0, W, H - 1, 0, 1, W, H - 1)
      for (let x = 0; x < W; x++) {
        const v = Math.min(255, Math.floor(Math.pow(lvAt(x / (W - 1)), 1.35) * 255))
        px[x * 4] = P[v * 4]; px[x * 4 + 1] = P[v * 4 + 1]; px[x * 4 + 2] = P[v * 4 + 2]; px[x * 4 + 3] = 255
      }
      st.ox.putImageData(st.row, 0, 0)
    }
    c.imageSmoothingEnabled = true
    c.imageSmoothingQuality = 'high'
    c.drawImage(st.off, 0, 0, w, h)
    // the live spectrum as a bright edge on top
    c.beginPath()
    for (let x = 0; x <= w; x += 3 * d) { const y = (1 - lvAt(x / w)) * h * 0.3; x ? c.lineTo(x, y) : c.moveTo(x, y) }
    c.strokeStyle = hexA(C.scrInk, 0.55); c.lineWidth = d
    c.stroke()
  },
  // ORBIT — radial spectrum around a pulsing core (around the cover on the stage)
  (c, w, h, d, st, bg, opt) => {
    const bass = lvAt(0.05)
    let cx = w / 2, cy = h / 2, R = Math.min(w, h) * 0.24
    let maxLen = Math.min(w, h) * 0.24
    if (opt.ring) {
      cx = opt.ring.x; cy = opt.ring.y; R = opt.ring.r
      // Keep ring and rays inside the stage: shorten the rays first, then the ring
      const room = Math.min(cx, w - cx, cy, h - cy) - 6 * d
      maxLen = Math.max(6 * d, Math.min(R * 0.55, room - R * 1.07))
      if (R * 1.07 + maxLen > room) R = Math.max(10 * d, (room - maxLen) / 1.07)
    }
    const Rb = R * (1 + bass * 0.07)
    st.rot = ((st.rot || 0) + 0.003 + bass * 0.016) % 6.2832
    if (!opt.ring && w > h * 2.2) {
      // on a wide screen the waveform streams out of the ring like wings
      const pts = wavePoints(180)
      c.strokeStyle = hexA(C.trace, 0.55); c.lineWidth = 1.4 * d; c.shadowColor = C.trace; c.shadowBlur = 8 * d
      for (const side of [-1, 1]) {
        c.beginPath()
        const from = cx + side * (Rb + maxLen * 0.4), to = side < 0 ? 0 : w
        for (let i = 0; i <= 90; i++) {
          const u = i / 90, x = from + (to - from) * u
          const y = cy + pts[side < 0 ? i : 90 + i] * h * 0.42 * (1 - u) * (0.4 + u * 2.4 > 1 ? 1 : 0.4 + u * 2.4)
          i ? c.lineTo(x, y) : c.moveTo(x, y)
        }
        c.stroke()
      }
      c.shadowBlur = 0
    }
    const NB = opt.ring ? 144 : 96
    const P = [new Path2D(), new Path2D(), new Path2D()]
    for (let i = 0; i < NB; i++) {
      const a = st.rot + (i / NB) * 6.2832 - 1.5708
      const f = i < NB / 2 ? i / (NB / 2) : (NB - i) / (NB / 2)
      const v = lvAt(0.03 + f * 0.72)
      const len = 1.5 * d + v * maxLen
      const ca = Math.cos(a), sa = Math.sin(a)
      const p = P[v > 0.7 ? 2 : v > 0.42 ? 1 : 0]
      p.moveTo(cx + ca * Rb, cy + sa * Rb)
      p.lineTo(cx + ca * (Rb + len), cy + sa * (Rb + len))
    }
    c.lineCap = 'round'
    c.lineWidth = Math.max(1.4 * d, ((6.2832 * Rb) / NB) * 0.5)
    ;[C.v1, C.v2, C.v3].forEach((k, n) => { c.strokeStyle = k; c.shadowColor = k; c.shadowBlur = 9 * d; c.stroke(P[n]) })
    c.shadowBlur = 0
    c.lineCap = 'butt'
    c.beginPath()
    c.arc(cx, cy, Rb - 3 * d, 0, 6.2832)
    c.strokeStyle = hexA(C.trace, 0.7); c.lineWidth = 1.2 * d
    c.stroke()
    if (!opt.ring) {
      const core = c.createRadialGradient(cx, cy, 0, cx, cy, Rb - 5 * d)
      core.addColorStop(0, hexA(C.trace, 0.35 + bass * 0.5)); core.addColorStop(1, hexA(C.trace, 0))
      c.fillStyle = core
      c.beginPath(); c.arc(cx, cy, Rb - 5 * d, 0, 6.2832); c.fill()
    }
  },
  // PRISM — glowing gradient bars over a glassy reflection
  (c, w, h, d, st) => {
    const NB = Math.max(24, Math.min(72, Math.floor(w / (9 * d))))
    const slot = w / NB, bw = Math.max(2 * d, slot * 0.56), base = Math.round(h * 0.7)
    if (!st.pk || st.pk.length !== NB) st.pk = new Float32Array(NB)
    const grad = c.createLinearGradient(0, 0, w, 0)
    grad.addColorStop(0, C.v1); grad.addColorStop(0.5, C.v2); grad.addColorStop(1, C.v3)
    const up = new Path2D(), down = new Path2D(), caps = new Path2D()
    const rr = (p, x, y, ww, hh, r) => (p.roundRect ? p.roundRect(x, y, ww, hh, r) : p.rect(x, y, ww, hh))
    for (let i = 0; i < NB; i++) {
      const v = lvAt(0.02 + (i / (NB - 1)) * 0.86)
      const bh = Math.max(2 * d, v * base * 0.92)
      st.pk[i] = Math.max(bh, st.pk[i] - 2.4 * d)
      const x = i * slot + (slot - bw) / 2
      rr(up, x, base - bh, bw, bh, [bw / 2, bw / 2, d, d])
      rr(down, x, base + 3 * d, bw, bh * 0.4, [d, d, bw / 2, bw / 2])
      caps.rect(x, base - st.pk[i] - 4 * d, bw, 2 * d)
    }
    c.fillStyle = grad
    c.shadowColor = C.v2; c.shadowBlur = 14 * d
    c.fill(up)
    c.shadowBlur = 0
    c.globalAlpha = 0.2
    c.fill(down)
    c.globalAlpha = 0.9
    c.fillStyle = C.scrInk
    c.fill(caps)
    c.globalAlpha = 1
    c.fillStyle = hexA(C.scrInk, 0.14)
    c.fillRect(0, base + d, w, d)
  },
  // SNOW — snowfall; the drifts follow the spectrum, bass stirs up the wind
  (c, w, h, d, st, bg, opt) => {
    const t = performance.now() / 1000, bass = lvAt(0.05), M = 60
    const deep = opt.stage ? 0.3 : 0.5, size = Math.min(1, Math.max(0.55, h / (90 * d)))
    if (!st.flakes || st.fw !== w || st.fh !== h) {
      st.fw = w
      st.fh = h
      const n = Math.min(160, Math.max(14, Math.round((w * h) / (900 * d * d))))
      st.flakes = Array.from({ length: n }, () => ({ x: Math.random() * w, y: Math.random() * h, z: 0.35 + Math.random() * 0.65, ph: Math.random() * 6 }))
      st.drift = st.drift || new Float32Array(M + 1)
      st.wind = 0
    }
    st.wind = st.wind * 0.93 + (bass - 0.35) * 0.35
    for (let i = 0; i <= M; i++) {
      const to = 0.1 + lvAt(0.03 + (i / M) * 0.75) * deep
      st.drift[i] += (to - st.drift[i]) * (to > st.drift[i] ? 0.35 : 0.06)
    }
    const ground = (x) => h * (1 - driftAt(st.drift, x / w))
    c.strokeStyle = c.fillStyle = '#EAF4FF'
    c.lineWidth = 0.9 * d
    for (const f of st.flakes) {
      f.y += f.z * (1.1 + bass * 1.6) * d * size
      f.x += (Math.sin(t * 1.3 + f.ph) * 0.5 + st.wind * 9 * size) * f.z * d
      if (f.x < 0) f.x += w
      else if (f.x > w) f.x -= w
      if (f.y > ground(f.x)) { f.y = -6 * d; f.x = Math.random() * w }
      const r = f.z * 2.5 * d * size
      c.globalAlpha = 0.35 + f.z * 0.6
      c.beginPath()
      if (f.z > 0.72 && size > 0.7) {
        for (let k = 0; k < 3; k++) {
          const a = t * 0.6 + f.ph + k * 1.0472, x = Math.cos(a) * r * 1.6, y = Math.sin(a) * r * 1.6
          c.moveTo(f.x - x, f.y - y)
          c.lineTo(f.x + x, f.y + y)
        }
        c.stroke()
      } else {
        c.arc(f.x, f.y, r * 0.7, 0, 6.2832)
        c.fill()
      }
    }
    c.globalAlpha = 1
    for (const front of [false, true]) {
      const pts = []
      for (let i = 0; i <= M; i++) pts.push([(i / M) * w, h * (1 - st.drift[front ? i : M - i] * (front ? 0.72 : 1.05))])
      c.beginPath()
      smooth(c, pts)
      c.lineTo(w, h)
      c.lineTo(0, h)
      c.closePath()
      const gr = c.createLinearGradient(0, h * 0.4, 0, h)
      gr.addColorStop(0, front ? '#EAF4FF' : 'rgba(111,168,220,.4)')
      gr.addColorStop(1, front ? 'rgba(127,180,230,.45)' : 'rgba(111,168,220,.1)')
      c.fillStyle = gr
      c.fill()
    }
  },
  // LIGHTS — fairy lights on swaying wires, each bulb lit by its own band
  (c, w, h, d, st, bg, opt) => {
    const t = performance.now() / 1000
    const tall = opt.stage ? Math.min(h, w * 0.5) : h
    const rows = tall < 90 * d ? 1 : 2, spans = Math.max(2, Math.min(5, Math.round(w / (230 * d))))
    const size = Math.min(1, Math.max(0.5, tall / (70 * d))), bulbs = Math.max(8, Math.round(w / (30 * d * size)))
    for (let r = 0; r < rows; r++) {
      const y0 = tall * (rows === 1 ? 0.06 : 0.06 + r * 0.4), sag = tall * (rows === 1 ? 0.4 : 0.26)
      const wire = (u) => {
        const s = u * spans + r * 0.5, f = s - Math.floor(s)
        return y0 + 3.2 * sag * f * (1 - f) + Math.sin(t * 1.4 + u * 7 + r) * 2.5 * d * size
      }
      c.strokeStyle = '#2E6B45'
      c.lineWidth = 1.6 * d * size
      c.beginPath()
      for (let i = 0; i <= 120; i++) { const x = (i / 120) * w; i ? c.lineTo(x, wire(i / 120)) : c.moveTo(x, wire(0)) }
      c.stroke()
      for (let i = 0; i < bulbs; i++) {
        const u = (i + 0.5) / bulbs, x = u * w, y = wire(u)
        const v = Math.max(0, Math.min(1, lvAt(0.02 + u * 0.8) * 1.25 - 0.15))
        const R = (4.2 + v * 2.2) * d * size, by = y + R + 3 * d * size
        const color = BULBS[(i + r * 2) % BULBS.length]
        c.fillStyle = '#3B4A42'
        c.fillRect(x - 1.6 * d * size, y, 3.2 * d * size, 4 * d * size)
        if (v > 0.06) {
          const G = R * (3 + v * 3.4)
          c.globalAlpha = 0.75 * v
          c.drawImage(bulbGlow(color), x - G, by - G, G * 2, G * 2)
        }
        c.globalAlpha = 0.22 + 0.78 * v
        c.fillStyle = color
        c.beginPath()
        c.ellipse(x, by, R * 0.8, R * 1.15, 0, 0, 6.2832)
        c.fill()
        c.globalAlpha = v * 0.9
        c.fillStyle = '#fff'
        c.beginPath()
        c.arc(x - R * 0.2, by - R * 0.2, R * 0.3, 0, 6.2832)
        c.fill()
        c.globalAlpha = 1
      }
    }
  },
]

// Draws a visualizer into any canvas: the display, a mini player, the stage,
// or a gallery thumbnail. On the stage black is see-through (screen blend),
// and most of them sit in the lower band under the cover.
function drawViz(canvas, mode, opt = {}) {
  const g = fit(canvas)
  if (!g) return
  const { c, w, d } = g
  let h = g.h
  c.save()
  c.shadowBlur = 0
  c.globalAlpha = 1
  const bg = opt.stage ? '#000' : C.scr
  c.fillStyle = mode === 3 ? (opt.stage ? 'rgba(0,0,0,.25)' : hexA(C.scr, 0.22)) : bg
  c.fillRect(0, 0, w, h)
  if (opt.stage && !FULL_STAGE.includes(mode)) {
    const y0 = Math.round(h - Math.min(h * 0.44, w * 0.36))
    c.translate(0, y0)
    h -= y0
  }
  DRAW[mode](c, w, h, d, vstate(canvas), bg, opt)
  c.restore()
}

// The lyric line at a moment of the track: lines are { t, text } in order
function lyricAt(L, time) {
  const now = time + 0.2
  let idx = -1
  for (let i = 0; i < L.length; i++) {
    if (L[i].t <= now) idx = i
    else break
  }
  const t0 = idx >= 0 ? L[idx].t : 0, t1 = L[idx + 1] ? L[idx + 1].t : t0 + 6
  // a line is "sung" over most of its slot, not all of it — reads more naturally
  const p = idx < 0 ? 0 : Math.min(1, (now - t0) / Math.max(0.5, (t1 - t0) * 0.85))
  return { idx, p }
}
