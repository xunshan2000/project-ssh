#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod settings;

use anyhow::{Context, Result, ensure};
use project_ssh::{
    config::{Config, Connection, FileConfig, Project, ProjectConfig, link_like, metadata},
    remote,
    state::{self, Operation, State as Queue},
    transfer::{Outcome, Session},
    watch::{self, Control, Log, Phase, Update},
};
use serde::{Deserialize, Serialize};
use settings::{Profile, Settings, SharedConnection, new_id};
use std::{
    collections::{BTreeMap, VecDeque},
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};
use tauri::{
    AppHandle, Emitter, Manager, State, WebviewUrl, WebviewWindow, WebviewWindowBuilder,
    WindowEvent,
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
};
use tokio::sync::mpsc;

#[derive(Clone, Serialize)]
struct Record {
    at: u64,
    #[serde(flatten)]
    log: Log,
}

#[derive(Clone, Serialize)]
struct Status {
    phase: Phase,
    pending: usize,
    uploaded: usize,
    logs: VecDeque<Record>,
    #[serde(skip)]
    control: Option<mpsc::Sender<Control>>,
    #[serde(skip)]
    manual: bool,
}

impl Default for Status {
    fn default() -> Self {
        Self {
            phase: Phase::Stopped,
            pending: 0,
            uploaded: 0,
            logs: VecDeque::new(),
            control: None,
            manual: false,
        }
    }
}

struct Inner {
    settings: Settings,
    statuses: BTreeMap<String, Status>,
}
struct Desktop {
    base: PathBuf,
    legacy_base: Option<PathBuf>,
    inner: Mutex<Inner>,
    file_viewer: Mutex<Option<FileViewer>>,
    remote_save: tokio::sync::Mutex<()>,
    _lock: fs::File,
}
type Shared = Arc<Desktop>;
type Reply<T> = std::result::Result<T, String>;

fn lock_base(base: &Path) -> Result<fs::File> {
    let lock = fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(base.join("app.lock"))?;
    lock.try_lock()
        .context("Project SSH is already running; check the system tray")?;
    Ok(lock)
}

fn migrate_queue(legacy: &Path, base: &Path) -> Result<()> {
    let source = legacy.join(".project-ssh-state");
    let Some(meta) = metadata(&source)? else {
        return Ok(());
    };
    ensure!(
        meta.is_dir() && !link_like(&meta),
        "invalid legacy state directory"
    );
    let destination = base.join(".project-ssh-state");
    fs::create_dir_all(&destination)?;
    ensure!(
        metadata(&destination)?.is_some_and(|meta| meta.is_dir() && !link_like(&meta)),
        "invalid new state directory"
    );
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let name = entry.file_name();
        if !name.to_str().is_some_and(|name| {
            name.starts_with("project-")
                && [".sqlite3", ".sqlite3-wal", ".sqlite3-journal"]
                    .iter()
                    .any(|suffix| name.ends_with(suffix))
        }) {
            continue;
        }
        let path = entry.path();
        ensure!(
            metadata(&path)?.is_some_and(|meta| meta.is_file() && !link_like(&meta)),
            "invalid legacy queue file"
        );
        let mut staged = tempfile::NamedTempFile::new_in(&destination)?;
        std::io::copy(&mut fs::File::open(path)?, &mut staged)?;
        staged.as_file().sync_all()?;
        staged.persist(destination.join(&name))?;
    }
    Ok(())
}

impl Desktop {
    fn open(base: &Path, legacy: Option<&Path>) -> Result<Shared> {
        fs::create_dir_all(base)?;
        let base = fs::canonicalize(base)?;
        let legacy_base = match legacy.map(fs::canonicalize).transpose() {
            Ok(path) => path.filter(|path| *path != base),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        let lock = lock_base(&base)?;
        let mut legacy_lock = None;
        let (settings, migrated) = match fs::read_to_string(base.join("settings.toml")) {
            Ok(text) => Settings::load(&text)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if let Some(legacy) = legacy_base
                    .as_deref()
                    .filter(|dir| dir.join("settings.toml").is_file())
                {
                    legacy_lock = Some(
                        lock_base(legacy).context("请先从托盘退出旧版 Project SSH，再迁移配置")?,
                    );
                    let (mut settings, _) =
                        Settings::load(&fs::read_to_string(legacy.join("settings.toml"))?)?;
                    for project in &mut settings.projects {
                        if project.mapping.local_root.is_relative() {
                            project.mapping.local_root = legacy.join(&project.mapping.local_root);
                        }
                    }
                    for connection in &mut settings.connections {
                        for path in [
                            &mut connection.ssh.ssh_config,
                            &mut connection.ssh.identity_file,
                        ]
                        .into_iter()
                        .flatten()
                        {
                            if path.is_relative() {
                                *path = legacy.join(&*path);
                            }
                        }
                    }
                    migrate_queue(legacy, &base)?;
                    (settings, true)
                } else {
                    (Settings::default(), false)
                }
            }
            Err(error) => return Err(error.into()),
        };
        let desktop = Arc::new(Self {
            base,
            legacy_base,
            _lock: lock,
            inner: Mutex::new(Inner {
                settings,
                statuses: BTreeMap::new(),
            }),
            file_viewer: Mutex::new(None),
            remote_save: tokio::sync::Mutex::new(()),
        });
        if migrated {
            desktop.persist(&desktop.inner.lock().unwrap().settings)?;
        }
        drop(legacy_lock);
        Ok(desktop)
    }

