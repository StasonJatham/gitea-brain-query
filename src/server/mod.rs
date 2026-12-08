mod api;

use std::{
    fs,
    path::Path,
    sync::{Arc, mpsc},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use axum_server::{accept::NoDelayAcceptor, tls_rustls::RustlsConfig};
use tokio::{net::TcpListener, sync::oneshot};

use crate::{
    config::{Config, secret},
    index::{Builder, Snapshot, clean_staging, lock_index},
    source::Upstream,
};

use api::App;

#[derive(Default)]
struct Current {
    index: Option<Arc<Snapshot>>,
    upstream_revision: Option<String>,
    last_checked_at: Option<i64>,
    refresh_failed: bool,
    last_verified_at: Option<i64>,
    checkpoint_at: i64,
}

impl Current {
    fn stale(&self) -> bool {
        self.refresh_failed
            || self.index.as_ref().map(|index| &index.revision) != self.upstream_revision.as_ref()
            || self.index.is_none()
    }

    fn usable(&self, max_stale_seconds: i64) -> bool {
        self.index.is_some()
            && (!self.stale()
                || self.last_verified_at.is_some_and(|verified| {
                    max_stale_seconds > 0 && now().saturating_sub(verified) < max_stale_seconds
                }))
    }
}

#[tokio::main(worker_threads = 2)]
pub(super) async fn serve(path: &Path) -> Result<()> {
    let config = Config::load(path)?;
    let token = secret(&config.token_env)?;
    let identity = config.identity()?;
    let index_lock = lock_index(&config.index)?;
    let web = config.source.web_url()?;
    clean_staging(&config.index).context("purge abandoned staging files")?;
    let index = match Snapshot::open(&config.index, &identity, &config.sqlite, web.as_ref()) {
        Ok(index) => index.map(Arc::new),
        Err(error) => {
            eprintln!("cached index unavailable; will rebuild: {error:#}");
            None
        }
    };
    let last_verified_at = index.as_ref().map(|index| index.checkpoint_at);
    let current = Current {
        index,
        last_verified_at,
        checkpoint_at: last_verified_at.unwrap_or_default(),
        ..Current::default()
    };
    let app = Arc::new(App::new(&config, token, current, web));
    let tls = match &config.tls {
        Some(settings) => Some(
            RustlsConfig::from_pem_file(&settings.certificate, &settings.private_key)
                .await
                .context("load query service TLS certificate")?,
        ),
        None => None,
    };
    let listener = TcpListener::bind(config.bind)
        .await
        .context("bind query service")?;
    eprintln!("listening on {}", listener.local_addr()?);
    let refresh_app = Arc::clone(&app);
    let (stop, stop_signal) = mpsc::channel();
    let (finished, refresh_finished) = oneshot::channel();
    let refresher = thread::Builder::new()
        .name("index-refresh".into())
        .spawn(move || {
            let _index_lock = index_lock;
            let delay = Duration::from_secs(config.refresh_seconds);
            let mut upstream = None;
            loop {
                let result = (|| {
                    if upstream.is_none() {
                        upstream = Some(Upstream::new(&config)?);
                    }
                    refresh(
                        &refresh_app,
                        &config,
                        &identity,
                        upstream.as_ref().context("upstream unavailable")?,
                    )
                })();
                if let Err(error) = result {
                    eprintln!("index refresh failed: {error:#}");
                    if let Ok(mut current) = refresh_app.current.write() {
                        current.refresh_failed = true;
                        current.last_checked_at = Some(now());
                    }
                }
                if let Err(error) = maintain(&refresh_app, &config) {
                    eprintln!("index maintenance failed: {error:#}");
                }
                if !matches!(
                    stop_signal.recv_timeout(delay),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ) {
                    break;
                }
            }
            let _ = finished.send(());
        })
        .context("start index refresh worker")?;

    let router = api::router(app);
    let server = if let Some(tls) = tls {
        let handle = axum_server::Handle::new();
        let server = axum_server::from_tcp_rustls(listener.into_std()?, tls)?
            .map(|acceptor| acceptor.acceptor(NoDelayAcceptor::new()))
            .handle(handle.clone());
        let signal = tokio::spawn(async move {
            shutdown().await;
            let _ = stop.send(());
            handle.graceful_shutdown(Some(Duration::from_secs(3)));
        });
        let result = server.serve(router.into_make_service()).await;
        signal.abort();
        result
    } else {
        axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                shutdown().await;
                let _ = stop.send(());
            })
            .await
    };
    if tokio::time::timeout(Duration::from_secs(2), refresh_finished)
        .await
        .is_ok()
    {
        refresher
            .join()
            .map_err(|_| anyhow::anyhow!("index refresh worker failed"))?;
    } else {
        eprintln!("index refresh exceeded the shutdown grace period");
    }
    server?;
    Ok(())
}

