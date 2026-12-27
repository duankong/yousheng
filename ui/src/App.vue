<script setup lang="ts">
import { computed, onBeforeUnmount, provide, ref, shallowRef, watch } from 'vue'
import { ChevronDown, ChevronRight, CircleAlert, Clipboard, Copy, Ellipsis, History, Link2, LoaderCircle, Maximize2, Minus, Power, RotateCw, Settings, Signal, UserRoundPlus, X } from 'lucide-vue-next'
import { invoke, isTauri } from '@tauri-apps/api/core'
import { getCurrentWindow } from '@tauri-apps/api/window'
import Dialog from './features/Dialog.vue'
import SettingsDialog from './features/SettingsDialog.vue'
import Chat from './features/Chat.vue'
import Members from './features/Members.vue'
import ProfileEditor from './features/ProfileEditor.vue'
import PlayerAvatar from './features/PlayerAvatar.vue'
import RoomAudioControls from './features/RoomAudioControls.vue'
import { useLobby } from './features/useLobby'
import { useAudioControls } from './features/useAudioControls'
import { useChat } from './features/useChat'
import { usePendingInvite } from './features/usePendingInvite'
import { useUpdater } from './features/useUpdater'
import type { PeerSettings, ProfileUpdate } from './model'

type Panel = 'join' | 'invite' | 'close' | 'audio' | 'updates' | 'diagnostics' | 'profile' | 'connection' | ''
const panelTitles: Record<Panel, string> = { join: '加入房间', invite: '邀请好友', close: '关闭房间？', audio: '软件设置', updates: '软件设置', diagnostics: '软件设置', profile: '个人资料', connection: '房间连接详情', '': '' }
const transportLabels = { direct: '直连', relay: '中继', local: '本机房主', unknown: '暂未确定' }
type ConnectionDetails = {
  transport: keyof typeof transportLabels
  rttMs: number | null
  hostLinks: {
    direct: number
    relay: number
    unknown: number
    queuedDatagramBytes: number
    directMaxRttMs: number | null
    relayMaxRttMs: number | null
    directSendKbps: number | null
    relaySendKbps: number | null
    oldestSampleAgeMs: number | null
    staleLinks: number
    sampledRelayLinks: number
    slowRelayLinks: number
    stalledLinks: number
    relayPressure: boolean
  } | null
  mediaReceiveRetrying: boolean
  quicReceiveStalled: boolean
}
const byteCount = new Intl.NumberFormat('zh-CN')
function rttLabel(ms: number | null) {
  return ms === null ? '暂无数据' : ms < 1 ? '小于 1 ms' : Math.round(ms) + ' ms'
}
function routeLabel(ms: number | null, kbps: number | null) {
  const rate = kbps === null ? '采样中' : kbps > 0 && kbps < 1 ? '<1 kb/s' : byteCount.format(Math.round(kbps)) + ' kb/s'
  return rttLabel(ms) + ' · ' + rate
}
const historyDate = new Intl.DateTimeFormat('zh-CN', { month: 'long', day: 'numeric', hour: '2-digit', minute: '2-digit', hour12: false })
const panel = ref<Panel>('')
const details = ref<ConnectionDetails>()
const hostLinks = computed(() => details.value?.hostLinks)
const stalledLinks = computed(() => hostLinks.value?.stalledLinks ?? Number(!!details.value?.quicReceiveStalled))
const highRtt = computed(() => Math.max(details.value?.rttMs ?? 0,
  hostLinks.value?.directMaxRttMs ?? 0, hostLinks.value?.relayMaxRttMs ?? 0) >= 500)