    fn validate(&self, settings: &Settings, profiles: &[Profile]) -> Result<Config> {
        let mut parsed = FileConfig {
            connections: BTreeMap::new(),
            projects: BTreeMap::new(),
        };
        for p in profiles {
            parsed.projects.insert(
                p.id.clone(),
                ProjectConfig {
                    local_root: p.mapping.local_root.clone(),
                    connection: p.connection_id.clone(),
                    remote_root: p.mapping.remote_root.clone(),
                    exclude: p.mapping.exclude.clone(),
                    bulk_limit: p.mapping.bulk_limit,
                    sync_deletes: p.mapping.sync_deletes,
                },
            );
            if let Some(ssh) = settings.project_connection(&p.connection_id)? {
                parsed
                    .connections
                    .insert(p.connection_id.clone(), ssh.clone());
            }
        }
        let mut config =
            Config::validate(&self.base.join("settings.toml"), &self.base, parsed, true)?;
        if let Some(legacy) = &self.legacy_base {
            config.protect_directory(legacy)?;
        }
        Ok(config)
    }

    fn project(&self, settings: &Settings, id: &str) -> Result<(PathBuf, Project)> {
        let (dir, project) = self.mapping(settings, id)?;
        project.connection()?;
        Ok((dir, project))
    }

    fn mapping(&self, settings: &Settings, id: &str) -> Result<(PathBuf, Project)> {
        let profile = settings
            .projects
            .iter()
            .find(|profile| profile.id == id)
            .context("project not found")?;
        let mut config = self.validate(settings, std::slice::from_ref(profile))?;
        Ok((
            config.state_dir,
            config.projects.remove(id).context("project not found")?,
        ))
    }

    fn validate_connection(&self, ssh: &Connection) -> Result<Connection> {
        let parsed = FileConfig {
            connections: BTreeMap::from([("ssh".into(), ssh.clone())]),
            projects: BTreeMap::new(),
        };
        Config::validate(&self.base.join("settings.toml"), &self.base, parsed, true)?;
        let mut ssh = ssh.clone();
        for path in [&mut ssh.ssh_config, &mut ssh.identity_file]
            .into_iter()
            .flatten()
        {
            *path = fs::canonicalize(self.base.join(&*path))?;
        }
        Ok(ssh)
    }

    fn persist(&self, settings: &Settings) -> Result<()> {
        let mut tmp = tempfile::NamedTempFile::new_in(&self.base)?;
        tmp.write_all(toml::to_string_pretty(settings)?.as_bytes())?;
        tmp.as_file().sync_all()?;
        tmp.persist(self.base.join("settings.toml"))?;
        Ok(())
    }

    fn report(&self, id: &str, update: Update) {
        let mut data = self.inner.lock().unwrap();
        let status = data.statuses.entry(id.to_owned()).or_default();
        if !matches!(status.phase, Phase::Stopping) {
            status.phase = update.phase;
        }
        if let Some(pending) = update.pending {
            status.pending = pending;
        }
        if let Some(log) = update.log {
            record(status, log);
        }
    }

    fn start(self: &Arc<Self>, id: &str) -> Result<()> {
        let mut data = self.inner.lock().unwrap();
        let (dir, project) = self.project(&data.settings, id)?;
        let status = data.statuses.entry(id.to_owned()).or_default();
        ensure!(
            status.control.is_none() && !status.manual,
            "project already running"
        );
        let (sender, receiver) = mpsc::channel(8);
        status.control = Some(sender);
        status.phase = Phase::Starting;
        let shared = self.clone();
        let id = id.to_owned();
        tauri::async_runtime::spawn(async move {
            let result = watch::run(&dir, &project, receiver, |update| {
                shared.report(&id, update)
            })
            .await;
            shared.finished(&id, result);
        });
        Ok(())
    }

