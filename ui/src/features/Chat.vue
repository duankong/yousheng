<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { invoke } from '@tauri-apps/api/core'
import Attachment from './Attachment.vue'
import { ArrowUp, PhoneOff, Paperclip, ImagePlus, X } from 'lucide-vue-next'
import type { Snapshot } from '../model'
import PlayerAvatar from './PlayerAvatar.vue'
import { chatSendHint, type ChatAttempt } from './useChat'

const props = defineProps<{ snapshot: Snapshot; sessionId: string; host: boolean; outbox: ChatAttempt[]; busy: boolean }>()
const draft = defineModel<string>({ required: true })
const emit = defineEmits<{ leave: []; send: []; restore: [id: number]; dismiss: [id: number]; editProfile: [] }>()
const sendHint = computed(() => chatSendHint(props.outbox, draft.value))
const picker = ref<HTMLInputElement>()
const selected = ref<File>()
const uploading = ref(false)
const fileError = ref('')
const canSend = computed(() => !props.busy && (selected.value ? !uploading.value : !sendHint.value && !!draft.value.trim()))

function pick(images: boolean) {
  const input = picker.value!
  input.accept = images ? 'image/png,image/jpeg,image/gif,image/webp' : ''
  input.click()
}
function selectFile(file?: File) {
  if (props.busy || uploading.value) return
  fileError.value = ''
  selected.value = undefined
  if (!file) return focusComposer()
  if (!file.size || file.size > 16 * 1024 * 1024) {
    fileError.value = file.size ? '单个文件最大 16 MiB' : '无法发送空文件'
    return
  }
  if (new TextEncoder().encode(file.name).length > 240) {
    fileError.value = '文件名过长，请缩短后重选'
    return
  }
  selected.value = file
  focusComposer()
}
function paste(event: ClipboardEvent) {
  const file = event.clipboardData?.files[0]
  if (!file) return
  event.preventDefault()
  selectFile(file)
}
const log = ref<HTMLElement>()
const composer = ref<HTMLTextAreaElement>()
const history = computed(() => props.snapshot.messages)
const selfId = computed(() => props.snapshot.selfId)
const time = new Intl.DateTimeFormat('zh-CN', { hour: '2-digit', minute: '2-digit', hour12: false })
const date = new Intl.DateTimeFormat('zh-CN', { dateStyle: 'medium' })
const today = ref(date.format(Date.now()))
let midnightTimer: number

function refreshDay() {
  window.clearTimeout(midnightTimer)
  const now = Date.now()
  today.value = date.format(now)
  const midnight = new Date(now).setHours(24, 0, 0, 0)
  midnightTimer = window.setTimeout(refreshDay, midnight - now)
}

const members = computed(() => props.snapshot.members)
const authors = computed(() => new Map(members.value.map(member => [member.id, member])))
const roomAction = computed(() => props.host ? '关闭房间' : '退出房间')
const timestamps = computed<Map<number, { day: string; clock: string }>>(previous =>
  new Map(history.value.map(({ time: at }) => [at, previous?.get(at) ?? { day: date.format(at), clock: time.format(at) }]))
)
const messages = computed(() => history.value.map((msg, index, list) => {
  const previous = list[index - 1]
  const { day, clock } = timestamps.value.get(msg.time)!
  const startsGroup = !previous || msg.time - previous.time >= 5 * 60_000
    || day !== timestamps.value.get(previous.time)?.day
  return {
    ...msg,
    mine: msg.authorId === selfId.value,
    timestamp: `${day} ${clock}`,
    separator: startsGroup ? `${day === today.value ? '今天' : day} ${clock}` : '',
  }
}))

