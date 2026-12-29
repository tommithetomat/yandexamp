// Yandex Station as the thing that plays: the player shows what is on the
// speaker and controls it. The same track also runs here, muted and in step
// with the speaker, so visualizers draw the real sound.
// Loaded before app.js: only declarations here, app.js globals are used later.
'use strict'

const SP = {
  id: null, name: '', // the chosen speaker; null — this computer plays
  up: false, // the connection is alive
  track: null, key: '', playing: false, vol: 0, dur: 0,
  at: 0, base: 0, marks: [], // the speaker's clock, see spMark
  holdPlay: 0, holdPos: 0, holdVol: 0, // until then our own command outweighs its reports
  // The player leads the speaker through its own queue, a track at a time
  own: false, want: '', req: null, pend: 0, fails: 0, endTimer: null, list: '',
  synced: false, listing: false, stale: false, // whether the queue shown is what the speaker plays, see spStale
  again: false, settle: 0, sent: 0, lag: 0.4, // how long the speaker takes to start a track
  src: '', retry: 0, timer: null, seekTimer: null, volTimer: null,
}
const spNow = () => performance.now() / 1000

// ---------- what plays, wherever it plays ----------
const curTrack = () => (SP.id ? SP.track : S.queue[S.cur])
const isCur = (t, i) => (SP.id && SP.own ? i === S.cur && String(t.id) === SP.want : SP.id ? SP.synced && !!SP.track && !!SP.track.id && String(t.id) === SP.track.id : i === S.cur)
const curVol = () => (SP.id ? SP.vol : S.vol)
const sourceLabel = () => (!SP.id ? S.source || '' : SP.own && S.source ? `${S.source} · ${SP.name}` : `Колонка «${SP.name}»`)
const playPos = () => (SP.id ? spPos() : audio.currentTime || 0)
const playDur = () => (SP.id ? SP.dur : audio.duration && isFinite(audio.duration) ? audio.duration : S.dur)
const isRunning = () => (SP.id ? SP.playing : playState === 'play' && !audio.paused)
function seekTo(v) {
  if (SP.id) return spSeek(v)
  if (audio.src && isFinite(audio.duration)) audio.currentTime = v
}

// ---------- the speaker's clock ----------
// Reports come late and may be rounded down, never ahead: the furthest of the
// recent ones is the closest to the truth
function spMark(progress) {
  const o = progress - spNow()
  if (SP.marks.length && Math.abs(o - SP.base) > 1.5) {
    if (spNow() < SP.holdPos) return
    SP.marks = []
  }
  SP.marks.push(o)
  if (SP.marks.length > 24) SP.marks.shift()
  SP.base = Math.max(...SP.marks)
}
function spPos() {
  const p = SP.playing && SP.marks.length ? SP.base + spNow() : SP.at
  return Math.max(0, SP.dur ? Math.min(p, SP.dur) : p)
}
function spSetPlaying(on) {
  if (on === SP.playing) return
  spNoEnd()
  SP.at = spPos()
  SP.playing = on
  SP.marks = on ? [SP.at - spNow()] : []
  SP.base = SP.marks[0] || 0
}

