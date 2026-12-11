'use strict'
/* Stream widget for OBS. Shows what the player sends over /events; it has no
   controls and talks to nothing but the player (and the cover's CDN). */

const $ = (s) => document.querySelector(s)
const $$ = (s) => document.querySelectorAll(s)
const root = document.documentElement
const tmh = (sec) => {
  sec = Math.max(0, Math.floor(sec || 0))
  const two = (n) => String(n).padStart(2, '0')
  return two(Math.floor(sec / 60)) + '<i class="cl"></i>' + two(sec % 60)
}

let viz = 0
let wave = null
const QUIET = new Float32Array(64)
function wavePoints(M) {
  const out = new Float32Array(M + 1)
  if (!wave) return out
  for (let i = 0; i <= M; i++) {
    const x = (i / M) * (wave.length - 1), a = Math.floor(x), f = x - a
    out[i] = (wave[a] * (1 - f) + wave[Math.min(wave.length - 1, a + 1)] * f) / 128
  }
  return out
}

// Each look is designed 700 px wide and this tall (the player's settings
// recommend the same); a larger or smaller source scales everything
const HEIGHTS = { display: 280, pill: 80, vinyl: 104, neon: 140 }
let look = 'display'
function resize() {
  const H = HEIGHTS[look], k = Math.max(0.3, Math.min(innerWidth / 700, innerHeight / H)), ov = $('#ov')
  vizScale = k
  ov.style.width = innerWidth / k + 'px'
  // the display fills the source, the strips keep their height
  ov.style.height = (look === 'display' ? innerHeight / k : H) + 'px'
  ov.style.transform = `scale(${k})`
}

function setTitle(el, title) {
  if (el.dataset.t === title) return
  el.dataset.t = title
  el.classList.remove('marquee')
  const sp = document.createElement('span')
  sp.textContent = title
  el.replaceChildren(sp)
  requestAnimationFrame(() => {
    if (el.firstElementChild !== sp || sp.scrollWidth <= el.clientWidth + 2) return
    const part = () => { const p = document.createElement('span'); p.textContent = title; return p }
    sp.replaceChildren(part(), part())
    el.style.setProperty('--mq', Math.max(8, Math.round(title.length * 0.45)) + 's')
    el.classList.add('marquee')
  })
}
function setLabel(s) {
  const el = $('#vinyl-label'), key = s.cover || s.label
  if (el.dataset.k === key) return
  el.dataset.k = key
  el.textContent = s.label || '♪'
  if (!s.cover) return
  const img = new Image()
  img.alt = ''
  img.onload = () => { if (el.dataset.k === key) el.replaceChildren(img) }
  img.src = s.cover
}

// What's inside the looks. Titles are measured, so this only fills the one on show
let track = { title: '', artist: '', cover: '' }
function showTrack() {
  for (const el of $$(`[data-for="${look}"] .ti`)) setTitle(el, track.title || 'YandexAmp')
  for (const el of $$('.art')) el.style.backgroundImage = track.cover ? `url(${JSON.stringify(track.cover)})` : ''
  showLine()
}
// Strips: the line being sung, or the artist when there's none
let lyric = ''
function showLine() {
  for (const el of $$('.ln')) {
    const text = lyric || track.artist
    if (el.textContent !== text) el.textContent = text
    el.classList.toggle('k', !!lyric && !el.classList.contains('plain'))
  }
}
let first = true, swap = 0
function setTrack(s) {
  const changed = track.title !== s.title || track.artist !== s.artist || track.cover !== s.cover
  track = { title: s.title, artist: s.artist, cover: s.cover }
  if (!changed) { if (!swap) showTrack(); return }
  if (look === 'vinyl' && !first) {
    // The record goes into the sleeve, the cover changes, the record comes out
    $('.vin').classList.add('in')
    clearTimeout(swap)
    swap = setTimeout(() => {
      showTrack()
      swap = setTimeout(() => { swap = 0; $('.vin').classList.remove('in') }, 300)
    }, 520)
    return
  }
  first = false
  showTrack()
  const neon = $('.neon')
  neon.classList.remove('flick')
  void neon.offsetWidth
  neon.classList.add('flick')
}

