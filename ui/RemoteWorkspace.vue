<script setup lang="ts">
import { computed, defineAsyncComponent, nextTick, onMounted, onUnmounted, ref, shallowRef } from 'vue';
import { invoke } from '@tauri-apps/api/core';
import { save } from '@tauri-apps/plugin-dialog';
import { ArrowDown, ArrowUp, ChevronRight, Download, ExternalLink, Eye, FileCode2, Folder, FolderOpen, GitCompareArrows, RotateCw, Server } from 'lucide-vue-next';
import RemoteEdit from './RemoteEdit.vue';

type Entry = { name: string; path: string; directory: boolean; size: number | null; excluded: boolean };
type Listing = { entries: Entry[]; truncated: boolean };
type Preview = { kind: 'text'; text: string; size: number; version: string | null } | { kind: 'too_large' | 'not_text' | 'missing' };
type Branch = { listing?: Listing; pending?: boolean; error?: string };
type Row = { depth: number; entry: Entry } | { depth: number; path: string; status: string; warning?: boolean };
type ViewMode = 'preview' | 'diff';
type FileMenu = { entry: Entry; anchor: HTMLButtonElement; x: number; y: number };

const CodePanel = defineAsyncComponent(() => import('./CodePanel.vue'));
const props = defineProps<{ projectId: string; root: string; localRoot: string }>();
const emit = defineEmits<{ editing: [boolean] }>();
const branches = ref<Record<string, Branch>>(Object.create(null));
const expanded = ref(new Set<string>());
const selection = ref<Entry>();
const remote = ref<Preview>();
const local = ref<Preview>();
const editor = ref<{ step: (direction: number) => void }>();
const mode = ref<ViewMode>('preview');
const changes = ref<number>();
const currentChange = ref(0);
const fileBusy = ref(false);
const localBusy = ref(false);
const downloading = ref(false);
const openingWindow = ref(false);
const windowError = ref('');
const fileError = ref('');
const localError = ref('');
const downloadNote = ref('');
const downloadFailed = ref(false);
const showExcluded = ref(true);
const editing = ref(false);
const editNote = ref('');
const editError = ref(false);
const edit = ref<InstanceType<typeof RemoteEdit>>();
const fileMenu = shallowRef<FileMenu>();
const menuElement = ref<HTMLDivElement>();
let fileRequestId = 0;
let listingRevision = 0;

const pathLabel = computed(() => selection.value ? `${props.root}/${selection.value.path}` : props.root);
const rows = computed(() => {
  const output: Row[] = [];
  function append(path: string, depth: number) {
    const branch = branches.value[path];
    if (branch?.pending) output.push({ depth, path, status: '正在读取目录…' });
    else if (branch?.error) output.push({ depth, path, status: branch.error, warning: true });
    else if (!branch?.listing?.entries.length) output.push({ depth, path, status: '空目录' });
    else {
      for (const entry of branch.listing.entries) {
        output.push({ depth, entry });
        if (entry.directory && expanded.value.has(entry.path)) append(entry.path, depth + 1);
      }
      if (branch.listing.truncated) output.push({ depth, path, status: '仅显示前 5,000 项' });
    }
  }
  append('', 0);
  return output;
});

async function list(path: string) {
  if (branches.value[path]?.pending) return;
  const request = listingRevision;
  branches.value[path] = { pending: true };
  try {
    const listing = await invoke<Listing>('list_remote', { id: props.projectId, path, showExcluded: showExcluded.value });
    if (request === listingRevision) branches.value[path] = { listing };
  } catch (error) { if (request === listingRevision) branches.value[path] = { error: String(error) }; }
}

function toggle(path: string) {
  if (expanded.value.delete(path)) return;
  expanded.value.add(path);
  if (!branches.value[path]?.listing) void list(path);
}

async function openFile(entry: Entry) {
  const request = ++fileRequestId;
  selection.value = entry;
  fileBusy.value = true;
  localBusy.value = false;
  remote.value = undefined;
  local.value = undefined;
  fileError.value = '';
  localError.value = '';
  downloadNote.value = '';
  editNote.value = '';
  windowError.value = '';
  changes.value = undefined;
  currentChange.value = 0;
  mode.value = 'preview';
  try {
    const result = await invoke<Preview>('preview_remote', { id: props.projectId, path: entry.path });
    if (request === fileRequestId) remote.value = result;
  } catch (error) { if (request === fileRequestId) fileError.value = String(error); }
  finally { if (request === fileRequestId) fileBusy.value = false; }
}