// ---------- messages ----------
// `access`: macOS keeps the player out of the home network
function spWhy(why, access) {
  if (!access) return toast(why, 6000)
  toast(why, 20000, { label: 'Открыть настройки', run: () => { holdStrip(); api.app.openNetSettings() } })
}
function onStation(m) {
  if (!SP.id) return
  if (m.kind === 'closed') { spLeave(); return spWhy(m.error, m.access) }
  if (m.kind === 'lost') {
    SP.up = false
    spSetPlaying(false)
    return spState()
  }
  const s = m.state, now = spNow(), t = s.track
  const key = t ? t.id || t.title : '', fresh = !SP.up
  SP.up = true
  if (typeof s.volume === 'number' && now >= SP.holdVol) {
    const v = Math.round(s.volume * 100)
    if (v !== SP.vol) { SP.vol = v; renderVol() }
  }
  if (SP.pend) {
    // Our track is on its way; until then the reports are about the previous one
    // (the same track again: only the one that has just started)
    const mine = t && ((key === SP.want && (!SP.again || t.progress < 5)) || (SP.req && t.req === SP.req))
    if (!mine && now < SP.pend) return
    SP.pend = 0
    if (mine) {
      SP.key = key // may differ from ours: Yandex swaps versions of a track
      SP.fails = 0
      SP.settle = now + 1.5
      const lag = now - SP.sent - t.progress
      if (lag > 0 && lag < 5) SP.lag = (SP.lag + lag) / 2
    }
    else if (++SP.fails < 3) return next() // this one can't be played there
    else { SP.own = false; toast('Колонка не включает треки из очереди') }
  } else if (SP.own && key !== SP.key) {
    if (now < SP.settle) return // a late report about the previous track
    // Our track ran out and the speaker went on by itself — or it was asked for something else
    if (SP.dur && SP.dur - spPos() < 4) return spAdvance()
    SP.own = false
  } else if (SP.own && SP.playing && !s.playing && now >= SP.holdPlay && t.duration && t.duration - t.progress < 1) {
    return spAdvance()
  }
  // The player was restarted or came back while the speaker plays its queue
  if (fresh && !SP.own && t && String(t.req).startsWith('yandexamp-') && String(S.queue[S.cur]?.id) === key) {
    SP.own = true
    SP.want = key
  }
  const changed = key !== SP.key
  if (changed) {
    SP.key = key
    SP.marks = []
    SP.playing = false
    SP.at = t ? t.progress : 0
    SP.holdPlay = SP.holdPos = 0
    SP.track = t && {
      id: t.music ? t.id : '', title: t.title, artist: t.artist, artists: [], album: '',
      coverUri: t.cover, duration: t.duration * 1000,
    }
  }
  SP.dur = t ? t.duration : 0
  if (now >= SP.holdPlay || s.playing === SP.playing) spSetPlaying(s.playing && !!t)
  if (t && SP.playing) spMark(t.progress)
  // Paused: the report may be rounded, our own estimate is finer unless it's far off
  else if (t && now >= SP.holdPos && Math.abs(t.progress - SP.at) > 1.5) SP.at = t.progress
  if (changed || fresh) spShow()
  if (t && !SP.own) spList(t)
  spStale()
  spWatchEnd()
  spState()
  spFollow()
}
function spState() {
  const st = !SP.up || SP.pend ? 'load' : !SP.track ? 'stop' : SP.playing ? 'play' : 'pause'
  if (st !== playState) setState(st)
}
// The speaker names the track; artists, the clip and colours come from Yandex Music
async function spShow() {
  const t = SP.track, key = SP.key
  renderNowPlaying()
  renderQueue()
  syncStrip()
  if (!t) return
  mediaMeta(t)
  if (!t.id) return
  const r = await api.yandex.refreshTracks([t.id])
  if (!SP.id || SP.key !== key || !r.success || !r.data[0]) return
  SP.track = { ...r.data[0], id: t.id, coverUri: r.data[0].coverUri || t.coverUri }
  renderNowPlaying()
}


