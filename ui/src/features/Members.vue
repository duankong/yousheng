<script setup lang="ts">
import { computed, ref, watch } from 'vue'
import { LoaderCircle, Mic, MicOff, UserRoundPlus, Volume2, VolumeX, X } from 'lucide-vue-next'
import type { PeerSettings, Snapshot } from '../model'
import type { AudioControls } from './useAudioControls'
import PlayerAvatar from './PlayerAvatar.vue'

const props = defineProps<{ snapshot: Snapshot; speakers: string[]; peers: Record<string, PeerSettings>; controls: AudioControls; busy: boolean }>()
const emit = defineEmits<{ save: [id: string, settings: PeerSettings]; editProfile: []; invite: [] }>()
const editId = ref('')
const edit = computed(() => props.controls.peerSettings(editId.value))
const draftVolume = ref<number>()
const volume = computed(() => draftVolume.value ?? edit.value.volume)
const members = computed(() => props.snapshot.members)
const selfId = computed(() => props.snapshot.selfId)
const ownerId = computed(() => props.snapshot.ownerId)
const visible = computed(() => {
  return members.value.map(member => {
    const mine = member.id === selfId.value
    const owner = member.id === ownerId.value
    const muted = mine ? props.controls.current?.muted : props.peers[member.id]?.muted
    const micPending = mine && props.controls.audioPending('muted')
    const speaking = !muted && props.speakers.includes(member.id)
    return { ...member, mine, owner, muted, speaking, micPending }
  }).sort((first, second) => Number(second.owner) - Number(first.owner))
})
watch(members, list => {
  if (editId.value && !list.some(member => member.id === editId.value)) editId.value = ''
})
watch(editId, () => { draftVolume.value = undefined })

function select(id: string) {
  editId.value = id === editId.value ? '' : id
}

function closePanel(event: Event) {
  event.stopPropagation()
  const row = (event.currentTarget as HTMLElement).closest('li')
  editId.value = ''
  row?.querySelector<HTMLButtonElement>('.peer-button')?.focus()
}

function revealPanel(panel: Element) {
  panel.scrollIntoView({ block: 'nearest' })
}

function save(id: string, patch: Partial<PeerSettings>) {
  if (id === editId.value) draftVolume.value = undefined
  emit('save', id, { ...props.controls.peerSettings(id), ...patch })
}

function commitDraft() {
  if (editId.value && draftVolume.value !== undefined) save(editId.value, { volume: draftVolume.value })
}
defineExpose({ commitDraft })
</script>

<template>
  <aside class="members" aria-labelledby="member-title">
    <header class="member-heading">
      <h2 id="member-title">成员</h2>
      <span class="number" role="status">{{ visible.length }} 人</span>
    </header>
    <button class="button tinted member-invite" :disabled="busy" aria-haspopup="dialog" @click="emit('invite')">
      <UserRoundPlus aria-hidden="true" />邀请好友
    </button>
    <ul>
      <li v-for="member in visible" :key="member.id" @keydown.esc="editId === member.id && closePanel($event)">
        <div class="member-row" :class="{ speaking: member.speaking }">
          <span class="portrait">
            <PlayerAvatar :name="member.name" :avatar="member.avatar" :editable="member.mine"
              :class="{ mine: member.mine, speaking: member.speaking }" @edit="emit('editProfile')" />
          </span>
          <div class="member-info">
            <strong :title="member.name">{{ member.name }}</strong>
            <small v-if="member.speaking" class="speech">
              <span class="wave" aria-hidden="true"><i></i><i></i><i></i><i></i></span>正在发言
            </small>
            <small v-else-if="member.micPending">正在应用设置…</small>
            <small v-else-if="member.muted" :class="member.mine ? 'self-muted' : 'peer-muted'">{{ member.mine ? '麦克风已静音' : '本地已静音' }}</small>
            <small v-else-if="member.mine">{{ member.owner ? '我 · 房主' : '我' }}</small>
            <small v-else>{{ member.owner ? '房主' : '队友' }}</small>
          </div>
          <span v-if="member.mine" class="speaker" aria-hidden="true">
            <LoaderCircle v-if="member.micPending" class="room-spinner" />
            <MicOff v-else-if="member.muted" /><Mic v-else />
          </span>
          <button v-else class="peer-button" :disabled="busy" :title="`调节${member.name}的音量`"
            :aria-label="`调节${member.name}的音量`" :aria-expanded="editId === member.id" @click="select(member.id)">
            <span class="speaker" aria-hidden="true"><VolumeX v-if="member.muted" /><Volume2 v-else /></span>
          </button>
        </div>
        <Transition name="peer" @after-enter="revealPanel" @before-leave="$event.setAttribute('inert', '')">
          <div v-if="editId === member.id" class="peer-drawer">
            <div class="peer-panel" role="group" :aria-label="`${member.name}的个人收听设置`" :aria-busy="controls.peerSaving(member.id)">
              <div class="peer-head">
                <b>个人收听</b>
                <button class="icon-button" aria-label="收起音量设置" @click="closePanel"><X aria-hidden="true" /></button>
              </div>
              <div class="range-label">
                <label :for="`peer-volume-${member.id}`">音量</label><output aria-hidden="true">{{ volume }}%</output>
                <input :id="`peer-volume-${member.id}`" :value="volume" type="range" min="0" max="200" :disabled="busy"
                  :aria-label="`${member.name}的音量`" :aria-valuetext="`${volume}%`"
                  @input="draftVolume = ($event.target as HTMLInputElement).valueAsNumber"
                  @change="save(member.id, { volume: ($event.target as HTMLInputElement).valueAsNumber })" @blur="draftVolume = undefined" />
              </div>
              <label class="switch-row">我不听此人
                <input :checked="edit.muted" type="checkbox" role="switch" :disabled="busy"
                  @change="save(member.id, { muted: ($event.target as HTMLInputElement).checked })" />
              </label>
            </div>
          </div>
        </Transition>
      </li>
    </ul>
  </aside>