let reading: { message: HTMLElement; offset: number } | undefined
function updateScroll() {
  const element = log.value
  reading = undefined
  if (!element || element.scrollHeight - element.clientHeight - element.scrollTop < 72) return
  for (const message of element.querySelectorAll('article')) {
    const offset = message.offsetTop - element.scrollTop
    if (offset + message.offsetHeight > 0) {
      reading = { message, offset }
      break
    }
  }
}
function restoreScroll() {
  const element = log.value
  if (!element) return
  if (!reading) element.scrollTop = element.scrollHeight
  else if (reading.message.isConnected) element.scrollTop = reading.message.offsetTop - reading.offset
  else {
    element.scrollTop = 0
    updateScroll()
  }
}
const resize = new ResizeObserver(restoreScroll)
onMounted(() => {
  refreshDay()
  window.addEventListener('focus', refreshDay)
  document.addEventListener('visibilitychange', refreshDay)
  if (log.value) resize.observe(log.value)
  restoreScroll()
})
onBeforeUnmount(() => {
  window.clearTimeout(midnightTimer)
  window.removeEventListener('focus', refreshDay)
  document.removeEventListener('visibilitychange', refreshDay)
  resize.disconnect()
})
watch(history, (next, previous) => {
  if (reading) {
    const known = new Set(previous.map(msg => msg.id))
    if (next.some(msg => msg.authorId === selfId.value && !known.has(msg.id))) reading = undefined
  }
  restoreScroll()
}, { flush: 'post' })

function focusComposer() {
  composer.value?.focus({ preventScroll: true })
}
defineExpose({ focusComposer })

async function send() {
  if (!canSend.value) return
  const file = selected.value
  focusComposer()
  fileError.value = ''
  if (!file) return emit('send')
  uploading.value = true
  try {
    const sessionId = props.sessionId
    const bytes = new TextEncoder().encode(file.name)
    const name = Array.from(bytes, byte => byte.toString(16).padStart(2, '0')).join('')
    await invoke('send_attachment', await file.arrayBuffer(), {
      headers: { 'x-session': sessionId, 'x-filename': name },
    })
    selected.value = undefined
  } catch (reason) {
    fileError.value = String(reason)
  } finally {
    uploading.value = false
  }
}

function restore(id: number) {
  if (props.busy || draft.value) return
  emit('restore', id)
  focusComposer()
}

function keydown(event: KeyboardEvent) {
  if (event.key === 'Enter' && !event.shiftKey && !event.isComposing && event.keyCode !== 229) {
    event.preventDefault()
    // An unconfirmed upload needs an explicit retry, even when a text draft is present.
    if (!event.repeat && !(selected.value && fileError.value)) void send()
  }
}
</script>

