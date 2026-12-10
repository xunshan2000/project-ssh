use anyhow::{Context, Result, bail, ensure};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io::ErrorKind,
    path::{Component, Path, PathBuf},
    time::UNIX_EPOCH,
};
use walkdir::WalkDir;

const SYNC_ONLY_EXCLUDES: &[&str] = &[".env", ".env.*"];
const PROTECTED_EXCLUDES: &[&str] = &[
    ".git/",
    ".ssh/",
    ".idea/",
    "project-ssh.toml",
    ".project-ssh-state/",
    "*___jb_tmp___",
    "*___jb_old___",
    "*.swp",
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileConfig {
    pub connections: BTreeMap<String, Connection>,
    pub projects: BTreeMap<String, ProjectConfig>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Connection {
    pub host: String,
    pub ssh_config: Option<PathBuf>,
    pub user: Option<String>,
    pub port: Option<u16>,
    pub identity_file: Option<PathBuf>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectConfig {
    pub local_root: PathBuf,
    pub connection: String,
    pub remote_root: String,
    #[serde(default)]
    pub exclude: Vec<String>,
    #[serde(default = "default_bulk_limit")]
    pub bulk_limit: usize,
    #[serde(default)]
    pub sync_deletes: bool,
}

fn default_bulk_limit() -> usize {
    100
}

pub struct Config {
    pub state_dir: PathBuf,
    pub projects: BTreeMap<String, Project>,
}

pub struct Project {
    pub name: String,
    pub local_root: PathBuf,
    pub remote_root: String,
    connection: Option<Connection>,
    pub bulk_limit: usize,
    pub sync_deletes: bool,
    rules: Gitignore,
    protected_rules: Gitignore,
    protected: Vec<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stamp {
    pub size: u64,
    pub modified: String,
}

impl Config {
    pub fn protect_directory(&mut self, directory: &Path) -> Result<()> {
        for project in self.projects.values_mut() {
            ensure!(
                !project.local_root.starts_with(directory),
                "project cannot watch an application data directory"
            );
            project.protected.push(directory.to_owned());
        }
        Ok(())
    }

    pub fn load(path: &Path) -> Result<Self> {
        let path = fs::canonicalize(path).with_context(|| format!("open {}", path.display()))?;
        let base = path
            .parent()
            .context("configuration needs a parent directory")?;
        let parsed: FileConfig = toml::from_str(&fs::read_to_string(&path)?)
            .with_context(|| format!("parse {}", path.display()))?;
        Self::validate(&path, base, parsed, false)
    }

    pub fn validate(
        path: &Path,
        base: &Path,
        parsed: FileConfig,
        protect_base: bool,
    ) -> Result<Self> {
        let state_dir = base.join(".project-ssh-state");
        let mut protected = vec![path.to_path_buf(), state_dir.clone()];
        if protect_base {
            protected.push(base.to_path_buf());
        }
        let mut connections = parsed.connections;
        for (name, connection) in &mut connections {
            ensure!(safe_id(name), "invalid connection name: {name:?}");
            ensure!(
                connection
                    .host
                    .as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_alphanumeric)
                    && connection
                        .host
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c)),
                "connection {name}: host must be an OpenSSH alias or hostname"
            );
            if let Some(path) = &mut connection.ssh_config {
                *path = fs::canonicalize(base.join(&*path)).with_context(|| {
                    format!("connection {name}: open SSH config {}", path.display())
                })?;
                ensure!(
                    path.is_file(),
                    "SSH config must be a file: {}",
                    path.display()
                );
                protected.push(path.clone());
            }
            if let Some(path) = &mut connection.identity_file {
                *path = fs::canonicalize(base.join(&*path)).with_context(|| {
                    format!("connection {name}: open identity {}", path.display())
                })?;
                ensure!(
                    path.is_file(),
                    "SSH identity must be a file: {}",
                    path.display()
                );
                protected.push(path.clone());
            }
            ensure!(
                connection.port != Some(0),
                "connection {name}: invalid port"
            );
            ensure!(
                connection.user.as_ref().is_none_or(|user| !user.is_empty()
                    && user
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))),
                "connection {name}: invalid SSH user"
            );
        }
        let mut projects: BTreeMap<String, Project> = BTreeMap::new();
        for (name, raw) in parsed.projects {
            ensure!(safe_id(&name), "invalid project name: {name:?}");
            let local_root = fs::canonicalize(base.join(&raw.local_root))
                .with_context(|| format!("project {name}: open {}", raw.local_root.display()))?;
            ensure!(
                local_root.is_dir(),
                "project {name}: local_root is not a directory"
            );
            ensure!(
                local_root.parent().is_some(),
                "project {name}: cannot watch a filesystem root"
            );
            ensure!(
                !local_root.starts_with(if protect_base { base } else { &state_dir }),
                "project {name}: cannot watch the application data directory"
            );
            ensure!(
                raw.bulk_limit > 0,
                "project {name}: bulk_limit must be positive"
            );
            let remote_root = raw.remote_root.trim_end_matches('/');
            ensure!(
                remote_root
                    .strip_prefix('/')
                    .is_some_and(|tail| tail.split('/').all(safe_component)),
                "project {name}: remote_root must be an absolute POSIX directory other than /"
            );
            let connection = if raw.connection.is_empty() {
                None
            } else {
                let connection = connections.get(&raw.connection).with_context(|| {
                    format!("project {name}: unknown connection {}", raw.connection)
                })?;
                for other in projects
                    .values()
                    .filter(|other| remote_overlap(remote_root, &other.remote_root))
                {
                    ensure!(
                        !other.connection.as_ref().is_some_and(|ssh| {
                            connection.host == ssh.host
                                && connection.ssh_config == ssh.ssh_config
                                && connection.user == ssh.user
                                && connection.port == ssh.port
                        }),
                        "projects {name} and {} overlap on the same SSH target",
                        other.name
                    );
                }
                Some(connection.clone())
            };
            let mut rules = GitignoreBuilder::new(&local_root);
            rules.case_insensitive(cfg!(windows))?;
            for rule in PROTECTED_EXCLUDES {
                rules.add_line(None, rule)?;
            }
            let protected_rules = rules.build()?;
            for rule in SYNC_ONLY_EXCLUDES {
                rules.add_line(None, rule)?;
            }
            for rule in &raw.exclude {
                ensure!(
                    !rule.trim().is_empty()
                        && !rule.starts_with(['!', '#'])
                        && !rule.contains('\\'),
                    "project {name}: use a nonempty exclusion pattern with forward slashes: {rule:?}"
                );
                rules
                    .add_line(None, rule)
                    .with_context(|| format!("project {name}: exclusion {rule:?}"))?;
            }
            projects.insert(
                name.clone(),
                Project {
                    name,
                    local_root,
                    remote_root: remote_root.to_owned(),
                    connection,
                    bulk_limit: raw.bulk_limit,
                    sync_deletes: raw.sync_deletes,
                    rules: rules.build()?,
                    protected_rules,
                    protected: protected.clone(),
                },
            );
        }
        Ok(Self {
            state_dir,
            projects,
        })
    }
}