const detailsRefresh = ref(0)
const detailsError = ref(false)
const invite = ref('')
const shareLink = ref('')
const inviteError = ref('')
const notice = ref('')
const copyInput = ref<HTMLInputElement>()
const chat = ref<InstanceType<typeof Chat>>()
const members = ref<InstanceType<typeof Members>>()
const settings = ref<InstanceType<typeof SettingsDialog>>()
const joinInput = ref<HTMLInputElement>()
const joinButton = ref<HTMLButtonElement>()
let joinOrigin: HTMLElement | undefined
const roomMenu = ref<HTMLElement>()
const windowBar = shallowRef<HTMLElement>()
provide('windowBar', windowBar)
const showHistory = ref(false)
let historyClick: { x: number; y: number; time: number } | undefined
let shareRequest = 0
const { preferences, snapshot, session, ready, busy, error, offline, active, voice, level, speakers, voiceLabel, inVoice, previewError,
  connect, joinStatus, confirmHostSession, cancelJoin, leave, canRetryVoice, retryVoice, retryingVoice, history, historyLoading, historyError, refreshHistory
} = useLobby(link => queueInvite(link), room => preserve(room))
const callDeviceError = computed(() => voice.value.state === 'device-error' ? voice.value.message || voiceLabel.value : '')
const installBlocked = computed(() => busy.value || active.value)
const updater = useUpdater(preferences, ready, installBlocked, () => session.value?.id ?? null)
const dismissedAudioError = ref('')
const peerFailure = ref<{ id: string; message: string }>()
const audioControls = useAudioControls(preferences, () => { dismissedAudioError.value = '' })
watch(() => audioControls.speakerError, (message, previous) => {
  if (message && panel.value !== 'audio') error.value = message
  else if (!message && error.value === previous) error.value = ''
})
const dismissedUpdate = ref('')
const firstRun = computed(() => !!preferences.value && !preferences.value.nickname.trim())
const editingProfile = computed(() => firstRun.value || panel.value === 'profile')
const myName = computed(() => preferences.value?.nickname || '本地玩家')
const dismissedShortcutError = ref<string | null>()
watch(() => preferences.value?.shortcutError, () => { dismissedShortcutError.value = undefined })
const visibleFailures = computed(() => {
  if (panel.value) return ''
  const audio = audioControls.writeError !== dismissedAudioError.value && audioControls.writeError
  return [error.value, peerFailure.value?.message, audio].filter(Boolean).join(' ')
})
const banner = computed(() => {
  const shortcutError = preferences.value?.shortcutError
  return visibleFailures.value || offline.value || (shortcutError !== dismissedShortcutError.value && shortcutError) || ''
})
const recentCount = 3
const visibleHistory = computed(() => showHistory.value ? history.value : history.value.slice(0, recentCount))
const blocked = computed(() => busy.value || updater.installing || !ready.value || firstRun.value)
const { draft, outbox, recovery, lastChatReceipt, preserve, sendChat, restoreAttempt, removeAttempt, removeRecovery } =
  useChat(session, snapshot, () => !active.value || blocked.value, error)
const { queue: queueInvite, discard: discardInvite } = usePendingInvite(
  () => blocked.value || !!panel.value,
  () => [session.value?.invite, session.value?.sourceInvite, shareLink.value],
  link => {
    askJoin(link)
    if (!active.value) void enter()
  },
)
const inviteAction = computed(() => session.value?.isHost ? { icon: UserRoundPlus, title: '邀请好友' }
  : busy.value ? { icon: LoaderCircle, title: '正在开启房间…' }
    : { icon: Power, title: '开启房间' })
const homeStatus = computed(() => session.value?.isHost ? '等待好友加入'
  : ready.value && !firstRun.value && !busy.value ? '房间未开启' : '')
const canDismissJoin = computed(() => panel.value === 'join' && joinStatus.value === 'waiting')
const hostRoomToClose = computed(() => {
  const current = session.value
  if (current?.isHost && (active.value || confirmHostSession.value === current.id)) return current.id
})
const joinFeedback = computed(() => joinStatus.value === 'cancelling' ? '正在取消加入…'
  : joinStatus.value === 'finishing' ? '正在完成房间切换，请稍候。' : '')

// Both the title-bar button and system close requests pass through Tauri's close event.
if (isTauri()) {
  let savingOnClose = false
  const listener = getCurrentWindow().onCloseRequested(async event => {
    if (savingOnClose) return event.preventDefault()
    savingOnClose = true
    try {
      // A system close can arrive before change/blur, even while another save is pending.
      while (true) {
        settings.value?.commitDraft()
        members.value?.commitDraft()
        if (!audioControls.hasPendingWrites()) return
        if (!await audioControls.flushForClose()) return event.preventDefault()
      }
    } finally { savingOnClose = false }
  }).catch(reason => { error.value = String(reason) })
  onBeforeUnmount(() => { void listener.then(unlisten => unlisten?.()) })
}

async function windowAction(action: 'close' | 'minimize' | 'toggleMaximize') {
  try { await getCurrentWindow()[action]() }
  catch (reason) { error.value = String(reason) }
}

