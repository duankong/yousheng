<script setup lang="ts">
import { computed, onBeforeUnmount, ref, watch } from 'vue'
import { invoke } from '@tauri-apps/api/core'
import { AudioWaveform, ChevronsUpDown, Mic, Play, Volume2 } from 'lucide-vue-next'
import { modes, type Devices } from '../model'
import { audioGainLimits, type AudioControls } from './useAudioControls'

const props = defineProps<{ controls: AudioControls; level: number; speaking: boolean; connected: boolean; visible: boolean; previewError: string; callDeviceError: string; callInputActive?: boolean }>()
const draft = computed(() => props.controls.effective)
const shortcutEdit = ref<string | null>(null)
const devices = ref<Devices>()
const deviceError = ref('')
const loadingDevices = computed(() => !devices.value && !deviceError.value)
const gains = [
  { key: 'inputGain', id: 'audio-input-gain', label: '麦克风', icon: Mic },
  { key: 'outputGain', id: 'audio-output-gain', label: '扬声器', icon: Volume2 },
] as const
const deviceFields = [
  { key: 'inputDevice', list: 'inputs', label: '输入设备', icon: Mic },
  { key: 'outputDevice', list: 'outputs', label: '输出设备', icon: Volume2 },
] as const
type DeviceKey = typeof deviceFields[number]['key']
const devicePair = ref<Partial<Record<DeviceKey, string>>>()
const switchingDevices = computed(() => props.controls.audioPending('inputDevice') || props.controls.audioPending('outputDevice'))
const stagedInput = computed(() => devicePair.value?.inputDevice !== undefined)
const stagedOutput = computed(() => devicePair.value?.outputDevice !== undefined)
function deviceOptions(endpoints: Devices['inputs']) {
  const options = [{ id: '', name: '系统默认设备' }]
  const originalNames = new Set(endpoints.map(item => item.name))
  const seen = new Map([[options[0].name, 1]])
  const sorted = [...endpoints].sort((a, b) => a.name.localeCompare(b.name) || a.id.localeCompare(b.id))
  for (const { id, name } of sorted) {
    if (!id) continue
    let index = (seen.get(name) ?? 0) + 1
    while (index > 1 && originalNames.has(`${name} (${index})`)) index++
    seen.set(name, index)
    options.push({ id, name: index === 1 ? name : `${name} (${index})` })
  }
  return options
}
const deviceMenus = computed(() => deviceFields.map(field => {
  const saved = devicePair.value?.[field.key] ?? draft.value?.[field.key] ?? ''
  if (loadingDevices.value) {
    const name = '正在加载设备…'
    return { ...field, options: [{ id: saved, name }], selected: name, saved, missing: false }
  }
  const options = deviceOptions(devices.value?.[field.list] ?? [])
  let selected = options.find(item => item.id === saved)
  const missing = !selected
  if (!selected) {
    selected = { id: saved, name: devices.value ? '设备已断开或变更，请重新选择' : '无法确认当前设备' }
    options.push(selected)
  }
  return { ...field, options, selected: selected.name, saved, missing }
}))
function chooseDevice(key: DeviceKey, id: string) {
  const other = key === 'inputDevice' ? 'outputDevice' : 'inputDevice'
  const selected = devicePair.value?.[other]
  // Both endpoints can be listed yet fail to open. A pair must reach set_audio together.
  if (selected !== undefined) {
    props.controls.change(other, selected)
    devicePair.value = undefined
  } else if (devicePair.value || deviceMenus.value.some(device => device.key === other && device.missing)) {
    if (key === 'outputDevice') props.controls.resetSpeakerPreview()
    devicePair.value = { [key]: id }
    return
  }
  props.controls.change(key, id)
}
function useDefaultDevices() {
  devicePair.value = undefined
  // The write queue combines synchronous changes into one set_audio request.
  props.controls.change('inputDevice', '')
  props.controls.change('outputDevice', '')
}
const monitorProblem = computed(() => props.visible && (props.previewError || props.controls.monitorError))
const modeKeys = Object.keys(modes) as (keyof typeof modes)[]
const meter = computed(() => {
  if (!props.callInputActive && (props.callDeviceError || stagedInput.value)) return 0
  return Math.max(0, Math.min(100, props.level))
})
const meterStatus = computed(() => {
  const current = props.controls.current
  const audio = draft.value
  if (!current || !audio) return ''
  if (props.callInputActive) return '仍在使用原麦克风'
  if (stagedInput.value) return '输入设备尚未应用'
  if (props.callDeviceError) return '通话设备不可用'
  if (audio.inputDevice !== current.inputDevice || audio.inputGain !== current.inputGain ||
      audio.mode !== current.mode || audio.threshold !== current.threshold) return '正在应用输入设置'
  if (monitorProblem.value) return '麦克风不可用'
  if (!props.controls.monitoring) return '正在打开麦克风'
  if (audio.mode === 'activation') return meter.value >= audio.threshold ? '达到阈值' : '低于阈值'
  if (props.connected && props.speaking) return '正在发言'
  return '试音中'
})

