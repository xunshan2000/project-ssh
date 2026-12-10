use crate::config::{Connection, Project, Stamp};
use anyhow::{Context, Result, anyhow, ensure};
use openssh_sftp_client::{Error as SftpError, Sftp, SftpOptions, fs::Fs};
use openssh_sftp_error::SftpErrorKind;
use std::{
    io,
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::AsyncReadExt,
    process::{Child, Command},
    task::JoinHandle,
    time::timeout,
};
use uuid::Uuid;

pub struct Session {
    pub(crate) sftp: Sftp,
    _child: Child,
    stderr: Arc<Mutex<Vec<u8>>>,
    stderr_task: JoinHandle<()>,
}

pub enum Outcome {
    Uploaded(Stamp),
    Deleted,
    Changed,
    Skipped,
}

#[derive(Debug)]
pub struct TransferError {
    pub permanent: bool,
    pub error: anyhow::Error,
}

impl Session {
    pub async fn connect(connection: &Connection) -> std::result::Result<Self, TransferError> {
        let mut command = Command::new("ssh");
        if let Some(path) = &connection.ssh_config {
            command.arg("-F").arg(path);
        }
        if let Some(user) = &connection.user {
            command.arg("-l").arg(user);
        }
        if let Some(port) = connection.port {
            command.arg("-p").arg(port.to_string());
        }
        if let Some(path) = &connection.identity_file {
            command.arg("-i").arg(path);
        }
        #[cfg(windows)]
        command.creation_flags(0x08000000);
        let mut child = command
            .args([
                "-oBatchMode=yes",
                "-oStrictHostKeyChecking=yes",
                "-oUpdateHostKeys=no",
                "-oConnectTimeout=8",
                "-oServerAliveInterval=15",
                "-oServerAliveCountMax=2",
                "-oClearAllForwardings=yes",
                "-oForwardAgent=no",
                "-oControlMaster=no",
                "-oControlPath=none",
                "-T",
                "-s",
                &connection.host,
                "sftp",
            ])
            .env("LC_ALL", "C")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| TransferError {
                permanent: true,
                error: anyhow!(error).context("start system OpenSSH (ssh must be on PATH)"),
            })?;
        let input = child.stdin.take().expect("piped stdin");
        let output = child.stdout.take().expect("piped stdout");
        let mut error_pipe = child.stderr.take().expect("piped stderr");
        let stderr = Arc::new(Mutex::new(Vec::new()));
        let captured = stderr.clone();
        let mut stderr_task = tokio::spawn(async move {
            let mut bytes = [0; 1024];
            while let Ok(n @ 1..) = error_pipe.read(&mut bytes).await {
                let mut captured = captured.lock().expect("SSH diagnostics lock");
                let excess = (captured.len() + n).saturating_sub(4096);
                captured.drain(..excess);
                captured.extend_from_slice(&bytes[..n]);
            }
        });
        let opened = timeout(
            Duration::from_secs(15),
            Sftp::new(input, output, SftpOptions::default()),
        )
        .await;
        let sftp = match opened {
            Ok(Ok(sftp)) => sftp,
            other => {
                let error = match other {
                    Ok(Err(error)) => anyhow!(error).context("open SFTP subsystem"),
                    Err(error) => anyhow!(error).context("SFTP handshake timed out"),
                    Ok(Ok(_)) => unreachable!(),
                };
                let _ = timeout(Duration::from_millis(250), &mut stderr_task).await;
                stderr_task.abort();
                return Err(classify(error, &stderr));
            }
        };
        Ok(Self {
            sftp,
            _child: child,
            stderr,
            stderr_task,
        })
    }

    pub async fn check(&self, project: &Project) -> Result<()> {
        self.require_atomic_upload()?;
        timeout(Duration::from_secs(15), async {
            let mut fs = self.sftp.fs();
            require_remote_root(&mut fs, project).await?;
            let path = temporary(&project.remote_root);
            let mut options = self.sftp.options();
            let mut file = options
                .write(true)
                .create_new(true)
                .open(&path)
                .await
                .context("write probe in remote_root")?;
            let result = async {
                file.write_all(b"project-ssh check\n").await?;
                file.close().await?;
                Ok::<(), anyhow::Error>(())
            }
            .await;
            let cleanup = fs.remove_file(&path).await;
            result?;
            cleanup.context("remove write probe")?;
            Ok(())
        })
        .await
        .context("remote write check timed out")?
    }

    pub async fn upload(
        &self,
        project: &Project,
        path: &str,
    ) -> std::result::Result<Outcome, TransferError> {
        let result = self.upload_file(project, path).await;
        result.map_err(|error| classify(error, &self.stderr))
    }

    pub async fn delete(
        &self,
        project: &Project,
        path: &str,
    ) -> std::result::Result<Outcome, TransferError> {
        let result = timeout(Duration::from_secs(30), self.delete_file(project, path))
            .await
            .context("remote deletion timed out")
            .and_then(|result| result);
        result.map_err(|error| classify(error, &self.stderr))
    }

    async fn delete_file(&self, project: &Project, path: &str) -> Result<Outcome> {
        if !project.sync_deletes
            || project.excluded(path, false).is_some()
            || !project.missing(path)?
        {
            return Ok(Outcome::Skipped);
        }
        let mut fs = self.sftp.fs();
        require_remote_root(&mut fs, project).await?;
        if !check_parents(&mut fs, project, path, false).await? {
            return Ok(Outcome::Skipped);
        }
        let target = project.remote(path);
        match fs.symlink_metadata(&target).await {
            Ok(meta) => ensure!(
                meta.file_type().is_some_and(|kind| kind.is_file()),
                Permanent(format!(
                    "refusing to delete a non-regular remote file: {target}"
                ))
            ),
            Err(error) if not_found(&error) => return Ok(Outcome::Skipped),
            Err(error) => return Err(error.into()),
        }
        if !project.missing(path)? {
            return Ok(Outcome::Skipped);
        }
        match fs.remove_file(&target).await {
            Ok(()) => Ok(Outcome::Deleted),
            Err(error) if not_found(&error) => Ok(Outcome::Skipped),
            Err(error) => Err(error.into()),
        }
    }

    async fn upload_file(&self, project: &Project, path: &str) -> Result<Outcome> {
        self.require_atomic_upload()?;
        if project.excluded(path, false).is_some() {
            return Ok(Outcome::Skipped);
        }
        let Some(before) = project.stamp(path)? else {
            return Ok(Outcome::Skipped);
        };
        let mut input = match tokio::fs::File::open(project.local(path)).await {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Outcome::Changed),
            Err(error) => return Err(error).context("open local file"),
        };
        let target = project.remote(path);
        let (parent, _) = target.rsplit_once('/').expect("absolute target");
        let stage = temporary(parent);
        let mut fs = self.sftp.fs();
        timeout(Duration::from_secs(30), async {
            require_remote_root(&mut fs, project).await?;
            check_parents(&mut fs, project, path, true).await?;
            Ok::<(), anyhow::Error>(())
        })
        .await
        .context("remote directory check timed out")??;
        let mode = match timeout(Duration::from_secs(30), fs.symlink_metadata(&target)).await? {
            Ok(meta) => {
                ensure!(
                    meta.file_type().is_some_and(|kind| kind.is_file()),
                    Permanent(format!("remote target is not a regular file: {target}"))
                );
                meta.permissions()
            }
            Err(error) if not_found(&error) => None,
            Err(error) => return Err(error.into()),
        };
        let mut options = self.sftp.options();
        let mut output = timeout(
            Duration::from_secs(30),
            options.write(true).create_new(true).open(&stage),
        )
        .await??;
        let result = async {
            // Limit inactivity, not the total size or duration of the transfer.
            let mut chunk = vec![0; 64 * 1024];
            let mut transferred = 0;
            loop {
                let size = input.read(&mut chunk).await?;
                if size == 0 {
                    break;
                }
                transferred += size as u64;
                if transferred > before.size {
                    return Ok(Outcome::Changed);
                }
                timeout(Duration::from_secs(45), output.write_all(&chunk[..size])).await??;
            }
            if let Some(mode) = mode {
                timeout(Duration::from_secs(30), output.set_permissions(mode)).await??;
            }
            timeout(Duration::from_secs(30), output.close()).await??;
            if transferred != before.size || project.stamp(path)?.as_ref() != Some(&before) {
                return Ok(Outcome::Changed);
            }
            timeout(Duration::from_secs(30), fs.rename(&stage, &target)).await??;
            Ok(Outcome::Uploaded(before))
        }
        .await;
        if !matches!(result, Ok(Outcome::Uploaded(_))) {
            let _ = timeout(Duration::from_secs(2), fs.remove_file(&stage)).await;
        }
        result
    }

    pub(crate) fn require_atomic_upload(&self) -> Result<()> {
        ensure!(
            self.sftp.support_posix_rename(),
            Permanent(
                "server does not support posix-rename@openssh.com; refusing unsafe replacement"
                    .into()
            )
        );
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stderr_task.abort();
    }
}

