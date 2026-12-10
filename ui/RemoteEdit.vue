<script setup lang="ts">
import { computed, ref } from 'vue';
import { invoke } from '@tauri-apps/api/core';
import { Pencil, Save, X } from 'lucide-vue-next';

type TextPreview = { kind: 'text'; text: string; size: number; version: string | null };
const props = defineProps<{ id: string; path: string; target: string; text: string; version: string | null; disabled?: boolean }>();
const emit = defineEmits<{ editing: [boolean]; saved: [TextPreview]; note: [string, boolean] }>();
const dialog = ref<HTMLDialogElement>();
const active = ref(false);
const saving = ref(false);
const draft = ref('');
const changed = computed(() => draft.value !== props.text.replace(/\r\n?/g, '\n'));

function begin() {
  draft.value = props.text.replace(/\r\n?/g, '\n');
  active.value = true;
  emit('note', '', false);
  emit('editing', true);
}
function finish() {
  active.value = false;
  draft.value = '';
  emit('editing', false);
}
function requestSave() {
  if (active.value && changed.value && !saving.value && !dialog.value?.open) dialog.value?.showModal();
}
async function save() {
  if (!props.version || saving.value) return;
  saving.value = true;
  try {
    const result = await invoke<TextPreview>('save_remote', { id: props.id, path: props.path, version: props.version, text: draft.value });
    emit('saved', result);
    finish();
    emit('note', '已保存到远端', false);
  } catch (error) { emit('note', String(error), true); }
  finally { saving.value = false; dialog.value?.close(); }
}
function update(text: string) { draft.value = text; }
defineExpose({ update, requestSave });
</script>

<template>
  <button v-if="!active" class="icon" aria-label="编辑远端" :title="version ? '编辑远端' : '混用换行符的文件只能预览'" :disabled="disabled || !version" @click="begin"><Pencil :size="15" /></button>
  <template v-else>
    <button class="icon" aria-label="保存远端" title="保存远端 (Ctrl+S)" :disabled="!changed || saving" @click="requestSave"><Save :size="16" /></button>
    <button class="icon" aria-label="放弃修改" title="放弃修改" :disabled="saving" @click="emit('note', '', false); finish()"><X :size="16" /></button>
  </template>
  <dialog ref="dialog" class="dialog confirm remote-save-dialog" @cancel.prevent="!saving && dialog?.close()">
    <header class="dialog-head"><h2>保存到远端</h2></header>
    <div class="dialog-body"><code>{{ target }}</code></div>
    <footer class="dialog-footer"><button autofocus :disabled="saving" @click="dialog?.close()">取消</button><button class="primary" :disabled="saving" @click="save">{{ saving ? '正在保存…' : '确认保存' }}</button></footer>
  </dialog>
</template>
