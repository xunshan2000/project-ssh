use anyhow::{Context, Result};
use project_ssh::{
    config::{Config, Connection, FileConfig, Project, ProjectConfig},
    state::{Operation, State},
    transfer::Session,
    watch::{self, Control, Phase},
};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    sync::mpsc,
    time::{sleep, timeout},
};

fn project(
    base: &Path,
    name: &str,
    root: &Path,
    limit: usize,
    ssh: Option<PathBuf>,
) -> Result<Project> {
    let raw = FileConfig {
        connections: BTreeMap::from([(
            "test".into(),
            Connection {
                host: "loopback-test".into(),
                ssh_config: ssh,
                ..Connection::default()
            },
        )]),
        projects: BTreeMap::from([(
            name.into(),
            ProjectConfig {
                local_root: root.into(),
                connection: "test".into(),
                remote_root: format!("/site/{name}"),
                exclude: vec!["storage/logs/".into(), "*.tmp".into()],
                bulk_limit: limit,
                sync_deletes: false,
            },
        )]),
    };
    Ok(
        Config::validate(&base.join("settings.toml"), base, raw, false)?
            .projects
            .remove(name)
            .unwrap(),
    )
}

#[test]
fn filters_paths_and_keeps_pending_across_reopen() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("local");
    fs::create_dir_all(root.join("storage/logs"))?;
    fs::write(root.join("app.php"), "initial")?;
    fs::write(root.join(".env"), "secret")?;
    fs::write(root.join("storage/logs/data"), "ignored")?;
    let p = project(temp.path(), "alpha", &root, 100, None)?;
    assert_eq!(p.remote("app.php"), "/site/alpha/app.php");
    assert!(p.relative(Path::new("../outside")).is_err());
    assert!(p.excluded("storage/logs/new.log", false).is_some());
    assert!(p.excluded(".env", false).is_some());
    assert_eq!(p.files().count(), 1);
    let db = temp.path().join("queue");
    let mut state = State::open(&db, &p)?;
    assert!(!state.reconcile(&p)?);
    assert_eq!(state.count()?, 0);
    assert!(State::open(&db, &p).is_err());
    state.observe(&p, ["app.php".into(), ".env".into()])?;
    assert_eq!(state.count()?, 1);
    drop(state);
    fs::write(root.join("offline.php"), "created offline")?;
    let mut state = State::open(&db, &p)?;
    assert!(state.reconcile(&p)?);
    assert_eq!(state.count()?, 2);
    state.mark_uploaded("app.php", &p.stamp("app.php")?.unwrap())?;
    assert_eq!(
        state.next()?,
        Some(("offline.php".into(), Operation::Upload))
    );
    fs::remove_file(root.join("offline.php"))?;
    state.reconcile(&p)?;
    assert_eq!(state.count()?, 0);
    Ok(())
}

#[test]
fn only_observed_tracked_deletions_are_queued_and_can_be_disabled() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("local");
    fs::create_dir_all(root.join("src"))?;
    fs::write(root.join("src/tracked.php"), "old")?;
    fs::write(root.join("offline.php"), "offline")?;
    let mut p = project(temp.path(), "alpha", &root, 100, None)?;
    let mut state = State::open(&temp.path().join("queue"), &p)?;
    state.reconcile(&p)?;
    fs::remove_dir_all(root.join("src"))?;
    fs::remove_file(root.join("offline.php"))?;
    state.observe_removals(&p, ["src".into()])?;
    assert_eq!(state.count()?, 0);
    p.sync_deletes = true;
    state.observe_removals(&p, ["src".into(), "unknown.php".into()])?;
    state.reconcile(&p)?;
    assert_eq!(state.count()?, 1);
    assert_eq!(
        state.next()?,
        Some(("src/tracked.php".into(), Operation::Delete))
    );
    fs::create_dir(root.join("src"))?;
    fs::write(root.join("src/tracked.php"), "new")?;
    state.reconcile(&p)?;
    assert_eq!(
        state.next()?,
        Some(("src/tracked.php".into(), Operation::Upload))
    );
    fs::remove_file(root.join("src/tracked.php"))?;
    state.observe_removals(&p, ["src/tracked.php".into()])?;
    p.sync_deletes = false;
    state.reconcile(&p)?;
    assert_eq!(state.count()?, 0);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires the loopback server from tests/loopback.py"]
