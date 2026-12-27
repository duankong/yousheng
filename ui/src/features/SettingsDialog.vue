<script setup lang="ts">
import { computed, defineAsyncComponent, ref, watch } from 'vue'
import { invoke } from '@tauri-apps/api/core'
import { Activity, AudioLines, Download, LoaderCircle, RefreshCw } from 'lucide-vue-next'
import { version } from '../../package.json'
import type { Updater } from './useUpdater'
import type { AudioControls } from './useAudioControls'
import AudioSettingsView from './AudioSettings.vue'
import Dialog from './Dialog.vue'

const ReleaseNotes = defineAsyncComponent(() => import('./ReleaseNotes.vue'))
const tabs = [
  { id: 'audio', label: '声音', icon: AudioLines },
  { id: 'updates', label: '软件更新', icon: RefreshCw },
  { id: 'diagnostics', label: '通话诊断', icon: Activity },
] as const
type Tab = typeof tabs[number]['id']
const props = defineProps<{ tab: Tab; controls: AudioControls; level: number; speaking: boolean; connected: boolean; previewError: string; callDeviceError: string; callInputActive?: boolean; peerError?: string; updater: Updater }>()
const emit = defineEmits<{ close: []; tab: [tab: Tab] }>()
const audioForm = ref<InstanceType<typeof AudioSettingsView>>()
const content = ref<HTMLElement>()
const leaving = ref(false)
const exporting = ref(false)
const exportPath = ref('')
const exportError = ref('')
const locked = computed(() => leaving.value || props.updater.saving || props.updater.installing || exporting.value)
const selected = computed(() => tabs.findIndex(item => item.id === props.tab))
const audioError = computed(() => [props.tab === 'audio' && props.controls.writeError, props.peerError].filter(Boolean).join(' '))

defineExpose({ commitDraft: () => audioForm.value?.finishShortcut() })

watch(audioError, message => {
  const focused = document.activeElement
  if (message && focused && content.value?.contains(focused)) focused.scrollIntoView({ block: 'nearest' })
}, { flush: 'post' })

async function navigate(to?: Tab) {
  if (locked.value || to === props.tab) return
  leaving.value = true
  try {
    if (props.tab === 'audio' && audioForm.value && !(await audioForm.value.flush())) {
      if (document.activeElement === document.body) content.value?.focus({ preventScroll: true })
      return
    }
    if (to) {
      emit('tab', to)
      if (content.value) content.value.scrollTop = 0
    } else emit('close')
  } finally { leaving.value = false }
}

function toggleUpdates(event: Event) {
  const checkbox = event.target as HTMLInputElement
  const selected = checkbox.checked
  checkbox.checked = props.updater.enabled
  void props.updater.setEnabled(selected)
}

async function exportDiagnostics() {
  if (locked.value) return
  exporting.value = true
  exportPath.value = ''
  exportError.value = ''
  try {
    exportPath.value = await invoke<string>('export_call_diagnostics')
  } catch (reason) {
    const message = reason instanceof Error ? reason.message : String(reason ?? '')
    exportError.value = message || '请稍后重试。'
  } finally { exporting.value = false }
}
</script>

