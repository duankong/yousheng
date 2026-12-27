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
    modules,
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

test('device failures keep the current call while the audio worker retries locally', async () => {
  const { lobby, open, push, calls } = await createLobby({ lobby_action() {} })
  const room = open()
  room.accept(snapshot([], [{ id: 'host', name: 'Host' }, { id: 'guest', name: 'Guest' }]))
  await room.connected
  assert.equal(lobby.active.value, true)
  push('voice-status', { state: 'connecting' })
  push('voice-status', { state: 'device-error', direction: 'input', stage: 'legacy_selection', inputActive: false })
  for (let attempt = 0; attempt < 3; attempt++) await lobby.retryVoice()
  assert.deepEqual(calls.filter(call => call.command === 'lobby_action'), [])
  assert.equal(lobby.canRetryVoice.value, false)
  assert.match(lobby.voice.value.message, /麦克风.*重新选择/)
  assert.equal(lobby.inVoice.value, false)

  push('voice-status', { state: 'connected' })
  assert.equal(lobby.inVoice.value, true)
  assert.equal(lobby.session.value.id, room.id)
})

test('output failure warns about live capture across retries without exposing driver text', async () => {
  const { lobby, push } = await createLobby({ get_preferences: () => ({ audio: { muted: false } }) })
  push('voice-status', { state: 'connected' })
  push('voice-level', { level: 42 })
  const failed = { state: 'device-error', direction: 'output', stage: 'callback', inputActive: true, message: 'private driver text' }
  push('voice-status', failed)
  assert.match(lobby.voice.value.message, /扬声器.*麦克风仍可能发送声音/)
  assert.doesNotMatch(lobby.voice.value.message, /private/)
  assert.equal(lobby.level.value, 42)
  assert.equal(lobby.canRetryVoice.value, false)
  push('voice-status', { ...failed, direction: 'input', stage: 'open' })
  assert.match(lobby.voice.value.message, /重新打开麦克风失败.*原麦克风仍可能发送声音/)
  lobby.preferences.value.audio.muted = true
  assert.match(lobby.voice.value.message, /麦克风已静音/)
  lobby.preferences.value.audio.muted = false
  push('voice-status', { ...failed, stage: 'open', inputActive: false })
  assert.equal(lobby.level.value, 0)
  assert.doesNotMatch(lobby.voice.value.message, /发送声音|private/)
  push('voice-status', { state: 'connected' })
  assert.deepEqual(lobby.voice.value, { state: 'connected' })
})

async function createAudioSettings(devices, setAudio = () => {}) {
  const { parse, compileScript } = require('vue/compiler-sfc')
  const audio = { ...devices, mode: 'open', inputGain: 100, outputGain: 100 }
  const { lobby, calls, modules } = await createLobby({
    get_preferences: () => ({ nickname: '', audio }),
    list_devices: () => ({
      inputs: [{ id: 'mic', name: 'Mic' }, { id: 'new-mic', name: 'New mic' }],
      outputs: [{ id: 'speaker', name: 'Speaker' }, { id: 'new-speaker', name: 'New speaker' }],
    }),
    monitor_microphone() {},
    preview_speaker_volume() {},
    set_audio: setAudio,
  })
  const controls = feature('useAudioControls', modules)
  const props = vue.reactive({
    visible: true, connected: false, level: 42, previewError: '', callDeviceError: '设备启动失败',
    controls: controls.useAudioControls(lobby.preferences),
  })
  const filename = join(__dirname, '../src/features/AudioSettings.vue')
  const { descriptor } = parse(readFileSync(filename, 'utf8'), { filename })
  const script = compileScript(descriptor, { id: 'voice', inlineTemplate: true })
  const compiled = transpileModule(script.content, {
    compilerOptions: { module: ModuleKind.CommonJS, target: ScriptTarget.ES2022 },
  }).outputText
  const exports = {}
  const imports = { ...modules, 'lucide-vue-next': require('lucide-vue-next'), '../model': { modes: { open: '持续' } }, './useAudioControls': controls }
  new Function('require', 'exports', compiled)(name => imports[name], exports)
  const render = exports.default.setup(props, { expose() {} })
  function nodes(node = render({}, [])) {
    return [node, ...(Array.isArray(node.children) ? node.children.flatMap(child => nodes(child)) : [])]
  }
  await new Promise(resolve => setImmediate(resolve))
  const writes = () => calls.filter(call => call.command === 'set_audio').map(call => call.args.audio)
  const button = label => nodes().find(node => node.type === 'button' && node.children.includes(label))
  const picker = label => nodes().find(node => node.type === 'select' && node.props['aria-label'] === label).props
  function choose(label, value) {
    const select = picker(label)
    assert.equal(select.disabled, false)
    select.onChange({ target: { value } })
  }
  return { audio, props, nodes, calls, writes, button, picker, choose }
}

test('output failure keeps the installed microphone meter visible through staging and rollback', async () => {
  const { props, nodes, choose, button } = await createAudioSettings(
    { inputDevice: 'mic', outputDevice: 'speaker' }, () => { throw new Error('busy') },
  )
  props.callDeviceError = '扬声器不可用，麦克风仍可能发送声音。'
  props.callInputActive = true
  const meter = () => nodes().find(node => node.props?.role === 'meter').props['aria-valuenow']
  assert.equal(meter(), 42)
  assert.ok(!nodes().some(node => node.children === '试音中'))
  button('同时更换输入和输出').props.onClick()
  choose('输入设备', 'new-mic')
  props.level = 57
  assert.equal(meter(), 57)
  assert.ok(nodes().some(node => node.children === '仍在使用原麦克风'))
  choose('输出设备', 'new-speaker')
  assert.equal(await props.controls.flush(), false)
  assert.equal(meter(), 57)
  assert.equal(props.controls.current.inputDevice, 'mic')
  props.callInputActive = false
  assert.equal(meter(), 0)
})