pub(crate) async fn require_remote_root(fs: &mut Fs, project: &Project) -> Result<()> {
    let meta = fs
        .symlink_metadata(&project.remote_root)
        .await
        .map_err(|error| {
            if not_found(&error) {
                Permanent(format!(
                    "remote_root does not exist: {}",
                    project.remote_root
                ))
                .into()
            } else {
                anyhow!(error)
            }
        })?;
    ensure!(
        meta.file_type().is_some_and(|kind| kind.is_dir()),
        Permanent(format!(
            "remote_root is not a real directory: {}",
            project.remote_root
        ))
    );
    Ok(())
}

pub(crate) async fn check_parents(
    fs: &mut Fs,
    project: &Project,
    path: &str,
    create: bool,
) -> Result<bool> {
    let Some((parents, _)) = path.rsplit_once('/') else {
        return Ok(true);
    };
    let mut dir = project.remote_root.clone();
    for part in parents.split('/') {
        dir.push('/');
        dir.push_str(part);
        match fs.symlink_metadata(&dir).await {
            Ok(meta) => ensure!(
                meta.file_type().is_some_and(|kind| kind.is_dir()),
                Permanent(format!("remote parent is not a real directory: {dir}"))
            ),
            Err(error) if not_found(&error) && create => fs.create_dir(&dir).await?,
            Err(error) if not_found(&error) => return Ok(false),
            Err(error) => return Err(error.into()),
        }
    }
    Ok(true)
}

