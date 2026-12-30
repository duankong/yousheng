<script setup lang="ts">
import { onBeforeUnmount, onMounted, ref, watch, watchEffect } from 'vue'
import { invoke } from '@tauri-apps/api/core'
import { Download, FileText, Image as Picture } from 'lucide-vue-next'
import Dialog from './Dialog.vue'

const props = defineProps<{ sessionId: string; id: string; name: string; file: { size: number; image: boolean }; uploading: boolean }>()
const emit = defineEmits<{ resize: [] }>()
const card = ref<HTMLElement>()
const preview = ref('')
const expanded = ref(false)
// The room can announce our new card before the upload reply primes the cache.
const pending = ref<'save' | 'preview' | null>(props.uploading ? 'preview' : null)
if (props.uploading) watch(() => props.uploading, () => { pending.value = null }, { once: true })
const status = ref('')
const size = props.file.size
const label = size < 1024 ? size + ' B' : size < 1024 ** 2 ? Math.ceil(size / 1024) + ' KiB' : (size / 1024 ** 2).toFixed(1) + ' MiB'
let observer: IntersectionObserver | undefined
const nearby = ref(false)
let autoPreview = props.file.image && size <= 2 * 1024 * 1024
const height = ref(0)

function releasePreview() {
  if (!preview.value) return
  URL.revokeObjectURL(preview.value)
  preview.value = ''
}

function loaded(event: Event) {
  height.value = (event.target as HTMLImageElement).offsetHeight
  emit('resize')
}

async function read(save: boolean) {
  if (!card.value || pending.value) return
  pending.value = save ? 'save' : 'preview'
  // An immediate save takes precedence over the deferred thumbnail download.
  if (save && !preview.value) autoPreview = false
  if (save || !autoPreview) status.value = ''
  try {
    const data = await invoke<ArrayBuffer>('read_attachment', {
      sessionId: props.sessionId, id: props.id, size, saveAs: save ? props.name : null,
    })
    if (!card.value) return
    if (save) status.value = '已保存到下载文件夹 · ' + new TextDecoder().decode(data)
    else if (nearby.value) preview.value = URL.createObjectURL(new Blob([data]))
  } catch (reason) {
    if (!save) autoPreview = false
    status.value = String(reason)
  } finally {
    pending.value = null
    if (card.value) emit('resize')
  }
}

function brokenImage() {
  autoPreview = false
  height.value = 0
  releasePreview()
  status.value = '图片无法预览，可保存原文件'
}

// Drop decoded originals away from the viewport, retaining layout for scroll anchoring.
watchEffect(cleanup => {
  if (!nearby.value) {
    if (!expanded.value) releasePreview()
  } else if (autoPreview && !preview.value && !pending.value) {
    const timer = window.setTimeout(() => void read(false), 120)
    cleanup(() => window.clearTimeout(timer))
  }
})
onMounted(() => {
  if (!props.file.image) return
  observer = new IntersectionObserver(entries => {
    nearby.value = entries[entries.length - 1].isIntersecting
  }, { rootMargin: '250px 0px' })
  observer.observe(card.value!)
})
onBeforeUnmount(() => {
  observer?.disconnect()
  releasePreview()
})
</script>

<template>
  <div ref="card" class="attachment">
    <button v-if="preview || height" class="thumbnail" type="button" :style="{ height: height ? height + 'px' : undefined }"
      :title="preview ? '查看大图' : '查看图片'" :disabled="!preview && !!pending" @click="preview ? expanded = true : read(false)">
      <img v-if="preview" :src="preview" :alt="name" @load="loaded" @error="brokenImage" />
      <span v-else>{{ pending === 'preview' ? '加载中…' : '查看图片' }}</span>
    </button>
    <div class="file-row">
      <component :is="file.image ? Picture : FileText" v-if="!preview && !height" aria-hidden="true" />
      <div class="file-info">
        <bdi :title="name">{{ name }}</bdi>
        <small>{{ label }} <button v-if="file.image && !preview && !height" class="text-button" :disabled="!!pending" @click="read(false)">{{ pending === 'preview' ? '加载中…' : '查看图片' }}</button></small>
      </div>
      <button class="icon-button" :disabled="!!pending" title="保存到下载文件夹" :aria-label="'保存 ' + name" @click="read(true)"><Download /></button>
    </div>
    <small v-if="pending === 'save' || status" role="status">{{ pending === 'save' ? '正在保存…' : status }}</small>
    <Dialog v-if="expanded" :title="name" wide @close="expanded = false">
      <img class="original" :src="preview" :alt="name" />
    </Dialog>
  </div>
</template>

<style scoped>
.attachment { width: 245px; max-width: 100%; padding: 5px; border: 1px solid var(--line); background: white; border-radius: 15px; }
.thumbnail { display: block; width: 100%; padding: 0; border-radius: 11px; overflow: hidden; cursor: zoom-in; background: #edf2f6; }
.thumbnail img { display: block; width: 100%; max-height: 190px; object-fit: contain; }
.original { display: block; max-width: 100%; max-height: 70vh; margin: auto; object-fit: contain; }
.file-row { display: flex; align-items: center; gap: 9px; padding: 5px 3px 5px 7px; }
.file-row > svg { width: 23px; color: var(--accent); flex: none; }
.file-info { flex: 1; min-width: 0; font-size: 13px; }
bdi { display: block; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; font-weight: 550; }
small { font-size: 11px; color: var(--muted); }
.attachment > small { display: block; overflow-wrap: anywhere; padding: 0 7px 5px; }
.text-button { font-size: inherit; margin-left: 4px; }
.icon-button { background: var(--accent-soft); color: var(--accent); }
.icon-button svg { width: 16px; height: 16px; }
</style>
