<script setup lang="ts">
import { computed, defineAsyncComponent, nextTick, onMounted, onUnmounted, ref, watch } from 'vue';
import { invoke } from '@tauri-apps/api/core';
import { open } from '@tauri-apps/plugin-dialog';
import { Activity, ArrowDownUp, ArrowRight, CircleAlert, CloudUpload, FileCode2, Folder, FolderOpen, ImagePlus, KeyRound, ListFilter, Pause, Play, Plus, Radio, RotateCcw, RotateCw, Server, Settings2, Trash2, Upload, X } from 'lucide-vue-next';
import mark from './mark.svg';

type Phase = 'stopped' | 'starting' | 'watching' | 'uploading' | 'deleting' | 'retry' | 'review' | 'blocked' | 'stopping';
type Profile = { id: string; name: string; local_root: string; remote_root: string; connection_id: string; exclude: string[]; bulk_limit: number; auto_start: boolean; sync_deletes: boolean; icon?: string };
type Ssh = { host: string; user: string | null; port: number | null; identity_file: string | null; ssh_config: string | null };
type SharedConnection = { id: string; name: string; ssh: Ssh };
type Record = { at: number; kind: string; message: string; path: string | null; size: number | null };
type Status = { phase: Phase; pending: number; uploaded: number; logs: Record[] };
type Snapshot = { projects: Profile[]; connections: SharedConnection[]; statuses: { [id: string]: Status | undefined } };
type PathResult = { local: string; remote: string; excluded: string | null; operation?: 'upload' | 'delete' };
type BatchStart = { started: number; unbound: number; errors: string[] };
type Tab = 'activity' | 'connection' | 'mapping' | 'exclude' | 'remote';

const phases: RecordMap = { stopped: '已停止', starting: '正在启动', watching: '监听中', uploading: '上传中', deleting: '正在删除', retry: '等待重试', review: '待确认', blocked: '同步受阻', stopping: '正在停止' };
const logLabels: { [kind: string]: string } = { uploaded: '已上传', downloaded: '已下载', edited: '远端已编辑', deleted: '已删除', error: '失败', info: '监听' };
type RecordMap = { [key in Phase]: string };
const tabs = [{ id: 'activity', label: '活动', icon: Activity }, { id: 'remote', label: '远端文件', icon: FolderOpen }, { id: 'connection', label: '连接', icon: Server }, { id: 'mapping', label: '映射', icon: ArrowDownUp }, { id: 'exclude', label: '排除规则', icon: ListFilter }] as const;
const RemoteWorkspace = defineAsyncComponent(() => import('./RemoteWorkspace.vue'));
const empty = (): Profile => ({ id: '', name: '', local_root: '', remote_root: '', connection_id: '', exclude: [], bulk_limit: 100, auto_start: false, sync_deletes: false });
const emptyConnection = (): SharedConnection => ({ id: '', name: '', ssh: { host: '', user: null, port: null, identity_file: null, ssh_config: null } });
const data = ref<Snapshot>({ projects: [], connections: [], statuses: {} });
const selected = ref('');
const connectionsView = ref(false);
const tab = ref<Tab>('activity');
const editingRemote = ref(false);
const project = computed(() => data.value.projects.find(p => p.id === selected.value));
const connectionFor = (id: string) => data.value.connections.find(c => c.id === id);
const connection = computed(() => project.value && connectionFor(project.value.connection_id));
const address = (ssh: Ssh) => `${ssh.user ? ssh.user + '@' : ''}${ssh.host}${ssh.port ? ':' + ssh.port : ''}`;
const linkedProjects = (id: string) => id ? data.value.projects.filter(p => p.connection_id === id) : [];
const status = computed<Status>(() => data.value.statuses[selected.value] ?? { phase: 'stopped', pending: 0, uploaded: 0, logs: [] });
const active = computed(() => data.value.projects.filter(p => (data.value.statuses[p.id]?.phase ?? 'stopped') !== 'stopped').length);
const running = computed(() => status.value.phase !== 'stopped');
const projectStatus = (id: string) => data.value.statuses[id]?.phase ?? 'stopped';
const canStartAll = computed(() => data.value.projects.some(p => p.connection_id && projectStatus(p.id) === 'stopped'));
const loaded = ref(false);
const loadError = ref('');
const message = ref('');
const warning = ref(false);
const busy = ref(false);
const draft = ref<Profile | null>(null);
const excludeText = ref('');
const formMsg = ref('');
const formError = ref(false);
const editor = ref<HTMLDialogElement>();
const iconInput = ref<HTMLInputElement>();
const iconBusy = ref(false);
const iconError = ref('');
const connectionEditor = ref<HTMLDialogElement>();
const connectionDraft = ref<SharedConnection>();
const connectionBusy = ref(false);
const connectionMsg = ref('');
const connectionError = ref(false);
const fromProject = ref(false);
const connectionToRemove = ref<SharedConnection>();
const editedConnectionProjects = computed(() => linkedProjects(connectionDraft.value?.id ?? ''));
const connectionLocked = computed(() => editedConnectionProjects.value.some(p => projectStatus(p.id) !== 'stopped'));
const changedSsh = computed(() => {
  const saved = connectionFor(connectionDraft.value?.id ?? '');
  return saved && JSON.stringify(saved.ssh) !== JSON.stringify(cleanConnection().ssh);
});
const confirm = ref<HTMLDialogElement>();
const confirmation = ref<'delete' | 'review' | 'upload' | 'connection' | null>(null);
const reviewPaths = ref<PathResult[]>([]);
const reviewIncludesDeletes = computed(() => reviewPaths.value.some(p => p.operation === 'delete'));
const query = ref('');
const pathResult = ref<PathResult>();
const manualPath = ref<PathResult>();
let timer: number | undefined;
let refreshRequest: Promise<void> | undefined;