<template>
  <Dialog class="settings-dialog" title="软件设置" wide :dismissible="!locked" @close="navigate()">
    <div class="settings-nav" role="group" aria-label="设置分类" :style="{ '--selected': selected }">
      <button v-for="item in tabs" :id="`settings-${item.id}`" :key="item.id" type="button"
        aria-controls="settings-content" :aria-pressed="tab === item.id" :aria-disabled="locked" @click="navigate(item.id)">
        <component :is="item.icon" aria-hidden="true" />
        {{ item.label }}
      </button>
    </div>
    <div id="settings-content" ref="content" class="settings-content" role="region" :aria-labelledby="`settings-${tab}`" tabindex="0">
      <AudioSettingsView ref="audioForm" v-show="tab === 'audio'" class="settings-section" :inert="leaving" :visible="tab === 'audio'" :controls="controls"
        :level="level" :speaking="speaking" :connected="connected" :preview-error="previewError" :call-device-error="callDeviceError" :call-input-active="callInputActive" />
      <section v-if="tab === 'updates'" class="settings-section update-settings">
        <h2>软件更新</h2>
        <div class="app-info">
          <img src="/grovecall.png" width="69" height="69" alt="" draggable="false" />
          <h3>友声 GroveCall</h3>
          <p>当前版本 {{ version }}</p>
        </div>
        <div class="settings-group">
          <label class="settings-row switch-row">启动时自动检查更新<input type="checkbox" role="switch" :checked="updater.enabled" :disabled="locked" @change="toggleUpdates" /></label>
          <div class="settings-row">
            <span role="status">{{ updater.checking ? '正在检查更新…' : updater.status || '从 GitHub 获取新版本' }}</span>
            <button class="settings-action" :disabled="updater.checking || locked" @click="updater.check(true)">检查更新</button>
          </div>
        </div>
        <p v-if="updater.error" class="form-error" role="alert">{{ updater.error }}</p>
        <div v-if="updater.available" class="settings-group update-version">
          <h3>发现新版本 {{ updater.available.version }}</h3>
          <ReleaseNotes v-if="updater.available.notes.trim()" :notes="updater.available.notes" />
          <p class="section-description">{{ updater.installBlocked ? '请先结束当前通话并返回首页，再安装更新。' : '安装更新会关闭本机空房间，并重新启动友声。' }}</p>
          <p v-if="updater.installError" class="form-error" role="alert">{{ updater.installError }}</p>
          <button class="button primary" aria-live="polite" :aria-busy="updater.installing" :disabled="updater.installBlocked || updater.checking || locked" @click="updater.install()">
            <LoaderCircle v-if="updater.installing" class="room-spinner" aria-hidden="true" />
            {{ updater.installing ? '正在下载并验证更新…' : '下载并安装' }}
          </button>
        </div>
        <p v-else class="section-description">安装更新前会询问你。</p>
      </section>
      <section v-else-if="tab === 'diagnostics'" class="settings-section">
        <h2>通话诊断</h2>
        <p class="section-description">遇到延迟或断音时，可以在退出友声前导出诊断报告。退出后，本机内存中的记录会清空。</p>
        <div class="settings-group">
          <div class="settings-row">通话状态<strong>{{ callDeviceError ? '通话设备异常' : connected ? '语音已连接' : '未连接语音' }}</strong></div>
          <p v-if="callDeviceError" class="form-error" role="alert">{{ callDeviceError }}</p>
          <div class="settings-row">记录范围<strong>本次运行的最近 30 分钟</strong></div>
        </div>
        <p class="section-description">报告包含音频设备状态、语音收发和网络连接统计，排除录音、聊天内容和邀请链接。文件保存在「下载」文件夹，是否分享由你决定。</p>
        <button type="button" class="button tinted" :disabled="locked" @click="exportDiagnostics">
          <Download aria-hidden="true" />{{ exporting ? '正在导出…' : '导出诊断' }}
        </button>
        <div role="status">
          <p v-if="exporting || exportPath" class="section-description">{{ exporting ? '正在导出诊断…' : '诊断文件已保存。' }}</p>
        </div>
        <label v-if="exportPath" class="field">保存路径
          <input :value="exportPath" readonly spellcheck="false" @click="($event.target as HTMLInputElement).select()" />
        </label>
        <p v-if="exportError" class="form-error" role="alert">导出诊断失败。{{ exportError }}</p>
      </section>
    </div>
    <p v-if="audioError" :key="audioError" class="form-error audio-error" role="alert">{{ audioError }}</p>
  </Dialog>
</template>