async fn loopback_upload() -> Result<()> {
    let ssh = PathBuf::from(std::env::var_os("SSH_E2E_CONFIG").context("SSH_E2E_CONFIG")?);
    let remote = PathBuf::from(std::env::var_os("SSH_E2E_REMOTE").context("SSH_E2E_REMOTE")?);
    let temp = tempfile::tempdir()?;
    let alpha = temp.path().join("alpha");
    let beta = temp.path().join("beta");
    fs::create_dir_all(alpha.join("src"))?;
    fs::create_dir_all(&beta)?;
    fs::write(alpha.join("baseline.php"), "baseline")?;
    let pa = project(temp.path(), "alpha", &alpha, 2, Some(ssh.clone()))?;
    let mut pb = project(temp.path(), "beta", &beta, 2, Some(ssh.clone()))?;
    pb.sync_deletes = true;
    let probe = Session::connect(pa.connection()?)
        .await
        .map_err(|error| error.error)?;
    probe.check(&pa).await?;
    drop(probe);
    let dir = temp.path().join("state");
    let (a, ax) = mpsc::channel(3);
    let (b, bx) = mpsc::channel(3);
    let (tx, mut updates) = mpsc::unbounded_channel();
    let btx = tx.clone();
    let da = dir.clone();
    let db = dir.clone();
    let a_job = tokio::spawn(async move {
        watch::run(&da, &pa, ax, |u| {
            let _ = tx.send(("alpha", u));
        })
        .await
    });
    let b_job = tokio::spawn(async move {
        watch::run(&db, &pb, bx, |u| {
            let _ = btx.send(("beta", u));
        })
        .await
    });
    timeout(Duration::from_secs(5), async {
        let mut ready = std::collections::BTreeSet::new();
        while let Some((name, update)) = updates.recv().await {
            if matches!(update.phase, Phase::Watching) {
                ready.insert(name);
            }
            if ready.len() == 2 {
                break;
            }
        }
    })
    .await?;
    let item = "test\u{76ee}.txt";
    fs::write(alpha.join("src").join(item), "first")?;
    fs::write(alpha.join(".env"), "never")?;
    fs::write(beta.join("second.php"), "second project")?;
    wait_file(&remote.join("site/alpha/src").join(item), "first").await?;
    wait_file(&remote.join("site/beta/second.php"), "second project").await?;
    let remote_beta = remote.join("site/beta");
    fs::rename(beta.join("second.php"), beta.join("renamed.php"))?;
    wait_file(&remote_beta.join("renamed.php"), "second project").await?;
    wait_removed(&remote_beta.join("second.php")).await?;
    fs::create_dir(beta.join("nested"))?;
    for n in 0..3 {
        fs::write(beta.join(format!("nested/{n}.php")), "batch")?;
    }
    wait_phase(&mut updates, "beta", Phase::Review).await?;
    b.send(Control::Approve).await?;
    wait_file(&remote_beta.join("nested/2.php"), "batch").await?;
    fs::write(remote_beta.join("nested/remote-only.php"), "keep")?;
    fs::remove_dir_all(beta.join("nested"))?;
    wait_phase(&mut updates, "beta", Phase::Review).await?;
    assert!(remote_beta.join("nested/0.php").is_file());
    b.send(Control::Approve).await?;
    wait_removed(&remote_beta.join("nested/2.php")).await?;
    assert!(remote_beta.join("nested/remote-only.php").is_file());
    fs::write(alpha.join("src").join(item), "latest")?;
    wait_file(&remote.join("site/alpha/src").join(item), "latest").await?;
    fs::remove_file(alpha.join("src").join(item))?;
    for number in 1..=3 {
        fs::write(alpha.join(format!("bulk{number}.php")), "bulk")?;
    }
    wait_phase(&mut updates, "alpha", Phase::Review).await?;
    assert!(!remote.join("site/alpha/bulk1.php").exists());
    a.send(Control::Approve).await?;
    wait_file(&remote.join("site/alpha/bulk3.php"), "bulk").await?;
    assert!(!remote.join("site/alpha/.env").exists());
    assert!(!remote.join("site/alpha/baseline.php").exists());
    assert_eq!(
        fs::read_to_string(remote.join("site/alpha/src").join(item))?,
        "latest"
    );
    a.send(Control::Stop).await?;
    b.send(Control::Stop).await?;
    a_job.await??;
    b_job.await??;
    fs::write(alpha.join("offline.php"), "catch up")?;
    let pa = project(temp.path(), "alpha", &alpha, 2, Some(ssh))?;
    let (a, ax) = mpsc::channel(3);
    let worker = tokio::spawn(async move { watch::run(&dir, &pa, ax, |_| {}).await });
    wait_file(&remote.join("site/alpha/offline.php"), "catch up").await?;
    a.send(Control::Stop).await?;
    worker.await??;
    Ok(())
}

async fn wait_phase(
    updates: &mut mpsc::UnboundedReceiver<(&str, watch::Update)>,
    name: &str,
    phase: Phase,
) -> Result<()> {
    timeout(Duration::from_secs(10), async {
        while let Some((project, update)) = updates.recv().await {
            if project == name
                && std::mem::discriminant(&update.phase) == std::mem::discriminant(&phase)
            {
                return true;
            }
        }
        false
    })
    .await
    .context("waiting for project phase")?
    .then_some(())
    .context("watcher closed")
}

async fn wait_removed(path: &Path) -> Result<()> {
    timeout(Duration::from_secs(14), async {
        while path.exists() {
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .with_context(|| format!("waiting for deletion of {path:?}"))?;
    Ok(())
}

async fn wait_file(path: &Path, content: &str) -> Result<()> {
    timeout(Duration::from_secs(14), async {
        loop {
            if fs::read_to_string(path).is_ok_and(|text| text == content) {
                break;
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .with_context(|| format!("waiting for {path:?}"))?;
    Ok(())
}
