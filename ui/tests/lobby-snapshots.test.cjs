const assert = require('node:assert/strict')
const { readFileSync } = require('node:fs')
const { join } = require('node:path')
const { test } = require('node:test')
const { ModuleKind, ScriptTarget, transpileModule } = require('typescript')
const vue = require('vue')

const source = readFileSync(join(__dirname, '../src/features/useLobby.ts'), 'utf8')
const compiled = transpileModule(source, {
  compilerOptions: { module: ModuleKind.CommonJS, target: ScriptTarget.ES2022 },
}).outputText

function feature(name, modules) {
  const text = name === 'useLobby' ? compiled : transpileModule(
    readFileSync(join(__dirname, `../src/features/${name}.ts`), 'utf8'),
    { compilerOptions: { module: ModuleKind.CommonJS, target: ScriptTarget.ES2022 } },
  ).outputText
  const exports = {}
  new Function('require', 'exports', text)(name => modules[name], exports)
  return exports
}

async function createLobby(overrides = {}) {
  const handlers = new Map()
  const openings = []
  const chats = []
  const calls = []
  const sequences = new Map()
  const commands = {
    get_preferences: () => ({ nickname: '' }),
    take_invite: () => null,
    list_room_history: () => [],
    host_lobby: open,
    join_lobby: open,
    lobby_action(args) {
      const reply = Promise.withResolvers()
      chats.push({ args, ...reply })
      return reply.promise
    },
    leave_lobby() {},
    ...overrides,
  }
  function open(args) {
    const reply = Promise.withResolvers()
    openings.push({ id: args.sessionId, args, reply })
    return reply.promise
  }
  let mounted
  const modules = {
    vue: { ...vue, onMounted: callback => { mounted = callback }, onBeforeUnmount() {} },
    '@tauri-apps/api/core': {
      isTauri: () => true,
      invoke: async (command, args) => {
        calls.push({ command, args })
        return commands[command](args)
      },
    },
    '@tauri-apps/api/event': {
      listen: async (name, callback) => {
        handlers.set(name, payload => callback({ payload }))
        return () => handlers.delete(name)
      },
    },
  }
  const { useLobby } = feature('useLobby', modules)
  let preserveChat = () => {}
  const lobby = useLobby(() => {}, room => preserveChat(room))
  await mounted()
  lobby.preferences.value.nickname = 'Guest'
  return {
    lobby,
    chats,
    calls,
    chat() {
      const { useChat } = feature('useChat', modules)
      const chat = useChat(lobby.session, lobby.snapshot, () => !lobby.active.value || lobby.busy.value, lobby.error)
      preserveChat = chat.preserve
      return chat
    },
    open(invite, confirmedHostSessionId) {
      const connected = lobby.connect(invite, confirmedHostSessionId)
      const { id, args, reply } = openings.at(-1)
      sequences.set(id, 1)
      return {
        id,
        args,
        connected,
        accept: (snapshot, extra = {}) => reply.resolve({
          id, isHost: !invite, invite: invite ?? 'local', snapshot: { sequence: 1, ...snapshot }, ...extra,
        }),
        reject: reply.reject,
      }
    },
    emit(sessionId, event) {
      if (event.type === 'snapshot') {
        const sequence = event.sequence ?? sequences.get(sessionId) + 1
        sequences.set(sessionId, Math.max(sequence, sequences.get(sessionId)))
        event = { ...event, sequence }
      }
      handlers.get('lobby-event')({ ...event, sessionId })
    },
    push: (name, payload) => handlers.get(name)(payload),
  }
}

function message(index) {
  return { id: String(index), authorId: 'host', authorName: 'Host', text: `message ${index}`, time: index }
}

function snapshot(messages, members = [{ id: 'host', name: 'Host', avatar: 'picture' }]) {
  return {
    type: 'snapshot', roomProtocol: 3, roomId: 'room', roomName: 'Room', membersVersion: 1,
    ownerId: 'host', ownerNickname: 'Host', selfId: 'host',
    members, messages,
  }
}