    fn finished(&self, id: &str, result: Result<()>) {
        let mut data = self.inner.lock().unwrap();
        let status = data.statuses.entry(id.to_owned()).or_default();
        status.control = None;
        status.manual = false;
        status.phase = Phase::Stopped;
        if let Err(error) = result {
            record(
                status,
                Log {
                    kind: "error",
                    message: format!("{error:#}"),
                    path: None,
                    size: None,
                },
            );
        }
    }
}

fn is_running(data: &Inner, id: &str) -> bool {
    data.statuses
        .get(id)
        .is_some_and(|s| s.control.is_some() || s.manual)
}

fn record(status: &mut Status, log: Log) {
    if log.kind == "uploaded" {
        status.uploaded += 1;
    }
    let at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    status.logs.push_front(Record { at, log });
    status.logs.truncate(140);
}

fn reply<T>(result: Result<T>) -> Reply<T> {
    result.map_err(|error| format!("{error:#}"))
}

#[tauri::command]
fn snapshot(app: State<'_, Shared>) -> Snapshot {
    let data = app.inner.lock().unwrap();
    Snapshot {
        projects: data.settings.projects.clone(),
        connections: data.settings.connections.clone(),
        statuses: data.statuses.clone(),
    }
}

#[derive(Serialize)]
struct Snapshot {
    projects: Vec<Profile>,
    connections: Vec<SharedConnection>,
    statuses: BTreeMap<String, Status>,
}

#[tauri::command]
fn save_project(app: State<'_, Shared>, mut profile: Profile) -> Reply<Profile> {
    reply((|| {
        if let Some(icon) = &profile.icon {
            settings::validate_icon(icon)?;
        }
        let mut data = app.inner.lock().unwrap();
        profile.mapping.name = profile.mapping.name.trim().to_owned();
        ensure!(
            !profile.mapping.name.is_empty() && profile.mapping.name.chars().count() <= 70,
            "项目名称应为 1 到 70 个字符"
        );
        ensure!(
            profile.mapping.local_root.is_absolute(),
            "请选择绝对路径作为本地目录"
        );
        let mut settings = data.settings.clone();
        let target = data.settings.project_connection(&profile.connection_id)?;
        if target.is_none() {
            profile.mapping.auto_start = false;
        }
        let mut replaced = None;
        if profile.id.is_empty() {
            profile.id = new_id();
            settings.projects.push(profile.clone());
        } else {
            ensure!(
                !is_running(&data, &profile.id),
                "stop the project before editing"
            );
            let old = settings
                .projects
                .iter_mut()
                .find(|p| p.id == profile.id)
                .context("project not found")?;
            if old.mapping.local_root != profile.mapping.local_root
                || old.mapping.remote_root != profile.mapping.remote_root
                || data.settings.project_connection(&old.connection_id)? != target
            {
                replaced = Some(std::mem::replace(&mut profile.id, new_id()));
            }
            *old = profile.clone();
        }
        app.validate(&settings, &settings.projects)?;
        app.persist(&settings)?;
        data.settings = settings;
        if let Some(id) = replaced {
            data.statuses.remove(&id);
        }
        Ok(profile)
    })())
}

#[tauri::command]
fn remove_project(app: State<'_, Shared>, id: String) -> Reply<()> {
    reply((|| {
        let mut data = app.inner.lock().unwrap();
        ensure!(
            !data
                .statuses
                .get(&id)
                .is_some_and(|s| s.control.is_some() || s.manual),
            "stop the project before removing it"
        );
        let mut settings = data.settings.clone();
        settings.projects.retain(|p| p.id != id);
        app.persist(&settings)?;
        data.settings = settings;
        data.statuses.remove(&id);
        Ok(())
    })())
}