// ---------- the queue ----------
// The speaker plays something the player didn't start and whose list it doesn't
// tell (the wave by voice, say): the queue here is left from before
function spStale() {
  const on = !!SP.id && !!SP.track && !SP.own && !SP.synced && !SP.listing
  if (on === SP.stale) return
  SP.stale = on
  renderQueue()
}
function spNoEnd() {
  clearTimeout(SP.endTimer)
  SP.endTimer = null
}
// The next track is sent a moment before the end, or the speaker picks its own
function spWatchEnd() {
  if (!SP.own || !SP.playing || SP.endTimer || !SP.dur) return
  const left = SP.dur - spPos(), lead = Math.max(0.2, Math.min(1.5, SP.lag))
  if (left > 3) return
  SP.endTimer = setTimeout(() => {
    SP.endTimer = null
    if (SP.id && SP.own && SP.playing && !SP.pend && SP.dur - spPos() < 2) spAdvance()
  }, Math.max(0, left - lead) * 1000)
}
function spAdvance() {
  const t = S.queue[S.cur]
  if (S.wave && t) api.yandex.waveFeedback('trackFinished', t.id, SP.dur)
  if (S.repeat && t) return playAt(S.cur, false)
  next()
}
// Called by playAt: the track is S.queue[S.cur]
async function spPlay(t) {
  const id = String(t.id)
  spNoEnd()
  SP.again = SP.key === id
  SP.sent = spNow()
  Object.assign(SP, {
    own: true, want: id, req: null, pend: spNow() + 8, list: '', synced: false, listing: false, stale: false,
    track: { ...t, id }, key: id, playing: false, dur: (t.duration || 0) / 1000, at: 0, marks: [], holdPlay: 0, holdPos: 0,
  })
  clearTimeout(SP.seekTimer)
  renderNowPlaying()
  renderQueue()
  revealCurrent()
  spState()
  syncStrip()
  mediaMeta(t)
  spFollow()
  if (S.wave) api.yandex.waveFeedback('trackStarted', t.id)
  rememberPlayed(t)
  extendWave()
  schedulePrefetch()
  const r = await api.station.send('track', id)
  if (SP.want !== id || !SP.pend) return
  if (r.success) { SP.req = r.data; return }
  SP.pend = 0
  SP.own = false
  toast(r.error)
}
// Started by voice or from the phone. The speaker doesn't tell its queue, but
// names the playlist or album, and that one can be loaded
async function spList(t) {
  const { type, id } = t.list || {}
  const list = `${type}|${id}`
  if (list !== SP.list) {
    SP.list = list
    SP.synced = false
    const pl = type === 'Playlist' && /^(\d+):(\d+)$/.exec(id)
    SP.listing = !!pl || (type === 'Album' && /^\d+$/.test(id))
    if (!SP.listing) return
    const r = await (pl ? api.yandex.getPlaylistTracks(pl[1], pl[2]) : api.yandex.getAlbumTracks(id))
    if (!SP.id || SP.own || SP.list !== list) return
    SP.listing = false
    if (!r.success || !r.data.tracks.length) return spStale()
    SP.synced = true
    setQueue(r.data.tracks, r.data.title || 'Плейлист с колонки', false)
  }
  if (!SP.synced) return
  const k = SP.track ? S.queue.findIndex((x) => String(x.id) === SP.track.id) : -1
  if (k < 0 || k === S.cur) return
  S.cur = k
  saveQueue()
  revealCurrent()
}

// ---------- the muted twin ----------
function spDropAudio() {
  SP.src = ''
  audio.playbackRate = 1
  if (!audio.getAttribute('src')) return
  audio.pause()
  audio.removeAttribute('src')
  audio.load()
}
async function spLoad(id) {
  spDropAudio()
  SP.src = id
  SP.retry = spNow() + 15
  const r = await api.yandex.getTrackUrl(id)
  if (SP.id && SP.src === id && r.success) audio.src = r.url
}
function spFollow() {
  const id = SP.up && SP.track ? SP.track.id : ''
  if (!id) return spDropAudio()
  // Failed to load: the clock and lyrics still run, try the sound again later
  const broken = !audio.getAttribute('src') || audio.error
  if (SP.src !== id || (broken && spNow() > SP.retry)) return spLoad(id)
  if (broken || audio.readyState < 1 || audio.seeking) return
  if (!SP.playing) { if (!audio.paused) audio.pause(); return }
  const pos = spPos(), gap = pos - audio.currentTime
  if (pos > audio.duration - 0.3) return
  if (audio.paused || Math.abs(gap) > 0.7) {
    audio.playbackRate = 1
    audio.currentTime = pos
    if (audio.paused) audio.play().catch(() => {})
  } else {
    // Small gaps are closed by speed: nobody hears it, and seeking would make the picture jump
    audio.playbackRate = Math.abs(gap) > 0.03 ? Math.max(0.85, Math.min(1.15, 1 + gap * 0.5)) : 1
  }
}

// ---------- commands ----------
async function spSend(cmd, value = null) {
  const r = await api.station.send(cmd, value)
  if (!r.success && SP.id) toast(r.error)
}
function spToggle() {
  if (!SP.up) return toast('Подключаемся к колонке…')
  if (SP.pend) return
  if (!SP.track) return S.queue.length ? playAt(Math.max(0, S.cur), false) : toast('Колонка молчит — выберите трек')
  spSend(SP.playing ? 'stop' : 'play')
  spSetPlaying(!SP.playing)
  SP.holdPlay = spNow() + 1.5
  spState()
  spFollow()
}
function spSeek(v) {
  if (!SP.track || !SP.dur || SP.pend) return
  spNoEnd()
  SP.at = v
  SP.marks = SP.playing ? [v - spNow()] : []
  SP.base = v - spNow()
  SP.holdPos = spNow() + 2
  clearTimeout(SP.seekTimer)
  SP.seekTimer = setTimeout(() => { if (SP.id) spSend('seek', v) }, 200)
}
function spSetVol(v) {
  SP.vol = Math.max(0, Math.min(100, Math.round(v)))
  SP.holdVol = spNow() + 1.5
  renderVol()
  if (SP.volTimer) return
  SP.volTimer = setTimeout(() => {
    SP.volTimer = null
    if (SP.id) spSend('volume', SP.vol / 100)
  }, 120)
}