function chatDelta(sequence) {
  const { members, ...update } = snapshot([message(sequence)])
  return { ...update, sequence, messagesAfter: String(sequence - 1), retainedMessageCount: sequence }
}

test('early deltas merge in order using only the reply as their baseline', async () => {
  const { lobby, open, emit, chats } = await createLobby()
  const opening = open()
  const baseline = snapshot([message(1)])
  emit(opening.id, { ...snapshot([]), sequence: 1 })
  emit(opening.id, { ...chatDelta(3), membersVersion: 2, voiceUnavailable: 'down' })
  emit(opening.id, {
    ...snapshot([message(2)], [{ id: 'host', name: 'Renamed' }]),
    sequence: 2, membersVersion: 2, messagesAfter: '1', retainedMessageCount: 2,
  })
  opening.accept(baseline)
  assert.equal(await opening.connected, true)
  assert.deepEqual(lobby.snapshot.value.messages, [message(1), message(2), message(3)])
  assert.deepEqual(lobby.snapshot.value.members, [{ id: 'host', name: 'Renamed', avatar: 'picture' }])
  assert.equal(lobby.voice.value.message, 'down')
  assert.equal(chats.length, 0)
})

test('chat and voice updates reuse the roster, late frames cannot undo changes', async () => {
  const { lobby, open, emit } = await createLobby()
  const room = open()
  room.accept(snapshot([message(1)]))
  await room.connected
  const members = lobby.snapshot.value.members
  emit(room.id, chatDelta(2))
  emit(room.id, { ...chatDelta(3), voicePending: 'cleaning' })
  assert.equal(lobby.snapshot.value.members, members)
  emit(room.id, { ...snapshot([message(1)]), sequence: 1 })
  assert.equal(lobby.snapshot.value.messages.at(-1).id, '3')
  assert.equal(lobby.voice.value.message, 'cleaning')
})

test('a gap requests one complete snapshot and resumes chat, roster and voice', async () => {
  const { lobby, open, emit, chats } = await createLobby()
  const room = open('invite')
  emit(room.id, chatDelta(3))
  room.accept(snapshot([message(1)]))
  await room.connected
  emit(room.id, { ...chatDelta(4), membersVersion: 2, voiceUnavailable: 'down' })
  assert.deepEqual(chats.map(call => call.args), [{ sessionId: room.id, action: { type: 'resync' } }])
  const members = [{ id: 'host', name: 'Renamed', avatar: '' }]
  emit(room.id, { ...snapshot([1, 2, 3, 4].map(message), members), membersVersion: 2, voiceUnavailable: 'down' })
  chats[0].reject('late error')
  await new Promise(setImmediate)
  assert.equal(lobby.error.value, '')
  assert.equal(lobby.voice.value.message, 'down')
  assert.deepEqual(lobby.snapshot.value.members, members)
  emit(room.id, { ...chatDelta(5), sequence: 6, membersVersion: 2 })
  assert.deepEqual(lobby.snapshot.value.messages, [1, 2, 3, 4, 5].map(message))
})

test('a full queue drains a late baseline before trimming, even before admission', async t => {
  t.mock.timers.enable({ apis: ['setTimeout'] })
  for (const early of [false, true]) {
    const { lobby, open, emit, chats } = await createLobby()
    const room = open('invite')
    const admit = async () => {
      room.accept(snapshot([message(1)]))
      await room.connected
    }
    if (!early) await admit()
    for (let i = 4; i <= 67; i++) emit(room.id, chatDelta(i))
    emit(room.id, { ...snapshot([1, 2, 3].map(message)), sequence: 3 })
    if (early) await admit()
    assert.equal(lobby.snapshot.value.sequence, 67)
    assert.deepEqual(lobby.snapshot.value.messages, Array.from({ length: 67 }, (_, i) => message(i + 1)))
    assert.equal(chats.length, early ? 0 : 1)
    t.mock.timers.tick(15_000)
    assert.equal(lobby.error.value, '')
  }
})