watch([active, history], () => { showHistory.value = false })
watch([panel, blocked, session], () => roomMenu.value?.hidePopover?.())
watch([panel, busy, chat], ([view, waiting, mounted], [previous]) => {
  if (waiting) return
  if (view === 'join') {
    joinInput.value?.focus({ preventScroll: true })
    return
  }
  const origin = joinOrigin
  joinOrigin = undefined
  // The original button can disappear while a dialog is open, e.g. a friend joins.
  const focused = document.activeElement
  if (view || (focused !== document.body && !focused?.closest('dialog:not([open])'))) return
  if (previous === 'join' && origin?.isConnected) origin.focus({ preventScroll: true })
  else if (mounted) mounted.focusComposer()
  else if (previous) joinButton.value?.focus({ preventScroll: true })
}, { flush: 'post' })

watch([panel, session, detailsRefresh], ([view, current], _, onCleanup) => {
  if (view !== 'connection') return
  details.value = undefined
  detailsError.value = false
  if (!current) return
  let cancelled = false
  let refresh: ReturnType<typeof setTimeout> | undefined
  onCleanup(() => { cancelled = true; clearTimeout(refresh) })
  async function readDetails() {
    try {
      const result = await invoke<ConnectionDetails>('lobby_connection_details')
      if (cancelled) return
      details.value = result
      refresh = setTimeout(readDetails, 2000)
    } catch {
      if (cancelled) return
      details.value = undefined
      detailsError.value = true
    }
  }
  void readDetails()
})
let timer: ReturnType<typeof setTimeout> | undefined
onBeforeUnmount(() => clearTimeout(timer))
function inform(message: string) {
  clearTimeout(timer)
  notice.value = message
  timer = setTimeout(() => { notice.value = '' }, 3600)
}
function openPanel(next: Panel) {
  error.value = ''
  panel.value = next
}
function clearPanel() {
  shareRequest++
  inviteError.value = ''
  confirmHostSession.value = undefined
  panel.value = ''
  error.value = ''
}
async function closePanel() {
  if (canDismissJoin.value) {
    const link = invite.value
    if (await cancelJoin() && panel.value === 'join') {
      discardInvite(link)
      clearPanel()
    }
  } else if (!busy.value && !updater.installing) {
    clearPanel()
  }
}
function askJoin(link = '') {
  if (blocked.value) return
  const focused = document.activeElement
  joinOrigin = focused instanceof HTMLElement && focused !== document.body && !focused.closest('dialog') ? focused : undefined
  confirmHostSession.value = undefined
  invite.value = link
  openPanel('join')
}
function profileSaved(updated: ProfileUpdate) {
  if (!preferences.value) return
  const onboarding = firstRun.value
  preferences.value.nickname = updated.nickname
  preferences.value.avatar = updated.avatar
  closePanel()
  if (updated.profileSyncError) error.value = updated.profileSyncError
  else if (onboarding) void connect()
  else inform('个人资料已保存')
}
async function savePeer(id: string, settings: PeerSettings) {
  try {
    await audioControls.savePeer(id, settings)
    if (peerFailure.value?.id === id) peerFailure.value = undefined
  } catch (reason) {
    peerFailure.value = { id, message: '队友收听设置未应用：' + String(reason) }
  }
}
async function enter(userSubmitted = false) {
  const link = invite.value.trim()
  if (blocked.value || !link) return
  const confirmedHostSessionId = userSubmitted ? hostRoomToClose.value : undefined
  if (await connect(link, confirmedHostSessionId) && panel.value === 'join') panel.value = ''
}
function toggleHistory(event: MouseEvent) {
  showHistory.value = !showHistory.value
  historyClick = event.detail ? { x: event.clientX, y: event.clientY, time: event.timeStamp } : undefined
}
async function joinRecent(link: string, event: MouseEvent) {
  if (blocked.value) return
  // The list slides under the pointer. A second click on the toggle must not join a room.
  if (event.detail && historyClick && event.timeStamp - historyClick.time < 500 &&
    Math.hypot(event.clientX - historyClick.x, event.clientY - historyClick.y) < 8) return
  if (active.value) askJoin(link)
  else {
    askJoin(link)
    await enter()
  }
}
function inviteOrOpenRoom() {
  if (blocked.value) return
  if (session.value?.isHost) void openShare()
  else void connect()
}
async function leaveRoom() {
  if (session.value?.isHost) openPanel('close')
  else await leave()
}
async function closeRoom() {
  if (session.value?.isHost && await leave()) panel.value = ''
}
async function copyRecovered(original: string, id: number) {
  try {
    await navigator.clipboard.writeText(original)
    inform('消息原文已复制')
  } catch {
    const element = document.getElementById(`recovered-original-${id}`)
    const selection = window.getSelection()
    if (element && selection) {
      const range = document.createRange()
      range.selectNodeContents(element)
      selection.removeAllRanges()
      selection.addRange(range)
      inform('请按 Ctrl+C 复制选中的原文')
    }
  }
}
async function openShare() {
  const current = session.value
  if (!current || blocked.value) return
  const request = ++shareRequest
  openPanel('invite')
  inviteError.value = ''
  shareLink.value = current.isHost ? '' : current.invite
  if (!current.isHost) return
  try {
    const link = await invoke<string>('share_host_invite')
    if (request === shareRequest && session.value?.id === current.id && panel.value === 'invite') shareLink.value = link
  } catch (reason) {
    if (request === shareRequest && session.value?.id === current.id && panel.value === 'invite') inviteError.value = String(reason)
  }
}
async function copyInvite() {
  if (!shareLink.value) return
  try {
    await navigator.clipboard.writeText(shareLink.value)
    closePanel()
    inform('邀请链接已复制')
  } catch {
    copyInput.value?.select()
    inviteError.value = '请按 Ctrl+C 复制已选中的邀请链接。'
  }
}
function dismissBanner() {
  if (visibleFailures.value) {
    error.value = ''
    peerFailure.value = undefined
    dismissedAudioError.value = audioControls.writeError
  } else if (offline.value) offline.value = ''
  else dismissedShortcutError.value = preferences.value?.shortcutError
}
watch(() => session.value?.id, () => {
  shareLink.value = ''
}, { flush: 'sync' })
watch(offline, message => {
  if (message && ['invite', 'close', 'connection'].includes(panel.value)) panel.value = ''
})
</script>