// ---------- choosing ----------
async function pickSpeaker(btn) {
  const menu = $('#menu')
  if (!menu.classList.contains('hidden') && menu._anchor === btn) return closeMenu()
  // The search takes seconds, so last time's speakers are shown at once and
  // the list corrects itself while it's open
  const known = store.get('speakers', [])
  const fresh = known.length && spNow() - spListed < 60 && !known.some((s) => s.why)
  spMenu(btn, known, !known.length)
  if (fresh) return
  const r = await spSearch()
  const open = !menu.classList.contains('hidden') && menu._anchor === btn
  if (!r.success) {
    if (!known.length) { if (open) closeMenu(); fail(r.error) }
    return
  }
  if (!open) return
  if (JSON.stringify(r.data) !== JSON.stringify(known)) { closeMenu(); spMenu(btn, r.data) }
  if (!r.data.length && !SP.id) toast('Не нашли колонок ни в аккаунте, ни в домашней сети')
}
let spListed = -Infinity, spSearching = null
function spSearch() {
  spSearching ||= api.station.list().then((r) => {
    if (r.success) { store.set('speakers', r.data); spListed = spNow() }
    return r
  }).finally(() => { spSearching = null })
  return spSearching
}
function spMenu(btn, list, busy = false) {
  if (SP.id && !list.some((s) => s.id === SP.id)) list = [{ id: SP.id, name: SP.name }, ...list]
  openPicker(btn, [{ id: 'pc', label: 'Этот компьютер' }, ...list.map((s) => ({ id: s.id, label: s.name, off: s.why })),
    ...(busy ? [{ id: '', label: 'Ищем колонки…', busy }] : [])],
    SP.id || 'pc', (id) => {
      if (id === 'pc') return spLeave()
      const s = list.find((x) => x.id === id)
      if (s && s.why) spWhy(s.why, s.access)
      else spUse(s)
    })
}
function spMode() {
  const on = !!SP.id, b = $('#btn-out')
  document.body.classList.toggle('speaker', on)
  b.setAttribute('aria-pressed', String(on))
  b.title = on ? `Играет: ${SP.name}` : 'Где играть: компьютер или колонка'
  // These shape this computer's sound only
  for (const el of $$('.eq, .bal')) el.inert = on
  applyVol()
  applyEq()
  applyBal()
  renderVol()
  renderNowPlaying()
  renderQueue()
  syncStrip()
}
async function spUse(sp) {
  if (!sp || sp.id === SP.id) return
  playSeq++ // a track still being resolved must not start here
  clearTimeout(stallTimer)
  spDropAudio()
  Object.assign(SP, {
    id: sp.id, name: sp.name, up: false, track: null, key: '', playing: false,
    dur: 0, at: 0, marks: [], holdPlay: 0, holdPos: 0, holdVol: 0, retry: 0,
    own: false, want: '', req: null, pend: 0, fails: 0, list: '', synced: false, listing: false, stale: false,
  })
  spNoEnd()
  clearInterval(SP.timer)
  SP.timer = setInterval(spFollow, 400)
  ensureAudio()
  AC.resume()
  spMode()
  spState()
  const r = await api.station.start(sp.id)
  if (!r.success && SP.id === sp.id) { spLeave(); toast(r.error) }
}
function spLeave() {
  if (!SP.id) return
  api.station.stop()
  clearInterval(SP.timer)
  clearTimeout(SP.seekTimer)
  spDropAudio()
  SP.id = SP.track = null
  SP.playing = SP.up = SP.own = SP.synced = SP.listing = SP.stale = false
  SP.pend = 0
  SP.want = ''
  spNoEnd()
  spMode()
  setState('stop')
  const t = S.queue[S.cur]
  S.dur = t ? (t.duration || 0) / 1000 : 0
  if (t) mediaMeta(t)
}