test('failed recovery stays bounded until the gap closes, then a new gap can recover', async () => {
  const { lobby, open, emit, chats } = await createLobby()
  const room = open('invite')
  room.accept(snapshot([message(1)]))
  await room.connected
  for (let i = 3; i <= 13; i++) {
    emit(room.id, chatDelta(i))
    chats.at(-1).reject('failed')
    await new Promise(setImmediate)
    assert.match(lobby.error.value, /重新加入/)
  }
  assert.equal(chats.length, 1)
  emit(room.id, chatDelta(2))
  assert.equal(lobby.snapshot.value.sequence, 13)
  assert.equal(lobby.error.value, '')
  emit(room.id, chatDelta(15))
  assert.equal(chats.length, 2)
  emit(room.id, chatDelta(14))
  assert.equal(lobby.snapshot.value.sequence, 15)
})

test('a checkpoint detects a lost final frame without disturbing a current room', async () => {
  const { lobby, open, emit, chats } = await createLobby()
  const room = open('invite')
  room.accept(snapshot([message(1)]))
  await room.connected
  const initial = lobby.snapshot.value
  emit(room.id, { type: 'checkpoint', sequence: 1 })
  emit('old', { type: 'checkpoint', sequence: 9 })
  assert.equal(lobby.snapshot.value, initial)
  assert.equal(lobby.error.value, '')
  assert.equal(chats.length, 0)
  emit(room.id, { type: 'checkpoint', sequence: 2 })
  emit(room.id, { type: 'checkpoint', sequence: 2 })
  assert.deepEqual(chats.map(call => call.args), [{ sessionId: room.id, action: { type: 'resync' } }])
  emit(room.id, { ...snapshot([message(1), message(2)]), sequence: 3, voiceUnavailable: 'down' })
  emit(room.id, { type: 'checkpoint', sequence: 2 })
  assert.equal(lobby.snapshot.value.messages.at(-1).id, '2')
  assert.equal(lobby.voice.value.message, 'down')
  assert.equal(chats.length, 1)
})

test('an early checkpoint survives admission and a lost resync stops at the timeout', async t => {
  t.mock.timers.enable({ apis: ['setTimeout'] })
  const { lobby, open, emit, chats } = await createLobby()
  const room = open()
  emit(room.id, { type: 'checkpoint', sequence: 2 })
  room.accept(snapshot([message(1)]))
  await room.connected
  assert.equal(chats.length, 1)
  chats[0].resolve()
  await new Promise(setImmediate)
  emit(room.id, { type: 'checkpoint', sequence: 3 })
  t.mock.timers.tick(15_000)
  emit(room.id, { type: 'checkpoint', sequence: 3 })
  assert.match(lobby.error.value, /重新加入/)
  assert.equal(chats.length, 1)
  emit(room.id, chatDelta(2))
  emit(room.id, { ...snapshot([message(1), message(2)]), sequence: 3 })
  assert.equal(lobby.error.value, '')
  assert.equal(lobby.snapshot.value.sequence, 3)
})

test('missing roster updates trigger recovery even with contiguous chat', async () => {
  const { lobby, open, emit, chats } = await createLobby()
  const room = open('invite')
  room.accept(snapshot([message(1)]))
  await room.connected
  emit(room.id, { ...chatDelta(2), membersVersion: 2 })
  chats[0].reject('failed')
  await new Promise(setImmediate)
  assert.match(lobby.error.value, /重新加入/)
  emit(room.id, { ...chatDelta(3), membersVersion: 2 })
  assert.equal(chats.length, 1)
  emit(room.id, { ...snapshot([1, 2, 3].map(message)), sequence: 4, membersVersion: 2 })
  assert.equal(lobby.error.value, '')
  emit(room.id, { ...chatDelta(5), sequence: 6, membersVersion: 2 })
  assert.equal(chats.length, 2)
  const next = open('next')
  next.accept(snapshot([]))
  await next.connected
  chats[1].reject('late error')
  await new Promise(setImmediate)
  assert.equal(lobby.error.value, '')
})