#[tauri::command]
fn save_connection(
    app: State<'_, Shared>,
    mut connection: SharedConnection,
) -> Reply<SharedConnection> {
    reply((|| {
        connection.name = connection.name.trim().to_owned();
        connection.ssh.host = connection.ssh.host.trim().to_owned();
        ensure!(
            !connection.name.is_empty() && connection.name.chars().count() <= 70,
            "连接名称应为 1 到 70 个字符"
        );
        let mut data = app.inner.lock().unwrap();
        let mut settings = data.settings.clone();
        ensure!(
            !settings
                .connections
                .iter()
                .any(|c| c.id != connection.id && c.name.eq_ignore_ascii_case(&connection.name)),
            "已存在同名连接"
        );
        if let Some(existing) = settings
            .connections
            .iter()
            .find(|c| c.id != connection.id && c.ssh == connection.ssh)
        {
            anyhow::bail!("已有相同的 SSH 配置：{}", existing.name);
        }
        let mut replaced = Vec::new();
        if connection.id.is_empty() {
            app.validate_connection(&connection.ssh)?;
            connection.id = new_id();
            settings.connections.push(connection.clone());
        } else {
            let old = settings
                .connections
                .iter_mut()
                .find(|c| c.id == connection.id)
                .context("连接不存在")?;
            let changed = old.ssh != connection.ssh;
            *old = connection.clone();
            if changed {
                app.validate_connection(&connection.ssh)?;
                for profile in settings
                    .projects
                    .iter_mut()
                    .filter(|p| p.connection_id == connection.id)
                {
                    ensure!(
                        !is_running(&data, &profile.id),
                        "请先停止项目「{}」再修改 SSH 参数",
                        profile.mapping.name
                    );
                    // A changed target must not inherit queued uploads from its previous binding.
                    replaced.push(std::mem::replace(&mut profile.id, new_id()));
                }
                if !replaced.is_empty() {
                    app.validate(&settings, &settings.projects)?;
                }
            }
        }
        app.persist(&settings)?;
        data.settings = settings;
        for id in replaced {
            data.statuses.remove(&id);
        }
        Ok(connection)
    })())
}

#[tauri::command]
fn remove_connection(app: State<'_, Shared>, id: String) -> Reply<()> {
    reply((|| {
        let mut data = app.inner.lock().unwrap();
        let users: Vec<_> = data
            .settings
            .projects
            .iter()
            .filter(|p| p.connection_id == id)
            .map(|p| p.mapping.name.as_str())
            .collect();
        ensure!(
            users.is_empty(),
            "以下项目仍在使用此连接：{}",
            users.join("、")
        );
        let mut settings = data.settings.clone();
        settings.connections.retain(|c| c.id != id);
        app.persist(&settings)?;
        data.settings = settings;
        Ok(())
    })())
}

#[tauri::command]
fn start_project(app: State<'_, Shared>, id: String) -> Reply<()> {
    reply(app.inner().start(&id))
}

#[derive(Default, Serialize)]
struct BatchStart {
    started: usize,
    unbound: usize,
    errors: Vec<String>,
}

#[tauri::command]
fn start_all_projects(app: State<'_, Shared>) -> BatchStart {
    let mut result = BatchStart::default();
    let candidates = {
        let data = app.inner.lock().unwrap();
        data.settings
            .projects
            .iter()
            .filter_map(|project| {
                if is_running(&data, &project.id) {
                    None
                } else if project.connection_id.is_empty() {
                    result.unbound += 1;
                    None
                } else {
                    Some((project.id.clone(), project.mapping.name.clone()))
                }
            })
            .collect::<Vec<_>>()
    };
    for (id, name) in candidates {
        match app.inner().start(&id) {
            Ok(()) => result.started += 1,
            Err(error) => result.errors.push(format!("{name}：{error:#}")),
        }
    }
    result
}

#[tauri::command]
fn control_project(app: State<'_, Shared>, id: String, action: String) -> Reply<()> {
    reply((|| {
        let mut data = app.inner.lock().unwrap();
        let status = data
            .statuses
            .get_mut(&id)
            .context("project is not running")?;
        let control = status
            .control
            .as_ref()
            .context("project is not listening")?;
        let message = match action.as_str() {
            "stop" => Control::Stop,
            "retry" => Control::Retry,
            "approve" => Control::Approve,
            _ => anyhow::bail!("unknown action"),
        };
        control
            .try_send(message)
            .context("cannot send project command")?;
        if matches!(message, Control::Stop) {
            status.phase = Phase::Stopping;
        }
        Ok(())
    })())
}

#[tauri::command]
async fn test_project_connection(app: State<'_, Shared>, mut profile: Profile) -> Reply<()> {
    reply(
        async {
            profile.id = "probe".into();
            let project = {
                let data = app.inner.lock().unwrap();
                app.validate(&data.settings, &[profile])?
                    .projects
                    .remove("probe")
                    .context("missing probe")?
            };
            let session = Session::connect(project.connection()?)
                .await
                .map_err(|error| error.error)?;
            session.check(&project).await
        }
        .await,
    )
}