async function compare() {
  if (!selection.value || remote.value?.kind !== 'text') return;
  mode.value = 'diff';
  changes.value = undefined;
  currentChange.value = 0;
  local.value = undefined;
  localError.value = '';
  localBusy.value = true;
  const request = fileRequestId;
  try {
    const result = await invoke<Preview>('preview_local', { id: props.projectId, path: selection.value.path });
    if (request === fileRequestId) local.value = result;
  } catch (error) { if (request === fileRequestId) localError.value = String(error); }
  finally { if (request === fileRequestId) localBusy.value = false; }
}

function reloadTree() {
  listingRevision++;
  expanded.value.clear();
  branches.value = Object.create(null);
  void list('');
}

function refresh() {
  reloadTree();
  if (selection.value) void openFile(selection.value);
}

function toggleExcluded() {
  showExcluded.value = !showExcluded.value;
  if (!showExcluded.value && selection.value?.excluded) {
    fileRequestId++;
    selection.value = remote.value = local.value = undefined;
    fileBusy.value = localBusy.value = false;
    mode.value = 'preview';
    changes.value = undefined;
    fileError.value = editNote.value = downloadNote.value = windowError.value = '';
  }
  reloadTree();
}

function setEditing(value: boolean) {
  editing.value = value;
  emit('editing', value);
}

async function download() {
  const entry = selection.value;
  if (!entry || downloading.value) return;
  downloading.value = true;
  downloadNote.value = '';
  downloadFailed.value = false;
  try {
    const destination = await save({ title: '下载远端文件', defaultPath: entry.name });
    if (!destination) return;
    await invoke('download_remote', { id: props.projectId, path: entry.path, destination });
    downloadNote.value = `已下载 ${entry.name}`;
  } catch (error) { downloadFailed.value = true; downloadNote.value = String(error); }
  finally { downloading.value = false; }
}

async function openWindow(entry = selection.value, requestedMode?: ViewMode) {
  if (!entry || openingWindow.value) return;
  openingWindow.value = true;
  windowError.value = '';
  try {
    const text = requestedMode
      ? await invoke<Preview>('preview_remote', { id: props.projectId, path: entry.path })
      : remote.value;
    if (!text) return;
    if (text.kind !== 'text') throw new Error(descriptions[text.kind]);
    await invoke('open_file_viewer', { request: {
      id: props.projectId, path: entry.path, remoteText: text.text, remoteVersion: text.version,
      localText: !requestedMode && mode.value === 'diff' && local.value?.kind === 'text' ? local.value.text : null,
      compareOnOpen: requestedMode === 'diff',
    } });
  } catch (error) { windowError.value = String(error); }
  finally { openingWindow.value = false; }
}

async function showFileMenu(event: MouseEvent | KeyboardEvent, entry: Entry) {
  if (entry.directory || openingWindow.value) return;
  const anchor = event.currentTarget as HTMLButtonElement;
  const bounds = anchor.getBoundingClientRect();
  const pointer = event instanceof MouseEvent && (event.button === 2 || event.clientX !== 0 || event.clientY !== 0) ? event : null;
  const menu = { entry, anchor, x: pointer?.clientX ?? bounds.left, y: pointer?.clientY ?? bounds.bottom };
  fileMenu.value = menu;
  await nextTick();
  if (fileMenu.value !== menu || !menuElement.value) return;
  const { offsetWidth, offsetHeight } = menuElement.value;
  fileMenu.value = {
    ...menu,
    x: Math.max(4, Math.min(menu.x, window.innerWidth - offsetWidth - 4)),
    y: Math.max(4, Math.min(menu.y, window.innerHeight - offsetHeight - 4)),
  };
  menuElement.value.querySelector('button')?.focus({ preventScroll: true });
}

function dismissMenu(restoreFocus = false) {
  if (restoreFocus) fileMenu.value?.anchor.focus({ preventScroll: true });
  fileMenu.value = undefined;
}

function onMenuKey(event: KeyboardEvent) {
  if (event.key === 'Escape' || event.key === 'Tab') {
    if (event.key === 'Escape') event.preventDefault();
    dismissMenu(true);
    return;
  }
  if (!['ArrowDown', 'ArrowUp', 'Home', 'End'].includes(event.key)) return;
  event.preventDefault();
  const items = Array.from(menuElement.value?.querySelectorAll('button') ?? []);
  const index = items.indexOf(document.activeElement as HTMLButtonElement);
  const next = event.key === 'Home' ? 0 : event.key === 'End' ? items.length - 1
    : (index + (event.key === 'ArrowDown' ? 1 : -1) + items.length) % items.length;
  items[next]?.focus();
}

