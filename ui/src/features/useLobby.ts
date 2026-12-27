import { computed, onBeforeUnmount, onMounted, ref, shallowRef } from 'vue'
import { invoke, isTauri } from '@tauri-apps/api/core'
import { listen, type UnlistenFn } from '@tauri-apps/api/event'
import type { LobbyEvent, Preferences, RecentRoom, RoomUpdate, Session, Snapshot, SnapshotUpdate, VoiceStatus } from '../model'

interface RoomSession {
  session: Session
  snapshot: Snapshot
  updates: RoomUpdate[]
}

interface RoomOpening {
  id: string
  snapshot?: Snapshot
  updates: RoomUpdate[]
  offline?: string
  error?: string
  cancellation?: Promise<boolean>
}

const syncFailure = '房间同步失败，请重新加入房间'

function deviceMessage(status: VoiceStatus, muted: boolean) {
  const device = status.direction === 'output' ? '扬声器' : status.direction === 'input' ? '麦克风' : '音频设备'
  if (status.inputActive) {
    const problem = status.direction === 'output' ? '扬声器不可用' : `重新打开${device}失败`
    return problem + (muted ? '，原麦克风已静音。' : '，原麦克风仍可能发送声音。')
  }
  if (status.stage === 'legacy_selection' || status.stage === 'invalid_selection') {
    return `保存的${device}标识已失效，请在声音设置中重新选择。`
  }
  return `${device}不可用，请检查设备或在声音设置中重新选择。`
}

function drain(updates: RoomUpdate[], previous?: Snapshot) {
  if (updates.length > 1) updates.sort((a, b) => a.sequence - b.sequence)
  let next = previous
  for (const update of updates) {
    if (update.type === 'checkpoint' || update.sequence <= (next?.sequence ?? 1)) continue
    if (isComplete(update)) next = update
    else if (next) next = applyDelta(update, next) ?? next
  }
  // A late baseline may unlock the entire queue. Bound only the unresolved tail.
  while (updates.length && next && updates[0].sequence <= next.sequence) updates.shift()
  if (updates.length > 64) updates.splice(0, updates.length - 64)
  return next
}

function isComplete(update: SnapshotUpdate): update is Snapshot {
  return update.messagesAfter === undefined && !!update.members?.every(member => member.avatar !== undefined)
}

function applyDelta(update: SnapshotUpdate, previous: Snapshot): Snapshot | undefined {
  if (update.sequence !== previous.sequence + 1) return
  const { messagesAfter, retainedMessageCount, ...snapshot } = update
  let messages = snapshot.messages
  if (messagesAfter !== undefined) {
    if (previous.messages.at(-1)?.id !== messagesAfter) return
    messages = messages.length
      ? previous.messages.concat(messages).slice(-retainedMessageCount)
      : previous.messages
  }
  let members = previous.members
  if (snapshot.members) {
    const avatars = new Map(previous.members.map(member => [member.id, member.avatar]))
    members = snapshot.members.map(member => member.avatar === undefined
      ? { ...member, avatar: avatars.get(member.id) }
      : member)
  } else if (snapshot.membersVersion !== previous.membersVersion) return
  return { ...snapshot, members, messages }
}