pub(crate) fn temporary(parent: &str) -> String {
    format!("{parent}/.project-ssh-{}.part", Uuid::new_v4())
}

fn not_found(error: &SftpError) -> bool {
    matches!(error, SftpError::SftpError(SftpErrorKind::NoSuchFile, _))
}

#[derive(Debug)]
struct Permanent(String);

impl std::fmt::Display for Permanent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Permanent {}

fn classify(error: anyhow::Error, captured: &Mutex<Vec<u8>>) -> TransferError {
    let captured = captured.lock().expect("SSH diagnostics lock");
    let diagnostics = String::from_utf8_lossy(&captured);
    let details = format!("{error:#}\n{diagnostics}").to_ascii_lowercase();
    let permanent = error.is::<Permanent>()
        || matches!(
            error.downcast_ref::<SftpError>(),
            Some(SftpError::SftpError(SftpErrorKind::PermDenied, _))
        )
        || [
            "permission denied",
            "host key verification failed",
            "remote host identification has changed",
            "bad configuration option",
            "subsystem request failed",
        ]
        .iter()
        .any(|message| details.contains(message));
    let error = if diagnostics.trim().is_empty() {
        error
    } else {
        error.context(diagnostics.trim().to_owned())
    };
    TransferError { permanent, error }
}