test('a late recovery frame drains newer deltas and detects a second gap', async () => {
  const { lobby, open, emit, chats } = await createLobby()
  const room = open('invite')
  room.accept(snapshot([message(1)]))
  await room.connected
  emit(room.id, chatDelta(3))
  emit(room.id, { ...chatDelta(4), sequence: 5 })
  emit(room.id, { ...chatDelta(6), sequence: 7 })
  assert.equal(chats.length, 1)
  emit(room.id, { ...snapshot([1, 2, 3].map(message)), sequence: 4 })
  assert.deepEqual(lobby.snapshot.value.messages, [1, 2, 3, 4].map(message))
  assert.equal(chats.length, 2)
  emit(room.id, { ...chatDelta(5), sequence: 6 })
  assert.deepEqual(lobby.snapshot.value.messages, [1, 2, 3, 4, 5, 6].map(message))
})

test('an acknowledged resync that never arrives times out and can recover late', async t => {
  t.mock.timers.enable({ apis: ['setTimeout'] })
  const { lobby, open, emit, chats } = await createLobby()
  const room = open('invite')
  room.accept(snapshot([message(1)]))
  await room.connected
  emit(room.id, chatDelta(3))
  chats[0].resolve()
  await new Promise(setImmediate)
  t.mock.timers.tick(30_000)
  assert.match(lobby.error.value, /重新加入/)
  emit(room.id, snapshot([1, 2, 3].map(message)))
  assert.equal(lobby.error.value, '')
  assert.equal(lobby.snapshot.value.messages.length, 3)
})

test('a reply-first room tolerates its full event and reuses chat on metadata-only updates', async () => {
  const { lobby, open, emit } = await createLobby()
  const opening = open()
  const baseline = snapshot([message(1)])
  opening.accept(baseline)
  assert.equal(await opening.connected, true)
  emit(opening.id, { ...baseline, sequence: 1 })
  const messages = lobby.snapshot.value.messages
  emit(opening.id, {
    ...snapshot([], [{ id: 'host', name: 'Host', avatar: '' }]),
    messagesAfter: '1', retainedMessageCount: 1,
  })
  assert.equal(lobby.snapshot.value.messages, messages)
  assert.equal(lobby.snapshot.value.members[0].avatar, '')
})

test('chat rolls over at the Rust-supplied length and a full snapshot can resync it', async () => {
  const { lobby, open, emit, chats } = await createLobby()
  const opening = open()
  opening.accept(snapshot(Array.from({ length: 100 }, (_, index) => message(index))))
  await opening.connected
  emit(opening.id, {
    ...snapshot([message(100), message(101)]),
    messagesAfter: '99', retainedMessageCount: 100,
  })
  assert.equal(lobby.snapshot.value.messages.length, 100)
  assert.equal(lobby.snapshot.value.messages[0].id, '2')
  assert.equal(lobby.snapshot.value.messages.at(-1).id, '101')
  emit(opening.id, { ...snapshot([message(102)]), messagesAfter: 'old', retainedMessageCount: 100 })
  assert.equal(chats[0].args.action.type, 'resync')
  assert.equal(lobby.snapshot.value.messages.at(-1).id, '101')
  emit(opening.id, snapshot([message(103)]))
  assert.deepEqual(lobby.snapshot.value.messages, [message(103)])
})

test('the old session cannot update the new one and early offline beats acceptance', async () => {
  const { lobby, open, emit } = await createLobby()
  const old = open()
  old.accept(snapshot([message(1)]))
  await old.connected
  const next = open('another-room')
  next.accept(snapshot([message(2)]))
  await next.connected
  emit(old.id, snapshot([message(3)]))
  emit(old.id, { type: 'offline', message: 'Old room closed' })
  assert.equal(lobby.session.value.id, next.id)
  assert.deepEqual(lobby.snapshot.value.messages, [message(2)])

  const lost = open()
  emit(lost.id, { type: 'offline', message: 'Closed before the reply' })
  lost.accept(snapshot([message(4)]))
  assert.equal(await lost.connected, false)
  assert.equal(lobby.offline.value, 'Closed before the reply')
  assert.equal(lobby.snapshot.value, undefined)
})

