use crate::{
    config::{Connection, Project, link_like, metadata},
    state::{Operation, State},
    transfer::{Outcome, Session, TransferError},
};
use anyhow::{Context, Result, ensure};
use notify::{
    Event, EventKind, RecursiveMode, Watcher,
    event::{ModifyKind, RenameMode},
};
use std::{
    collections::BTreeSet,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::mpsc,
    time::{Instant, sleep_until, timeout_at},
};

#[derive(Clone, Copy, Debug, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Stopped,
    Starting,
    Watching,
    Uploading,
    Deleting,
    Retry,
    Review,
    Blocked,
    Stopping,
}

pub struct Update {
    pub phase: Phase,
    pub pending: Option<usize>,
    pub log: Option<Log>,
}

#[derive(Clone, serde::Serialize)]
pub struct Log {
    pub kind: &'static str,
    pub message: String,
    pub path: Option<String>,
    pub size: Option<u64>,
}

#[derive(Clone, Copy)]
pub enum Control {
    Stop,
    Retry,
    Approve,
}

type FilesystemEvent = notify::Result<Event>;
const DEBOUNCE: Duration = Duration::from_millis(350);
const EVENT_LIMIT: usize = 1024;
const SESSION_IDLE: Duration = Duration::from_secs(8);

pub async fn run(
    dir: &Path,
    project: &Project,
    mut commands: mpsc::Receiver<Control>,
    report: impl Fn(Update),
) -> Result<()> {
    let connection = project.connection()?;
    let (sender, mut events) = mpsc::channel(EVENT_LIMIT);
    let overflow = Arc::new(AtomicBool::new(false));
    let missed = overflow.clone();
    let mut watcher = notify::recommended_watcher(move |event: FilesystemEvent| {
        if event
            .as_ref()
            .is_ok_and(|event| matches!(event.kind, EventKind::Access(_)) && !event.need_rescan())
        {
            return;
        }
        if sender.try_send(event).is_err() {
            missed.store(true, Ordering::Release);
        }
    })
    .context("create filesystem watcher")?;
    watcher
        .watch(&project.local_root, RecursiveMode::Recursive)
        .context("watch local directory")?;

    let mut state = State::open(dir, project)?;
    let initialized = state.reconcile(project)?;
    let mut pending = state.count()?;
    report(Update {
        phase: Phase::Watching,
        pending: Some(pending),
        log: Some(Log {
            kind: "info",
            message: if initialized { "resumed" } else { "baseline" }.into(),
            path: None,
            size: None,
        }),
    });
    let mut session = None;
    let mut session_deadline = Instant::now();
    let mut delay = Duration::from_secs(1);
    let mut retry_at = Instant::now();
    let mut blocked = false;
    let mut approved = false;
    let mut review = false;

    loop {
        match commands.try_recv() {
            Ok(Control::Stop) | Err(mpsc::error::TryRecvError::Disconnected) => break,
            Ok(Control::Approve) if review => approved = true,
            Ok(Control::Retry) => {
                blocked = false;
                retry_at = Instant::now();
            }
            _ => (),
        }
        if let Ok(first) = events.try_recv() {
            ingest(first, &mut events, &overflow, &mut state, project).await?;
            pending = state.count()?;
            approved = false;
        }
        if pending == 0 {
            approved = false;
        }
        review = !approved && pending > project.bulk_limit;
        let phase = if blocked {
            Phase::Blocked
        } else if review {
            Phase::Review
        } else if pending > 0 && retry_at > Instant::now() {
            Phase::Retry
        } else {
            Phase::Watching
        };
        if !blocked && !review && pending > 0 && retry_at <= Instant::now() {
            let (path, operation) = state.next()?.context("pending queue is inconsistent")?;
            let (phase, kind) = match operation {
                Operation::Upload => (Phase::Uploading, "uploaded"),
                Operation::Delete => (Phase::Deleting, "deleted"),
            };
            report(Update {
                phase,
                pending: Some(pending),
                log: None,
            });
            let result = transfer(&mut session, connection, project, &path, operation).await;
            session_deadline = Instant::now() + SESSION_IDLE;
            match result {
                Ok(outcome @ (Outcome::Uploaded(_) | Outcome::Deleted)) => {
                    let size = match outcome {
                        Outcome::Uploaded(stamp) => {
                            state.mark_uploaded(&path, &stamp)?;
                            Some(stamp.size)
                        }
                        _ => {
                            state.forget(&path)?;
                            None
                        }
                    };
                    pending -= 1;
                    delay = Duration::from_secs(1);
                    report(Update {
                        phase: Phase::Watching,
                        pending: Some(pending),
                        log: Some(Log {
                            kind,
                            message: project.remote(&path),
                            path: Some(path),
                            size,
                        }),
                    });
                }
                Ok(Outcome::Skipped) => {
                    if operation == Operation::Upload
                        && project.sync_deletes
                        && project.missing(&path)?
                    {
                        state.clear_pending(&path)?;
                    } else {
                        state.forget(&path)?;
                    }
                    pending -= 1;
                }
                Ok(Outcome::Changed) => {
                    retry_at = Instant::now() + DEBOUNCE;
                }
                Err(error) => {
                    session.take();
                    blocked = error.permanent;
                    retry_at = Instant::now() + delay;
                    delay = (delay * 2).min(Duration::from_secs(60));
                    report(Update {
                        phase: if blocked {
                            Phase::Blocked
                        } else {
                            Phase::Retry
                        },
                        pending: Some(pending),
                        log: Some(Log {
                            kind: "error",
                            message: format!("{:#}", error.error),
                            path: Some(path),
                            size: None,
                        }),
                    });
                }
            }
            continue;
        }
        report(Update {
            phase,
            pending: Some(pending),
            log: None,
        });
        if session.is_some() && session_deadline <= Instant::now() {
            session.take();
        }
        tokio::select! {
            biased;
            command = commands.recv() => match command {
                None | Some(Control::Stop) => break,
                Some(Control::Approve) if review && !blocked => approved = true,
                Some(Control::Retry) => { blocked = false; retry_at = Instant::now(); }
                _ => (),
            },
            Some(first) = events.recv() => {
                ingest(first, &mut events, &overflow, &mut state, project).await?;
                pending = state.count()?;
                approved = false;
            }
            _ = sleep_until(retry_at), if !blocked && !review && pending > 0 => (),
            _ = sleep_until(session_deadline), if session.is_some() => { session.take(); },
        }
    }
    Ok(())
}