function onState(s) {
  if (HEIGHTS[s.style] && s.style !== look) {
    look = s.style
    $('#ov').dataset.style = look
    clearTimeout(swap)
    swap = 0
    $('.vin').classList.remove('in')
    resize()
  }
  root.dataset.finish = s.finish
  for (const k of ['--trace', '--v2', '--led']) s.vars[k] ? root.style.setProperty(k, s.vars[k]) : root.style.removeProperty(k)
  readColors()
  viz = s.viz
  lines = s.lines
  document.body.classList.toggle('playing', s.play === 'play')
  $('#state').textContent = { play: 'PLAY', pause: 'PAUSE', load: 'LOAD' }[s.play] || 'STOP'
  $('#led-eq').classList.toggle('on', s.eq)
  $('#led-wave').classList.toggle('on', s.wave)
  $('#artist').textContent = s.artist
  $('#np-source').textContent = s.source
  $('#dot').classList.toggle('hidden', !s.artist || !s.source)
  setTrack(s)
  setLabel(s)
  $('#ov').classList.remove('off')
}

let clock = null // the last frame's time, and when it was taken
function onFrame(f) {
  feedLevels(f.l || QUIET)
  wave = f.w || null
  clock = f
  dirty = true
}

// Time and lyrics run by this page's own clock: a frame that came late
// carries the moment it was made, so it's no less exact
let lines = null, lastSec = -1, lastDur = -1, lastProg = '', lastP = ''
function tick() {
  if (!clock) return
  const late = clock.run ? Math.min(5, Math.max(0, (Date.now() - clock.at) / 1000)) : 0
  const t = clock.t + late, d = clock.d, sec = Math.floor(t)
  if (sec !== lastSec || d !== lastDur) {
    lastSec = sec
    lastDur = d
    $('#t-cur').innerHTML = tmh(t)
    for (const el of $$('.clock')) el.innerHTML = tmh(t)
    $('#t-left').innerHTML = '-' + tmh(d - t)
  }
  const prog = d > 0 ? Math.min(1, t / d).toFixed(4) : '0'
  if (prog !== lastProg) root.style.setProperty('--prog', lastProg = prog)

  const K = lines ? lyricAt(lines, t) : null
  const text = K && K.idx >= 0 ? lines[K.idx].text : '', p = text ? K.p.toFixed(3) : '0'
  if (p !== lastP) root.style.setProperty('--p', lastP = p)
  const el = $('#lyric'), span = el.firstElementChild
  if (lyric !== text) {
    lyric = text
    if (!swap) showLine()
    el.classList.toggle('hidden', !text)
    span.textContent = text
  }
  if (text) span.style.setProperty('--p', p)
}

// Frames arrive 30 times a second; draw each one at most once
let dirty = false
function loop() {
  requestAnimationFrame(loop)
  tick()
  if (!dirty) return
  dirty = false
  drawViz($(`[data-for="${look}"] canvas`), viz)
}

if (window.__TAURI__) {
  // The player's floating strip: drag to move, double click to open the player
  const { core, event } = window.__TAURI__
  document.body.classList.add('strip')
  event.listen('strip-state', (e) => onState(e.payload))
  event.listen('strip-frame', (e) => onFrame(e.payload))
  addEventListener('contextmenu', (e) => e.preventDefault())
  addEventListener('dblclick', () => core.invoke('strip_activate'))
  // Dragging starts after a small move: the system's drag swallows the clicks
  let from = null
  addEventListener('mousedown', (e) => { from = e.button === 0 ? e : null })
  addEventListener('mouseup', () => { from = null })
  addEventListener('mousemove', (e) => {
    if (!from || Math.hypot(e.screenX - from.screenX, e.screenY - from.screenY) < 4) return
    from = null
    core.invoke('strip_drag')
  })
} else {
  // OBS. The player was closed or the widget turned off: hide until it's back
  const es = new EventSource('events')
  es.addEventListener('state', (e) => onState(JSON.parse(e.data)))
  es.addEventListener('frame', (e) => onFrame(JSON.parse(e.data)))
  es.onerror = () => $('#ov').classList.add('off')
}

readColors()
resize()
addEventListener('resize', resize)
loop()