test('a committed history supersedes a late startup read even if the room closes before the reply', async () => {
  const startup = Promise.withResolvers()
  const { lobby, open, emit, calls } = await createLobby({ list_room_history: () => startup.promise })
  const recent = [{ hostId: 'host', nickname: 'Host', invite: 'fresh', lastJoinedAt: 10 }]
  const joined = open('old')
  emit(joined.id, { type: 'offline', message: 'Closed before the reply' })
  joined.accept(snapshot([]), { invite: 'fresh', history: recent })
  assert.equal(await joined.connected, false)
  startup.resolve([])
  await new Promise(resolve => setImmediate(resolve))
  assert.deepEqual(lobby.history.value, recent)
  assert.equal(lobby.historyLoading.value, false)
  assert.equal(calls.filter(c => c.command === 'list_room_history').length, 1)
})

test('joining shares the confirmed invitation even if saving history fails', async () => {
  const { lobby, open, calls } = await createLobby()
  const joined = open('old')
  joined.accept(snapshot([]), { invite: 'fresh', historyError: 'disk full' })
  assert.equal(await joined.connected, true)
  assert.equal(lobby.session.value.invite, 'fresh')
  assert.equal(lobby.session.value.sourceInvite, 'old')
  assert.equal(lobby.error.value, 'disk full')
  assert.deepEqual(lobby.history.value, [])
  assert.equal(calls.filter(c => c.command === 'list_room_history').length, 1)
})

test('a cancelled join leaves the active room in place and ignores candidate events', async () => {
  const cancellation = Promise.withResolvers()
  const requested = []
  const { lobby, chat: createChat, open, emit } = await createLobby({
    cancel_join: ({ sessionId }) => { requested.push(sessionId); return cancellation.promise },
  })
  const chat = createChat()
  const current = open()
  current.accept(snapshot([message(1)], [{ id: 'host' }, { id: 'guest' }]))
  await current.connected
  chat.draft.value = 'The current room draft'
  const candidate = open('another-room')
  assert.equal(lobby.joinStatus.value, 'waiting')
  const cancelling = lobby.cancelJoin()
  assert.deepEqual(requested, [candidate.id])
  emit(candidate.id, snapshot([message(3)]))
  candidate.accept(snapshot([message(2)]))
  await vue.nextTick()
  assert.equal(lobby.session.value.id, current.id)

  cancellation.resolve(true)
  assert.equal(await cancelling, true)
  assert.equal(await candidate.connected, false)
  assert.equal(lobby.error.value, '')
  emit(candidate.id, { type: 'offline', message: 'Cancelled candidate' })
  assert.equal(lobby.session.value.id, current.id)
  assert.equal(lobby.snapshot.value.messages[0].id, '1')
  assert.equal(chat.draft.value, 'The current room draft')
  assert.deepEqual(chat.recovery.value, [])
})

test('a join continues when cancellation arrives after the room handoff', async () => {
  const { lobby, open } = await createLobby({ cancel_join: () => false })
  const current = open()
  current.accept(snapshot([]))
  await current.connected
  const candidate = open('another-room')
  assert.equal(await lobby.cancelJoin(), false)
  assert.equal(lobby.joinStatus.value, 'finishing')
  assert.equal(lobby.session.value.id, current.id)
  candidate.accept(snapshot([]))
  assert.equal(await candidate.connected, true)
  assert.equal(lobby.session.value.id, candidate.id)
  assert.equal(lobby.joinStatus.value, undefined)
})