watch(() => props.callDeviceError, error => {
  if (!error) devicePair.value = undefined
})
watch(() => props.controls.current?.inputDevice, () => {
  if (props.visible && props.controls.monitorError) props.controls.monitorMicrophone(true)
})
watch(() => props.visible, (visible, _, onCleanup) => {
  if (!visible) { void flush(); return }
  let current = true
  devices.value = undefined
  deviceError.value = ''
  props.controls.monitorMicrophone(true)
  onCleanup(() => {
    current = false
    devicePair.value = undefined
    props.controls.monitorMicrophone(false)
    props.controls.resetSpeakerPreview()
  })
  void invoke<Devices>('list_devices')
    .then(value => { if (current) devices.value = value })
    .catch(reason => { if (current) deviceError.value = '无法加载声音设备：' + String(reason) })
}, { immediate: true })

function finishShortcut() {
  if (shortcutEdit.value === null) return
  props.controls.change('shortcut', shortcutEdit.value.trim())
  shortcutEdit.value = null
}
function flush() {
  finishShortcut()
  return props.controls.flush()
}
defineExpose({ finishShortcut, flush })
onBeforeUnmount(() => { void flush() })
</script>

<template>
  <section v-if="draft">
    <h2>声音</h2>
    <p v-if="callDeviceError" class="form-error" role="alert">{{ callDeviceError }}</p>
    <p v-if="deviceError" class="form-error" role="alert">{{ deviceError }}</p>
    <div class="settings-group">
      <label v-for="device in deviceMenus" :key="device.key" class="settings-row device-row">
        <span><component :is="device.icon" aria-hidden="true" />{{ device.label }}</span>
        <span class="device-picker">
          <span class="device-name" aria-hidden="true">{{ device.selected }}</span>
          <ChevronsUpDown aria-hidden="true" />
          <select :value="device.saved" :title="device.selected" :aria-label="device.label" :disabled="loadingDevices || switchingDevices"
            @change="chooseDevice(device.key, ($event.target as HTMLSelectElement).value)">
            <optgroup :aria-label="device.label">
              <option v-for="item in device.options" :key="item.id" :value="item.id"
                :disabled="device.missing && item.id === device.saved">{{ item.name }}</option>
            </optgroup>
          </select>
        </span>
      </label>
      <p v-if="devicePair" class="section-description" role="status">
        <template v-if="stagedOutput">请再选择输入设备，两项将一起应用。</template>
        <template v-else-if="stagedInput">请再选择输出设备，两项将一起应用。</template>
        <template v-else>请选择新的输入和输出设备，两项将一起应用。</template>
      </p>
      <div v-if="callDeviceError || devicePair" class="settings-row device-actions">
        <button type="button" class="settings-action" :disabled="loadingDevices || switchingDevices"
          @click="devicePair = devicePair ? undefined : {}">{{ devicePair ? '取消一起更换' : '同时更换输入和输出' }}</button>
        <button v-if="callDeviceError && (draft.inputDevice || draft.outputDevice)" type="button" class="settings-action" :disabled="switchingDevices"
          @click="useDefaultDevices">输入和输出一起改用系统默认设备</button>
      </div>
    </div>
    <div class="settings-group">
      <label v-for="gain in gains" :key="gain.key" class="settings-row range-label" :for="gain.id">
        <span><component :is="gain.icon" aria-hidden="true" />{{ gain.label }}</span>
        <input :id="gain.id" :value="draft[gain.key]" type="range" min="0" :max="audioGainLimits[gain.key]"
          :disabled="gain.key === 'outputGain' && stagedOutput"
          :aria-label="gain.label + '音量'" :aria-valuetext="draft[gain.key] + '%'"
          :style="{ '--fill': draft[gain.key] / audioGainLimits[gain.key] * 100 + '%' }"
          @input="controls.change(gain.key, ($event.target as HTMLInputElement).valueAsNumber, true)" @change="controls.finishGain(gain.key)" />
        <output aria-hidden="true">{{ draft[gain.key] }}%</output>
      </label>
    </div>
    <div class="settings-group">
      <div class="settings-row mode-row">
        <span>发言方式</span>
        <div class="segmented" role="group" aria-label="发言方式" :style="{ '--mode': modeKeys.indexOf(draft.mode) }">
          <button v-for="mode in modeKeys" :key="mode" type="button" :aria-pressed="draft.mode === mode" @click="controls.change('mode', mode)">{{ modes[mode] }}</button>
        </div>
      </div>
      <label v-if="draft.mode === 'ptt'" class="settings-row shortcut-row">全局发言快捷键
        <input :value="shortcutEdit ?? draft.shortcut" placeholder="例如 F8" maxlength="60" @input="shortcutEdit = ($event.target as HTMLInputElement).value" @change="finishShortcut" @keydown.enter.prevent="finishShortcut" />
      </label>
      <p v-if="draft.mode === 'ptt' && controls.shortcutError" class="form-error" role="alert">{{ controls.shortcutError }}</p>
      <label v-if="draft.mode === 'activation'" class="settings-row range-label" for="audio-threshold">
        <span>激活阈值</span>
        <input id="audio-threshold" :value="draft.threshold" type="range" min="0" max="100"
          :style="{ '--fill': draft.threshold + '%' }" :aria-valuetext="draft.threshold + '%'"
          @input="controls.change('threshold', ($event.target as HTMLInputElement).valueAsNumber, true)" @change="controls.flush()" />
        <output aria-hidden="true">{{ draft.threshold }}%</output>
      </label>
      <label class="settings-row switch-row">麦克风降噪<input :checked="draft.noiseSuppression" type="checkbox" role="switch" @change="controls.change('noiseSuppression', ($event.target as HTMLInputElement).checked)" /></label>
      <label class="settings-row switch-row">回声消除<input :checked="draft.echoCancellation" type="checkbox" role="switch" @change="controls.change('echoCancellation', ($event.target as HTMLInputElement).checked)" /></label>
    </div>
    <div class="settings-group">
      <div class="settings-row">扬声器试听
        <button class="settings-action" type="button" :disabled="stagedOutput" :aria-disabled="stagedOutput || !controls.canPreviewSpeaker" @click="controls.previewSpeaker()">
          <Play aria-hidden="true" />{{ draft.outputMuted ? '扬声器已静音' : draft.outputGain === 0 ? '音量为零' : '播放提示音' }}
        </button>
      </div>
      <p v-if="controls.speakerError" class="form-error" role="alert">{{ controls.speakerError }}</p>
      <div class="settings-row level-panel">
        <span><AudioWaveform aria-hidden="true" />实时输入电平</span>
        <small>{{ meterStatus }}</small>
        <div class="meter" role="meter" aria-label="输入电平" :aria-valuenow="meter" aria-valuemin="0" aria-valuemax="100">
          <i :style="{ transform: `scaleX(${meter / 100})` }"></i>
          <b v-if="draft.mode === 'activation'" :style="{ left: draft.threshold + '%' }"></b>
        </div>
      </div>
      <p v-if="monitorProblem" class="form-error" role="alert" data-preview-error>{{ monitorProblem }}</p>
    </div>
  </section>
