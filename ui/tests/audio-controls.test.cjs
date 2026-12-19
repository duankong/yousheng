const assert = require('node:assert/strict')
const { readFileSync } = require('node:fs')
const { join } = require('node:path')
const { setImmediate } = require('node:timers/promises')
const { test } = require('node:test')
const { ModuleKind, ScriptTarget, transpileModule } = require('typescript')
const vue = require('vue')

const source = readFileSync(join(__dirname, '../src/features/useAudioControls.ts'), 'utf8')
const compiled = transpileModule(source, {
  compilerOptions: { module: ModuleKind.CommonJS, target: ScriptTarget.ES2022 },
}).outputText

function audioControls(shortcutError, onWriteFailure) {
  const calls = []
  let timer
  const preferences = vue.ref({ shortcutError, peers: {}, audio: {
    inputGain: 100, muted: false, outputGain: 100, outputMuted: false, outputDevice: '',
  } })
  const exports = {}
  const ipc = {
    invoke(command, args) {
      const deferred = Promise.withResolvers()
      calls.push({ command, args, ...deferred })
      return deferred.promise
    },
  }
  const load = new Function('require', 'exports', 'setTimeout', 'clearTimeout', compiled)
  load(name => {
    if (name === '@tauri-apps/api/core') return ipc
    return require(name)
  }, exports, callback => { timer = callback; return 1 }, () => { timer = undefined })
  return { controls: exports.useAudioControls(preferences, onWriteFailure), preferences, calls, tick: () => timer() }
}

test('each write failure is reported and the latest unresolved key takes precedence', async () => {
  const messages = []
  const { controls, calls } = audioControls(undefined, message => messages.push(message))
  async function fail(key, value, reason) {
    controls.change(key, value)
    const saved = controls.flush()
    await setImmediate()
    calls.at(-1).reject(reason)
    assert.equal(await saved, false)
    assert.equal(controls.writeError, '声音设置未应用：' + reason)
  }
  await fail('outputDevice', 'headset', 'device failed')
  await fail('muted', true, 'mute failed')
  await fail('muted', true, 'mute failed')
  await fail('outputDevice', 'headset', 'device retry failed')
  assert.deepEqual(messages, [
    '声音设置未应用：device failed', '声音设置未应用：mute failed',
    '声音设置未应用：mute failed', '声音设置未应用：device retry failed',
  ])
  controls.change('outputDevice', 'headset')
  const retry = controls.flush()
  await setImmediate()
  calls.at(-1).resolve()
  assert.equal(await retry, false)
  assert.equal(controls.writeError, '声音设置未应用：mute failed')
  assert.equal(controls.effective.muted, false)
  assert.equal(await controls.flush(), true)
})

test('closing flushes a drag and waits for coalesced retries and newly added writes', async () => {
  const { controls, calls } = audioControls()
  controls.change('outputGain', 110, true)
  assert.equal(controls.hasPendingWrites(), true)
  const closing = controls.flushForClose()
  await setImmediate()
  assert.equal(calls[0].args.audio.outputGain, 110)
  controls.change('outputGain', 120, true)
  const saved = controls.savePeer('one', { volume: 110, muted: false })
  calls[0].reject('superseded audio')
  await setImmediate()
  assert.equal(calls[2].args.audio.outputGain, 120)
  controls.savePeer('one', { volume: 115, muted: true })
  calls[1].reject('superseded peer')
  calls[2].resolve()
  await setImmediate()
  assert.deepEqual(calls[3].args, { id: 'one', volume: 115, muted: true })
  controls.change('inputGain', 130, true)
  calls[3].resolve()
  await saved
  await setImmediate()
  assert.equal(calls[4].args.audio.inputGain, 130)
  assert.equal(controls.hasPendingWrites(), true)
  calls[4].resolve()
  assert.equal(await closing, true)
  assert.equal(controls.hasPendingWrites(), false)
})