async fn transfer(
    session: &mut Option<Session>,
    connection: &Connection,
    project: &Project,
    path: &str,
    operation: Operation,
) -> std::result::Result<Outcome, TransferError> {
    if session.is_none() {
        *session = Some(Session::connect(connection).await?);
    }
    let session = session.as_ref().expect("connected session");
    match operation {
        Operation::Upload => session.upload(project, path).await,
        Operation::Delete => session.delete(project, path).await,
    }
}

async fn ingest(
    first: FilesystemEvent,
    events: &mut mpsc::Receiver<FilesystemEvent>,
    overflow: &AtomicBool,
    state: &mut State,
    project: &Project,
) -> Result<()> {
    let mut paths = BTreeSet::new();
    let mut removals = BTreeSet::new();
    let mut reconcile = false;
    let deadline = Instant::now() + Duration::from_millis(1200);
    let mut next = Some(first);
    while let Some(event) = next {
        match event {
            Ok(event) if !event.need_rescan() => {
                for (index, path) in event.paths.into_iter().enumerate() {
                    let Ok(relative) = project.relative(&path) else {
                        continue;
                    };
                    if relative.is_empty() {
                        reconcile = true;
                        continue;
                    }
                    if project.excluded(&relative, false).is_none() {
                        if paths.len() < EVENT_LIMIT {
                            if project.sync_deletes
                                && (matches!(
                                    event.kind,
                                    EventKind::Remove(_)
                                        | EventKind::Modify(ModifyKind::Name(RenameMode::From))
                                ) || index == 0
                                    && matches!(
                                        event.kind,
                                        EventKind::Modify(ModifyKind::Name(RenameMode::Both))
                                    ))
                            {
                                removals.insert(relative.clone());
                            }
                            paths.insert(relative);
                        } else {
                            reconcile = true;
                        }
                    }
                }
            }
            _ => reconcile = true,
        }
        if Instant::now() >= deadline {
            break;
        }
        next = timeout_at(deadline.min(Instant::now() + DEBOUNCE), events.recv())
            .await
            .ok()
            .flatten();
    }
    reconcile |= overflow.swap(false, Ordering::AcqRel);
    state.observe_removals(project, removals)?;
    for path in &paths {
        if project.excluded(path, true).is_some() {
            continue;
        }
        match metadata(&project.local(path))? {
            Some(meta) if meta.is_dir() && !link_like(&meta) => reconcile = true,
            _ if state.has_children(path)? => reconcile = true,
            _ => (),
        }
    }
    if reconcile {
        ensure!(
            metadata(&project.local_root)?.is_some_and(|meta| meta.is_dir() && !link_like(&meta)),
            "local project directory is no longer available"
        );
        state.reconcile(project)?;
    }
    state.observe(project, paths)
}