async function refresh() {
  if (!refreshRequest) refreshRequest = (async () => {
    try {
      data.value = await invoke<Snapshot>('snapshot');
      if (!data.value.projects.some(p => p.id === selected.value)) selected.value = data.value.projects[0]?.id ?? '';
      loadError.value = '';
    } catch (error) { loadError.value = String(error); }
    finally { loaded.value = true; refreshRequest = undefined; }
  })();
  await refreshRequest;
}
onMounted(() => { void refresh(); timer = window.setInterval(() => void refresh(), 900); });
onUnmounted(() => window.clearInterval(timer));
watch(selected, () => { tab.value = 'activity'; query.value = ''; pathResult.value = undefined; message.value = ''; });

async function act(fn: () => Promise<void>, success = '') {
  busy.value = true; message.value = ''; warning.value = false;
  try { await fn(); message.value = success; await refresh(); }
  catch (error) { warning.value = true; message.value = String(error); }
  finally { busy.value = false; }
}

async function edit(profile = empty()) {
  draft.value = { ...profile, exclude: [...profile.exclude] };
  iconError.value = '';
  if (!profile.id && data.value.connections.length === 1) draft.value.connection_id = data.value.connections[0].id;
  excludeText.value = profile.exclude.join('\n'); formMsg.value = ''; formError.value = false;
  await nextTick(); editor.value?.showModal();
}
function closeEditor() { if (!busy.value) { editor.value?.close(); draft.value = null; } }
async function chooseIcon(event: Event) {
  const input = event.target as HTMLInputElement;
  const file = input.files?.[0];
  input.value = '';
  const project = draft.value;
  if (!file || !project || iconBusy.value) return;
  iconError.value = '';
  iconBusy.value = true;
  try {
    if (!['image/png', 'image/jpeg', 'image/webp'].includes(file.type)) throw new Error('请选择 PNG、JPG 或 WebP 图片');
    if (file.size > 4 * 1024 * 1024) throw new Error('图片不能超过 4 MB');
    const bitmap = await createImageBitmap(file);
    try {
      const canvas = document.createElement('canvas');
      canvas.width = canvas.height = 48;
      const context = canvas.getContext('2d');
      if (!context) throw new Error('无法生成图标');
      const scale = 48 / Math.max(bitmap.width, bitmap.height);
      const width = Math.max(1, Math.round(bitmap.width * scale));
      const height = Math.max(1, Math.round(bitmap.height * scale));
      context.drawImage(bitmap, (48 - width) / 2, (48 - height) / 2, width, height);
      if (draft.value === project) project.icon = canvas.toDataURL('image/png');
    } finally { bitmap.close(); }
  } catch (error) { if (draft.value === project) iconError.value = error instanceof Error ? error.message : String(error); }
  finally { iconBusy.value = false; }
}
function cleaned(): Profile {
  const p = draft.value!;
  return { ...p, name: p.name.trim(), local_root: p.local_root.trim(), remote_root: p.remote_root.trim(),
    exclude: excludeText.value.split('\n').map(t => t.trim()).filter(Boolean) };
}
async function formAction(save: boolean) {
  if (iconBusy.value) return;
  busy.value = true; formMsg.value = ''; formError.value = false;
  try {
    if (save) {
      const saved = await invoke<Profile>('save_project', { profile: cleaned() });
      await refreshRequest;
      await refresh(); selectProject(saved.id); editor.value?.close(); draft.value = null;
    } else { await invoke('test_project_connection', { profile: cleaned() }); formMsg.value = 'SFTP 已连接，远端目录可写。'; }
  } catch (error) { formError.value = true; formMsg.value = String(error); }
  finally { busy.value = false; }
}
async function browse(field: 'local_root' | 'identity_file' | 'ssh_config') {
  try {
    const picked = await open({ directory: field === 'local_root', multiple: false });
    if (!picked) return;
    if (field === 'local_root' && draft.value) draft.value.local_root = picked;
    if (field !== 'local_root' && connectionDraft.value) connectionDraft.value.ssh[field] = picked;
  } catch (error) {
    if (field === 'local_root') { formError.value = true; formMsg.value = String(error); }
    else { connectionError.value = true; connectionMsg.value = String(error); }
  }
}
function selectProject(id: string) { connectionsView.value = false; selected.value = id; message.value = ''; }
function showConnections() { connectionsView.value = true; message.value = ''; }
async function editConnection(saved = emptyConnection(), pick = false) {
  connectionDraft.value = { ...saved, ssh: { ...saved.ssh } };
  fromProject.value = pick;
  connectionMsg.value = ''; connectionError.value = false;
  await nextTick(); connectionEditor.value?.showModal();
}
function closeConnection() {
  if (!connectionBusy.value) { connectionEditor.value?.close(); connectionDraft.value = undefined; }
}
function cleanConnection(): SharedConnection {
  const c = connectionDraft.value!;
  const ssh = c.ssh;
  return { ...c, name: c.name.trim(), ssh: { ...ssh, host: ssh.host.trim(), user: ssh.user?.trim() || null,
    port: ssh.port || null, identity_file: ssh.identity_file?.trim() || null, ssh_config: ssh.ssh_config?.trim() || null } };
}
async function connectionAction(save: boolean) {
  connectionBusy.value = true; connectionMsg.value = ''; connectionError.value = false;
  try {
    const config = cleanConnection();
    if (save) {
      const saved = await invoke<SharedConnection>('save_connection', { connection: config });
      await refreshRequest;
      await refresh();
      if (fromProject.value && draft.value) draft.value.connection_id = saved.id;
      connectionEditor.value?.close(); connectionDraft.value = undefined;
    } else {
      await invoke('test_saved_connection', { ssh: config.ssh });
      connectionMsg.value = 'SFTP 连接成功。';
    }
  } catch (error) { connectionError.value = true; connectionMsg.value = String(error); }
  finally { connectionBusy.value = false; }
}
function removeConnection(item: SharedConnection) {
  connectionToRemove.value = item;
  void openConfirm('connection');
}
const control = (action: string) => act(() => invoke('control_project', { id: selected.value, action }));
const start = () => act(() => invoke('start_project', { id: selected.value }));
async function startAll() {
  if (busy.value || !canStartAll.value) return;
  busy.value = true; warning.value = false; message.value = '';
  try {
    const result = await invoke<BatchStart>('start_all_projects');
    await refresh();
    const summary = [result.started ? `${result.started} 个项目已发起监听` : '未启动新项目'];
    if (result.unbound) summary.push(`跳过 ${result.unbound} 个未绑定 SSH 的项目`);
    if (result.errors.length) summary.push(`启动失败：${result.errors.join('；')}`);
    warning.value = result.errors.length > 0;
    message.value = summary.join('。');
  } catch (error) { warning.value = true; message.value = String(error); }
  finally { busy.value = false; }
}
const test = () => act(() => invoke('test_project_connection', { profile: project.value }), 'SFTP 已连接，远端目录可写。');
const preview = () => act(async () => { pathResult.value = undefined; pathResult.value = await invoke<PathResult>('preview_path', { id: selected.value, path: query.value.trim() }); });
async function openConfirm(mode: 'delete' | 'review' | 'upload' | 'connection') {
  if (mode === 'review') await act(async () => { reviewPaths.value = await invoke<PathResult[]>('get_pending', { id: selected.value }); });
  if (warning.value && mode === 'review') return;
  confirmation.value = mode;
  await nextTick(); confirm.value?.showModal();
}
async function manual() {
  await act(async () => {
    const path = await open({ directory: false, multiple: false, defaultPath: project.value?.local_root });
    if (!path) return;
    manualPath.value = await invoke<PathResult>('preview_path', { id: selected.value, path });
    if (manualPath.value.excluded) throw new Error(`已排除：${manualPath.value.excluded}`);
    await openConfirm('upload');
  });
}
async function confirmAction() {
  const mode = confirmation.value;
  confirm.value?.close();
  if (mode === 'review') await control('approve');
  if (mode === 'delete') await act(() => invoke('remove_project', { id: selected.value }));
  if (mode === 'connection' && connectionToRemove.value) await act(() => invoke('remove_connection', { id: connectionToRemove.value!.id }));
  if (mode === 'upload' && manualPath.value) await act(() => invoke('send_file', { id: selected.value, path: manualPath.value!.local }));
}
const time = (at: number) => new Intl.DateTimeFormat('zh-CN', { hour: '2-digit', minute: '2-digit', second: '2-digit', hour12: false }).format(at);
const groupBytes = new Intl.NumberFormat('zh-CN');
function formatBytes(bytes: number) {
  const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB', 'PiB', 'EiB'];
  const unit = bytes < 1024 ? 0 : Math.min(Math.floor(Math.log2(bytes) / 10), units.length - 1);
  return `${(bytes / 1024 ** unit).toFixed(unit ? 1 : 0)} ${units[unit]}`;
}
</script>