test('closing catches a late peer failure even when it settles before a slower peer', async () => {
  const { controls, calls } = audioControls()
  const slow = controls.savePeer('slow', { volume: 120, muted: false })
  const closing = controls.flushForClose()
  let done = false
  closing.then(() => { done = true })
  await setImmediate()
  const fast = controls.savePeer('fast', { volume: 50, muted: true })
  await setImmediate()
  calls[1].reject(new Error('peer failed'))
  await assert.rejects(fast, /peer failed/)
  await setImmediate()
  assert.equal(done, false)
  calls[0].resolve()
  await slow
  assert.equal(await closing, false)
  assert.equal(controls.hasPendingWrites(), false)
  assert.equal(await controls.flushForClose(), true)
})

test('a failed drag blocks only this close and an old error cannot block a new save', async () => {
  const { controls, calls } = audioControls()
  controls.change('inputGain', 110, true)
  const closing = controls.flushForClose()
  await setImmediate()
  calls[0].reject('gain failed')
  assert.equal(await closing, false)
  assert.equal(controls.effective.inputGain, 100)
  assert.equal(await controls.flushForClose(), true)
  controls.change('muted', true)
  const retry = controls.flushForClose()
  await setImmediate()
  calls[1].resolve()
  assert.equal(await retry, true)
  assert.match(controls.writeError, /gain failed/)
})

test('undoing a pending mute stays busy until the last write settles', async () => {
  const { controls, calls } = audioControls()
  controls.change('muted', true)
  await setImmediate()
  assert.equal(controls.current.muted, false)
  assert.equal(controls.audioPending('muted'), true)
  controls.change('muted', false)
  const saved = controls.flush()
  assert.equal(controls.effective.muted, false)
  assert.equal(controls.audioPending('muted'), true)
  calls[0].resolve()
  await setImmediate()
  assert.equal(controls.current.muted, true)
  assert.equal(calls[1].args.audio.muted, false)
  assert.equal(controls.audioPending('muted'), true)
  calls[1].reject(new Error('unmute failed'))
  assert.equal(await saved, false)
  assert.equal(controls.audioPending('muted'), false)
  assert.equal(controls.effective.muted, true)
})

test('peer saves coalesce per member while the confirmed status follows acknowledgements', async () => {
  const { controls, preferences, calls } = audioControls()
  const first = controls.savePeer('one', { volume: 101, muted: false })
  await setImmediate()
  controls.savePeer('one', { volume: 102, muted: false })
  const last = controls.savePeer('one', { volume: 103, muted: true })
  const other = controls.savePeer('two', { volume: 80, muted: true })
  await setImmediate()
  assert.equal(calls.length, 2)
  assert.equal(controls.peerSaving('one'), true)
  assert.deepEqual(controls.peerSettings('one'), { volume: 103, muted: true })
  assert.deepEqual(preferences.value.peers, {})
  calls[1].resolve()
  await other
  assert.equal(controls.peerSaving('two'), false)
  assert.equal(preferences.value.peers.two.muted, true)
  calls[0].resolve()
  await setImmediate()
  assert.deepEqual(preferences.value.peers.one, { volume: 101, muted: false })
  assert.deepEqual(calls[2].args, { id: 'one', volume: 103, muted: true })
  calls[2].resolve()
  await Promise.all([first, last])
  assert.equal(controls.peerSaving('one'), false)
  assert.deepEqual(preferences.value.peers.one, { volume: 103, muted: true })
})

test('a failed peer save retries newer edits and rolls back only a final failure', async () => {
  const { controls, calls } = audioControls()
  const saved = controls.savePeer('one', { volume: 110, muted: false })
  await setImmediate()
  controls.savePeer('one', { volume: 112, muted: true })
  calls[0].reject(new Error('superseded'))
  await setImmediate()
  assert.deepEqual(calls[1].args, { id: 'one', volume: 112, muted: true })
  calls[1].resolve()
  await saved
  const retry = controls.savePeer('one', { volume: 115, muted: false })
  await setImmediate()
  calls[2].reject(new Error('last write failed'))
  await assert.rejects(retry, /last write failed/)
  assert.deepEqual(controls.peerSettings('one'), { volume: 112, muted: true })
  assert.equal(controls.peerSaving('one'), false)
})