function onFileKey(event: KeyboardEvent, entry: Entry) {
  if (!entry.directory && (event.key === 'ContextMenu' || (event.key === 'F10' && event.shiftKey))) {
    event.preventDefault();
    void showFileMenu(event, entry);
  }
}

function chooseFileAction(viewMode: ViewMode) {
  const entry = fileMenu.value?.entry;
  dismissMenu(true);
  if (entry) void openWindow(entry, viewMode);
}

function onOutsidePointer(event: PointerEvent) {
  if (!menuElement.value?.contains(event.target as Node)) dismissMenu();
}

function closeFileMenu() { dismissMenu(); }

const descriptions = { too_large: '超过 512 KB，无法预览', not_text: '不是可预览的 UTF-8 文本', missing: '本地没有对应文件' };
const readableBytes = (size: number) => size < 1024 ? `${size} B` : `${(size / 1024).toFixed(1)} KB`;
onMounted(() => {
  window.addEventListener('pointerdown', onOutsidePointer, true);
  window.addEventListener('resize', closeFileMenu);
  window.addEventListener('blur', closeFileMenu);
  void list('');
});
onUnmounted(() => {
  window.removeEventListener('pointerdown', onOutsidePointer, true);
  window.removeEventListener('resize', closeFileMenu);
  window.removeEventListener('blur', closeFileMenu);
});
</script>

