<script setup lang="ts">
import { inject, onBeforeUnmount, onMounted, ref, useId, type ShallowRef } from 'vue'
import { X } from 'lucide-vue-next'

const props = withDefaults(defineProps<{ title: string; wide?: boolean; dismissible?: boolean }>(), { dismissible: true })
const emit = defineEmits<{ close: [] }>()
function dismiss() { if (props.dismissible) emit('close') }
const dialog = ref<HTMLDialogElement>()
const bar = ref<HTMLElement>()
const windowBar = inject<ShallowRef<HTMLElement | undefined>>('windowBar')
const titleId = useId()
onMounted(() => {
  dialog.value?.showModal()
  // The native modal makes the surrounding title bar inert. Keep its real buttons above the backdrop.
  if (bar.value?.showPopover && windowBar) {
    bar.value.showPopover()
    windowBar.value = bar.value
  }
})
// Return focus and release the native modal layer as soon as the exit transition starts.
onBeforeUnmount(() => {
  if (!dialog.value) return
  if (windowBar && windowBar.value === bar.value) windowBar.value = undefined
  bar.value?.hidePopover?.()
  dialog.value.close()
  dialog.value.inert = true
  dialog.value.setAttribute('aria-hidden', 'true')
})
</script>

<template>
  <dialog ref="dialog" class="dialog" :class="{ wide }" :aria-labelledby="titleId"
    @cancel.prevent="dismiss" @click="($event.target === dialog) && dismiss()">
    <div class="dialog-body">
      <header class="dialog-head"><h2 :id="titleId">{{ title }}</h2>
        <button v-if="dismissible" class="icon-button" aria-label="关闭" @click="dismiss"><X /></button>
      </header>
      <slot />
    </div>
    <div ref="bar" class="modal-window-bar" popover="manual" data-tauri-drag-region="deep"></div>
  </dialog>
</template>

<style scoped>
.modal-window-bar {
  inset: 0 0 auto;
  width: 100%;
  height: var(--bar-height);
  margin: 0;
  padding: 0 var(--edge);
  border: 0;
  background: transparent;
  user-select: none;
}
.modal-window-bar:popover-open { display: flex; align-items: center; }
</style>