test('ordinary audio saves preserve the shortcut error returned by the backend', async () => {
  const { controls, preferences, calls } = audioControls('shortcut unavailable')
  controls.change('inputGain', 115)
  const saved = controls.flush()
  await setImmediate()
  calls[0].resolve('shortcut unavailable')
  assert.equal(await saved, true)
  assert.equal(controls.current.inputGain, 115)
  assert.equal(preferences.value.shortcutError, 'shortcut unavailable')
  assert.equal(controls.shortcutError, 'shortcut unavailable')

  controls.change('shortcut', 'F9')
  const replaced = controls.flush()
  await setImmediate()
  calls[1].resolve(null)
  assert.equal(await replaced, true)
  assert.equal(controls.shortcutError, '')
})

test('a failed device and mode change keeps the last confirmed PTT settings for queued writes', async () => {
  const { controls, preferences, calls } = audioControls('F8 unavailable')
  Object.assign(preferences.value.audio, { mode: 'ptt', inputDevice: 'A', shortcut: 'F8' })
  controls.change('inputDevice', 'B')
  controls.change('mode', 'open')
  const saved = controls.flush()
  await setImmediate()
  assert.equal(calls[0].args.audio.mode, 'open')
  assert.equal(calls[0].args.audio.inputDevice, 'B')
  controls.change('inputGain', 120)
  calls[0].reject('disk full')
  await setImmediate()
  assert.equal(calls[1].args.audio.inputDevice, 'A')
  assert.equal(calls[1].args.audio.mode, 'ptt')
  assert.equal(calls[1].args.audio.shortcut, 'F8')
  calls[1].resolve('F8 unavailable')
  assert.equal(await saved, false)
  assert.equal(controls.shortcutError, 'F8 unavailable')
  assert.match(controls.writeError, /disk full/)
  assert.equal(controls.current.inputGain, 120)
  assert.deepEqual(controls.current, controls.effective)
})

test('closing the settings orders microphone stop after a delayed start', async () => {
  const { controls, calls } = audioControls()
  controls.monitorMicrophone(true)
  await setImmediate()
  controls.monitorMicrophone(false)
  await setImmediate()
  assert.deepEqual(calls.map(({ command, args }) => [command, args]), [
    ['monitor_microphone', { active: true }],
  ])
  calls[0].resolve()
  await setImmediate()
  assert.equal(controls.monitoring, false)
  assert.deepEqual(calls[1].args, { active: false })
  calls[1].resolve()
  await setImmediate()
  assert.equal(controls.monitoring, false)
})

test('reopening the settings waits for the prior stop and ignores that page’s failure', async () => {
  const { controls, calls } = audioControls()
  controls.monitorMicrophone(true)
  await setImmediate()
  calls[0].resolve()
  await setImmediate()
  assert.equal(controls.monitoring, true)
  controls.monitorMicrophone(false)
  await setImmediate()
  controls.monitorMicrophone(true)
  await setImmediate()
  assert.equal(calls.length, 2)
  assert.deepEqual(calls[1].args, { active: false })
  calls[1].reject(new Error('stale stop error'))
  await setImmediate()
  assert.equal(controls.monitorError, '')
  assert.deepEqual(calls[2].args, { active: true })
  calls[2].resolve()
  await setImmediate()
  assert.equal(controls.monitoring, true)
})