<template>
  <section class="remote-workspace" aria-label="远端工作区">
    <aside class="remote-explorer" aria-label="目录浏览器">
      <header class="explorer-header"><span><Server :size="15" />远端目录</span><div class="explorer-actions"><button class="icon" title="显示排除项" aria-label="显示排除项" :aria-pressed="showExcluded" :disabled="editing || !!branches['']?.pending" @click="toggleExcluded"><Eye :size="15" /></button><button class="icon" title="刷新远端目录" aria-label="刷新远端目录" :disabled="editing || !!branches['']?.pending" @click="refresh"><RotateCw :size="15" /></button></div></header>
      <code class="explorer-root" :title="root">{{ root }}</code>
      <div class="explorer-list" aria-label="项目文件" @contextmenu.prevent @scroll="closeFileMenu">
        <template v-for="row in rows" :key="'entry' in row ? `entry:${row.entry.path}` : `status:${row.path}`">
          <button v-if="'entry' in row" class="tree-row" :class="{ selected: selection?.path === row.entry.path || fileMenu?.entry.path === row.entry.path }" :style="{ '--depth': Math.min(row.depth, 12) }" :title="row.entry.path" :aria-expanded="row.entry.directory ? expanded.has(row.entry.path) : fileMenu?.entry.path === row.entry.path" :aria-haspopup="row.entry.directory ? undefined : 'menu'" :aria-current="selection?.path === row.entry.path ? 'true' : undefined" :disabled="!row.entry.directory && (fileBusy || editing)" @click="row.entry.directory ? toggle(row.entry.path) : openFile(row.entry)" @contextmenu="showFileMenu($event, row.entry)" @keydown="onFileKey($event, row.entry)">
            <ChevronRight v-if="row.entry.directory" class="tree-chevron" :class="{ expanded: expanded.has(row.entry.path) }" :size="13" aria-hidden="true" />
            <component :is="row.entry.directory ? expanded.has(row.entry.path) ? FolderOpen : Folder : FileCode2" :size="15" class="file-icon" aria-hidden="true" />
            <span>{{ row.entry.name }}</span>
            <small v-if="row.entry.excluded" class="excluded-label">不同步</small>
          </button>
          <div v-else class="tree-status" :class="{ 'error-text': row.warning }" :style="{ '--depth': Math.min(row.depth, 12) }" :role="row.warning ? 'alert' : 'status'">
            {{ row.status }} <button v-if="row.warning" @click="list(row.path)">重试</button>
          </div>
        </template>
      </div>
    </aside>
    <Teleport to="body">
      <div v-if="fileMenu" ref="menuElement" class="file-context-menu" role="menu" :aria-label="fileMenu.entry.name" :style="{ left: `${fileMenu.x}px`, top: `${fileMenu.y}px` }" @keydown="onMenuKey" @contextmenu.prevent>
        <button type="button" role="menuitem" tabindex="-1" @click="chooseFileAction('preview')"><Eye :size="15" aria-hidden="true" />预览</button>
        <button type="button" role="menuitem" tabindex="-1" @click="chooseFileAction('diff')"><GitCompareArrows :size="15" aria-hidden="true" />对比</button>
      </div>
    </Teleport>

    <div class="remote-editor">
      <div class="editor-toolbar">
        <div class="editor-file"><FileCode2 :size="15" aria-hidden="true" /><span :title="pathLabel">{{ selection?.name ?? '代码预览' }}</span></div>
        <div v-if="selection" class="editor-actions">
          <div class="editor-modes" aria-label="查看模式">
            <button :aria-pressed="mode === 'preview'" :disabled="editing" @click="mode = 'preview'">预览</button>
            <button :aria-pressed="mode === 'diff'" :disabled="editing || remote?.kind !== 'text' || localBusy" @click="compare"><GitCompareArrows :size="14" aria-hidden="true" />对比</button>
          </div>
          <RemoteEdit v-if="remote?.kind === 'text'" ref="edit" :key="selection.path" :id="projectId" :path="selection.path" :target="pathLabel" :text="remote.text" :version="remote.version" :disabled="mode === 'diff' && local?.kind !== 'text'" @editing="setEditing" @saved="remote = $event" @note="(message, failed) => { editNote = message; editError = failed; }" />
          <button class="icon" title="在新窗口打开" aria-label="在新窗口打开" :disabled="editing || remote?.kind !== 'text' || (mode === 'diff' && local?.kind !== 'text') || openingWindow" @click="openWindow()"><ExternalLink :size="16" /></button>
          <button class="icon" title="下载另存为" aria-label="下载另存为" :disabled="selection.excluded || editing || downloading || fileBusy || !!fileError" @click="download"><Download :size="16" /></button>
        </div>
      </div>
      <div v-if="mode === 'diff' && local?.kind === 'text'" class="compare-head">
        <div :title="`${localRoot}/${selection?.path}`">本地</div><div :title="pathLabel">远端</div>
        <div class="diff-steps"><button class="icon" title="上一处差异" aria-label="上一处差异" :disabled="!changes" @click="editor?.step(-1)"><ArrowUp :size="15" /></button><button class="icon" title="下一处差异" aria-label="下一处差异" :disabled="!changes" @click="editor?.step(1)"><ArrowDown :size="15" /></button></div>
      </div>
      <div class="editor-content">
        <p v-if="fileBusy || (mode === 'diff' && localBusy)" class="editor-message" role="status">正在读取文件…</p>
        <div v-else-if="fileError || (mode === 'diff' && localError)" class="editor-message error-text" role="alert">
          <span>{{ fileError || localError }}</span><button @click="fileError && selection ? openFile(selection) : compare()">重试</button>
        </div>
        <p v-else-if="!selection" class="editor-message"><FileCode2 :size="22" :stroke-width="1.5" />未选择文件</p>
        <p v-else-if="remote && remote.kind !== 'text'" class="editor-message">{{ descriptions[remote.kind] }}</p>
        <p v-else-if="mode === 'diff' && local && local.kind !== 'text'" class="editor-message">{{ local.kind === 'missing' ? descriptions.missing : `本地文件：${descriptions[local.kind]}` }}</p>
        <CodePanel v-else-if="remote?.kind === 'text'" ref="editor" :filename="selection.name" :remote="remote.text" :local="mode === 'diff' && local?.kind === 'text' ? local.text : undefined" :editable="editing" @changes="changes = $event" @navigate="currentChange = $event" @update="edit?.update($event)" @save="edit?.requestSave()" />
      </div>
      <footer class="editor-status">
        <span v-if="windowError" class="error-text" role="alert">{{ windowError }}</span>
        <span v-else-if="openingWindow" role="status">正在打开文件窗口…</span>
        <span v-else-if="editNote" :class="{ 'error-text': editError }" :role="editError ? 'alert' : 'status'">{{ editNote }}</span>
        <span v-else-if="downloading" role="status">正在下载…</span>
        <span v-else-if="downloadNote" :class="{ 'error-text': downloadFailed }" role="status">{{ downloadNote }}</span>
        <span v-else-if="mode === 'diff' && changes !== undefined" aria-live="polite">{{ currentChange ? `差异 ${currentChange} / ${changes}` : changes ? `${changes} 处差异` : '文本相同' }}</span>
        <code v-else :title="pathLabel">{{ selection?.path ?? root }}</code>
        <span v-if="remote?.kind === 'text'" class="editor-meta">{{ selection?.excluded ? '不同步 · ' : '' }}UTF-8 · {{ readableBytes(remote.size) }} · {{ editing ? '编辑远端' : '只读' }}</span>
      </footer>
    </div>
  </section>
</template>
