use crate::{
    config::Project,
    transfer::{Session, check_parents, require_remote_root, temporary},
};
use anyhow::{Context, Result, ensure};
use futures_util::StreamExt;
use openssh_sftp_client::{
    file::File,
    metadata::{MetaData, MetaDataBuilder, Permissions},
};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{path::Path, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWrite, AsyncWriteExt},
    time::timeout,
};

const PREVIEW_BYTES: usize = 512 * 1024;
const CHUNK: u32 = 32 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(25);
const DIRECTORY_LIMIT: usize = 5000;

#[derive(Serialize)]
pub struct Entry {
    pub name: String,
    pub path: String,
    pub directory: bool,
    pub size: Option<u64>,
    pub excluded: bool,
}

#[derive(Serialize)]
pub struct Listing {
    pub entries: Vec<Entry>,
    pub truncated: bool,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Preview {
    Text {
        text: String,
        size: usize,
        version: Option<String>,
    },
    TooLarge,
    NotText,
    Missing,
}

pub async fn list(
    session: &Session,
    project: &Project,
    path: &str,
    show_excluded: bool,
) -> Result<Listing> {
    validate(project, path, true)?;
    ensure!(
        show_excluded || path.is_empty() || project.excluded(path, true).is_none(),
        "此路径已排除"
    );
    timeout(IO_TIMEOUT, async {
        let mut fs = session.sftp.fs();
        require_remote_root(&mut fs, project).await?;
        ensure!(
            check_parents(&mut fs, project, path, false).await?,
            "远端目录不存在"
        );
        let directory = if path.is_empty() {
            project.remote_root.clone()
        } else {
            project.remote(path)
        };
        ensure!(
            fs.symlink_metadata(&directory)
                .await?
                .file_type()
                .is_some_and(|kind| kind.is_dir()),
            "不是普通远端目录"
        );
        let stream = fs.open_dir(&directory).await?.read_dir();
        tokio::pin!(stream);
        let mut entries = Vec::new();
        let mut truncated = false;
        while let Some(entry) = stream.next().await {
            let entry = entry?;
            let Some(name) = entry.filename().to_str() else {
                continue;
            };
            if name.contains(['/', '\\']) || name == "." || name == ".." {
                continue;
            }
            let Some(kind) = entry
                .file_type()
                .filter(|kind| kind.is_dir() || kind.is_file())
            else {
                continue;
            };
            let relative = if path.is_empty() {
                name.to_owned()
            } else {
                format!("{path}/{name}")
            };
            if validate(project, &relative, kind.is_dir()).is_err() {
                continue;
            }
            let excluded = project.excluded(&relative, kind.is_dir()).is_some();
            if excluded && !show_excluded {
                continue;
            }
            if entries.len() == DIRECTORY_LIMIT {
                truncated = true;
                break;
            }
            entries.push(Entry {
                name: name.to_owned(),
                path: relative,
                directory: kind.is_dir(),
                size: entry.metadata().len(),
                excluded,
            });
        }
        entries.sort_unstable_by(|a, b| {
            b.directory
                .cmp(&a.directory)
                .then_with(|| a.name.cmp(&b.name))
        });
        Ok(Listing { entries, truncated })
    })
    .await
    .context("读取远端目录超时")?
}

pub async fn preview(session: &Session, project: &Project, path: &str) -> Result<Preview> {
    timeout(IO_TIMEOUT, async {
        let (mut file, meta) = open_file(session, project, path).await?;
        let Some(data) = read_text_bytes(&mut file, &meta).await? else {
            return Ok(Preview::TooLarge);
        };
        Ok(remote_preview(project, path, data))
    })
    .await
    .context("读取远端文件超时")?
}

async fn read_text_bytes(file: &mut File, meta: &MetaData) -> Result<Option<Vec<u8>>> {
    if meta.len().is_some_and(|size| size > PREVIEW_BYTES as u64) {
        return Ok(None);
    }
    let mut data = Vec::new();
    while let Some(chunk) = file.read(CHUNK, Default::default()).await? {
        if data.len() + chunk.len() > PREVIEW_BYTES {
            return Ok(None);
        }
        data.extend_from_slice(&chunk);
    }
    Ok(Some(data))
}

fn version(project: &Project, path: &str, data: &[u8]) -> String {
    let mut hash = Sha256::new();
    hash.update(format!(
        "{:?}",
        (
            project.connection().ok(),
            &project.local_root,
            project.remote(path)
        )
    ));
    hash.update([0]);
    hash.update(data);
    format!("{:x}", hash.finalize())
}

fn remote_preview(project: &Project, path: &str, data: Vec<u8>) -> Preview {
    let version = version(project, path, &data);
    let mut result = decode(data);
    if let Preview::Text {
        text,
        version: editable,
        ..
    } = &mut result
        && line_ending(text).is_some()
    {
        *editable = Some(version);
    }
    result
}

pub async fn save(
    session: &Session,
    project: &Project,
    path: &str,
    expected: &str,
    text: &str,
) -> Result<Preview> {
    validate(project, path, false)?;
    ensure!(
        text.len() <= PREVIEW_BYTES && valid_text(text) && !text.contains('\r'),
        "只支持不超过 512 KB 的 UTF-8 文本"
    );
    session.require_atomic_upload()?;
    let conflict = "远端文件或连接映射已变化。未覆盖远端，草稿仍保留";
    let (original, meta) = timeout(IO_TIMEOUT, async {
        let (mut file, meta) = open_file(session, project, path).await?;
        let original = read_text_bytes(&mut file, &meta).await?.context(conflict)?;
        file.close().await?;
        ensure!(version(project, path, &original) == expected, "{conflict}");
        Ok::<_, anyhow::Error>((original, meta))
    })
    .await
    .context("校验远端文件超时")??;
    let original_text = std::str::from_utf8(&original)?;
    ensure!(valid_text(original_text), "远端文件不是可编辑的文本");
    let ending = line_ending(original_text).context("混用换行符的文件只能预览")?;
    let mut data = Vec::new();
    if original_text.starts_with('\u{feff}') {
        data.extend_from_slice("\u{feff}".as_bytes());
    }
    data.extend_from_slice(text.replace('\n', ending).as_bytes());
    ensure!(data.len() <= PREVIEW_BYTES, "保存后超过 512 KB");
    let permissions = meta.permissions().context("服务器未提供原文件权限")?;
    let target = project.remote(path);
    let (parent, _) = target.rsplit_once('/').expect("absolute target");
    let stage = temporary(parent);
    let mut fs = session.sftp.fs();
    let mut created = false;
    let result = timeout(IO_TIMEOUT, async {
        let mut output = session
            .sftp
            .options()
            .write(true)
            .read(true)
            .create_new(true)
            .open(&stage)
            .await?;
        created = true;
        let mut private = Permissions::new();
        private.set_read_by_owner(true);
        private.set_write_by_owner(true);
        output
            .set_permissions(private)
            .await
            .context("保护远端临时文件失败")?;
        output
            .write_all(&data)
            .await
            .context("写入远端临时文件失败")?;
        let staged = output.metadata().await?;
        if (meta.uid(), meta.gid()) != (staged.uid(), staged.gid()) {
            let owner = meta.uid().zip(meta.gid()).context("无法保留原文件所有者")?;
            output
                .set_metadata(MetaDataBuilder::new().id(owner).create())
                .await?;
        }
        output
            .set_permissions(permissions)
            .await
            .context("无法保留原文件权限")?;
        output.close().await?;
        let (mut file, current) = open_file(session, project, path).await?;
        let current_bytes = read_text_bytes(&mut file, &current).await?;
        file.close().await?;
        ensure!(
            (meta.permissions(), meta.uid(), meta.gid())
                == (current.permissions(), current.uid(), current.gid())
                && current_bytes.as_deref() == Some(original.as_slice()),
            "{conflict}"
        );
        fs.rename(&stage, &target)
            .await
            .context("原子替换远端文件失败")?;
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("保存远端文件超时，请刷新确认远端内容")
    .and_then(|result| result);
    if result.is_err() && created {
        let _ = timeout(Duration::from_secs(2), fs.remove_file(&stage)).await;
    }
    result?;
    Ok(remote_preview(project, path, data))
}

pub async fn local_preview(project: &Project, path: &str) -> Result<Preview> {
    validate(project, path, false)?;
    let Some(stamp) = project.stamp(path)? else {
        ensure!(project.missing(path)?, "本地路径不是普通文件");
        return Ok(Preview::Missing);
    };
    if stamp.size > PREVIEW_BYTES as u64 {
        return Ok(Preview::TooLarge);
    }
    let mut file = tokio::fs::File::open(project.local(path))
        .await?
        .take(PREVIEW_BYTES as u64 + 1);
    let mut data = Vec::new();
    file.read_to_end(&mut data).await?;
    Ok(if data.len() > PREVIEW_BYTES {
        Preview::TooLarge
    } else {
        decode(data)
    })
}

pub async fn download(
    session: &Session,
    project: &Project,
    path: &str,
    mut output: impl AsyncWrite + Unpin,
) -> Result<u64> {
    validate(project, path, false)?;
    ensure!(project.excluded(path, false).is_none(), "此路径已排除");
    let (mut file, meta) = timeout(IO_TIMEOUT, open_file(session, project, path))
        .await
        .context("打开远端文件超时")??;
    let mut received = 0;
    while let Some(chunk) = timeout(IO_TIMEOUT, file.read(CHUNK, Default::default()))
        .await
        .context("下载超时")??
    {
        output.write_all(&chunk).await?;
        received += chunk.len() as u64;
    }
    ensure!(
        meta.len().is_none_or(|size| size == received),
        "远端文件在下载期间发生变化"
    );
    output.flush().await?;
    Ok(received)
}

async fn open_file(session: &Session, project: &Project, path: &str) -> Result<(File, MetaData)> {
    validate(project, path, false)?;
    let mut fs = session.sftp.fs();
    require_remote_root(&mut fs, project).await?;
    ensure!(
        check_parents(&mut fs, project, path, false).await?,
        "远端目录不存在"
    );
    let path = project.remote(path);
    let meta = fs.symlink_metadata(&path).await?;
    ensure!(
        meta.file_type().is_some_and(|kind| kind.is_file()),
        "不是普通远端文件"
    );
    Ok((session.sftp.open(&path).await?, meta))
}

pub fn validate(project: &Project, path: &str, directory: bool) -> Result<()> {
    ensure!(
        (directory || !path.is_empty()) && project.relative(Path::new(path))? == path,
        "路径必须位于项目映射目录内"
    );
    ensure!(
        !path
            .split('/')
            .any(|name| name.starts_with(".project-ssh-") && name.ends_with(".part"))
            && (path.is_empty() || !project.protected(path, directory)),
        "此路径受内置保护"
    );
    Ok(())
}

fn valid_text(text: &str) -> bool {
    !text
        .bytes()
        .any(|c| c < 32 && !matches!(c, b'\n' | b'\r' | b'\t' | 12))
}

fn line_ending(text: &str) -> Option<&'static str> {
    let mut bytes = text.bytes().peekable();
    let mut first = None;
    while let Some(byte) = bytes.next() {
        let ending = match byte {
            b'\r' if bytes.next_if_eq(&b'\n').is_some() => "\r\n",
            b'\r' => "\r",
            b'\n' => "\n",
            _ => continue,
        };
        if *first.get_or_insert(ending) != ending {
            return None;
        }
    }
    Some(first.unwrap_or("\n"))
}

fn decode(data: Vec<u8>) -> Preview {
    let size = data.len();
    match String::from_utf8(data) {
        Ok(text) if valid_text(&text) => Preview::Text {
            text: text
                .strip_prefix('\u{feff}')
                .map(str::to_owned)
                .unwrap_or(text),
            size,
            version: None,
        },
        _ => Preview::NotText,
    }
}