async fn shutdown() {
    #[cfg(unix)]
    if let Ok(mut terminate) =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = terminate.recv() => {},
        }
        return;
    }
    let _ = tokio::signal::ctrl_c().await;
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn refresh(app: &App, config: &Config, identity: &str, upstream: &Upstream<'_>) -> Result<()> {
    let started = std::time::Instant::now();
    let revision = upstream
        .revision(config.source.branch())
        .context("check upstream branch revision")?;
    let updated = now();
    let checkpoint_interval = (config.max_stale_seconds / 4).clamp(1, 300) as i64;
    let checkpoint_due = {
        let mut current = app
            .current
            .write()
            .map_err(|_| anyhow::anyhow!("index state unavailable"))?;
        current.last_checked_at = Some(updated);
        current.upstream_revision = Some(revision.clone());
        current.refresh_failed = false;
        if current
            .index
            .as_ref()
            .is_some_and(|index| index.revision == revision)
        {
            current.last_verified_at = Some(updated);
            Some(updated.saturating_sub(current.checkpoint_at) >= checkpoint_interval)
        } else {
            None
        }
    };
    if let Some(due) = checkpoint_due {
        if due {
            match fs::File::open(&config.index)
                .and_then(|file| file.set_modified(SystemTime::now()))
            {
                Ok(()) => {
                    app.current
                        .write()
                        .map_err(|_| anyhow::anyhow!("index state unavailable"))?
                        .checkpoint_at = updated
                }
                Err(error) => eprintln!("could not record index verification checkpoint: {error}"),
            }
        }
        return Ok(());
    }
    let mut builder = Builder::new(&config.index).context("create staging index")?;
    let counts = upstream
        .read_archive(&revision, &config.include, |stream, has_prefix| {
            builder.populate(
                stream,
                has_prefix,
                &config.include,
                identity,
                &revision,
                now(),
            )
        })
        .context("index upstream snapshot")?;
    let index = builder.publish(&config.index, identity, &config.sqlite, app.web.as_ref())?;
    {
        let mut current = app
            .current
            .write()
            .map_err(|_| anyhow::anyhow!("index state unavailable"))?;
        current.checkpoint_at = index.checkpoint_at;
        current.last_verified_at = Some(now());
        current.index = Some(Arc::new(index));
    }
    eprintln!(
        "indexed {revision}: {} documents, {} memory records, {} systems in {:.3}s",
        counts.documents,
        counts.memories,
        counts.systems,
        started.elapsed().as_secs_f64()
    );
    Ok(())
}

fn maintain(app: &App, config: &Config) -> Result<()> {
    let (index, usable) = {
        let current = app
            .current
            .read()
            .map_err(|_| anyhow::anyhow!("index state unavailable"))?;
        (current.index.clone(), current.usable(app.max_stale_seconds))
    };
    let Some(index) = index else { return Ok(()) };
    index.evict_idle_results();
    if !usable {
        match fs::remove_file(&config.index) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("purge expired SQLite snapshot"),
        }
        let mut current = app
            .current
            .write()
            .map_err(|_| anyhow::anyhow!("index state unavailable"))?;
        current.index = None;
        current.last_verified_at = None;
        current.checkpoint_at = 0;
        eprintln!("purged expired index {}", index.revision);
    }
    Ok(())
}