</template>

<style scoped>
.settings-row span {
  display: inline-flex;
  align-items: center;
  gap: 6px;
}
.settings-row svg { width: 17px; height: 17px; }
.form-error { margin: 0 0 12px; }
.range-label output {
  flex: 0 0 38px;
  font-size: 12px;
  font-variant-numeric: tabular-nums;
  color: var(--muted);
  text-align: right;
}
.range-label input {
  appearance: none;
  min-width: 45px;
  width: 55%;
  height: 32px;
  padding: 0;
  margin: 0 0 0 auto;
  cursor: pointer;
  background: transparent;
}
.range-label input::-webkit-slider-runnable-track {
  height: 5px;
  border-radius: 6px;
  background: linear-gradient(to right, var(--accent) var(--fill), #e2e7ec var(--fill));
}
.range-label input::-webkit-slider-thumb {
  appearance: none;
  width: 17px;
  height: 17px;
  margin-top: -6px;
  border-radius: 50%;
  border: 1px solid var(--line);
  background: white;
  box-shadow: 0 1px 4px #172e4740;
  transition: transform .2s var(--spring);
}
.range-label input:active::-webkit-slider-thumb { transform: scale(1.12); }
.mode-row { flex-wrap: wrap; padding-block: 6px; }
.segmented {
  display: grid;
  position: relative;
  grid-template-columns: repeat(3, 1fr);
  padding: 2px;
  background: #e9edf2;
  border-radius: 9px;
}
.segmented::before {
  position: absolute;
  content: '';
  inset: 2px auto 2px 2px;
  width: calc((100% - 4px) / 3);
  border-radius: 7px;
  background: white;
  box-shadow: 0 1px 3px #14314d26;
  transform: translateX(calc(var(--mode) * 100%));
  transition: transform .25s var(--spring);
}
.segmented button {
  position: relative;
  min-height: 27px;
  padding: 0 clamp(6px, 1.3vw, 13px);
  font-size: 12px;
  color: var(--muted);
  border-radius: 7px;
}
.segmented button:hover { color: var(--ink); }
.segmented button[aria-pressed=true] { color: var(--accent-text); font-weight: 600; }
.device-row { padding-block: 8px; }
.device-actions { flex-wrap: wrap; }
.device-row > span:first-child { flex: none; }
.device-picker {
  position: relative;
  width: 69%;
  min-width: 0;
  height: 32px;
  padding: 0 5px 0 11px;
  border: 1px solid #2c536420;
  border-radius: 9px;
  background: linear-gradient(#ffffffc9, #fff0) #edf3f8;
  box-shadow: inset 0 1px #fff, 0 1px 2px #14314d0d;
  font-size: 13px;
  cursor: pointer;
  transition: background-color .18s, border-color .18s, box-shadow .18s;
}
.device-picker .device-name {
  display: block;
  flex: 1;
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}
.device-picker select {
  position: absolute;
  inset: 0;
  width: 100%;
  height: 100%;
  opacity: 0;
  cursor: pointer;
}
.device-picker:has(select:disabled), .device-picker select:disabled { color: var(--muted); cursor: progress; }
.device-picker:hover:has(select:enabled) { background-color: #e2edf7; border-color: #34597944; }
.device-picker:has(:open, :focus-visible) {
  border-color: var(--accent);
  box-shadow: 0 0 0 3px var(--accent-soft);
}
.device-picker svg {
  width: 19px;
  height: 20px;
  padding: 2px;
  border-radius: 6px;
  color: white;
  background: linear-gradient(#ffffff21, #fff0) var(--accent);
  stroke-width: 2.5;
  transition: transform .2s var(--spring);
}
.device-picker:active:has(select:enabled) svg { transform: scale(.89); }
@supports (appearance: base-select) {
  .device-picker select, .device-picker select::picker(select) { appearance: base-select; }
  .device-picker select::picker(select) {
    width: anchor-size(width);
    /* Scroll the list inside the rounded surface to avoid a slow first paint in WebView2. */
    overflow: visible;
    max-height: none;
    margin-block: 5px;
    padding: 5px;
    border: 1px solid #fff;
    border-radius: 14px;
    box-shadow: 0 0 0 1px #173c581a, 0 9px 26px #17364f30, 0 2px 5px #17364f12;
    color: var(--ink);
    background: #f8fbfff7;
    backdrop-filter: var(--glass-filter);
    opacity: 0;
    transform: scale(.98);
    transition: opacity .13s, transform .18s var(--ease), display .13s allow-discrete, overlay .13s allow-discrete;
  }
  .device-picker select:open::picker(select) { opacity: 1; transform: none; }
  @starting-style {
    .device-picker select:open::picker(select) { opacity: 0; transform: scale(.98); }
  }
  .device-picker optgroup {
    display: block;
    max-height: min(286px, calc(45dvh - 12px));
    margin: 0;
    padding: 0;
    overflow: auto;
    overscroll-behavior: contain;
    font: inherit;
  }
  .device-picker option {
    display: flex;
    align-items: center;
    gap: 7px;
    min-height: 33px;
    padding: 7px 9px;
    border-radius: 9px;
    white-space: normal;
    overflow-wrap: anywhere;
    cursor: pointer;
  }
  .device-picker option::checkmark { width: 14px; flex: none; font-weight: 700; }
  .device-picker option:checked { color: var(--accent-text); background: var(--accent-soft); }
  .device-picker option:is(:hover, :focus-visible) { color: white; background: var(--accent); outline: none; }
  @media (prefers-reduced-motion: reduce) {
    .device-picker select::picker(select) { transition: none; }
  }
  @media (prefers-reduced-transparency: reduce), (prefers-contrast: more) {
    .device-picker, .device-picker select::picker(select) { background: white; border-color: var(--line); }
  }
}
.shortcut-row input {
  min-width: 0;
  max-width: 68%;
  height: 30px;
  border: 0;
  border-radius: 6px;
  color: var(--muted);
  font-size: 12px;
  text-align: right;
  text-overflow: ellipsis;
  width: 52%;
  padding-inline: 8px;
  background: var(--panel);
}
.level-panel { flex-wrap: wrap; padding: 11px 0 14px; }
.level-panel small { font-size: 12px; color: var(--muted); }
.meter {
  position: relative;
  width: 100%;
  height: 5px;
  border-radius: 6px;
  background: #e2e7ec;
}
.meter i {
  display: block;
  height: 100%;
  background: var(--live);
  border-radius: inherit;
  transform-origin: left;
  transition: transform .1s linear;
}
.meter b {
  position: absolute;
  inset-block: -3px;
  width: 2px;
  border-radius: 1px;
  background: var(--ink);
  transform: translateX(-50%);
}
@media (forced-colors: active) {
  .device-picker select { opacity: 1; appearance: auto; }
  .device-picker .device-name, .device-picker svg { display: none; }
  .range-label input { appearance: auto; }
  .range-label input::-webkit-slider-runnable-track,
  .range-label input::-webkit-slider-thumb { all: revert; }
  .segmented button[aria-pressed=true] { outline: 1px solid Highlight; }
  .meter { border: 1px solid CanvasText; }
  .meter i { background: Highlight; }
  .meter b { background: CanvasText; }
}
</style>