test('a successful final gain clears the failed intermediate gain and plays one preview', async () => {
  const { controls, calls, tick } = audioControls()
  controls.change('outputGain', 110, true)
  assert.equal(calls.length, 0)
  tick()
  await setImmediate()
  controls.change('outputGain', 120, true)
  const preview = controls.finishGain('outputGain')
  const flushed = controls.flush()
  calls[0].reject(new Error('temporary write failure'))
  await setImmediate()
  assert.equal(calls[1].args.audio.outputGain, 120)
  calls[1].resolve()
  assert.equal(await flushed, true)
  assert.equal(controls.current.outputGain, 120)
  assert.equal(controls.error, '')
  assert.deepEqual(calls.slice(2).map(({ command, args }) => [command, args]), [
    ['preview_speaker_volume', { gain: 120 }],
  ])
  calls[2].resolve()
  await preview
})

test('a later microphone drag cannot defer the speaker gain past its explicit flush', async () => {
  const { controls, calls, tick } = audioControls()
  controls.change('outputGain', 110, true)
  tick()
  await setImmediate()
  controls.change('outputGain', 120, true)
  const preview = controls.finishGain('outputGain')
  const flushed = controls.flush()
  controls.change('inputGain', 115, true)
  calls[0].resolve()
  await setImmediate()
  assert.equal(calls[1]?.args.audio.outputGain, 120)
  assert.equal(calls[1].args.audio.inputGain, 115)
  calls[1].resolve()
  assert.equal(await flushed, true)
  await setImmediate()
  assert.deepEqual(calls.slice(2).map(({ command, args }) => [command, args]), [
    ['preview_speaker_volume', { gain: 120 }],
  ])
  calls[2].resolve()
  await preview
})

test('a successful speaker gain previews even when a coalesced microphone edit failed', async () => {
  const { controls, calls, tick } = audioControls()
  controls.change('inputGain', 115, true)
  controls.change('outputGain', 110, true)
  tick()
  await setImmediate()
  assert.equal(calls[0].args.audio.inputGain, 115)
  assert.equal(calls[0].args.audio.outputGain, 110)
  controls.change('outputGain', 120, true)
  const preview = controls.finishGain('outputGain')
  const flushed = controls.flush()
  calls[0].reject(new Error('microphone settings failed'))
  await setImmediate()
  assert.equal(calls[1].args.audio.inputGain, 100)
  calls[1].resolve()
  assert.equal(await flushed, false)
  assert.equal(controls.current.outputGain, 120)
  assert.match(controls.error, /microphone settings failed/)
  assert.deepEqual(calls.slice(2).map(({ command, args }) => [command, args]), [
    ['preview_speaker_volume', { gain: 120 }],
  ])
  calls[2].reject(new Error('speaker preview failed'))
  await preview
  assert.match(controls.error, /microphone settings failed/)
})

test('a failed final gain rolls back and allows a later flush with no work', async () => {
  const { controls, calls } = audioControls()
  controls.change('outputGain', 120, true)
  const preview = controls.finishGain('outputGain')
  const flushed = controls.flush()
  await setImmediate()
  calls[0].reject(new Error('write failed'))
  assert.equal(await flushed, false)
  await preview
  assert.equal(controls.effective.outputGain, 100)
  assert.match(controls.error, /write failed/)
  assert.equal(await controls.flush(), true)
  assert.equal(calls.length, 1)
})

test('an unrelated change does not clear an unresolved microphone error', async () => {
  const { controls, calls } = audioControls()
  controls.change('inputGain', 115)
  const failed = controls.flush()
  await setImmediate()
  calls[0].reject(new Error('microphone settings failed'))
  assert.equal(await failed, false)
  controls.change('outputDevice', 'speakers')
  const changed = controls.flush()
  assert.match(controls.error, /microphone settings failed/)
  await setImmediate()
  calls[1].resolve()
  assert.equal(await changed, false)
  assert.match(controls.error, /microphone settings failed/)
  controls.change('inputGain', 115)
  const recovered = controls.flush()
  await setImmediate()
  calls[2].resolve()
  assert.equal(await recovered, true)
  assert.equal(controls.error, '')
})