test('an empty room that gained a guest can prompt again without losing its session', async () => {
  const { lobby, open } = await createLobby()
  const current = open()
  current.accept(snapshot([]))
  await current.connected

  const candidate = open('another-room')
  assert.equal(candidate.args.confirmedHostSessionId, undefined)
  candidate.reject({ confirmationRequired: current.id })
  assert.equal(await candidate.connected, false)
  assert.equal(lobby.session.value.id, current.id)
  assert.equal(lobby.error.value, '')
  assert.equal(lobby.confirmHostSession.value, current.id)

  const confirmed = open('another-room', lobby.confirmHostSession.value)
  assert.equal(confirmed.args.invite, 'another-room')
  assert.equal(confirmed.args.confirmedHostSessionId, current.id)
  confirmed.accept(snapshot([]))
  assert.equal(await confirmed.connected, true)
  assert.equal(lobby.confirmHostSession.value, undefined)
})

test('explicit leave settles a waiting join and then exits the current room', async () => {
  const calls = []
  const { lobby, open } = await createLobby({
    cancel_join: ({ sessionId }) => { calls.push(['cancel', sessionId]); return true },
    leave_lobby: ({ sessionId }) => { calls.push(['leave', sessionId]) },
  })
  const current = open()
  current.accept(snapshot([]))
  await current.connected
  const candidate = open('another-room')
  const closing = lobby.leave()
  await vue.nextTick()
  assert.deepEqual(calls, [['cancel', candidate.id]])
  candidate.reject('cancelled')
  assert.equal(await closing, true)
  assert.deepEqual(calls, [['cancel', candidate.id], ['leave', current.id]])
  assert.equal(lobby.session.value, undefined)
})

test('external invites wait for settings and transitions and keep only the latest', async () => {
  const { usePendingInvite } = feature('usePendingInvite', { vue })
  const panel = vue.ref('audio')
  const transitioning = vue.ref(false)
  const current = vue.ref('duipin://join/current#key')
  const consumed = []
  const { queue } = usePendingInvite(
    () => transitioning.value || !!panel.value,
    () => [current.value],
    link => consumed.push(link),
  )
  queue('first')
  panel.value = 'updates'
  await vue.nextTick()
  queue('second')
  panel.value = 'diagnostics'
  await vue.nextTick()
  assert.deepEqual(consumed, [])

  transitioning.value = true
  panel.value = ''
  queue('latest')
  await vue.nextTick()
  assert.deepEqual(consumed, [])
  transitioning.value = false
  await vue.nextTick()
  assert.deepEqual(consumed, ['latest'])
  queue('https://example.com/#duipin://join/current#key')
  await vue.nextTick()
  assert.deepEqual(consumed, ['latest'])

  transitioning.value = true
  queue('duipin://join/current#key')
  await vue.nextTick()
  current.value = 'duipin://join/next#key'
  transitioning.value = false
  await vue.nextTick()
  assert.deepEqual(consumed, ['latest', 'duipin://join/current#key'])
})

test('cancelling a join discards a queued copy of that invite', async () => {
  const { usePendingInvite } = feature('usePendingInvite', { vue })
  const open = vue.ref(true)
  const consumed = []
  const { queue, discard } = usePendingInvite(() => open.value, () => [], link => consumed.push(link))
  queue('https://example.com/#duipin://join/cancelled#key')
  discard('duipin://join/cancelled#key')
  open.value = false
  await vue.nextTick()
  assert.deepEqual(consumed, [])
})

