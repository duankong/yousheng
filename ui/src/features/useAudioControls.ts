import { computed, reactive, ref, shallowRef, type Ref } from 'vue'
import { invoke } from '@tauri-apps/api/core'
import type { AudioSettings, PeerSettings, Preferences } from '../model'

export const audioGainLimits = { inputGain: 200, outputGain: 150 } as const
type AudioGain = keyof typeof audioGainLimits
const defaultPeer: PeerSettings = { volume: 100, muted: false }

export function useAudioControls(
  preferences: Ref<Preferences | undefined>,
  onWriteFailure?: (message: string) => void,
) {
  const current = computed(() => preferences.value?.audio)
  const pending = shallowRef<Partial<AudioSettings>>()
  const applying = shallowRef<Partial<AudioSettings>>()
  const effective = computed(() => {
    const audio = current.value
    if (audio) return { ...audio, ...applying.value, ...pending.value }
  })
  const writeErrors = reactive(new Map<keyof AudioSettings, { message: string; pairedDevices: boolean }>())
  const writeError = computed(() => [...writeErrors.values()].at(-1)?.message ?? '')
  const speakerError = ref('')
  const previewing = ref(false)
  const canPreviewSpeaker = computed(() => {
    const audio = current.value
    return !!audio && !previewing.value && !audio.outputMuted && audio.outputGain > 0 &&
      !audioPending('outputGain') && !audioPending('outputDevice') && !audioPending('outputMuted')
  })
  const error = computed(() => writeError.value || speakerError.value)
  const shortcutError = computed(() => preferences.value?.shortcutError ?? '')
  const monitoring = ref(false)
  const monitorError = ref('')
  const peerChanges = reactive(new Map<string, { settings: PeerSettings; saved: Promise<void> }>())
  const closeFailures = new Set<string>()
  let closing: Promise<boolean> | undefined
  let timer: ReturnType<typeof setTimeout> | undefined
  let writing: Promise<boolean> | undefined
  let monitorQueue = Promise.resolve()
  let monitorRevision = 0
  let flushRequested = false
  let speakerGainBefore: number | undefined
  let speakerRevision = 0

  async function drain() {
    try {
      while (!timer && pending.value) {
        const patch = pending.value
        const keys = Object.keys(patch) as (keyof AudioSettings)[]
        pending.value = undefined
        applying.value = patch
        try {
          const prefs = preferences.value
          if (!prefs) throw new Error('个人设置尚未就绪')
          const audio = { ...prefs.audio, ...patch }
          const shortcutProblem = await invoke<string | null>('set_audio', { audio })
          if (preferences.value) {
            preferences.value.audio = { ...preferences.value.audio, ...patch }
            preferences.value.shortcutError = shortcutProblem
          }
          // A successful device switch also validates the restored half of a failed pair.
          if (patch.inputDevice !== undefined || patch.outputDevice !== undefined) {
            for (const key of ['inputDevice', 'outputDevice'] as const) {
              if (patch[key] === undefined && writeErrors.get(key)?.pairedDevices) keys.push(key)
            }
          }
          for (const key of keys) {
            writeErrors.delete(key)
            closeFailures.delete(key)
          }
        } catch (reason) {
          const message = '声音设置未应用：' + String(reason)
          const pairedDevices = patch.inputDevice !== undefined && patch.outputDevice !== undefined
          for (const key of keys) {
            writeErrors.delete(key)
            writeErrors.set(key, { message, pairedDevices })
            if (closing) closeFailures.add(key)
          }
          onWriteFailure?.(message)
        } finally { applying.value = undefined }
      }
      return writeErrors.size === 0
    } finally {
      writing = undefined
      flushRequested = false
    }
  }

  function savePending(immediate: boolean): Promise<boolean> {
    clearTimeout(timer)
    timer = undefined
    if (!writing && !pending.value) return Promise.resolve(true)
    flushRequested ||= immediate
    return writing ??= Promise.resolve().then(drain)
  }

  function flush() {
    return savePending(true)
  }

  function hasPendingWrites() {
    return !!writing || !!pending.value || peerChanges.size > 0
  }

  async function waitForWrites() {
    try {
      do {
        const peers = Array.from(peerChanges.values(), change => change.saved)
        await Promise.allSettled([flush(), ...peers])
      } while (hasPendingWrites())
      return closeFailures.size === 0
    } finally {
      closeFailures.clear()
      closing = undefined
    }
  }

  function flushForClose() {
    return closing ??= waitForWrites()
  }

  function audioPending(key: keyof AudioSettings) {
    return applying.value?.[key] !== undefined || pending.value?.[key] !== undefined
  }

  function monitorMicrophone(active: boolean) {
    const revision = ++monitorRevision
    monitoring.value = false
    monitorError.value = ''
    monitorQueue = monitorQueue.then(async () => {
      if (revision !== monitorRevision) return
      try {
        await invoke('monitor_microphone', { active })
        if (revision === monitorRevision) monitoring.value = active
      } catch (reason) {
        if (active && revision === monitorRevision) monitorError.value = String(reason)
      }
    })
  }

  function change<K extends keyof AudioSettings>(key: K, value: AudioSettings[K], dragging = false) {
    const audio = effective.value
    if (!audio || audio[key] === value) return
    if (key === 'outputGain' || key === 'outputMuted' || key === 'outputDevice') {
      if (key === 'outputGain') speakerGainBefore ??= audio.outputGain
      resetSpeakerPreview()
    }
    pending.value = { ...pending.value, [key]: value }
    // A sustained drag previews periodically. Pointer release and navigation flush immediately.
    if (!dragging) void flush()
    else if (!timer && !flushRequested) timer = setTimeout(() => { void savePending(false) }, 120)
  }

  async function finishGain(key: AudioGain) {
    if (key === 'inputGain') {
      await flush()
      return
    }
    const before = speakerGainBefore
    speakerGainBefore = undefined
    const revision = speakerRevision
    const audio = effective.value
    await flush()
    if (!audio || before === undefined || audio.outputGain === before ||
        audio.outputMuted || revision !== speakerRevision || writeErrors.has(key) ||
        current.value?.outputGain !== audio.outputGain || current.value.outputDevice !== audio.outputDevice) return
    await previewSpeaker()
  }

  function resetSpeakerPreview() {
    ++speakerRevision
    previewing.value = false
    speakerError.value = ''
  }

  async function previewSpeaker() {
    const audio = current.value
    if (!audio || !canPreviewSpeaker.value) return
    const revision = ++speakerRevision
    previewing.value = true
    speakerError.value = ''
    try {
      await invoke('preview_speaker_volume', { gain: audio.outputGain })
    } catch (reason) {
      if (revision === speakerRevision) speakerError.value = '扬声器试听失败：' + String(reason)
    } finally {
      if (revision === speakerRevision) previewing.value = false
    }
  }

  function peerSettings(id: string) {
    return peerChanges.get(id)?.settings ?? preferences.value?.peers[id] ?? defaultPeer
  }

  function peerSaving(id: string) {
    return peerChanges.has(id)
  }

  async function drainPeer(id: string) {
    const change = peerChanges.get(id)
    if (!change) return
    try {
      while (true) {
        const settings = change.settings
        try {
          await invoke('set_peer', { id, ...settings })
        } catch (reason) {
          if (change.settings !== settings) continue
          if (closing) closeFailures.add(`peer:${id}`)
          throw reason
        }
        closeFailures.delete(`peer:${id}`)
        if (preferences.value) preferences.value.peers[id] = settings
        if (change.settings.volume === settings.volume && change.settings.muted === settings.muted) return
      }
    } finally { peerChanges.delete(id) }
  }

  function savePeer(id: string, settings: PeerSettings) {
    if (!preferences.value) return Promise.resolve()
    const change = peerChanges.get(id)
    if (change) {
      change.settings = { ...settings }
      return change.saved
    }
    const saved = Promise.resolve().then(() => drainPeer(id))
    peerChanges.set(id, { settings: { ...settings }, saved })
    return saved
  }

  return reactive({
    current, effective, error, shortcutError, monitoring, monitorError, monitorMicrophone,
    change, flush, flushForClose, hasPendingWrites, finishGain, audioPending, peerSettings, peerSaving, savePeer,
    writeError, speakerError, canPreviewSpeaker, previewSpeaker, resetSpeakerPreview,
  })
}

export type AudioControls = ReturnType<typeof useAudioControls>
