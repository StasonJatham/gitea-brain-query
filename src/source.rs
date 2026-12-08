use std::{
    io::{self, BufReader, Read},
    path::Path,
    process::{Child, ChildStdout, Command, Stdio},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use flate2::read::MultiGzDecoder;
use reqwest::{Url, blocking::Client, header};
use serde::Deserialize;

use crate::config::{Config, Include, Source, extend_url, secret, validated_url};

pub enum Upstream<'a> {
    Gitea {
        client: Client,
        repository: Url,
        archive_has_prefix: bool,
    },
    Git {
        dir: &'a Path,
    },
}

#[derive(Deserialize)]
struct Branch {
    commit: Commit,
}

#[derive(Deserialize)]
struct Commit {
    id: String,
}

impl<'a> Upstream<'a> {
    pub fn new(config: &'a Config) -> Result<Self> {
        match &config.source {
            Source::Git { git_dir, .. } => Ok(Self::Git { dir: git_dir }),
            Source::Gitea {
                url,
                owner,
                repo,
                token_env,
                archive_has_prefix,
                ..
            } => {
                let mut headers = header::HeaderMap::new();
                if let Some(name) = token_env {
                    let mut token =
                        header::HeaderValue::try_from(format!("token {}", secret(name)?))
                            .map_err(|_| anyhow::anyhow!("invalid Gitea authorization header"))?;
                    token.set_sensitive(true);
                    headers.insert(header::AUTHORIZATION, token);
                }
                let client = Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .no_proxy()
                    .timeout(Duration::from_secs(config.request_timeout_seconds))
                    .default_headers(headers)
                    .build()?;
                let repository =
                    extend_url(validated_url(url)?, ["api", "v1", "repos", owner, repo])?;
                Ok(Self::Gitea {
                    client,
                    repository,
                    archive_has_prefix: *archive_has_prefix,
                })
            }
        }
    }

    pub fn revision(&self, branch: &str) -> Result<String> {
        let revision = match self {
            Self::Gitea {
                client, repository, ..
            } => {
                let url = extend_url(
                    repository.clone(),
                    ["branches"].into_iter().chain(branch.split('/')),
                )?;
                let response = client.get(url).send()?.error_for_status()?;
                serde_json::from_reader::<_, Branch>(ByteLimit::new(response, 1024 * 1024))?
                    .commit
                    .id
            }
            Self::Git { dir } => {
                let output = git(dir)
                    .args([
                        "rev-parse",
                        "--verify",
                        &format!("refs/heads/{branch}^{{commit}}"),
                    ])
                    .stderr(Stdio::null())
                    .output()
                    .context("resolve branch from local Git repository")?;
                ensure!(
                    output.status.success(),
                    "Git could not resolve the configured branch"
                );
                String::from_utf8(output.stdout)?.trim().to_owned()
            }
        };
        ensure!(
            matches!(revision.len(), 40 | 64) && revision.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid upstream commit ID"
        );
        Ok(revision.to_ascii_lowercase())
    }

    pub fn read_archive<T>(
        &self,
        revision: &str,
        include: &Include,
        read: impl FnOnce(&mut dyn Read, bool) -> Result<T>,
    ) -> Result<T> {
        let limit = include.max_archive_bytes;
        match self {
            Self::Gitea {
                client,
                repository,
                archive_has_prefix,
            } => {
                let url = extend_url(
                    repository.clone(),
                    ["archive", &format!("{revision}.tar.gz")],
                )?;
                let response = client.get(url).send()?.error_for_status()?;
                let mut archive =
                    ByteLimit::new(MultiGzDecoder::new(ByteLimit::new(response, limit)), limit);
                read(&mut archive, *archive_has_prefix)
            }
            Self::Git { dir } => {
                let selected = git(dir)
                    .args(["ls-tree", "-z", "--name-only", revision, "--"])
                    .args(include.paths())
                    .stderr(Stdio::null())
                    .output()
                    .context("find configured Git paths")?;
                ensure!(
                    selected.status.success(),
                    "Git could not list the configured paths"
                );
                let selected = std::str::from_utf8(&selected.stdout)?;
                ensure!(
                    !selected.is_empty(),
                    "none of the configured paths exist at this revision"
                );
                let mut child = GitChild(
                    git(dir)
                        .args(["archive", "--format=tar", revision, "--"])
                        .args(selected.split_terminator('\0'))
                        .stdout(Stdio::piped())
                        .stderr(Stdio::null())
                        .spawn()
                        .context("start Git archive")?,
                );
                let stdout: ChildStdout = child
                    .0
                    .stdout
                    .take()
                    .context("missing Git archive output")?;
                let result = read(
                    &mut BufReader::with_capacity(64 * 1024, ByteLimit::new(stdout, limit)),
                    false,
                )?;
                ensure!(
                    child.0.wait()?.success(),
                    "Git could not archive the commit and configured paths"
                );
                Ok(result)
            }
        }
    }
}

fn git(dir: &Path) -> Command {
    let mut command = Command::new("git");
    let mut safe_directory = std::ffi::OsString::from("safe.directory=");
    safe_directory.push(dir);
    command
        .arg("-c")
        .arg(safe_directory)
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .args(["--literal-pathspecs", "--git-dir"])
        .arg(dir)
        .env_remove("GIT_NAMESPACE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .stdin(Stdio::null());
    command
}

struct GitChild(Child);

impl Drop for GitChild {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

struct ByteLimit<R> {
    inner: R,
    remaining: u64,
}

impl<R> ByteLimit<R> {
    fn new(inner: R, remaining: u64) -> Self {
        Self { inner, remaining }
    }
}

impl<R: Read> Read for ByteLimit<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.remaining == 0 {
            return if self.inner.read(&mut [0])? == 0 {
                Ok(0)
            } else {
                Err(io::Error::other("archive or response exceeds byte limit"))
            };
        }
        let length = self.remaining.min(buf.len() as u64) as usize;
        let count = self.inner.read(&mut buf[..length])?;
        self.remaining -= count as u64;
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_limit_accepts_exact_size_and_rejects_trailing_data() -> io::Result<()> {
        let mut buffer = Vec::new();
        ByteLimit::new(&b"abc"[..], 3).read_to_end(&mut buffer)?;
        assert_eq!(buffer, b"abc");
        let mut limited = ByteLimit::new(&b"abcd"[..], 3);
        assert!(limited.read(&mut []).is_ok());
        buffer.clear();
        let error = limited
            .read_to_end(&mut buffer)
            .expect_err("trailing data must fail");
        assert_eq!(error.kind(), io::ErrorKind::Other);
        assert_eq!(buffer, b"abc");
        Ok(())
    }
}