test('an unexpected disconnect keeps only unsent or unconfirmed originals for manual recovery', async () => {
  const { lobby, chat: createChat, open, emit, chats } = await createLobby()
  const chat = createChat()
  const current = open()
  current.accept({ ...snapshot([message(1)], [{ id: 'host' }, { id: 'guest' }]), roomName: 'Old room' })
  await current.connected

  chat.draft.value = 'confirmed'
  const confirmed = chat.sendChat()
  chats[0].resolve()
  await confirmed
  chat.draft.value = ' failed \n'
  const failed = chat.sendChat()
  chats[1].reject('No receipt')
  await failed
  chat.draft.value = 'pending'
  const pending = chat.sendChat()
  chat.draft.value = ' draft \n'
  emit(current.id, { type: 'offline', message: 'Lost connection' })
  assert.equal(lobby.snapshot.value, undefined)
  assert.deepEqual(chat.recovery.value.map(({ original, roomName, kind }) => [original, roomName, kind]), [
    [' draft \n', 'Old room', 'draft'],
    [' failed \n', 'Old room', 'unconfirmed'],
    ['pending', 'Old room', 'unconfirmed'],
  ])
  assert.equal(chat.draft.value, '')
  assert.equal(chat.outbox.value.length, 0)
  chats[2].resolve()
  await pending
  assert.deepEqual(chat.recovery.value.map(entry => entry.original), [' draft \n', ' failed \n'])

  const next = open('different-room')
  next.accept({ ...snapshot([]), roomName: 'New room' })
  await next.connected
  assert.equal(chat.draft.value, '')
  assert.equal(chat.outbox.value.length, 0)
  assert.equal(chats.length, 3)
  chat.draft.value = 'intentional leave'
  await lobby.leave()
  assert.deepEqual(chat.recovery.value.map(entry => entry.original), [' draft \n', ' failed \n'])
  assert.equal(chat.draft.value, '')
})

test('preview errors stay separate from live voice status', async () => {
  const { lobby, push } = await createLobby()
  push('voice-status', { state: 'connected' })
  push('voice-preview-error', 'Microphone unavailable')
  assert.equal(lobby.previewError.value, 'Microphone unavailable')
  assert.equal(lobby.inVoice.value, true)
  assert.deepEqual(lobby.voice.value, { state: 'connected' })
  push('voice-preview-error', '')
  assert.equal(lobby.previewError.value, '')
  assert.equal(lobby.inVoice.value, true)
})

test('room voice failure overrides late local status and stays scoped to the room', async () => {
  const retries = []
  const { lobby, open, emit, push } = await createLobby({
    lobby_action: args => retries.push(args),
  })
  const first = open('first')
  first.accept(snapshot([]))
  await first.connected
  push('voice-status', { state: 'connected' })

  const failure = 'The host voice service stopped'
  const failed = { ...snapshot([]), voiceUnavailable: failure }
  emit(first.id, failed)
  push('voice-status', { state: 'connected' })
  assert.deepEqual(lobby.voice.value, { state: 'failed', message: failure })
  assert.equal(lobby.inVoice.value, false)
  assert.equal(lobby.canRetryVoice?.value, false)
  await lobby.retryVoice()
  assert.equal(retries.length, 0)

  const next = open('next')
  next.accept(snapshot([]))
  await next.connected
  push('voice-status', { state: 'connected' })
  emit(first.id, failed)
  assert.deepEqual(lobby.voice.value, { state: 'connected' })
  assert.equal(lobby.inVoice.value, true)
  push('voice-status', { state: 'disconnected' })
  assert.equal(lobby.canRetryVoice.value, true)
  await lobby.retryVoice()
  assert.deepEqual(retries, [{ sessionId: next.id, action: { type: 'retryVoice' } }])
})

test('voice cleanup is shown as pending until the room issues a fresh epoch', async () => {
  const retries = []
  const { lobby, open, emit, push } = await createLobby({
    lobby_action: args => retries.push(args),
  })
  const room = open('room')
  const pending = 'The previous voice session is being cleaned up'
  room.accept({ ...snapshot([]), voicePending: pending })
  await room.connected
  push('voice-status', { state: 'disconnected' })
  assert.equal(lobby.voice.value.message, pending)
  assert.equal(lobby.inVoice.value, false)
  assert.equal(lobby.canRetryVoice.value, false)
  await lobby.retryVoice()
  assert.equal(retries.length, 0)

  emit(room.id, snapshot([]))
  push('voice-status', { state: 'connecting' })
  assert.deepEqual(lobby.voice.value, { state: 'connecting' })
})