<style scoped>
.settings-dialog.wide {
  width: min(670px, calc(100% - 48px));
  height: min(574px, calc(100dvh - 92px));
  overflow: hidden;
  background: #f9fbfdee;
}
.settings-dialog :deep(.dialog-body) {
  display: grid;
  grid-template: 68px minmax(0, 1fr) auto / clamp(141px, 20vw, 169px) minmax(0, 1fr);
  height: 100%;
  padding: 0;
}
.settings-dialog :deep(.dialog-head), .settings-nav {
  background: #dde7f18a;
  border-right: 1px solid var(--line);
}
.settings-dialog :deep(.dialog-head) {
  margin: 0;
  padding: 17px 14px 25px;
}
.settings-dialog :deep(.dialog-head h2) {
  font-size: 14px;
  letter-spacing: 0;
}
.settings-nav {
  --tab-height: 40px;
  grid-row: 2 / -1;
  position: relative;
  overflow-y: auto;
  padding: 0 10px;
}
.settings-nav::before {
  content: '';
  position: absolute;
  inset: 1px 10px auto;
  height: calc(var(--tab-height) - 2px);
  border-radius: 11px;
  background: var(--accent);
  transform: translateY(calc(var(--tab-height) * var(--selected)));
  transition: transform .26s var(--ease);
}
.settings-nav button {
  position: relative;
  display: flex;
  align-items: center;
  gap: 9px;
  border-radius: 11px;
  width: 100%;
  height: var(--tab-height);
  padding: 0 13px;
  color: var(--ink);
  font-size: 13px;
  font-weight: 520;
  transition: color .18s var(--ease), background-color .18s var(--ease);
}
.settings-nav button svg {
  width: 17px;
  height: 17px;
}
.settings-nav button[aria-pressed=false]:hover:not([aria-disabled=true]) {
  background: #071a3009;
}
.settings-nav button[aria-pressed=true] {
  color: white;
}
.settings-nav button:focus-visible {
  outline-offset: -3px;
}
.settings-nav button[aria-pressed=true]:focus-visible {
  outline-color: white;
}
.settings-nav button[aria-disabled=true] {
  cursor: default;
}
.settings-content {
  grid-column: 2;
  grid-row: 1 / 3;
  min-width: 0;
  overflow: auto;
  padding: 22px;
  scroll-padding-block: 8px;
  background: #f7f8fa;
  scrollbar-width: thin;
  overscroll-behavior: contain;
}
.audio-error {
  grid-area: 3 / 2;
  max-height: 18dvh;
  overflow: auto;
  margin: 0;
  padding: 10px 22px;
  background: #fff5f5;
  border-top: 1px solid var(--line);
}
.settings-content:focus-visible, .audio-error:focus-visible {
  outline: 2px solid var(--accent);
  outline-offset: -2px;
}
.settings-section {
  animation: pane-arrive .23s var(--ease);
  overflow-wrap: anywhere;
}
@keyframes pane-arrive {
  from { opacity: 0; transform: translateY(5px); }
}
.settings-section :deep(> h2) {
  margin: 0 0 16px;
  font-size: 18px;
  font-weight: 650;
  letter-spacing: -.5px;
}
.settings-content :deep(.settings-group) {
  margin: 0 0 14px;
  padding: 0 14px;
  background: white;
  border: 1px solid #2334490f;
  border-radius: 13px;
  box-shadow: 0 1px 2px #1b314005;
}
.settings-content :deep(.settings-row) {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 10px;
  min-height: 44px;
  margin: 0;
  color: var(--ink);
  font-size: 13px;
  font-weight: 400;
}
.settings-content :deep(.settings-row + .settings-row) {
  border-top: 1px solid var(--line);
}
.settings-content :deep(.settings-action) {
  display: inline-flex;
  align-items: center;
  flex: none;
  gap: 6px;
  padding: 7px 0;
  font-size: 12px;
  color: var(--accent-text);
}
.settings-content :deep(.settings-action:hover:not(:disabled, [aria-disabled=true])) {
  text-decoration: underline;
}
.settings-content :deep(.settings-action[aria-disabled=true]) {
  color: var(--muted);
  cursor: default;
  transform: none;
}
.settings-row strong { font-weight: 550; }
.settings-section .button { width: 100%; }
.update-version .button[aria-busy=true] { opacity: 1; cursor: progress; }
.update-version .form-error { margin: 0 0 10px; }
.section-description, .app-info p {
  color: var(--muted);
  font-size: 13px;
  line-height: 1.7;
}
.section-description { margin: 12px 0 14px; }
.app-info {
  margin: 38px auto 22px;
  text-align: center;
}
.app-info img {
  display: block;
  margin: 0 auto 14px;
  border-radius: 16px;
  box-shadow: 0 2px 11px #253f5617;
}
.app-info h3 { font-size: 18px; }
.settings-content .update-version {
  padding-block: 14px;
  margin-top: 14px;
}
.update-version h3 { font-size: 14px; }
@media (forced-colors: active) {
  .settings-nav button[aria-pressed=true] { border: 2px solid Highlight; }
  .settings-content :deep(.settings-action[aria-disabled=true]) { color: GrayText; }
}
@media (max-width: 600px) {
  .settings-dialog :deep(.dialog-body) { grid-template-columns: 137px minmax(0, 1fr); }
  .settings-content { padding: 17px; }
  .settings-content :deep(.settings-group) { padding-inline: 10px; }
}
</style>