<template>
  <div class="app">
    <header class="appbar">
      <div class="brand"><img :src="mark" width="34" height="34" alt="" /><strong>Project SSH</strong><span class="divider"></span><span class="workspace">部署工作台</span></div>
      <div class="appbar-meta"><span :class="['dot', active && 'live']"></span>{{ active }} 个项目运行中</div>
    </header>

    <div class="shell">
      <aside class="sidebar" aria-label="项目">
        <div class="side-title"><div><span>项目</span><span class="count">{{ data.projects.length }}</span></div><button class="icon" title="新建项目" aria-label="新建项目" :disabled="editingRemote" @click="edit()"><Plus :size="19" /></button></div>
        <button class="side-batch" title="启动所有已绑定 SSH 且已停止的项目" :disabled="busy || !canStartAll" @click="startAll"><Play :size="15" aria-hidden="true" />全部监听</button>
        <div class="project-list">
          <button v-for="p in data.projects" :key="p.id" :class="['project-row', !connectionsView && selected === p.id && 'selected']" :aria-current="!connectionsView && selected === p.id ? 'true' : undefined" :disabled="editingRemote && selected !== p.id" @click="selectProject(p.id)">
            <span class="project-icon" aria-hidden="true"><img v-if="p.icon" :src="p.icon" alt="" /><Folder v-else :size="17" /></span><span class="project-copy"><strong :title="p.name">{{ p.name }}</strong><small :title="connectionFor(p.connection_id)?.name">{{ connectionFor(p.connection_id)?.name ?? '未绑定 SSH' }}</small></span><span :class="['dot', projectStatus(p.id)]" :title="phases[projectStatus(p.id)]" :aria-label="phases[projectStatus(p.id)]"></span>
          </button>
          <div v-if="loaded && !data.projects.length" class="side-empty">没有已配置的项目</div>
        </div>
        <div class="side-footer"><button :class="['settings-nav', connectionsView && 'selected']" :aria-current="connectionsView ? 'page' : undefined" :disabled="editingRemote" @click="showConnections"><Server :size="16" /><span>SSH 连接</span><span class="count">{{ data.connections.length }}</span></button></div>
      </aside>

      <main v-if="connectionsView" class="main connections-view">
        <header class="project-head"><div class="head-line"><div class="title-line"><h1>SSH 连接</h1></div><button class="primary" @click="editConnection()"><Plus :size="17" />新建连接</button></div></header>
        <div v-if="message" :class="['notice', warning && 'error-text']" role="status"><CircleAlert v-if="warning" :size="17" />{{ message }}<button class="icon" aria-label="关闭提示" @click="message = ''"><X :size="14" /></button></div>
        <section class="pane">
          <div class="connections-table" v-if="data.connections.length">
            <div class="connections-row connections-heading"><span>连接 / 地址</span><span>引用项目</span><span>操作</span></div>
            <div v-for="item in data.connections" :key="item.id" class="connections-row">
              <div class="connection-identity"><span class="project-icon"><Server :size="16" /></span><div><strong>{{ item.name }}</strong><code>{{ address(item.ssh) }}</code></div></div>
              <span class="muted" :title="linkedProjects(item.id).map(p => p.name).join('、')">{{ linkedProjects(item.id).length }} 个项目</span>
              <div class="actions"><button class="icon" :title="`编辑 ${item.name}`" :aria-label="`编辑 ${item.name}`" :disabled="busy" @click="editConnection(item)"><Settings2 :size="16" /></button><button class="icon danger" :title="`移除 ${item.name}`" :aria-label="`移除 ${item.name}`" :disabled="busy" @click="removeConnection(item)"><Trash2 :size="16" /></button></div>
            </div>
          </div>
          <div v-else class="log-empty"><Server :size="21" :stroke-width="1.5" />没有已保存的连接</div>
        </section>
      </main>

      <main v-else-if="!project" class="empty-screen">
        <div class="empty-content">
          <div class="empty-icon"><CloudUpload :size="31" :stroke-width="1.55" /></div>
          <h1>{{ !loaded ? '正在读取项目' : loadError ? '无法读取项目' : '尚未添加项目' }}</h1>
          <p v-if="loadError" class="error-text">{{ loadError }}</p>
          <button v-else-if="loaded" class="primary" @click="edit()"><Plus :size="17" />新建项目</button>
        </div>
      </main>

      <main v-else class="main">
        <section class="project-head">
          <div class="head-line">
            <div class="heading"><div class="title-line"><h1>{{ project.name }}</h1><span :class="['badge', status.phase]"><span :class="['dot', status.phase]"></span>{{ phases[status.phase] }}</span></div><div class="target"><Server :size="14" /><span>{{ connection?.name ?? '未配置连接' }}</span><code v-if="connection && address(connection.ssh) !== connection.name">{{ address(connection.ssh) }}</code></div></div>
            <div class="actions"><button class="icon" title="手动上传文件" aria-label="手动上传文件" :disabled="editingRemote || running || busy || !connection" @click="manual"><Upload :size="17" /></button><button class="icon" title="编辑项目" aria-label="编辑项目" :disabled="editingRemote || running || busy" @click="edit(project)"><Settings2 :size="17" /></button><button v-if="running" :disabled="status.phase === 'stopping' || busy" @click="control('stop')"><Pause :size="15" /><span>停止<span class="optional">监听</span></span></button><button v-else class="primary" :disabled="busy || !connection" @click="start"><Play :size="15" />启动监听</button></div>
          </div>
          <div class="mapping-bar"><div><FolderOpen :size="17" /><code :title="project.local_root">{{ project.local_root }}</code></div><ArrowRight :size="18" class="map-arrow" /><div><Server :size="16" /><code :title="project.remote_root">{{ project.remote_root }}</code></div></div>
        </section>

        <nav class="tabs" aria-label="项目视图"><button v-for="item in tabs" :key="item.id" :aria-current="tab === item.id ? 'page' : undefined" :class="tab === item.id && 'current'" :disabled="editingRemote && tab !== item.id" @click="tab = item.id"><component :is="item.icon" :size="16" />{{ item.label }}</button></nav>
        <div v-if="message" :class="['notice', warning && 'error-text']" role="status"><CircleAlert v-if="warning" :size="17" />{{ message }}<button class="icon" aria-label="关闭提示" @click="message = ''"><X :size="14" /></button></div>
        <div v-if="!connection" class="notice"><Server :size="17" />未绑定 SSH <button :disabled="busy" @click="edit(project)"><Settings2 :size="15" />绑定连接</button></div>
        <div v-if="status.phase === 'review'" class="notice caution"><CircleAlert :size="17" />{{ status.pending }} 项操作等待确认 <button :disabled="busy" @click="openConfirm('review')">查看队列</button></div>
        <div v-if="status.phase === 'blocked' || status.phase === 'retry'" class="notice caution"><CircleAlert :size="17" />{{ phases[status.phase] }}<button :disabled="busy" @click="control('retry')"><RotateCw :size="15" />立即重试</button></div>

        <section v-if="tab === 'activity'" class="pane">
          <div class="metrics"><div><span>待同步</span><strong>{{ status.pending }}</strong></div><div><span>已上传 · 本次运行</span><strong>{{ status.uploaded }}</strong></div><div><span>自动监听</span><strong class="metric-label">{{ phases[status.phase] }}</strong></div></div>
          <div class="section-title"><h2>同步记录</h2><span>{{ status.logs.length }} 条</span></div>
          <div class="log-table"><div class="log-head"><span>时间</span><span>状态</span><span>文件 / 信息</span><span class="log-size">大小</span></div>
            <div v-for="(log, index) in status.logs" :key="`${log.at}-${index}`" class="log-row">
              <time>{{ time(log.at) }}</time><span :class="['log-kind', log.kind]"><Trash2 v-if="log.kind === 'deleted'" :size="13" /><span v-else class="dot" :class="log.kind"></span>{{ logLabels[log.kind] ?? log.kind }}</span>
              <div><code v-if="log.path">{{ log.path }}</code><small>{{ log.message === 'baseline' ? '已建立本地基线' : log.message === 'resumed' ? '已检查停机期间的变更' : log.message }}</small></div>
              <span class="log-size" :title="log.size == null ? undefined : `${groupBytes.format(log.size)} 字节`">{{ log.size == null ? '—' : formatBytes(log.size) }}</span>
            </div>
            <div v-if="!status.logs.length" class="log-empty"><FileCode2 :size="25" :stroke-width="1.4" /><span>暂无同步记录</span></div>
          </div>
        </section>
        <section v-else-if="tab === 'connection'" class="pane">
          <div class="section-title"><h2>SFTP 连接</h2><button :disabled="busy || !connection" @click="test"><Radio :size="16" />测试连接</button></div>
          <dl v-if="connection"><div><dt>共享连接</dt><dd>{{ connection.name }}</dd></div><div><dt>主机 / SSH 别名</dt><dd>{{ connection.ssh.host }}</dd></div><div><dt>SSH 用户</dt><dd>{{ connection.ssh.user || 'OpenSSH 默认' }}</dd></div><div><dt>端口</dt><dd>{{ connection.ssh.port || 'OpenSSH 默认' }}</dd></div><div><dt>密钥文件</dt><dd>{{ connection.ssh.identity_file || 'OpenSSH / SSH Agent' }}</dd></div><div><dt>SSH 配置</dt><dd>{{ connection.ssh.ssh_config || 'OpenSSH 默认' }}</dd></div></dl>
          <button class="manage-link" @click="showConnections"><Settings2 :size="16" />管理共享连接</button>
          <button class="danger" :disabled="running || busy" @click="openConfirm('delete')"><Trash2 :size="16" />移除项目</button>
        </section>
        <section v-else-if="tab === 'mapping'" class="pane">
          <div class="section-title"><h2>路径映射</h2></div>
          <dl><div><dt>本地目录</dt><dd>{{ project.local_root }}</dd></div><div><dt>远端目录</dt><dd>{{ project.remote_root }}</dd></div><div><dt>远端删除</dt><dd>{{ project.sync_deletes ? '同步删除已跟踪文件' : '保留远端文件' }}</dd></div></dl>
          <form class="path-form" @submit.prevent="preview"><label for="preview">预览项目内路径</label><div class="field-action"><input id="preview" v-model="query" placeholder="src/index.php" required @input="pathResult = undefined" /><button :disabled="busy" type="submit">预览<ArrowRight :size="15" /></button></div></form>
          <div v-if="pathResult" class="path-output"><span v-if="pathResult.excluded" class="error-text">已排除：{{ pathResult.excluded }}</span><code v-else>{{ pathResult.remote }}</code></div>
        </section>
        <RemoteWorkspace v-else-if="tab === 'remote' && connection" :key="project.id" :project-id="project.id" :root="project.remote_root" :local-root="project.local_root" @editing="editingRemote = $event" />
        <section v-else-if="tab === 'exclude'" class="pane">
          <div class="section-title"><h2>排除规则</h2><span>{{ project.exclude.length }} 条自定义规则</span></div>
          <ul class="rules"><li v-for="rule in project.exclude" :key="rule"><ListFilter :size="16" /><code>{{ rule }}</code></li><li v-if="!project.exclude.length" class="muted">没有自定义规则</li></ul>
          <div class="section-title"><h2>内置排除</h2></div>
          <div class="builtins"><code v-for="rule in ['.git/', '.ssh/', '.idea/', '.env', '.env.*', 'project-ssh.toml', '.project-ssh-state/', '*___jb_tmp___', '*___jb_old___', '*.swp']" :key="rule">{{ rule }}</code></div>
        </section>
      </main>
    </div>

    <dialog ref="editor" class="dialog" @cancel.prevent="closeEditor">
      <form v-if="draft" @submit.prevent="formAction(true)">
        <header class="dialog-head"><div class="dialog-mark"><Folder :size="20" /></div><h2>{{ draft.id ? '编辑项目' : '新建项目' }}</h2><button type="button" class="icon" title="关闭" aria-label="关闭" :disabled="busy" @click="closeEditor"><X :size="19" /></button></header>
        <div class="dialog-body">
          <label>项目名称<input v-model="draft.name" placeholder="项目名称" maxlength="70" required autofocus /></label>
          <div class="project-icon-field" role="group" aria-labelledby="project-icon-label">
            <span id="project-icon-label">项目图标</span>
            <span class="project-icon" aria-hidden="true"><img v-if="draft.icon" :src="draft.icon" alt="" /><Folder v-else :size="17" /></span>
            <input ref="iconInput" type="file" accept="image/png,image/jpeg,image/webp" hidden @change="chooseIcon" />
            <button type="button" :disabled="busy || iconBusy" @click="iconInput?.click()"><ImagePlus :size="15" />选择图片</button>
            <button v-if="draft.icon" type="button" class="icon" title="恢复默认图标" aria-label="恢复默认图标" :disabled="busy || iconBusy" @click="draft.icon = undefined; iconError = ''"><RotateCcw :size="15" /></button>
          </div>
          <p v-if="iconError" class="form-msg error-text" role="alert">{{ iconError }}</p>
          <label>本地目录<span class="field-action"><input v-model="draft.local_root" placeholder="E:\code\project" required /><button type="button" class="icon" aria-label="选择本地目录" title="选择本地目录" @click="browse('local_root')"><FolderOpen :size="17" /></button></span></label>
          <label for="project-connection">SSH 连接</label>
          <div class="field-action connection-picker"><select id="project-connection" v-model="draft.connection_id" @change="formMsg = ''; if (!draft.connection_id) draft.auto_start = false"><option value="">暂不绑定 SSH</option><option v-for="item in data.connections" :key="item.id" :value="item.id">{{ item.name }} · {{ address(item.ssh) }}</option></select><button type="button" :disabled="busy" @click="editConnection(undefined, true)"><Plus :size="16" />新建连接</button></div>
          <label>远端目录<input v-model="draft.remote_root" placeholder="/srv/test/project" required /></label>
          <details><summary>高级设置</summary>
            <label class="narrow">批量确认阈值<input v-model.number="draft.bulk_limit" type="number" min="1" required /></label>
          </details>
          <label>排除规则<span class="field-meta">每行一条</span><textarea v-model="excludeText" rows="3" placeholder="vendor/&#10;storage/logs/&#10;*.log"></textarea></label>
          <label class="checkbox"><input v-model="draft.auto_start" :disabled="!draft.connection_id" type="checkbox" />打开工具时启动监听</label>
          <label class="checkbox"><input v-model="draft.sync_deletes" type="checkbox" />本地删除时同步删除远端文件</label>
          <p v-if="draft.sync_deletes" class="form-msg danger">仅在监听期间同步已跟踪文件的删除。远端文件不会移入回收站。</p>
          <p v-if="formMsg" :class="['form-msg', formError && 'error-text']" role="status">{{ formMsg }}</p>
        </div>
        <footer class="dialog-footer"><button type="button" class="test-button" :disabled="busy || iconBusy || !draft.connection_id || !draft.local_root || !draft.remote_root" @click="formAction(false)"><Radio :size="16" />{{ busy ? '请稍候' : '测试连接' }}</button><button type="button" :disabled="busy" @click="closeEditor">取消</button><button class="primary" type="submit" :disabled="busy || iconBusy">保存项目</button></footer>
      </form>
    </dialog>

    <dialog ref="connectionEditor" class="dialog" @cancel.prevent="closeConnection">
      <form v-if="connectionDraft" @submit.prevent="connectionAction(true)">
        <header class="dialog-head"><div class="dialog-mark"><Server :size="20" /></div><h2>{{ connectionDraft.id ? '编辑 SSH 连接' : '新建 SSH 连接' }}</h2><button type="button" class="icon" aria-label="关闭" :disabled="connectionBusy" @click="closeConnection"><X :size="19" /></button></header>
        <div class="dialog-body">
          <label>连接名称<input v-model="connectionDraft.name" maxlength="70" placeholder="测试服务器" required autofocus /></label>
          <p v-if="connectionLocked" class="form-msg caution">有项目正在使用此连接。停止引用项目后可修改 SSH 参数。</p>
          <fieldset :disabled="connectionLocked">
            <div class="fields"><label>主机 / SSH 别名<input v-model="connectionDraft.ssh.host" placeholder="test-server" required /></label><label>SSH 用户<input v-model="connectionDraft.ssh.user" placeholder="OpenSSH 默认" /></label><label>端口<input v-model.number="connectionDraft.ssh.port" type="number" min="1" max="65535" placeholder="默认" /></label></div>
            <label>密钥文件<span class="field-action"><input v-model="connectionDraft.ssh.identity_file" placeholder="OpenSSH / SSH Agent" /><button type="button" class="icon" aria-label="选择密钥文件" title="选择密钥文件" @click="browse('identity_file')"><KeyRound :size="17" /></button></span></label>
            <details :open="!!connectionDraft.ssh.ssh_config || undefined"><summary>高级设置</summary><label>SSH 配置文件<span class="field-action"><input v-model="connectionDraft.ssh.ssh_config" placeholder="OpenSSH 默认" /><button type="button" class="icon" aria-label="选择 SSH 配置" title="选择 SSH 配置" @click="browse('ssh_config')"><FolderOpen :size="17" /></button></span></label></details>
          </fieldset>
          <p v-if="changedSsh && editedConnectionProjects.length" class="form-msg caution">保存后，{{ editedConnectionProjects.length }} 个引用项目将重新建立同步基线，不沿用原待传队列。</p>
          <p v-if="connectionMsg" :class="['form-msg', connectionError && 'error-text']" role="status">{{ connectionMsg }}</p>
        </div>
        <footer class="dialog-footer"><button type="button" class="test-button" :disabled="connectionBusy || !connectionDraft.ssh.host" @click="connectionAction(false)"><Radio :size="16" />{{ connectionBusy ? '请稍候' : '测试连接' }}</button><button type="button" :disabled="connectionBusy" @click="closeConnection">取消</button><button class="primary" type="submit" :disabled="connectionBusy">保存连接</button></footer>
      </form>
    </dialog>

    <dialog ref="confirm" class="dialog confirm" @cancel="confirmation = null">
      <header class="dialog-head"><h2>{{ confirmation === 'review' ? '确认批量同步' : confirmation === 'upload' ? '确认上传文件' : confirmation === 'connection' ? '移除 SSH 连接' : '移除项目' }}</h2><button class="icon" aria-label="关闭" @click="confirm?.close()"><X :size="18" /></button></header>
      <div class="dialog-body">
        <template v-if="confirmation === 'review'"><p>{{ status.pending }} 项待同步操作<span v-if="status.pending > reviewPaths.length">，显示前 {{ reviewPaths.length }} 项</span></p><ul class="review-list"><li v-for="p in reviewPaths" :key="p.local"><span :class="p.operation === 'delete' ? 'danger' : 'muted'">{{ p.operation === 'delete' ? '删除' : '上传' }}</span> <code>{{ p.remote }}</code></li></ul></template>
        <template v-else-if="confirmation === 'upload'"><code>{{ manualPath?.remote }}</code></template>
        <p v-else-if="confirmation === 'connection'">{{ linkedProjects(connectionToRemove?.id ?? '').length ? `以下项目仍在使用此连接：${linkedProjects(connectionToRemove?.id ?? '').map(p => p.name).join('、')}` : `移除连接「${connectionToRemove?.name}」？` }}</p>
        <p v-else>移除「{{ project?.name }}」的本地配置。不会删除远端文件。</p>
      </div>
      <footer class="dialog-footer"><button @click="confirm?.close()">取消</button><button :class="confirmation === 'delete' || confirmation === 'connection' || (confirmation === 'review' && reviewIncludesDeletes) ? 'danger' : 'primary'" :disabled="confirmation === 'connection' && !!linkedProjects(connectionToRemove?.id ?? '').length" @click="confirmAction">{{ confirmation === 'delete' || confirmation === 'connection' ? '移除' : confirmation === 'review' ? '确认同步' : '确认上传' }}</button></footer>
    </dialog>
  </div>
</template>