<template>
  <div class="app-shell" :class="{ 'in-call': active, 'show-history': showHistory }">
    <header class="masthead" data-tauri-drag-region="deep">
      <div class="brand">
        <img src="/grovecall.png" width="23" height="23" alt="" draggable="false" />
        <strong>友声</strong><span>GroveCall</span>
      </div>
      <button type="button" class="icon-button more" aria-label="更多操作" title="更多操作" :disabled="blocked" popovertarget="room-menu">
        <Ellipsis aria-hidden="true" />
      </button>
      <div id="room-menu" ref="roomMenu" class="tray-menu" popover="auto" data-tauri-drag-region="false" @click="roomMenu?.hidePopover?.()">
        <button v-if="session" type="button" @click="openPanel('connection')"><Signal />房间连接详情</button>
        <button type="button" @click="openPanel('audio')"><Settings />软件设置</button>
        <button v-if="session" type="button" class="leave" @click="leaveRoom"><Power />{{ session.isHost ? '关闭房间' : '退出房间' }}</button>
        <button v-else type="button" @click="inviteOrOpenRoom"><Power />开启房间</button>
      </div>
    </header>

    <main class="main-view">
      <div v-if="banner" class="alert" role="alert">
        <CircleAlert aria-hidden="true" /><span>{{ banner }}</span>
        <button class="icon-button" aria-label="关闭提示" @click="dismissBanner"><X aria-hidden="true" /></button>
      </div>
      <div v-if="updater.available && updater.enabled && dismissedUpdate !== updater.available.version" class="alert update-banner" role="status">
        <span>友声 {{ updater.available.version }} 可以更新了</span>
        <button class="text-button" :disabled="blocked" @click="openPanel('updates')">查看更新</button>
        <button class="icon-button" aria-label="稍后提醒" @click="dismissedUpdate = updater.available.version"><X aria-hidden="true" /></button>
      </div>

      <div v-if="active && snapshot && session" :key="session.id" class="workspace">
        <Chat ref="chat" v-model="draft" :session-id="session.id" :snapshot="snapshot" :host="session.isHost" :outbox="outbox" :busy="blocked"
          @send="sendChat" @restore="restoreAttempt" @dismiss="removeAttempt"
          @edit-profile="openPanel('profile')" @leave="leaveRoom" />
        <Members ref="members" :snapshot="snapshot" :speakers="speakers" :peers="preferences?.peers ?? {}" :controls="audioControls" :busy="blocked"
          @invite="openShare" @edit-profile="openPanel('profile')" @save="savePeer" />
      </div>
      <div v-else class="home-view">
        <section class="home-hero" aria-labelledby="home-title" :inert="showHistory">
          <div>
            <h1 id="home-title">我的房间</h1>
            <p class="home-status" :class="{ 'is-live': session?.isHost }" role="status">{{ homeStatus }}</p>
            <div class="room-actions">
              <button class="button primary room-action" :disabled="blocked" :aria-haspopup="session?.isHost ? 'dialog' : undefined" @click="inviteOrOpenRoom">
                <component :is="inviteAction.icon" aria-hidden="true" :class="{ 'room-spinner': !session && busy }" />
                {{ inviteAction.title }}
              </button>
              <button ref="joinButton" class="button secondary room-action" :disabled="blocked" aria-haspopup="dialog" @click="askJoin()">
                <Link2 aria-hidden="true" />加入房间
              </button>
            </div>
          </div>
        </section>
        <section v-if="recovery.length && !showHistory" id="chat-recovery" class="history" aria-labelledby="recovery-title">
          <header class="history-heading"><h2 id="recovery-title">待恢复的消息</h2></header>
          <ul class="history-list">
            <li v-for="item in recovery" :key="item.id" class="recovery-item">
              <p><strong>{{ item.kind === 'draft' ? '未发送草稿' : '发送未确认' }}</strong><span>{{ item.roomName }}</span></p>
              <p :id="`recovered-original-${item.id}`" class="recovery-original">{{ item.original }}</p>
              <div>
                <button type="button" class="text-button" @click="copyRecovered(item.original, item.id)">复制原文</button>
                <button type="button" class="text-button" @click="removeRecovery(item.id)">移除</button>
              </div>
            </li>
          </ul>
        </section>
        <section class="history" aria-labelledby="history-title">
          <header class="history-heading">
            <h2 id="history-title">历史房间</h2>
            <button v-if="history.length > recentCount" class="text-button history-more" :aria-expanded="showHistory" aria-controls="room-history" @click="toggleHistory">
              {{ showHistory ? '收起' : '查看全部' }}<ChevronDown aria-hidden="true" />
            </button>
          </header>
          <div v-if="historyError" class="history-empty" role="alert">读取历史房间失败。<button class="text-button" @click="refreshHistory">重试</button></div>
          <ul v-else-if="visibleHistory.length" id="room-history" class="history-list">
            <li v-for="entry in visibleHistory" :key="entry.hostId" class="past-room">
              <PlayerAvatar :name="entry.nickname" />
              <div><b>{{ entry.nickname }} 的房间</b><time :datetime="new Date(entry.lastJoinedAt).toISOString()">{{ historyDate.format(entry.lastJoinedAt) }}</time></div>
              <button class="rejoin" :disabled="blocked" :aria-label="'加入' + entry.nickname + '的房间'" @click="joinRecent(entry.invite, $event)">加入</button>
            </li>
          </ul>
          <p v-else class="history-empty" :role="historyLoading ? 'status' : undefined">
            <History aria-hidden="true" />{{ historyLoading ? '正在读取历史房间…' : '加入过的好友房间会显示在这里。' }}
          </p>
        </section>
      </div>
    </main>

    <footer class="control-bar" aria-label="个人和通话控制">
      <p v-if="active && voice.message" class="voice-detail" role="status">{{ voice.message }}</p>
      <div class="control-row">
        <div class="personal-controls">
          <button type="button" class="profile-edit" :disabled="!preferences || blocked" aria-label="编辑个人资料" aria-haspopup="dialog" title="编辑个人资料" @click="openPanel('profile')">
            <PlayerAvatar class="mine" :name="myName" :avatar="preferences?.avatar" person />
            <span class="nickname">{{ myName }}</span>
          </button>
          <span class="divider" aria-hidden="true"></span>
          <button type="button" class="settings-link" :disabled="!preferences || blocked" aria-label="软件设置" aria-haspopup="dialog" @click="openPanel('audio')">
            <Settings aria-hidden="true" /><span>软件设置</span>
          </button>
        </div>
        <div v-if="active" class="voice-status">
          <button type="button" class="connection" :class="{ online: inVoice }" :title="callDeviceError ? '打开声音设置' : '查看房间连接详情'"
            aria-haspopup="dialog" @click="openPanel(callDeviceError ? 'audio' : 'connection')">
            <Signal aria-hidden="true" /><span role="status">{{ voiceLabel }}</span><ChevronRight aria-hidden="true" />
          </button>
          <button v-if="canRetryVoice" type="button" :disabled="blocked || retryingVoice" class="text-button retry-voice" @click="retryVoice">
            <RotateCw aria-hidden="true" />重试语音
          </button>
        </div>
        <RoomAudioControls :controls="audioControls" :dialog-open="!!panel || firstRun" />
      </div>
      <Transition name="notice"><div v-if="notice" class="toast" role="status"><Clipboard aria-hidden="true" />{{ notice }}</div></Transition>
    </footer>

    <Teleport :to="windowBar ?? 'body'" :disabled="!windowBar">
      <div class="window-controls" role="group" aria-label="窗口控制">
        <button type="button" aria-label="关闭窗口" title="关闭窗口" @click="windowAction('close')"><X /></button>
        <button type="button" aria-label="最小化" title="最小化" @click="windowAction('minimize')"><Minus /></button>
        <button type="button" aria-label="最大化或还原" title="最大化或还原" @click="windowAction('toggleMaximize')"><Maximize2 /></button>
      </div>
    </Teleport>
    <Transition name="sheet">
      <ProfileEditor v-if="editingProfile && preferences" :preferences="preferences" :first-run="firstRun" @quit="windowAction('close')" @close="closePanel" @saved="profileSaved" />
      <SettingsDialog v-else-if="(panel === 'audio' || panel === 'updates' || panel === 'diagnostics') && preferences" ref="settings" :tab="panel" :level="level"
        :speaking="!!snapshot && speakers.includes(snapshot.selfId)" :connected="inVoice" :preview-error="previewError" :call-device-error="callDeviceError"
        :call-input-active="voice.inputActive"
        :updater="updater" :controls="audioControls" :peer-error="peerFailure?.message" @tab="panel = $event" @close="closePanel" />
      <Dialog v-else-if="panel" :key="panel" :title="panelTitles[panel]" :dismissible="!busy || canDismissJoin" @close="closePanel">
        <div v-if="panel === 'connection'">
          <div>
            <p v-if="detailsError" class="dialog-desc" role="status">暂时无法读取连接信息，请刷新重试。</p>
            <p v-else-if="!details" class="dialog-desc" role="status">正在读取连接信息…</p>
            <dl v-if="details || lastChatReceipt" class="connection-facts">
              <template v-if="details">
                <div><dt>连接方式</dt><dd>{{ transportLabels[details.transport] }}</dd></div>
                <div v-if="details.transport !== 'local'"><dt>和房主的网络往返时间</dt><dd>{{ rttLabel(details.rttMs) }}</dd></div>
                <template v-if="hostLinks">
                  <div><dt>已认证连接</dt><dd>直连 {{ hostLinks.direct }} · 中继 {{ hostLinks.relay }} · 待确定 {{ hostLinks.unknown }}</dd></div>
                  <div v-if="hostLinks.direct"><dt>直连往返 · 发送</dt><dd>{{ routeLabel(hostLinks.directMaxRttMs, hostLinks.directSendKbps) }}</dd></div>
                  <div v-if="hostLinks.relay"><dt>中继往返 · 发送</dt><dd>{{ routeLabel(hostLinks.relayMaxRttMs, hostLinks.relaySendKbps) }}</dd></div>
                  <div><dt>本机 QUIC 数据报积压</dt><dd>{{ hostLinks.staleLinks ? '数据不全' : byteCount.format(hostLinks.queuedDatagramBytes) + ' B' }}</dd></div>
                  <div v-if="hostLinks.oldestSampleAgeMs !== null"><dt>最早采样</dt><dd>{{ (hostLinks.oldestSampleAgeMs / 1000).toFixed(1) }} 秒前<span v-if="hostLinks.staleLinks"> · {{ hostLinks.staleLinks }} 条已过期</span></dd></div>
                </template>
              </template>
              <div v-if="lastChatReceipt"><dt>最近一条文字消息</dt>
                <dd>{{ lastChatReceipt.elapsedMs === undefined ? '等待房主确认' : (lastChatReceipt.confirmed ? '房主已确认' : '未确认') + ' · ' + lastChatReceipt.elapsedMs + ' ms' }}</dd></div>
            </dl>
            <p v-if="stalledLinks" class="dialog-desc relay-warning" role="status">{{ hostLinks ? stalledLinks + ' 条连接' : '与房主的连接' }}已连续至少 4 秒未收到数据，语音可能中断。</p>
            <p v-else-if="hostLinks?.relayPressure" class="dialog-desc relay-warning" role="status">{{ hostLinks.slowRelayLinks }} 条中继连接持续变慢，共用的中继路径可能拥堵。</p>
            <p v-else-if="hostLinks?.slowRelayLinks" class="dialog-desc">1 条中继连接持续变慢。</p>
            <p v-else-if="highRtt" class="dialog-desc relay-warning" role="status">当前网络往返时间较长，通话可能有明显延迟。</p>
            <p v-else-if="hostLinks?.relay && hostLinks.sampledRelayLinks < hostLinks.relay" class="dialog-desc">中继样本不足，正在收集数据。</p>
            <template v-if="hostLinks">
              <p class="dialog-desc">每 2 秒刷新。显示最长往返时间和 QUIC 发送速率合计，新连接和刚切换路径的连接暂不计入速率。积压仅统计本机数据报队列。</p>
            </template>
            <p v-if="details?.mediaReceiveRetrying" class="dialog-desc">本机语音发送正在恢复，文字聊天可继续使用。</p>
          </div>
          <footer class="dialog-actions"><button class="button" :disabled="!details && !detailsError" @click="detailsRefresh++">刷新</button></footer>
        </div>
        <form v-else-if="panel === 'join'" class="join-form" @submit.prevent="enter(true)">
          <p v-if="hostRoomToClose" class="dialog-desc">加入成功后会关闭你的房间，当前成员会断开连接。</p>
          <p v-else-if="active" class="dialog-desc">加入成功后会退出当前房间。</p>
          <label class="field">好友的邀请链接<input ref="joinInput" v-model.trim="invite" required autofocus spellcheck="false" placeholder="粘贴友声邀请链接" :disabled="busy" /></label>
          <p v-if="error" class="form-error" role="alert">{{ error }}</p>
          <p v-if="joinFeedback" class="dialog-desc" role="status">{{ joinFeedback }}</p>
          <footer class="dialog-actions">
            <button class="button" type="button" :disabled="busy && !canDismissJoin" @click="closePanel">取消</button>
            <button class="button tinted" :disabled="blocked || !invite.trim()">{{ busy ? '正在加入…' : hostRoomToClose ? '关闭并加入' : '加入房间' }}</button>
          </footer>
        </form>
        <div v-else-if="panel === 'invite'">
          <label class="field">邀请链接<input ref="copyInput" :value="shareLink" :placeholder="inviteError ? '' : '正在准备邀请链接…'" readonly @focus="copyInput?.select()" /></label>
          <p v-if="inviteError" class="form-error" role="alert">{{ inviteError }}</p>
          <footer class="dialog-actions">
            <button class="button" type="button" @click="closePanel">关闭</button>
            <button class="button tinted" :disabled="!shareLink" @click="copyInvite"><Copy aria-hidden="true" />复制链接</button>
          </footer>
        </div>
        <div v-else-if="panel === 'close'">
          <p class="dialog-desc">关闭后，房间里的所有成员都会断开连接。</p>
          <p v-if="error" class="form-error" role="alert">{{ error }}</p>
          <footer class="dialog-actions">
            <button class="button" autofocus :disabled="busy" @click="closePanel">取消</button>
            <button class="button danger" :disabled="busy" @click="closeRoom">关闭房间</button>
          </footer>
        </div>
      </Dialog>
    </Transition>
  </div>
</template>

<style scoped>
.relay-warning { color: var(--danger); font-weight: 600; }
.recovery-item { padding: 14px 18px; font-size: 13px; }
.recovery-item + .recovery-item { border-top: 1px solid var(--line); }
.recovery-item span { margin-inline-start: 8px; color: var(--muted); }
.recovery-original { margin: 6px 0; white-space: pre-wrap; overflow-wrap: anywhere; user-select: text; }
.recovery-item .text-button + .text-button { margin-inline-start: 12px; }
</style>