test('a live device error offers one explicit input and output reset even for listed devices', async () => {
  let defaultsBusy = true
  const { audio, props, nodes, writes, button } = await createAudioSettings(
    { inputDevice: 'mic', outputDevice: 'speaker' },
    () => { if (defaultsBusy) throw new Error('busy') },
  )
  assert.equal(props.controls.monitoring, true)
  assert.ok(nodes().some(node => node.children === props.callDeviceError))
  assert.ok(!nodes().some(node => node.children === '试音中'))
  assert.equal(nodes().find(node => node.props?.role === 'meter').props['aria-valuenow'], 0)
  assert.deepEqual(writes(), [])
  const reset = () => button('系统默认')
  const defaults = { ...audio, inputDevice: '', outputDevice: '' }
  reset().props.onClick()
  assert.equal(await props.controls.flush(), false)
  assert.deepEqual(writes(), [defaults])
  assert.deepEqual(props.controls.effective, audio)
  defaultsBusy = false
  reset().props.onClick()
  assert.equal(await props.controls.flush(), true)
  assert.deepEqual(writes(), [defaults, defaults])
  props.callDeviceError = ''
  props.connected = true
  assert.ok(nodes().some(node => node.children === '试音中'))
  nodes().find(node => node.type === 'select').props.onChange({ target: { value: 'mic' } })
  await props.controls.flush()
  assert.deepEqual(writes()[2], { ...defaults, inputDevice: 'mic' })
  assert.equal(reset(), undefined)
})

test('a call with broken defaults can replace both devices in one write and retry a rejected pair', async () => {
  const { audio, props, nodes, writes, button, picker, choose, calls } = await createAudioSettings(
    { inputDevice: '', outputDevice: '' },
    ({ audio }) => { if (audio.inputDevice === 'mic') throw new Error('mic busy') },
  )
  const preview = () => nodes().find(node => node.type === 'button' && 'aria-disabled' in node.props).props
  button('同时更换输入和输出').props.onClick()
  choose('输出设备', 'speaker')
  choose('输出设备', 'new-speaker')
  await props.controls.flush()
  assert.deepEqual(writes(), [])
  assert.deepEqual(props.controls.effective, audio)
  assert.equal(picker('输出设备').value, 'new-speaker')
  assert.equal(preview().disabled, true)
  assert.equal(nodes().find(node => node.props?.id === 'audio-output-gain').props.disabled, true)
  choose('输入设备', 'mic')
  assert.equal(picker('输出设备').disabled, true)
  assert.equal(await props.controls.flush(), false)
  assert.match(props.controls.writeError, /mic busy/)
  assert.equal(picker('输入设备').value, '')
  assert.equal(picker('输出设备').value, '')
  assert.deepEqual(props.controls.effective, audio)
  assert.equal(preview().disabled, false)

  button('同时更换输入和输出').props.onClick()
  choose('输入设备', 'new-mic')
  assert.ok(nodes().some(node => node.children === '输入设备尚未应用'))
  choose('输出设备', 'new-speaker')
  assert.equal(await props.controls.flush(), true)
  const pair = { ...audio, inputDevice: 'new-mic', outputDevice: 'new-speaker' }
  assert.deepEqual(writes(), [{ ...pair, inputDevice: 'mic' }, pair])
  assert.deepEqual(props.controls.current, pair)
  assert.equal(props.controls.writeError, '')
  await preview().onClick()
  assert.equal(calls.at(-1).command, 'preview_speaker_volume')
})

test('listed device pairs discard uncommitted choices on cancel, tab change or call recovery', async () => {
  const { audio, props, writes, button, picker, choose, calls } = await createAudioSettings({ inputDevice: 'mic', outputDevice: 'speaker' })
  props.controls.change('outputGain', 75, true)
  const preview = props.controls.finishGain('outputGain')
  button('同时更换输入和输出').props.onClick()
  choose('输出设备', 'new-speaker')
  await preview
  assert.equal(calls.some(call => call.command === 'preview_speaker_volume'), false)
  button('取消一起更换').props.onClick()
  assert.equal(picker('输出设备').value, 'speaker')

  button('同时更换输入和输出').props.onClick()
  choose('输入设备', '')
  props.visible = false
  await vue.nextTick()
  props.visible = true
  await new Promise(resolve => setImmediate(resolve))
  assert.equal(picker('输入设备').value, 'mic')
  button('同时更换输入和输出').props.onClick()
  choose('输出设备', 'new-speaker')
  props.callDeviceError = ''
  await vue.nextTick()
  assert.equal(picker('输出设备').value, 'speaker')
  assert.equal(button('取消一起更换'), undefined)
  choose('输入设备', 'new-mic')
  await props.controls.flush()
  const saved = { ...audio, outputGain: 75 }
  assert.deepEqual(writes(), [saved, { ...saved, inputDevice: 'new-mic' }])
})

test('two missing devices still stage the system default and apply it with the other selection', async () => {
  const { audio, props, writes, choose } = await createAudioSettings({ inputDevice: 'old-mic', outputDevice: 'old-speaker' })
  props.callDeviceError = ''
  await vue.nextTick()
  choose('输入设备', '')
  await props.controls.flush()
  assert.deepEqual(writes(), [])
  choose('输出设备', 'new-speaker')
  await props.controls.flush()
  assert.deepEqual(writes(), [{ ...audio, inputDevice: '', outputDevice: 'new-speaker' }])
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