<template>
  <section class="chat" aria-labelledby="room-title">
    <header class="chat-heading">
      <h1 id="room-title" :title="snapshot.roomName">{{ snapshot.roomName }}</h1>
      <button class="button leave-room" :disabled="busy" :aria-haspopup="host ? 'dialog' : undefined" @click="emit('leave')">
        <PhoneOff aria-hidden="true" />{{ roomAction }}
      </button>
    </header>
    <div ref="log" class="chat-log" role="log" tabindex="0" aria-label="房间聊天记录" @scroll="updateScroll">
      <template v-for="msg in messages" :key="msg.id">
        <time v-if="msg.separator">{{ msg.separator }}</time>
        <article class="message" :class="{ 'message-self': msg.mine }" :aria-label="`${msg.authorName} ${msg.timestamp}`">
          <PlayerAvatar :name="msg.authorName" :avatar="authors.get(msg.authorId)?.avatar" :editable="msg.mine"
            :class="{ mine: msg.mine }" :tabindex="msg.mine ? -1 : undefined" @edit="emit('editProfile')" />
          <div class="message-content" :title="msg.timestamp">
            <header v-if="!msg.mine">{{ msg.authorName }}</header>
            <p v-if="msg.attachment?.expired">{{ msg.text }} · 附件已过期</p>
            <Attachment v-else-if="msg.attachment" :session-id="sessionId" :id="msg.id" :name="msg.text"
              :file="msg.attachment" :uploading="msg.mine && uploading" @resize="restoreScroll" />
            <p v-else>{{ msg.text }}</p>
          </div>
        </article>
      </template>
    </div>
    <form class="composer" @submit.prevent="send">
      <div v-if="outbox.length" class="chat-attempts" aria-live="polite">
        <div v-for="item in outbox" :key="item.id" class="chat-attempt">
          <template v-if="item.error">
            <strong>发送未确认</strong>
            <p class="attempt-original">{{ item.original }}</p>
            <small>{{ item.error }}。请先核对房间记录。</small>
            <div>
              <button type="button" class="text-button" :disabled="busy || !!draft" @click="restore(item.id)">放回输入框</button>
              <button type="button" class="text-button" @click="emit('dismiss', item.id)">移除提示</button>
            </div>
          </template>
          <template v-else>
            <strong>等待房主确认</strong><p class="attempt-preview">{{ item.original }}</p>
          </template>
        </div>
      </div>
      <div v-if="selected" class="pending-file">
        <span>{{ uploading ? '正在发送' : '待发送' }} · {{ selected.name }}</span>
        <button type="button" class="icon-button" title="取消选择" aria-label="取消选择" :disabled="uploading" @click="selectFile()"><X /></button>
      </div>
      <div class="compose-box">
        <input ref="picker" type="file" hidden @change="selectFile(picker?.files?.[0]); picker!.value = ''" />
        <button type="button" class="icon-button" :disabled="busy || uploading" title="发送图片" aria-label="发送图片" @click="pick(true)"><ImagePlus /></button>
        <button type="button" class="icon-button" :disabled="busy || uploading" title="发送文件（最大 16 MiB）" aria-label="发送文件" @click="pick(false)"><Paperclip /></button>
        <textarea ref="composer" v-model="draft" rows="1" placeholder="发送消息" aria-label="房间消息" title="Enter 发送，Shift + Enter 换行" @keydown="keydown" @paste="paste"></textarea>
        <button class="send" :disabled="!canSend" :aria-label="selected ? '发送附件' : '发送消息'" :title="selected ? '发送附件' : '发送消息'"><ArrowUp aria-hidden="true" /></button>
      </div>
      <div v-if="fileError" class="send-hint file-error" role="alert">{{ fileError }}
        <button v-if="selected" type="button" class="text-button" :disabled="busy || uploading" @click="send">重试</button>
        <button v-else type="button" class="text-button" @click="fileError = ''">关闭</button>
      </div>
      <p v-else-if="sendHint && !selected" class="send-hint" role="status">{{ sendHint }}</p>
    </form>
  </section>
</template>

