<script setup lang="ts">
import { defineAsyncComponent, onMounted, onUnmounted, ref, shallowRef } from 'vue';
import { invoke } from '@tauri-apps/api/core';
import { type UnlistenFn } from '@tauri-apps/api/event';
import { getCurrentWebviewWindow } from '@tauri-apps/api/webviewWindow';
import { ArrowDown, ArrowUp, FileCode2, GitCompareArrows, Maximize, Minimize } from 'lucide-vue-next';
import RemoteEdit from './RemoteEdit.vue';

type FileSnapshot = { id: string; path: string; name: string; remote_path: string; local_path: string; remote_text: string; remote_version: string | null; local_text: string | null; compare_on_open: boolean };
type LocalPreview = { kind: 'text'; text: string } | { kind: 'too_large' | 'not_text' | 'missing' };
const CodePanel = defineAsyncComponent(() => import('./CodePanel.vue'));
const viewer = getCurrentWebviewWindow();
const file = shallowRef<FileSnapshot>();
const local = ref<string>();
const mode = ref<'preview' | 'diff'>('preview');
const editor = ref<{ step: (direction: number) => void }>();
const changes = ref<number>();
const currentChange = ref(0);
const fileVersion = ref(0);
const loadingLocal = ref(false);
const loadError = ref('');
const compareError = ref('');
const windowError = ref('');
const fullscreen = ref(false);
const resizing = ref(false);
const editing = ref(false);
const editNote = ref('');
const editError = ref(false);
const edit = ref<InstanceType<typeof RemoteEdit>>();
let unlisten: UnlistenFn | undefined;
let revision = 0;
let reloadPending = false;

async function load() {
  if (editing.value) { reloadPending = true; return; }
  const request = ++revision;
  try {
    const next = await invoke<FileSnapshot>('file_viewer_data');
    if (request !== revision) return;
    file.value = next;
    fileVersion.value = request;
    local.value = next.local_text ?? undefined;
    mode.value = next.local_text === null ? 'preview' : 'diff';
    changes.value = undefined;
    currentChange.value = 0;
    loadingLocal.value = false;
    loadError.value = '';
    compareError.value = '';
    editNote.value = '';
    if (next.compare_on_open && next.local_text === null) void compare();
  } catch (error) { if (request === revision) loadError.value = String(error); }
}

function setEditing(value: boolean) {
  editing.value = value;
  if (!value && reloadPending) {
    reloadPending = false;
    void load();
  }
}

function updateRemote(saved: { text: string; version: string | null }) {
  if (file.value) file.value = { ...file.value, remote_text: saved.text, remote_version: saved.version };
}

function preview() {
  mode.value = 'preview';
  changes.value = undefined;
  currentChange.value = 0;
}

async function compare() {
  if (!file.value || (mode.value === 'diff' && !compareError.value) || loadingLocal.value) return;
  mode.value = 'diff';
  if (local.value !== undefined) return;
  compareError.value = '';
  loadingLocal.value = true;
  const request = revision;
  try {
    const result = await invoke<LocalPreview>('preview_local', { id: file.value.id, path: file.value.path });
    if (request !== revision) return;
    if (result.kind === 'text') local.value = result.text;
    else compareError.value = { missing: '本地没有对应文件', too_large: '本地文件超过 512 KB', not_text: '本地文件不是 UTF-8 文本' }[result.kind];
  } catch (error) { if (request === revision) compareError.value = String(error); }
  finally { if (request === revision) loadingLocal.value = false; }
}

async function setFullscreen(value: boolean) {
  if (resizing.value) return;
  resizing.value = true;
  windowError.value = '';
  try { await viewer.setFullscreen(value); fullscreen.value = value; }
  catch (error) { windowError.value = String(error); }
  finally { resizing.value = false; }
}

function onKey(event: KeyboardEvent) {
  if (event.key === 'F11' || (event.key === 'Escape' && fullscreen.value && !event.defaultPrevented)) {
    event.preventDefault();
    void setFullscreen(event.key !== 'Escape' && !fullscreen.value);
  }
}

onMounted(async () => {
  window.addEventListener('keydown', onKey);
  try { unlisten = await viewer.listen('file-viewer-updated', () => void load()); }
  catch (error) { windowError.value = String(error); }
  await load();
});
onUnmounted(() => { unlisten?.(); window.removeEventListener('keydown', onKey); });
</script>

<template>
  <main class="detached-file remote-editor" aria-label="独立文件窗口">
    <header class="editor-toolbar">
      <div class="editor-file"><FileCode2 :size="17" aria-hidden="true" /><span :title="file?.remote_path">{{ file?.name ?? '远端文件' }}</span></div>
      <div class="editor-actions">
        <div v-if="file" class="editor-modes" aria-label="查看模式">
          <button :aria-pressed="mode === 'preview'" :disabled="editing" @click="preview">预览</button>
          <button :aria-pressed="mode === 'diff'" :disabled="editing || loadingLocal" @click="compare"><GitCompareArrows :size="14" aria-hidden="true" />对比</button>
        </div>
        <RemoteEdit v-if="file" ref="edit" :key="fileVersion" :id="file.id" :path="file.path" :target="file.remote_path" :text="file.remote_text" :version="file.remote_version" :disabled="mode === 'diff' && local === undefined" @editing="setEditing" @saved="updateRemote" @note="(message, failed) => { editNote = message; editError = failed; }" />
        <button class="icon" :aria-label="fullscreen ? '退出全屏' : '全屏'" :title="fullscreen ? '退出全屏 (Esc)' : '全屏 (F11)'" :disabled="resizing" @click="setFullscreen(!fullscreen)"><Minimize v-if="fullscreen" :size="16" /><Maximize v-else :size="16" /></button>
      </div>
    </header>
    <div v-if="mode === 'diff' && local !== undefined" class="compare-head">
      <div :title="file?.local_path">本地</div><div :title="file?.remote_path">远端</div>
      <div class="diff-steps"><button class="icon" title="上一处差异" aria-label="上一处差异" :disabled="!changes" @click="editor?.step(-1)"><ArrowUp :size="15" /></button><button class="icon" title="下一处差异" aria-label="下一处差异" :disabled="!changes" @click="editor?.step(1)"><ArrowDown :size="15" /></button></div>
    </div>
    <div class="editor-content">
      <p v-if="loadError || (mode === 'diff' && compareError)" class="editor-message error-text" role="alert">{{ loadError || compareError }}</p>
      <p v-else-if="!file || (mode === 'diff' && loadingLocal)" class="editor-message" role="status">正在读取文件…</p>
      <CodePanel v-else :key="fileVersion" ref="editor" :filename="file.name" :remote="file.remote_text" :local="mode === 'diff' ? local : undefined" :editable="editing" @changes="changes = $event" @navigate="currentChange = $event" @update="edit?.update($event)" @save="edit?.requestSave()" />
    </div>
    <footer class="editor-status">
      <span v-if="editNote" :class="{ 'error-text': editError }" :role="editError ? 'alert' : 'status'">{{ editNote }}</span>
      <span v-else-if="windowError" class="error-text" role="alert">{{ windowError }}</span>
      <code v-else :title="file?.remote_path">{{ file?.remote_path }}</code>
      <span v-if="mode === 'diff' && changes !== undefined" class="editor-meta" aria-live="polite">{{ currentChange ? `差异 ${currentChange} / ${changes}` : changes ? `${changes} 处差异` : '文本相同' }} · {{ editing ? '编辑远端' : '只读' }}</span>
      <span v-else class="editor-meta">{{ editing ? '编辑远端' : '只读' }}</span>
    </footer>
  </main>
</template>