export function useLobby(openInvite: (link: string) => void, preserveChat?: (room: Snapshot) => void) {
  const preferences = ref<Preferences>()
  const current = shallowRef<RoomSession>()
  const session = computed(() => current.value?.session)
  const snapshot = computed(() => current.value?.snapshot)
  const active = computed(() => !!current.value && (!current.value.session.isHost || current.value.snapshot.members.length > 1))
  const ready = ref(false)
  const history = ref<RecentRoom[]>([])
  const historyLoading = ref(false)
  const historyError = ref('')
  const busy = ref(false)
  const offline = ref('')
  const error = ref('')
  const lastSpeakers = ref<string[]>([])
  const silent: string[] = []
  const speakers = computed(() => snapshot.value?.voiceUnavailable || snapshot.value?.voicePending ? silent : lastSpeakers.value)
  const level = ref(0)
  const localVoice = ref<VoiceStatus>({ state: 'disconnected' })
  const voice = computed<VoiceStatus>(() => {
    const room = snapshot.value
    if (room?.voiceUnavailable) return { state: 'failed', message: room.voiceUnavailable }
    if (room?.voicePending) return { state: 'reconnecting', message: room.voicePending }
    const status = localVoice.value
    if (status.state === 'device-error') {
      return { ...status, message: deviceMessage(status, !!preferences.value?.audio?.muted) }
    }
    return localVoice.value
  })
  // DeviceRecovery owns local retries. A lobby retry would replace the live RTC session.
  const canRetryVoice = computed(() => !snapshot.value?.voiceUnavailable && !snapshot.value?.voicePending &&
    ['error', 'failed', 'disconnected'].includes(voice.value.state))
  const previewError = ref('')
  const joinStatus = ref<'waiting' | 'cancelling' | 'finishing'>()
  const confirmHostSession = ref<string>()
  const voiceRetry = shallowRef<{ sessionId: string }>()
  const retryingVoice = computed(() => !!voiceRetry.value && voiceRetry.value.sessionId === session.value?.id)
  const inVoice = computed(() => ['connected', 'online', 'ready'].includes(voice.value.state))
  const voiceLabel = computed(() => {
    if (inVoice.value) return '语音已连接'
    if (voice.value.state === 'connecting') return '正在连接语音'
    if (voice.value.state === 'reconnecting') return '语音重新连接中'
    if (voice.value.state === 'device-error') return '音频设备不可用'
    if (['error', 'failed'].includes(voice.value.state)) return '语音连接失败'
    return '语音未连接'
  })
  const removers: UnlistenFn[] = []
  let disposed = false
  let historyVersion = 0
  let manuallyClosed = false
  let restoreWhenIdle = false
  let pending: RoomOpening | undefined
  let joining: Promise<boolean> | undefined
  let leaving: string | undefined
  let resync: { through: number; timer: ReturnType<typeof setTimeout> } | undefined

  async function refreshHistory() {
    const version = ++historyVersion
    historyLoading.value = true
    historyError.value = ''
    try {
      const rooms = await invoke<RecentRoom[]>('list_room_history')
      if (version === historyVersion) history.value = rooms
    } catch (reason) {
      if (version === historyVersion) historyError.value = String(reason)
    } finally {
      if (version === historyVersion) historyLoading.value = false
    }
  }

  function clearSession() {
    stopResync()
    voiceRetry.value = undefined
    confirmHostSession.value = undefined
    current.value = undefined
    lastSpeakers.value = []
    level.value = 0
    localVoice.value = { state: 'disconnected' }
  }

  function restoreHost() {
    if (busy.value || !restoreWhenIdle) return
    restoreWhenIdle = false
    if (!manuallyClosed && !current.value) void run(() => openSession(undefined, true))
  }

  function disconnected(message: string, isHost: boolean) {
    clearSession()
    offline.value = message || '房间连接已断开'
    if (!isHost) {
      restoreWhenIdle = true
      restoreHost()
    }
  }

  function stopResync() {
    if (resync) clearTimeout(resync.timer)
    resync = undefined
    if (error.value === syncFailure) error.value = ''
  }

  function requestResync(sessionId: string, through: number) {
    if (resync || disposed) return
    const failed = () => {
      if (resync !== request || session.value?.id !== sessionId) return
      // Keep this gap registered until a full frame or late deltas cover it.
      clearTimeout(request.timer)
      error.value = syncFailure
    }
    // A command acknowledgement alone does not guarantee receipt of the new snapshot.
    const request = { through, timer: setTimeout(failed, 10_000) }
    resync = request
    void invoke('lobby_action', { sessionId, action: { type: 'resync' } }).catch(failed)
  }

  function publish(room: RoomSession) {
    const { updates } = room
    const next = drain(updates, room.snapshot) ?? room.snapshot
    if (room !== current.value || next !== room.snapshot) current.value = { ...room, snapshot: next }
    if (resync && next.sequence >= resync.through) stopResync()
    if (updates.length) requestResync(room.session.id, updates[0].sequence)
  }

  function eventReceived(event: LobbyEvent) {
    if (pending?.id === event.sessionId) {
      if (event.type === 'snapshot' || event.type === 'checkpoint') {
        pending.updates.push(event)
        pending.snapshot = drain(pending.updates, pending.snapshot)
      } else if (event.type === 'offline') pending.offline = event.message || '房间连接已断开'
      else pending.error = event.message
      return
    }
    const room = current.value
    if (!room || room.session.id !== event.sessionId) return
    if (event.type === 'snapshot' || event.type === 'checkpoint') {
      if (event.sequence <= room.snapshot.sequence) return
      if (event.type === 'checkpoint' && event.sequence <= (room.updates.at(-1)?.sequence ?? 0)) return
      room.updates.push(event)
      publish(room)
    } else if (event.type === 'offline') {
      if (leaving !== room.session.id) preserveChat?.(room.snapshot)
      disconnected(event.message, room.session.isHost)
    } else error.value = event.message
  }

  async function subscribe<T>(name: string, handle: (payload: T) => void) {
    const off = await listen<T>(name, event => handle(event.payload))
    if (disposed) off()
    else removers.push(off)
  }

  onMounted(async () => {
    if (!isTauri()) return
    try {
      let pendingInvite = ''
      await Promise.all([
        subscribe<LobbyEvent>('lobby-event', eventReceived),
        subscribe<VoiceStatus>('voice-status', status => {
          localVoice.value = status
          if ((status.state === 'device-error' && !status.inputActive) ||
              ['error', 'failed', 'disconnected', 'idle'].includes(status.state)) {
            lastSpeakers.value = []
            level.value = 0
          }
        }),
        subscribe<string>('voice-preview-error', message => { previewError.value = message }),
        subscribe<{ level: number }>('voice-level', e => { level.value = e.level }),
        subscribe<string[]>('speakers', ids => { lastSpeakers.value = ids }),
        subscribe<string>('invite-open', link => { if (ready.value) openInvite(link); else pendingInvite = link }),
      ])
      preferences.value = await invoke<Preferences>('get_preferences')
      const startupInvite = await invoke<string | null>('take_invite')
      ready.value = true
      void refreshHistory()
      if (preferences.value.nickname.trim()) void connect()
      const link = pendingInvite || startupInvite
      if (link) openInvite(link)
    } catch (reason) { error.value = String(reason) }
  })
  onBeforeUnmount(() => { disposed = true; stopResync(); removers.forEach(off => off()) })

  async function openSession(invite?: string, keepNotice = false, confirmedHostSessionId?: string) {
    if (!preferences.value?.nickname.trim()) throw new Error('请先设置昵称')
    confirmHostSession.value = undefined
    const attempt: RoomOpening = { id: crypto.randomUUID(), updates: [] }
    pending = attempt
    if (invite) joinStatus.value = 'waiting'
    try {
      const args = { sessionId: attempt.id }
      const result = await invoke<Session & { snapshot: Snapshot; history?: RecentRoom[]; historyError?: string }>(
        invite ? 'join_lobby' : 'host_lobby', invite ? { ...args, invite, confirmedHostSessionId } : args,
      )
      // History is already committed, even if the new socket has since closed.
      if (result.history) {
        ++historyVersion
        history.value = result.history
        historyError.value = ''
        historyLoading.value = false
      }
      if (attempt.cancellation && await attempt.cancellation) return false
      if (attempt.offline) {
        disconnected(attempt.offline, result.isHost)
        throw new Error(attempt.offline)
      }
      const { id, isHost, invite: acceptedInvite } = result
      voiceRetry.value = undefined
      stopResync()
      publish({
        session: { id, isHost, invite: acceptedInvite, sourceInvite: invite },
        snapshot: attempt.snapshot ?? result.snapshot,
        updates: attempt.updates,
      })
      if (!keepNotice) offline.value = ''
      if (attempt.error) error.value = attempt.error
      if (result.historyError) error.value = result.historyError
      return true
    } catch (reason) {
      if (attempt.cancellation && await attempt.cancellation) return false
      if (invite && typeof reason === 'object' && reason && 'confirmationRequired' in reason) {
        const room = session.value
        if (room?.isHost && reason.confirmationRequired === room.id) {
          confirmHostSession.value = room.id
          return false
        }
        throw new Error('房间已切换，请重新确认')
      }
      throw reason
    } finally {
      pending = undefined
      joinStatus.value = undefined
    }
  }

  async function run(operation: () => Promise<boolean | void>) {
    if (busy.value) return false
    busy.value = true
    error.value = ''
    try {
      return (await operation()) !== false
    } catch (reason) { error.value = reason instanceof Error ? reason.message : String(reason); return false }
    finally {
      busy.value = false
      restoreHost()
    }
  }

  function connect(invite?: string, confirmedHostSessionId?: string) {
    if (busy.value) return Promise.resolve(false)
    if (!invite) return run(() => {
      manuallyClosed = false
      return openSession()
    })
    const task = run(() => openSession(invite, false, confirmedHostSessionId))
    joining = task
    void task.then(() => { if (joining === task) joining = undefined })
    return task
  }

  function requestJoinCancellation() {
    const attempt = pending
    if (!attempt || !joinStatus.value) return Promise.resolve(false)
    if (attempt.cancellation) return attempt.cancellation
    joinStatus.value = 'cancelling'
    attempt.cancellation = invoke<boolean>('cancel_join', { sessionId: attempt.id }).then(cancelled => {
      if (!cancelled) joinStatus.value = 'finishing'
      return cancelled
    }, reason => {
      attempt.cancellation = undefined
      joinStatus.value = 'waiting'
      error.value = String(reason)
      return false
    })
    return attempt.cancellation
  }

  async function cancelJoin() {
    const task = joining
    const cancelled = await requestJoinCancellation()
    if (cancelled) await task
    return cancelled
  }

  async function leave() {
    const room = session.value
    if (!room) return false
    if (joining) {
      const task = joining
      await requestJoinCancellation()
      await task
      if (session.value?.id !== room.id) return false
    }
    return run(async () => {
      leaving = room.id
      try {
        await invoke('leave_lobby', { sessionId: room.id })
        clearSession()
        offline.value = ''
        if (room.isHost) manuallyClosed = true
        else restoreWhenIdle = true
      } finally { leaving = undefined }
    })
  }

  async function retryVoice() {
    const room = session.value
    if (!room || !active.value || !canRetryVoice.value || busy.value || retryingVoice.value) return
    const request = { sessionId: room.id }
    voiceRetry.value = request
    const currentRequest = () => !disposed && voiceRetry.value === request && session.value?.id === request.sessionId
    error.value = ''
    try {
      await invoke('lobby_action', { sessionId: room.id, action: { type: 'retryVoice' } })
    } catch (reason) {
      if (currentRequest() && !busy.value) error.value = reason instanceof Error ? reason.message : String(reason)
    } finally {
      if (currentRequest()) voiceRetry.value = undefined
    }
  }

  return { preferences, session, snapshot, ready, busy, offline, error, speakers, level, voice, previewError,
    active, inVoice, voiceLabel, connect, joinStatus, confirmHostSession, cancelJoin, leave, canRetryVoice, retryVoice, retryingVoice, history, historyLoading, historyError, refreshHistory }
}