<style scoped>
.chat {
  display: flex;
  flex-direction: column;
  min-width: 0;
  min-height: 0;
  overflow: hidden;
  background: #ffffffba;
  border: 1px solid #ffffffdc;
  border-radius: 19px;
  box-shadow: 0 2px 8px #132e4509;
}
.chat-heading {
  display: flex;
  flex: none;
  justify-content: space-between;
  align-items: center;
  gap: 10px;
  height: clamp(51px, 6.7vw, 68px);
  padding-inline: clamp(13px, 2vw, 24px);
  border-bottom: 1px solid var(--line);
}
.chat-heading h1 {
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  font-size: clamp(17px, 2vw, 22px);
  letter-spacing: -.45px;
  font-weight: 650;
}
.button.leave-room {
  display: inline-flex;
  align-items: center;
  flex: none;
  gap: 6px;
  padding: 7px 12px;
  border: 0;
  border-radius: 15px;
  background: #ff424d11;
  color: var(--danger);
  font-size: 12px;
  font-weight: 550;
}
.leave-room svg { width: 15px; height: 15px; }
.button.leave-room:hover:not(:disabled) { background: #ff424d21; }
.chat-log {
  position: relative;
  min-height: 0;
  flex: 1;
  overflow: auto;
  overflow-anchor: none;
  overscroll-behavior: contain;
  padding: 16px clamp(14px, 2.2vw, 25px) 6px;
  scrollbar-width: thin;
  user-select: text;
}
.chat-log:focus-visible { outline: 2px solid var(--accent); outline-offset: -3px; }
.chat-log time { display: block; text-align: center; color: var(--muted); font-size: 11px; margin-bottom: 15px; }
.message {
  display: flex;
  align-items: flex-start;
  gap: 10px;
  margin-bottom: 17px;
}
.message:last-child { animation: message-arrive .26s var(--ease); }
@keyframes message-arrive {
  from { opacity: 0; transform: translateY(6px); }
}
.message .avatar { width: 32px; height: 32px; }
.message-content { min-width: 0; max-width: 78%; }
.message header { margin: 0 0 4px 3px; font-size: 11px; color: var(--muted); overflow-wrap: anywhere; }
.message p {
  width: fit-content;
  max-width: 100%;
  padding: 9px 14px;
  border-radius: 5px 17px 17px 17px;
  background: #e7edf2dc;
  font-size: 14px;
  line-height: 1.5;
  white-space: pre-wrap;
  overflow-wrap: anywhere;
}
.message-self { justify-content: flex-end; }
.message-self p { background: var(--accent); color: white; border-radius: 17px 17px 5px 17px; }
@media (hover: hover) {
  .message-self .avatar { transition: opacity .18s, transform .22s var(--ease); }
  .message-self:not(:hover, :focus-within) .avatar { opacity: 0; transform: translateX(4px); }
}
.composer { flex: none; margin: 5px 15px 15px; }
.chat-attempts {
  max-height: min(20vh, 130px);
  overflow: auto;
  margin-bottom: 8px;
  padding: 6px 12px;
  background: var(--accent-soft);
  border-radius: 13px;
  font-size: 12px;
  color: var(--muted);
  overflow-wrap: anywhere;
  scrollbar-width: thin;
}
.chat-attempt + .chat-attempt { margin-top: 8px; }
.chat-attempt strong { color: var(--ink); }
.attempt-original { white-space: pre-wrap; overflow-wrap: anywhere; user-select: text; }
.attempt-preview { white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
.pending-file { display: flex; align-items: center; gap: 5px; margin: 0 5px 5px; padding-left: 10px; border-radius: 12px; background: var(--accent-soft); font-size: 12px; }
.pending-file span { flex: 1; overflow: hidden; white-space: nowrap; text-overflow: ellipsis; }
.compose-box .icon-button { width: 26px; height: 29px; }
.composer .icon-button svg { width: 17px; height: 17px; }
.composer .file-error { color: var(--danger); }
.compose-box {
  display: flex;
  align-items: flex-end;
  gap: 4px;
  padding: 5px 5px 5px 9px;
  border: 1px solid #23344a21;
  border-radius: 22px;
  background: #fffd;
  transition: border-color .16s, box-shadow .16s;
}
.compose-box:focus-within { border-color: var(--accent); box-shadow: 0 0 0 3px var(--accent-soft); }
.compose-box textarea {
  field-sizing: content;
  flex: 1;
  min-width: 0;
  min-height: 29px;
  max-height: 85px;
  resize: none;
  border: 0;
  padding: 4px 0;
  background: transparent;
  color: inherit;
  outline: none;
  font-size: 14px;
  line-height: 1.5;
  scrollbar-width: thin;
}
.compose-box textarea::placeholder { color: var(--muted); }
.send {
  display: grid;
  place-items: center;
  flex: none;
  width: 29px;
  height: 29px;
  padding: 0;
  border-radius: 50%;
  background: var(--accent);
  color: white;
  transition: background-color .18s, opacity .18s, transform .25s var(--spring);
}
.send:hover:not(:disabled) { background: var(--accent-hover); transform: scale(1.06); }
.send:active:not(:disabled) { transform: scale(.94); }
.send:disabled { background: #bdc9d2; opacity: .75; }
.send-hint { margin: 5px 0 0 12px; font-size: 11px; color: var(--muted); }
@media (max-width: 910px), (max-height: 600px) {
  .chat-log { padding-block: 10px 0; }
  .chat-log time { margin-bottom: 9px; }
  .message { margin-bottom: 13px; }
  .message p { padding-block: 8px; }
}
</style>