</template>

<style scoped>
.members {
  min-width: 0;
  min-height: 0;
  padding: 0 7px 10px 10px;
  overflow: auto;
  overscroll-behavior: contain;
  scrollbar-width: thin;
  animation: members-arrive .36s var(--ease);
}
@keyframes members-arrive {
  from { opacity: 0; transform: translateX(15px); }
}
.member-heading {
  display: flex;
  align-items: center;
  justify-content: space-between;
  height: clamp(51px, 6.7vw, 68px);
  padding-inline: 4px;
}
.member-heading h2 { font-size: 15px; font-weight: 640; }
.number { font-size: 12px; color: var(--muted); font-variant-numeric: tabular-nums; }
.button.member-invite {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  gap: 7px;
  width: 100%;
  padding: 9px;
  background: #ffffffb0;
  border: 1px solid #fff9;
  border-radius: 13px;
  color: var(--accent-text);
  font-size: 13px;
  font-weight: 565;
}
.button.member-invite:hover:not(:disabled) { background: #ffffffe0; }
.member-invite svg, .speaker svg { width: 17px; height: 17px; }
.members ul { list-style: none; margin: 10px 0 0; padding: 0; }
.member-row {
  position: relative;
  display: flex;
  align-items: center;
  gap: 10px;
  padding: 11px 3px 11px 5px;
  border-radius: 12px;
  transition: background-color .18s;
}
.member-row:hover, .member-row:has([aria-expanded=true]) { background-color: #ffffff6b; }
.portrait { position: relative; display: flex; flex: none; }
.portrait .avatar { width: clamp(30px, 3.6vw, 37px); height: clamp(30px, 3.6vw, 37px); }
.portrait .avatar.speaking:not(:focus-visible) { outline: none; }
.portrait::before {
  content: '';
  position: absolute;
  inset: -4px;
  border: 2px solid #0bab72;
  border-radius: 50%;
  pointer-events: none;
  opacity: 0;
  transform: scale(.8);
  transition: opacity .2s, transform .24s var(--ease);
}
.speaking .portrait::before { opacity: 1; transform: none; }
.member-info { min-width: 0; flex: 1; }
.member-info strong {
  display: block;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  font-size: 14px;
  font-weight: 600;
}
.member-info small {
  display: flex;
  align-items: center;
  gap: 5px;
  min-height: 16px;
  margin-top: 2px;
  color: var(--muted);
  font-size: 11px;
  line-height: 1.4;
}
.member-info small.speech { color: var(--live); }
.member-info small:is(.self-muted, .peer-muted) { color: var(--danger); }
.wave { display: inline-flex; align-items: center; gap: 2px; height: 13px; }
.wave i {
  width: 2px;
  height: 7px;
  border-radius: 2px;
  background: #00a96f;
  animation: speaking .65s ease-in-out 6 alternate;
}
.wave i:nth-child(2) { height: 13px; animation-delay: -.13s; }
.wave i:nth-child(3) { height: 9px; animation-delay: -.26s; }
.wave i:nth-child(4) { height: 6px; animation-delay: -.39s; }
@keyframes speaking {
  0% { transform: scaleY(.35); }
  48% { transform: scaleY(1); }
  100% { transform: scaleY(.52); }
}
.speaker { display: grid; place-items: center; flex: none; width: 30px; height: 30px; color: var(--muted); }
.member-row:has(.peer-button) { padding-inline-end: 43px; }
.peer-button {
  position: absolute;
  inset: 0;
  display: flex;
  align-items: center;
  justify-content: flex-end;
  padding: 0 3px;
  border-radius: inherit;
}
.peer-button[aria-expanded=true] .speaker { color: var(--accent-text); }
.peer-drawer { display: grid; grid-template-rows: 1fr; }
.peer-enter-active, .peer-leave-active { transition: grid-template-rows .24s var(--ease), opacity .18s; }
.peer-enter-from, .peer-leave-to { grid-template-rows: 0fr; opacity: 0; }
.peer-panel {
  min-height: 0;
  overflow: hidden;
  padding-inline: 12px;
  background: #ffffffdc;
  border-radius: 13px;
  font-size: 12px;
}
.peer-head { display: flex; align-items: center; justify-content: space-between; margin-top: 8px; }
.peer-head .icon-button { height: 24px; width: 24px; }
.peer-head .icon-button svg { width: 13px; }
.peer-panel .range-label, .peer-panel .switch-row { margin-block: 9px; font-size: 12px; }
.peer-panel .range-label input { min-width: 0; }
.peer-panel .switch-row input:checked { background: var(--danger); }
</style>
