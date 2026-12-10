use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use project_ssh::config::Connection;
use serde::{Deserialize, Serialize};
use std::{io::Cursor, path::PathBuf};

#[derive(Clone, Serialize, Deserialize)]
pub struct Profile {
    #[serde(default)]
    pub id: String,
    pub connection_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(flatten)]
    pub mapping: Mapping,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Mapping {
    pub name: String,
    pub local_root: PathBuf,
    pub remote_root: String,
    #[serde(default)]
    pub exclude: Vec<String>,
    pub bulk_limit: usize,
    #[serde(default)]
    pub auto_start: bool,
    #[serde(default)]
    pub sync_deletes: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct SharedConnection {
    #[serde(default)]
    pub id: String,
    pub name: String,
    pub ssh: Connection,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Settings {
    pub projects: Vec<Profile>,
    pub connections: Vec<SharedConnection>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacySettings {
    projects: Vec<LegacyProfile>,
}

#[derive(Deserialize)]
struct LegacyProfile {
    id: String,
    host: String,
    user: Option<String>,
    port: Option<u16>,
    identity_file: Option<PathBuf>,
    ssh_config: Option<PathBuf>,
    #[serde(flatten)]
    mapping: Mapping,
}

impl Settings {
    pub fn load(text: &str) -> Result<(Self, bool)> {
        if let Ok(mut settings) = toml::from_str::<Self>(text) {
            for project in &mut settings.projects {
                if project
                    .icon
                    .as_deref()
                    .is_some_and(|icon| validate_icon(icon).is_err())
                {
                    project.icon = None;
                }
            }
            return Ok((settings, false));
        }
        let legacy: LegacySettings = toml::from_str(text).context("parse settings.toml")?;
        let mut settings = Self::default();
        for old in legacy.projects {
            let ssh = Connection {
                host: old.host,
                user: old.user,
                port: old.port,
                identity_file: old.identity_file,
                ssh_config: old.ssh_config,
            };
            let connection_id =
                if let Some(connection) = settings.connections.iter().find(|c| c.ssh == ssh) {
                    connection.id.clone()
                } else {
                    let id = new_id();
                    let target = format!(
                        "{}{}{}",
                        ssh.user
                            .as_ref()
                            .map(|u| format!("{u}@"))
                            .unwrap_or_default(),
                        ssh.host,
                        ssh.port.map(|p| format!(":{p}")).unwrap_or_default()
                    );
                    let mut name: String = target.chars().take(60).collect();
                    if name.is_empty() {
                        name = "SSH".into();
                    }
                    let base = name.clone();
                    let mut suffix = 2;
                    while settings
                        .connections
                        .iter()
                        .any(|c| c.name.eq_ignore_ascii_case(&name))
                    {
                        name = format!("{base} ({suffix})");
                        suffix += 1;
                    }
                    settings.connections.push(SharedConnection {
                        id: id.clone(),
                        name,
                        ssh,
                    });
                    id
                };
            settings.projects.push(Profile {
                id: old.id,
                connection_id,
                icon: None,
                mapping: old.mapping,
            });
        }
        Ok((settings, true))
    }

    pub fn connection(&self, id: &str) -> Result<&SharedConnection> {
        self.connections
            .iter()
            .find(|connection| connection.id == id)
            .context("select a saved SSH connection")
    }

    pub fn project_connection(&self, id: &str) -> Result<Option<&Connection>> {
        if id.is_empty() {
            Ok(None)
        } else {
            Ok(Some(&self.connection(id)?.ssh))
        }
    }
}

pub fn new_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

pub fn validate_icon(icon: &str) -> Result<()> {
    let encoded = icon
        .strip_prefix("data:image/png;base64,")
        .context("无效的项目图标")?;
    ensure!(encoded.len() <= 16 * 1024, "项目图标过大");
    let bytes = STANDARD.decode(encoded).context("无效的项目图标")?;
    let decoder =
        png::Decoder::new_with_limits(Cursor::new(bytes), png::Limits { bytes: 64 * 1024 });
    let mut reader = decoder.read_info().context("无效的项目图标")?;
    let info = reader.info();
    ensure!(
        info.width == 48 && info.height == 48 && info.animation_control.is_none(),
        "无效的项目图标尺寸或格式"
    );
    let mut buffer = vec![0; reader.output_buffer_size().context("无效的项目图标尺寸")?];
    reader.next_frame(&mut buffer).context("无效的项目图标")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_preconfigured_projects_without_ssh() -> Result<()> {
        let (settings, migrated) = Settings::load(
            r#"
connections = []
[[projects]]
id = "sample"
connection_id = ""
name = "Sample"
local_root = 'C:\workspace\sample'
remote_root = "/test/sample"
bulk_limit = 100
"#,
        )?;
        assert!(!migrated);
        assert!(settings.connections.is_empty());
        assert_eq!(settings.projects.len(), 1);
        assert!(settings.projects.iter().all(|p| p.connection_id.is_empty()
            && !p.mapping.auto_start
            && !p.mapping.sync_deletes
            && p.icon.is_none()));
        Ok(())
    }
}
