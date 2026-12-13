<script setup lang="ts">
import { computed, onBeforeUnmount, ref, watch } from 'vue'
import { LoaderCircle, Mic, MicOff, Volume2, VolumeX } from 'lucide-vue-next'
import { audioGainLimits, type AudioControls } from './useAudioControls'

const props = defineProps<{ controls: AudioControls; dialogOpen: boolean }>()
const audio = computed(() => props.controls.effective)
const items = [
  { gain: 'inputGain', mute: 'muted', name: '麦克风音量', muteLabel: '麦克风静音', off: '关闭麦克风', on: '取消麦克风静音', icon: Mic, mutedIcon: MicOff },
  { gain: 'outputGain', mute: 'outputMuted', name: '扬声器音量', muteLabel: '扬声器静音', off: '关闭扬声器', on: '恢复扬声器声音', icon: Volume2, mutedIcon: VolumeX },
] as const
type Gain = (typeof items)[number]['gain']
const toggles = ref<HTMLElement>()
const open = ref<Gain>()
let dragging = false
let hoverTimer: ReturnType<typeof setTimeout> | undefined

function show(gain: Gain, hovering = false) {
  if (!audio.value || dragging || props.dialogOpen) return
  if (hovering && open.value !== gain && toggles.value?.querySelector('.gain-control:has(.volume-popover) :focus-visible')) return
  clearTimeout(hoverTimer)
  // A diagonal move to the open slider briefly crosses the adjacent button.
  if (hovering && open.value && open.value !== gain) {
    hoverTimer = setTimeout(() => { open.value = gain }, 150)
  } else {
    open.value = gain
  }
}
function closeSoon(gain: Gain) {
  if (dragging || open.value !== gain) return
  clearTimeout(hoverTimer)
  hoverTimer = setTimeout(() => { open.value = undefined }, 180)
}
function leave(event: PointerEvent) {
  if (open.value && !(event.currentTarget as HTMLElement).querySelector(':focus-visible')) closeSoon(open.value)
}
function blur(gain: Gain, event: FocusEvent) {
  if (!(event.currentTarget as HTMLElement).contains(event.relatedTarget as Node | null)) closeSoon(gain)
}
function startDrag(event: PointerEvent) {
  clearTimeout(hoverTimer)
  dragging = true
  const slider = event.currentTarget as HTMLInputElement
  slider.setPointerCapture(event.pointerId)
}
function endDrag(gain: Gain, event: PointerEvent) {
  if (!dragging) return
  dragging = false
  void props.controls.flush()
  const group = (event.currentTarget as HTMLElement).closest('.gain-control')
  if (!group?.contains(document.elementFromPoint(event.clientX, event.clientY))) closeSoon(gain)
}
function hide() {
  clearTimeout(hoverTimer)
  open.value = undefined
  if (dragging) {
    dragging = false
    void props.controls.flush()
  }
}
function dismiss(event: KeyboardEvent) {
  const group = event.currentTarget as HTMLElement
  group.querySelector('button')?.focus()
  hide()
}
watch(() => props.dialogOpen, dialogOpen => { if (dialogOpen) hide() })
onBeforeUnmount(hide)
</script>

<template>
  <div ref="toggles" class="call-toggles" role="group" aria-label="声音快捷控制">
    <div v-for="item in items" :key="item.gain" class="gain-control" :class="{ open: open === item.gain }"
      @pointerenter="show(item.gain, true)" @pointerleave="leave"
      @focusin="show(item.gain)" @focusout="blur(item.gain, $event)" @keydown.esc.stop.prevent="dismiss">
      <button type="button" class="icon-button" :disabled="!audio" :aria-label="item.muteLabel"
        :aria-pressed="!!controls.current?.[item.mute]" :aria-busy="controls.audioPending(item.mute) || undefined"
        :title="controls.audioPending(item.mute) ? '正在应用声音设置…' : audio?.[item.mute] ? item.on : item.off"
        @click="audio && controls.change(item.mute, !audio[item.mute])">
        <LoaderCircle v-if="controls.audioPending(item.mute)" class="room-spinner" aria-hidden="true" />
        <component v-else :is="audio?.[item.mute] ? item.mutedIcon : item.icon" aria-hidden="true" />
      </button>
      <Transition name="volume" @before-leave="$event.setAttribute('inert', '')">
        <div v-if="audio && open === item.gain" class="volume-popover">
          <div class="volume-card" :style="{ '--volume-level': audio[item.gain] / audioGainLimits[item.gain] }">
            <input :id="'call-' + item.gain" type="range" min="0" :max="audioGainLimits[item.gain]" :value="audio[item.gain]"
              :aria-label="item.name" aria-orientation="vertical" :aria-valuetext="audio[item.gain] + '%'"
              @pointerdown="startDrag"
              @pointerup="endDrag(item.gain, $event)" @pointercancel="endDrag(item.gain, $event)"
              @lostpointercapture="endDrag(item.gain, $event)"
              @input="controls.change(item.gain, ($event.target as HTMLInputElement).valueAsNumber, true)" @change="controls.finishGain(item.gain)" />
            <span class="volume-value" aria-hidden="true">{{ audio[item.gain] }}%</span>
          </div>
        </div>
      </Transition>
    </div>
  </div>