#[tauri::command]
async fn test_saved_connection(app: State<'_, Shared>, ssh: Connection) -> Reply<()> {
    reply(
        async {
            let ssh = app.validate_connection(&ssh)?;
            Session::connect(&ssh).await.map_err(|error| error.error)?;
            Ok(())
        }
        .await,
    )
}

#[derive(Serialize)]
struct PathResult {
    local: String,
    remote: String,
    excluded: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    operation: Option<Operation>,
}

#[tauri::command]
fn preview_path(app: State<'_, Shared>, id: String, path: PathBuf) -> Reply<PathResult> {
    reply((|| {
        let data = app.inner.lock().unwrap();
        let (_, project) = app.mapping(&data.settings, &id)?;
        let relative = project.relative(&path)?;
        ensure!(
            !relative.is_empty(),
            "enter a file or folder inside the project"
        );
        let is_dir =
            path.to_string_lossy().ends_with(['/', '\\']) || project.local(&relative).is_dir();
        Ok(PathResult {
            remote: project.remote(&relative),
            excluded: project.excluded(&relative, is_dir),
            local: relative,
            operation: None,
        })
    })())
}

#[tauri::command]
fn get_pending(app: State<'_, Shared>, id: String) -> Reply<Vec<PathResult>> {
    reply((|| {
        let data = app.inner.lock().unwrap();
        let (dir, project) = app.project(&data.settings, &id)?;
        Ok(state::pending_paths(&dir, &project, 200)?
            .into_iter()
            .map(|(p, operation)| PathResult {
                remote: project.remote(&p),
                local: p,
                excluded: None,
                operation: Some(operation),
            })
            .collect())
    })())
}

fn remote_project(app: &Desktop, id: &str) -> Result<Project> {
    let data = app.inner.lock().unwrap();
    Ok(app.project(&data.settings, id)?.1)
}

const FILE_VIEWER: &str = "file-viewer";

