// latest.mjs <tag> <owner/repo> <folder> <notes>: writes latest.json for the
// player's updater. A missing file or signature fails the release.
import fs from 'node:fs'
import path from 'node:path'

const [, , tag, repo, dir, notes] = process.argv
const version = tag.replace(/^v/, '')
const entry = (name) => {
  if (!fs.existsSync(path.join(dir, name))) throw new Error(`${name} is missing`)
  const signature = fs.readFileSync(path.join(dir, `${name}.sig`), 'utf8').trim()
  if (!signature) throw new Error(`${name} has no signature`)
  return { signature, url: `https://github.com/${repo}/releases/download/${tag}/${name}` }
}
const mac = entry(`YandexAmp-${version}-macOS-update.tar.gz`)
const latest = {
  version,
  notes: fs.readFileSync(notes, 'utf8').trim(),
  pub_date: new Date().toISOString(),
  platforms: { 'windows-x86_64': entry(`YandexAmp-${version}-Windows-Setup.exe`), 'darwin-aarch64': mac, 'darwin-x86_64': mac },
}
fs.writeFileSync(path.join(dir, 'latest.json'), JSON.stringify(latest, null, 2) + '\n')