impl Project {
    pub fn connection(&self) -> Result<&Connection> {
        self.connection.as_ref().context("请先为项目绑定 SSH 连接")
    }

    pub fn relative(&self, path: &Path) -> Result<String> {
        let path = if path.is_absolute() {
            path.strip_prefix(&self.local_root)
                .with_context(|| format!("path outside project: {}", path.display()))?
        } else {
            path
        };
        let mut segments = Vec::new();
        for part in path.components() {
            match part {
                Component::CurDir => (),
                Component::Normal(segment) => {
                    let segment = segment.to_str().context("path is not valid UTF-8")?;
                    ensure!(
                        safe_component(segment),
                        "unsafe path component: {segment:?}"
                    );
                    segments.push(segment);
                }
                _ => bail!("paths must be inside the project: {}", path.display()),
            }
        }
        Ok(segments.join("/"))
    }

    pub fn local(&self, relative: &str) -> PathBuf {
        self.local_root.join(relative)
    }

    pub fn remote(&self, relative: &str) -> String {
        format!("{}/{relative}", self.remote_root)
    }

    pub fn excluded(&self, relative: &str, directory: bool) -> Option<String> {
        let path = self.local(relative);
        if self.protected.iter().any(|item| path.starts_with(item)) {
            return Some("local tool configuration or state".into());
        }
        match self
            .rules
            .matched_path_or_any_parents(Path::new(relative), directory)
        {
            ignore::Match::Ignore(rule) => Some(rule.original().to_owned()),
            _ => None,
        }
    }