test('a gain preview does not use the old device after the intended switch fails', async () => {
  const { controls, calls } = audioControls()
  controls.change('outputDevice', 'headset')
  await setImmediate()
  controls.change('outputGain', 120, true)
  const preview = controls.finishGain('outputGain')
  calls[0].reject(new Error('device switch failed'))
  await setImmediate()
  calls[1].resolve()
  await setImmediate()
  assert.equal(controls.current.outputGain, 120)
  assert.equal(controls.current.outputDevice, '')
  assert.equal(calls.length, 2)
  await preview
})

test('a newer drag supersedes a gain waiting to preview', async () => {
  const { controls, calls } = audioControls()
  controls.change('outputGain', 110, true)
  const first = controls.finishGain('outputGain')
  await setImmediate()
  controls.change('outputGain', 120, true)
  const second = controls.finishGain('outputGain')
  calls[0].resolve()
  await setImmediate()
  calls[1].resolve()
  await first
  assert.deepEqual(calls.slice(2).map(({ command, args }) => [command, args]), [
    ['preview_speaker_volume', { gain: 120 }],
  ])
  calls[2].resolve()
  await second
})

for (const [name, gain, mute] of [['zero gain', 0, false], ['muted output', 120, true]]) {
  test(`${name} suppresses the preview`, async () => {
    const { controls, calls } = audioControls()
    controls.change('outputGain', gain, true)
    if (mute) controls.change('outputMuted', true)
    const preview = controls.finishGain('outputGain')
    await setImmediate()
    calls[0].resolve()
    await preview
    assert.equal(calls.length, 1)
  })
}

test('switching output invalidates a late failure from an older preview', async () => {
  const { controls, calls } = audioControls()
  controls.change('outputGain', 120, true)
  const preview = controls.finishGain('outputGain')
  await setImmediate()
  calls[0].resolve()
  await setImmediate()
  assert.equal(calls[1].command, 'preview_speaker_volume')
  controls.change('outputDevice', 'headset')
  const switched = controls.flush()
  await setImmediate()
  calls[2].resolve()
  await switched
  calls[1].reject(new Error('preview failed'))
  await preview
  assert.equal(controls.error, '')
})

test('a manual retry clears the automatic preview failure without duplicating playback', async () => {
  const { controls, calls } = audioControls()
  controls.change('outputGain', 120, true)
  const automatic = controls.finishGain('outputGain')
  await setImmediate()
  calls[0].resolve()
  await setImmediate()
  calls[1].reject(new Error('temporary preview failure'))
  await automatic
  assert.match(controls.error, /temporary preview failure/)
  const retry = controls.previewSpeaker()
  await controls.previewSpeaker()
  assert.equal(controls.canPreviewSpeaker, false)
  assert.equal(calls.length, 3)
  assert.deepEqual(calls[2].args, { gain: 120 })
  calls[2].resolve()
  await retry
  assert.equal(controls.error, '')
  assert.equal(controls.canPreviewSpeaker, true)
})

test('closing the preview ignores a late failure and leaves a new preview in progress', async () => {
  const { controls, calls } = audioControls()
  const first = controls.previewSpeaker()
  controls.resetSpeakerPreview()
  const latest = controls.previewSpeaker()
  calls[0].reject(new Error('previous page'))
  await first
  assert.equal(controls.speakerError, '')
  assert.equal(controls.canPreviewSpeaker, false)
  calls[1].reject(new Error('current page'))
  await latest
  assert.match(controls.speakerError, /current page/)
  controls.change('outputMuted', true)
  await setImmediate()
  controls.change('outputMuted', false)
  assert.equal(controls.canPreviewSpeaker, false)
  assert.equal(controls.speakerError, '')
  calls[2].resolve()
  await setImmediate()
  calls[3].resolve()
  await controls.flush()
  assert.equal(controls.canPreviewSpeaker, true)
})
