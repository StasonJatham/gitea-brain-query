use std::{
    env, fs,
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use reqwest::Url;
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub bind: SocketAddr,
    pub tls: Option<Tls>,
    pub token_env: String,
    pub index: PathBuf,
    pub refresh_seconds: u64,
    pub max_stale_seconds: u64,
    pub request_timeout_seconds: u64,
    pub query_timeout_ms: u64,
    pub max_queries: usize,
    pub sqlite: Sqlite,
    pub source: Source,
    pub include: Include,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tls {
    pub certificate: PathBuf,
    pub private_key: PathBuf,
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Sqlite {
    pub search_readers: usize,
    pub search_cache_entries: usize,
    pub hot_cache_seconds: u64,
    pub cache_kib: u64,
    pub mmap_mib: u64,
    pub rank_cache_mib: usize,
}

impl Default for Sqlite {
    fn default() -> Self {
        Self {
            search_readers: 2,
            search_cache_entries: 128,
            hot_cache_seconds: 300,
            cache_kib: 512,
            mmap_mib: 0,
            rank_cache_mib: 4,
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Source {
    Gitea {
        url: String,
        owner: String,
        repo: String,
        branch: String,
        token_env: Option<String>,
        #[serde(default = "yes")]
        archive_has_prefix: bool,
    },
    Git {
        git_dir: PathBuf,
        branch: String,
        web_url: Option<String>,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Include {
    pub documents: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub document_metadata: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub memory: Vec<String>,
    pub systems: Option<String>,
    pub access: Option<String>,
    pub max_file_bytes: usize,
    pub max_document_metadata_bytes: usize,
    pub max_archive_bytes: u64,
    pub max_entries: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            bind: (Ipv4Addr::LOCALHOST, 8080).into(),
            tls: None,
            token_env: "BRAIN_QUERY_TOKEN".into(),
            index: "data/index.sqlite3".into(),
            refresh_seconds: 30,
            max_stale_seconds: 86400,
            request_timeout_seconds: 60,
            query_timeout_ms: 250,
            max_queries: 32,
            sqlite: Sqlite::default(),
            source: Source::Git {
                git_dir: PathBuf::new(),
                branch: "main".into(),
                web_url: None,
            },
            include: Include::default(),
        }
    }
}

impl Default for Include {
    fn default() -> Self {
        Self {
            documents: vec!["README.md".into(), "docs".into()],
            document_metadata: None,
            memory: Vec::new(),
            systems: None,
            access: None,
            max_file_bytes: 256 * 1024,
            max_document_metadata_bytes: 2 * 1024 * 1024,
            max_archive_bytes: 512 * 1024 * 1024,
            max_entries: 50_000,
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let config: Self = toml::from_str(
            &fs::read_to_string(path).context("read TOML configuration")?,
        )
        .map_err(|error| anyhow::anyhow!("invalid TOML configuration: {}", error.message()))?;
        ensure!(
            config.bind.ip().is_loopback() || config.tls.is_some(),
            "non-loopback bindings require TLS"
        );
        ensure!(
            (1..=86400).contains(&config.refresh_seconds),
            "invalid refresh_seconds"
        );
        ensure!(
            config.max_stale_seconds <= 30 * 86400,
            "invalid max_stale_seconds"
        );
        ensure!(
            (1..=600).contains(&config.request_timeout_seconds),
            "invalid request_timeout_seconds"
        );
        ensure!(
            (1..=900).contains(&config.query_timeout_ms),
            "invalid query_timeout_ms"
        );
        ensure!(
            (1..=1024).contains(&config.max_queries),
            "invalid max_queries"
        );
        ensure!(
            config.index.file_name().is_some(),
            "index must be a file path"
        );
        ensure!(
            (1..=16).contains(&config.sqlite.search_readers),
            "invalid sqlite.search_readers"
        );
        ensure!(
            config.sqlite.search_cache_entries <= 1024,
            "invalid sqlite.search_cache_entries"
        );
        ensure!(
            (1..=86400).contains(&config.sqlite.hot_cache_seconds),
            "invalid sqlite.hot_cache_seconds"
        );
        ensure!(
            (128..=65536).contains(&config.sqlite.cache_kib),
            "invalid sqlite.cache_kib"
        );
        ensure!(config.sqlite.mmap_mib <= 1024, "invalid sqlite.mmap_mib");
        ensure!(
            config.sqlite.rank_cache_mib <= 32,
            "invalid sqlite.rank_cache_mib"
        );
        config.source.validate()?;
        config.include.validate()?;
        Ok(config)
    }

    pub fn identity(&self) -> Result<String> {
        Ok(serde_json::to_string(&(3, &self.source, &self.include))?)
    }
}

impl Source {
    pub fn branch(&self) -> &str {
        match self {
            Self::Git { branch, .. } | Self::Gitea { branch, .. } => branch,
        }
    }

    fn validate(&self) -> Result<()> {
        let branch = self.branch();
        ensure!(
            !branch.is_empty()
                && branch.len() <= 255
                && !branch.starts_with('-')
                && !branch.contains("..")
                && branch
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"/_-.".contains(&byte))
                && branch.split('/').all(|part| !part.is_empty()
                    && !part.starts_with('.')
                    && !part.ends_with(".lock")
                    && !part.ends_with('.')),
            "invalid branch name"
        );
        match self {
            Self::Git {
                git_dir, web_url, ..
            } => {
                ensure!(git_dir.is_absolute(), "git_dir must be an absolute path");
                if let Some(url) = web_url {
                    validated_url(url)?;
                }
            }
            Self::Gitea {
                url, owner, repo, ..
            } => {
                validated_url(url)?;
                for component in [owner, repo] {
                    ensure!(
                        !matches!(component.as_str(), "" | "." | "..")
                            && component
                                .bytes()
                                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte)),
                        "invalid Gitea owner or repository"
                    );
                }
            }
        }
        Ok(())
    }

    pub fn web_url(&self) -> Result<Option<Url>> {
        match self {
            Self::Git { web_url, .. } => web_url.as_deref().map(validated_url).transpose(),
            Self::Gitea {
                url, owner, repo, ..
            } => Ok(Some(extend_url(
                validated_url(url)?,
                [owner.as_str(), repo.as_str()],
            )?)),
        }
    }
}

impl Include {
    pub fn paths(&self) -> impl Iterator<Item = &str> {
        self.documents
            .iter()
            .chain(&self.document_metadata)
            .chain(&self.memory)
            .chain(&self.systems)
            .chain(&self.access)
            .map(String::as_str)
    }

    fn validate(&self) -> Result<()> {
        ensure!(self.paths().next().is_some(), "include at least one path");
        for path in self.paths() {
            ensure!(
                safe_path(path),
                "include paths must be relative Git paths with no dot components"
            );
        }
        ensure!(
            self.systems.is_some() || self.access.is_none(),
            "include.systems is required with include.access"
        );
        ensure!(
            (1..=4 * 1024 * 1024).contains(&self.max_file_bytes),
            "invalid max_file_bytes"
        );
        ensure!(
            (1..=16 * 1024 * 1024).contains(&self.max_document_metadata_bytes),
            "invalid max_document_metadata_bytes"
        );
        ensure!(
            self.max_archive_bytes >= self.max_file_bytes as u64
                && self.max_archive_bytes <= 8 * 1024 * 1024 * 1024,
            "invalid max_archive_bytes"
        );
        ensure!(
            (1..=500_000).contains(&self.max_entries),
            "invalid max_entries"
        );
        Ok(())
    }
}

fn yes() -> bool {
    true
}

pub fn safe_path(path: &str) -> bool {
    path.len() <= 1024
        && !path.contains('\\')
        && !path.chars().any(char::is_control)
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

pub fn includes(root: &str, path: &str) -> bool {
    root == path
        || path
            .strip_prefix(root)
            .is_some_and(|suffix| suffix.starts_with('/'))
}

pub fn secret(name: &str) -> Result<String> {
    let value = env::var(name).with_context(|| format!("set the {name} environment variable"))?;
    ensure!(
        !value.is_empty()
            && value.len() <= 1024
            && value.bytes().all(|byte| byte.is_ascii_graphic()),
        "invalid token in {name}"
    );
    Ok(value)
}

pub fn validated_url(value: &str) -> Result<Url> {
    let url = Url::parse(value).context("invalid upstream URL")?;
    let loopback = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    ensure!(
        (url.scheme() == "https" || (url.scheme() == "http" && loopback))
            && url.has_host()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "upstream URL requires HTTPS (or loopback HTTP) and cannot contain credentials, query, or fragment"
    );
    Ok(url)
}

pub fn extend_url<'a>(mut url: Url, segments: impl IntoIterator<Item = &'a str>) -> Result<Url> {
    url.path_segments_mut()
        .map_err(|()| anyhow::anyhow!("invalid upstream URL path"))?
        .pop_if_empty()
        .extend(segments);
    Ok(url)
}