    pub(crate) fn protected(&self, relative: &str, directory: bool) -> bool {
        let path = self.local(relative);
        self.protected.iter().any(|item| path.starts_with(item))
            || self
                .protected_rules
                .matched_path_or_any_parents(Path::new(relative), directory)
                .is_ignore()
    }

    pub fn stamp(&self, relative: &str) -> Result<Option<Stamp>> {
        let mut path = self.local_root.clone();
        let mut parts = relative.split('/').peekable();
        while let Some(part) = parts.next() {
            ensure!(safe_component(part), "unsafe path component: {part:?}");
            path.push(part);
            let Some(meta) = metadata(&path)? else {
                return Ok(None);
            };
            if link_like(&meta) {
                return Ok(None);
            }
            if parts.peek().is_none() {
                return if meta.is_file() {
                    Ok(Some(stamp(&meta)?))
                } else {
                    Ok(None)
                };
            }
            if !meta.is_dir() {
                return Ok(None);
            }
        }
        Ok(None)
    }

    pub(crate) fn missing(&self, relative: &str) -> Result<bool> {
        ensure!(
            self.relative(Path::new(relative))? == relative && !relative.is_empty(),
            "invalid deletion path"
        );
        ensure!(
            metadata(&self.local_root)?.is_some_and(|meta| meta.is_dir() && !link_like(&meta)),
            "local project directory is no longer available"
        );
        let mut path = self.local_root.clone();
        for part in relative.split('/') {
            path.push(part);
            match metadata(&path)? {
                None => return Ok(true),
                Some(meta) if !link_like(&meta) && meta.is_dir() => (),
                Some(_) => return Ok(false),
            }
        }
        Ok(false)
    }

    pub fn files(&self) -> impl Iterator<Item = Result<(String, Stamp)>> + '_ {
        WalkDir::new(&self.local_root)
            .follow_links(false)
            .follow_root_links(false)
            .into_iter()
            .filter_entry(|entry| {
                entry.depth() == 0
                    || (self.relative(entry.path()).ok().is_some_and(|path| {
                        self.excluded(&path, entry.file_type().is_dir()).is_none()
                    }) && !entry.metadata().is_ok_and(|meta| link_like(&meta)))
            })
            .filter_map(|entry| match entry {
                Ok(entry) if entry.file_type().is_file() => Some((|| {
                    let path = self.relative(entry.path())?;
                    Ok((path, stamp(&entry.metadata()?)?))
                })()),
                Ok(_) => None,
                Err(error) => Some(Err(error.into())),
            })
    }
}

pub fn metadata(path: &Path) -> Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            Ok(None)
        }
        Err(error) => Err(error).with_context(|| format!("inspect {}", path.display())),
    }
}

pub fn link_like(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    meta.is_symlink()
}

fn stamp(meta: &fs::Metadata) -> Result<Stamp> {
    let time = meta.modified()?;
    let modified = match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_nanos().to_string(),
        Err(error) => format!("-{}", error.duration().as_nanos()),
    };
    Ok(Stamp {
        size: meta.len(),
        modified,
    })
}

fn safe_component(part: &str) -> bool {
    !part.is_empty()
        && !matches!(part, "." | "..")
        && !part.contains(['/', '\\', ':'])
        && !part.chars().any(char::is_control)
}

fn safe_id(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"_-".contains(&c))
}

fn remote_overlap(a: &str, b: &str) -> bool {
    a == b
        || a.strip_prefix(b).is_some_and(|tail| tail.starts_with('/'))
        || b.strip_prefix(a).is_some_and(|tail| tail.starts_with('/'))
}