#[derive(Clone, Serialize)]
struct FileViewer {
    id: String,
    path: String,
    name: String,
    remote_path: String,
    local_path: PathBuf,
    remote_text: String,
    remote_version: Option<String>,
    local_text: Option<String>,
    compare_on_open: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileViewerRequest {
    id: String,
    path: String,
    remote_text: String,
    remote_version: Option<String>,
    local_text: Option<String>,
    compare_on_open: bool,
}

#[tauri::command]
async fn open_file_viewer(
    window: WebviewWindow,
    app: State<'_, Shared>,
    request: FileViewerRequest,
) -> Reply<()> {
    reply((|| {
        ensure!(window.label() == "main", "请从项目窗口打开文件");
        let FileViewerRequest {
            id,
            path,
            remote_text,
            remote_version,
            local_text,
            compare_on_open,
        } = request;
        ensure!(
            remote_text.len() <= 512 * 1024
                && local_text
                    .as_ref()
                    .is_none_or(|text| text.len() <= 512 * 1024),
            "文件太大，无法预览"
        );
        let project = remote_project(&app, &id)?;
        remote::validate(&project, &path, false)?;
        let name = path.rsplit('/').next().context("无效的文件名")?.to_owned();
        let caption = format!("{name} | Project SSH");
        let file = FileViewer {
            id,
            name,
            remote_path: project.remote(&path),
            local_path: project.local(&path),
            path,
            remote_text,
            remote_version,
            local_text,
            compare_on_open,
        };
        let handle = window.app_handle();
        *app.file_viewer.lock().unwrap() = Some(file);
        if let Some(viewer) = handle.get_webview_window(FILE_VIEWER) {
            viewer.set_title(&caption)?;
            handle.emit_to(FILE_VIEWER, "file-viewer-updated", ())?;
            viewer.unminimize()?;
            viewer.set_focus()?;
        } else if let Err(error) =
            WebviewWindowBuilder::new(handle, FILE_VIEWER, WebviewUrl::default())
                .title(caption)
                .inner_size(1140.0, 760.0)
                .min_inner_size(540.0, 360.0)
                .center()
                .build()
        {
            app.file_viewer.lock().unwrap().take();
            return Err(error.into());
        }
        Ok(())
    })())
}

#[tauri::command]
fn file_viewer_data(window: WebviewWindow, app: State<'_, Shared>) -> Reply<FileViewer> {
    reply((|| {
        ensure!(window.label() == FILE_VIEWER, "仅可在独立文件窗口读取");
        app.file_viewer
            .lock()
            .unwrap()
            .clone()
            .context("未打开文件")
    })())
}

async fn remote_session(project: &Project) -> Result<Session> {
    Session::connect(project.connection()?)
        .await
        .map_err(|error| error.error)
}

#[tauri::command]
async fn list_remote(
    app: State<'_, Shared>,
    id: String,
    path: String,
    show_excluded: Option<bool>,
) -> Reply<remote::Listing> {
    reply(
        async {
            let project = remote_project(&app, &id)?;
            remote::list(
                &remote_session(&project).await?,
                &project,
                &path,
                show_excluded.unwrap_or(false),
            )
            .await
        }
        .await,
    )
}

#[tauri::command]
async fn save_remote(
    window: WebviewWindow,
    app: State<'_, Shared>,
    id: String,
    path: String,
    version: String,
    text: String,
) -> Reply<remote::Preview> {
    reply(
        async {
            ensure!(
                matches!(window.label(), "main" | FILE_VIEWER),
                "请从文件窗口保存"
            );
            let _save = app.remote_save.lock().await;
            let project = remote_project(&app, &id)?;
            remote::validate(&project, &path, false)?;
            ensure!(
                version.len() == 64 && text.len() <= 512 * 1024,
                "无效的远端文件版本或文本超过 512 KB"
            );
            let saved = remote::save(
                &remote_session(&project).await?,
                &project,
                &path,
                &version,
                &text,
            )
            .await?;
            let mut data = app.inner.lock().unwrap();
            if data.settings.projects.iter().any(|p| p.id == id) {
                record(
                    data.statuses.entry(id).or_default(),
                    Log {
                        kind: "edited",
                        message: project.remote(&path),
                        path: Some(path),
                        size: match &saved {
                            remote::Preview::Text { size, .. } => Some(*size as u64),
                            _ => None,
                        },
                    },
                );
            }
            Ok(saved)
        }
        .await,
    )
}

#[tauri::command]
async fn preview_remote(
    app: State<'_, Shared>,
    id: String,
    path: String,
) -> Reply<remote::Preview> {
    reply(
        async {
            let project = remote_project(&app, &id)?;
            remote::preview(&remote_session(&project).await?, &project, &path).await
        }
        .await,
    )
}

#[tauri::command]
async fn preview_local(app: State<'_, Shared>, id: String, path: String) -> Reply<remote::Preview> {
    reply(
        async {
            let project = remote_project(&app, &id)?;
            remote::local_preview(&project, &path).await
        }
        .await,
    )
}

fn download_destination(app: &Desktop, destination: &Path) -> Result<PathBuf> {
    ensure!(destination.is_absolute(), "请选择本地保存位置");
    let name = destination
        .file_name()
        .and_then(|name| name.to_str())
        .context("无效的文件名")?;
    ensure!(
        !name.contains(':') && !name.chars().any(char::is_control),
        "无效的文件名"
    );
    let parent = fs::canonicalize(destination.parent().context("请选择本地保存目录")?)?;
    ensure!(
        parent.is_dir() && !parent.starts_with(&app.base),
        "不能下载到应用数据目录"
    );
    let data = app.inner.lock().unwrap();
    for profile in &data.settings.projects {
        if let Ok(root) = fs::canonicalize(&profile.mapping.local_root) {
            #[cfg(windows)]
            let inside = parent.ancestors().any(|dir| {
                dir.to_string_lossy()
                    .eq_ignore_ascii_case(&root.to_string_lossy())
            });
            #[cfg(not(windows))]
            let inside = parent.starts_with(&root);
            ensure!(!inside, "请选择项目目录以外的位置，防止下载触发自动上传");
        }
    }
    let target = parent.join(name);
    ensure!(
        project_ssh::config::metadata(&target)?.is_none(),
        "目标文件已存在，请选择新文件名"
    );
    Ok(target)
}

#[tauri::command]
async fn download_remote(
    app: State<'_, Shared>,
    id: String,
    path: String,
    destination: PathBuf,
) -> Reply<u64> {
    reply(
        async {
            let project = remote_project(&app, &id)?;
            let target = download_destination(&app, &destination)?;
            let session = remote_session(&project).await?;
            let temp = tempfile::NamedTempFile::new_in(target.parent().context("无效的保存位置")?)?;
            let file = tokio::fs::File::from_std(temp.reopen()?);
            let written = remote::download(&session, &project, &path, file).await?;
            let target = download_destination(&app, &target)?;
            temp.persist_noclobber(&target)
                .context("保存下载文件失败")?;
            let mut data = app.inner.lock().unwrap();
            if data.settings.projects.iter().any(|p| p.id == id) {
                record(
                    data.statuses.entry(id).or_default(),
                    Log {
                        kind: "downloaded",
                        message: destination.display().to_string(),
                        path: Some(path),
                        size: Some(written),
                    },
                );
            }
            Ok(written)
        }
        .await,
    )
}

#[tauri::command]
fn send_file(app: State<'_, Shared>, id: String, path: PathBuf) -> Reply<()> {
    reply((|| {
        let mut data = app.inner.lock().unwrap();
        let (dir, project) = app.project(&data.settings, &id)?;
        let path = project.relative(&path)?;
        ensure!(
            !path.is_empty()
                && project.excluded(&path, false).is_none()
                && project.stamp(&path)?.is_some(),
            "choose an included regular file inside this project"
        );
        let status = data.statuses.entry(id.clone()).or_default();
        ensure!(
            status.control.is_none() && !status.manual,
            "stop the project before manual upload"
        );
        status.manual = true;
        status.phase = Phase::Uploading;
        let app = app.inner().clone();
        tauri::async_runtime::spawn(async move {
            let result = async {
                let mut queue = Queue::open(&dir, &project)?;
                queue.reconcile(&project)?;
                let session = Session::connect(project.connection()?)
                    .await
                    .map_err(|error| error.error)?;
                let Outcome::Uploaded(stamp) = session
                    .upload(&project, &path)
                    .await
                    .map_err(|error| error.error)?
                else {
                    anyhow::bail!("file changed or was removed during upload; select it again");
                };
                queue.mark_uploaded(&path, &stamp)?;
                app.report(
                    &id,
                    Update {
                        phase: Phase::Stopped,
                        pending: Some(queue.count()?),
                        log: Some(Log {
                            kind: "uploaded",
                            message: project.remote(&path),
                            path: Some(path),
                            size: Some(stamp.size),
                        }),
                    },
                );
                Ok(())
            }
            .await;
            app.finished(&id, result);
        });
        Ok(())
    })())
}

fn show(app: &AppHandle) {
    static REOPENING: Mutex<()> = Mutex::new(());
    let app = app.clone();
    // Windows WebView creation must not block the tray event callback.
    tauri::async_runtime::spawn_blocking(move || {
        let Ok(_guard) = REOPENING.try_lock() else {
            return;
        };
        if let Some(window) = app.get_webview_window("main") {
            let _ = window.unminimize();
            let _ = window.show();
            let _ = window.set_focus();
        } else if let Some(config) = app.config().app.windows.first()
            && let Ok(builder) = WebviewWindowBuilder::from_config(&app, config)
        {
            let _ = builder.build();
        }
    });
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .invoke_handler(tauri::generate_handler![
            snapshot,
            save_project,
            remove_project,
            save_connection,
            remove_connection,
            start_project,
            start_all_projects,
            control_project,
            test_project_connection,
            test_saved_connection,
            preview_path,
            get_pending,
            list_remote,
            open_file_viewer,
            file_viewer_data,
            preview_remote,
            save_remote,
            preview_local,
            download_remote,
            send_file
        ])
        .setup(|app| {
            let desktop = if let Some(base) = std::env::var_os("PROJECT_SSH_HOME") {
                Desktop::open(Path::new(&base), None)?
            } else {
                Desktop::open(
                    &app.path().home_dir()?.join(".project-ssh"),
                    Some(&app.path().app_local_data_dir()?),
                )?
            };
            app.manage(desktop.clone());
            let show_item = MenuItem::with_id(app, "show", "打开 Project SSH", true, None::<&str>)?;
            let exit_item = MenuItem::with_id(app, "quit", "退出", true, None::<&str>)?;
            TrayIconBuilder::new()
                .tooltip("Project SSH")
                .icon(
                    app.default_window_icon()
                        .context("missing tray icon")?
                        .clone(),
                )
                .menu(&Menu::with_items(app, &[&show_item, &exit_item])?)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "quit" => app.exit(0),
                    "show" => show(app),
                    _ => (),
                })
                .on_tray_icon_event(|tray, event| {
                    if matches!(
                        event,
                        TrayIconEvent::Click {
                            button: MouseButton::Left,
                            button_state: MouseButtonState::Up,
                            ..
                        }
                    ) {
                        show(tray.app_handle());
                    }
                })
                .build(app)?;
            let autostart: Vec<_> = desktop
                .inner
                .lock()
                .unwrap()
                .settings
                .projects
                .iter()
                .filter(|p| p.mapping.auto_start && !p.connection_id.is_empty())
                .map(|p| p.id.clone())
                .collect();
            for id in autostart {
                if let Err(error) = desktop.start(&id) {
                    desktop.finished(&id, Err(error));
                }
            }
            Ok(())
        })
        .on_window_event(|window, event| match event {
            WindowEvent::CloseRequested { api, .. } if window.label() == "main" => {
                api.prevent_close();
                let _ = window.destroy();
            }
            WindowEvent::Destroyed if window.label() == FILE_VIEWER => {
                window.state::<Shared>().file_viewer.lock().unwrap().take();
            }
            _ => (),
        })
        .build(tauri::generate_context!())
        .expect("start Project SSH")
        .run(|_, event| {
            if let tauri::RunEvent::ExitRequested {
                code: None, api, ..
            } = event
            {
                api.prevent_exit();
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migration_reuses_connection_and_keeps_queue_binding() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let base = fs::canonicalize(temp.path())?;
        let root = tempfile::tempdir()?;
        let path = root.path().display();
        let legacy = format!(
            r#"
[[projects]]
id = "existing"
name = "Alpha"
local_root = '{path}'
remote_root = "/test/alpha"
host = "example-test"
user = "deploy"
port = 2222
exclude = ["*.log"]
bulk_limit = 12
auto_start = false

[[projects]]
id = "second"
name = "Beta"
local_root = '{path}'
remote_root = "/test/beta"
host = "example-test"
user = "deploy"
port = 2222
bulk_limit = 100
"#
        );
        let mut old = Config::validate(
            &base.join("settings.toml"),
            &base,
            FileConfig {
                connections: BTreeMap::from([(
                    "existing".into(),
                    Connection {
                        host: "example-test".into(),
                        user: Some("deploy".into()),
                        port: Some(2222),
                        ..Connection::default()
                    },
                )]),
                projects: BTreeMap::from([(
                    "existing".into(),
                    ProjectConfig {
                        local_root: root.path().into(),
                        connection: "existing".into(),
                        remote_root: "/test/alpha".into(),
                        exclude: vec!["*.log".into()],
                        bulk_limit: 12,
                        sync_deletes: false,
                    },
                )]),
            },
            true,
        )?;
        let old_project = old.projects.remove("existing").unwrap();
        fs::write(root.path().join("keep.php"), "test")?;
        let mut queue = Queue::open(&old.state_dir, &old_project)?;
        queue.reconcile(&old_project)?;
        queue.observe(&old_project, ["keep.php".into()])?;
        drop(queue);
        fs::write(base.join("settings.toml"), &legacy)?;

        let fresh = tempfile::tempdir()?;
        let target = fresh.path().join(".project-ssh");
        let old_lock = lock_base(&base)?;
        assert!(Desktop::open(&target, Some(&base)).is_err());
        assert!(!target.join("settings.toml").exists());
        drop(old_lock);
        let desktop = Desktop::open(&target, Some(&base))?;
        let shared_id = {
            let data = desktop.inner.lock().unwrap();
            let settings = &data.settings;
            assert_eq!(settings.connections.len(), 1);
            assert_eq!(settings.projects[0].id, "existing");
            assert_eq!(settings.projects[0].mapping.exclude, ["*.log"]);
            assert_eq!(
                settings.projects[0].connection_id,
                settings.projects[1].connection_id
            );
            let (dir, project) = desktop.project(settings, "existing")?;
            assert_eq!(
                state::pending_paths(&dir, &project, 10)?,
                [("keep.php".into(), Operation::Upload)]
            );
            settings.connections[0].id.clone()
        };
        drop(desktop);
        assert_eq!(fs::read_to_string(base.join("settings.toml"))?, legacy);
        let (saved, migrated) = Settings::load(&fs::read_to_string(target.join("settings.toml"))?)?;
        assert!(!migrated);
        assert_eq!(saved.connections[0].id, shared_id);
        let _old_lock = lock_base(&base)?;
        let reopened = Desktop::open(&target, Some(&base))?;
        assert_eq!(
            reopened.inner.lock().unwrap().settings.connections[0].id,
            shared_id
        );
        Ok(())
    }
}