</template>

<style scoped>
.call-toggles { display: flex; grid-column: 3; justify-self: end; gap: 11px; }
.gain-control { position: relative; }
.icon-button {
  display: flex;
  width: clamp(40px, 4.6vw, 48px);
  height: clamp(40px, 4.6vw, 48px);
  border: 1px solid #fffe;
  background: linear-gradient(145deg, #ffffffa3, #ffffff24) #fff7;
  color: var(--ink);
  box-shadow: inset 0 1px 0 #fff, 0 1px 2px #1a415d15, 0 3px 7px #1a415d0c;
}
.icon-button svg { width: 21px; height: 21px; }
.icon-button svg:not(.room-spinner) { animation: toggle .22s var(--spring); }
@keyframes toggle { from { opacity: .4; transform: scale(.75); } }
.open .icon-button[aria-pressed=false], .icon-button[aria-pressed=false]:hover { color: var(--accent-text); background-color: #ffffffea; }
.icon-button[aria-pressed=true] { color: var(--danger); background: #fff1f2; }
.icon-button[aria-pressed=true]:hover { background: #f7e5e7; }
.volume-popover {
  position: absolute;
  z-index: 3;
  inset-inline: 0;
  bottom: 100%;
  padding-bottom: 10px;
  display: grid;
  justify-items: center;
  transform-origin: center bottom;
}
.volume-enter-active { transition: opacity .14s, transform .24s var(--spring); }
.volume-leave-active { transition: opacity .12s, transform .15s var(--ease); pointer-events: none; }
.volume-enter-from, .volume-leave-to { opacity: 0; transform: translateY(6px) scale(.94); }
.volume-card {
  --volume-track-length: 126px;
  --volume-thumb-size: 20px;
  --volume-padding: 12px;
  /* Native range thumb centers move between the inset endpoints of the track. */
  --volume-thumb-center: calc(var(--volume-thumb-size) / 2 + (var(--volume-track-length) - var(--volume-thumb-size)) * var(--volume-level));
  position: relative;
  width: 40px;
  padding: var(--volume-padding) 0;
  border-radius: 24px;
  background: #fcfdffec;
  backdrop-filter: var(--glass-filter);
  box-shadow: 0 6px 24px #1a415d24, 0 0 0 1px #213d5710, inset 0 1px white;
}
.volume-card input {
  display: block;
  width: 100%;
  height: var(--volume-track-length);
  margin: 0;
  appearance: none;
  writing-mode: vertical-lr;
  direction: rtl;
  touch-action: none;
  border-radius: inherit;
  background: transparent;
  cursor: pointer;
}
.volume-card input::-webkit-slider-runnable-track {
  width: 6px;
  border-radius: 3px;
  background: linear-gradient(to top, var(--accent) var(--volume-thumb-center), #dbe2e8 var(--volume-thumb-center));
}
.volume-card input::-webkit-slider-thumb {
  appearance: none;
  width: var(--volume-thumb-size);
  height: var(--volume-thumb-size);
  margin-left: -7px;
  border: 1px solid var(--line);
  border-radius: 50%;
  background: #fff;
  box-shadow: 0 1px 4px #0d2b4e40;
  transition: transform .2s var(--spring);
}
.volume-card input:active::-webkit-slider-thumb { transform: scale(1.12); }
.volume-value {
  position: absolute;
  inset-inline-end: calc(100% + 7px);
  bottom: calc(var(--volume-padding) + var(--volume-thumb-center));
  transform: translateY(50%);
  padding: 4px 8px;
  border-radius: 9px;
  background: #fffffff2;
  box-shadow: 0 2px 9px #22364a19;
  font-size: 12px;
  font-weight: 600;
  font-variant-numeric: tabular-nums;
  pointer-events: none;
}
@media (prefers-reduced-transparency: reduce), (prefers-contrast: more) {
  .volume-card { background: white; }
}
@media (forced-colors: active) {
  .volume-card input { appearance: auto; }
  .volume-card input::-webkit-slider-thumb { appearance: auto; margin-left: 0; }
}
</style>
