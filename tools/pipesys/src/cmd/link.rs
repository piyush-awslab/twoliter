use super::{fetch_fd, MIN_FD};
use anyhow::{bail, ensure, Context, Result};
use clap::Parser;
use futures::StreamExt;
use inotify::{Inotify, WatchMask};
use log::{info, warn};
use nix::unistd::setsid;
use std::io::ErrorKind;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use std::{env, process};
use tokio::fs;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::time::timeout;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
const READY: [u8; 4] = *b"LINK";

/// Retrieve a file descriptor from an abstract socket, and set up a
/// symlink to it that provides access to subsequent processes until
/// the symlink is removed.
#[derive(Debug, Parser)]
pub(crate) struct Link {
    /// Fetch the file descriptor for a path from this abstract socket.
    #[clap(long = "fd-socket")]
    fd_socket: String,

    /// Create this target path as a symlink to the file descriptor.
    #[clap(long = "target")]
    target: PathBuf,
}

impl Link {
    pub(crate) async fn execute(&self) -> Result<()> {
        let target = env::current_dir()
            .context("failed to read current directory")?
            .join(&self.target);
        match fs::symlink_metadata(&target).await {
            Ok(metadata) if metadata.is_symlink() => {
                fs::remove_file(&target).await.with_context(|| {
                    format!("failed to clean up symlink for {}", target.display())
                })?;
            }
            Ok(_) => bail!("found existing file or directory at {}", target.display()),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("failed to inspect target {}", target.display()));
            }
        }

        let parent = parent_dir(&target)?;
        let log_path = parent.join("pipesys-link.log");
        let log_file = fs::File::create(&log_path)
            .await
            .with_context(|| format!("failed to create log {}", log_path.display()))?
            .into_std()
            .await;
        let executable = env::current_exe().context("failed to locate pipesys executable")?;
        let child = Command::new(executable)
            .arg("link-worker")
            .arg("--fd-socket")
            .arg(&self.fd_socket)
            .arg("--target")
            .arg(&target)
            .current_dir(parent)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(log_file)
            .spawn()
            .context("failed to start link worker")?;

        PendingChild(Some(child))
            .wait_ready(&target, STARTUP_TIMEOUT)
            .await
            .with_context(|| {
                format!(
                    "link worker failed for {}; see {}",
                    target.display(),
                    log_path.display()
                )
            })
    }

    pub(crate) async fn run_worker(&self) -> Result<()> {
        setsid().context("failed to create link worker session")?;
        let socket = self.fd_socket.clone();
        let dir_fd = tokio::task::spawn_blocking(move || fetch_fd(&socket))
            .await
            .context("failed to join file descriptor request")??;
        let inotify = inotify_init(&self.target)?;
        let fd = dir_fd.as_raw_fd();
        let source = PathBuf::from(format!("/proc/{}/fd/{fd}", process::id()));
        fs::symlink(&source, &self.target).await.with_context(|| {
            format!(
                "failed to symlink {} to {}",
                source.display(),
                self.target.display()
            )
        })?;
        info!(
            "symlinked {} to {}",
            self.target.display(),
            source.display()
        );

        let result = async {
            ensure!(
                owns_link(&self.target, &source).await?,
                "link was replaced before readiness"
            );
            let mut stdout = tokio::io::stdout();
            stdout.write_all(&READY).await?;
            stdout.write_all(&fd.to_be_bytes()).await?;
            stdout.flush().await.context("failed to report readiness")?;
            wait_for_replacement(inotify, &self.target, &source).await
        }
        .await;
        drop(dir_fd);
        result
    }
}

#[derive(Debug)]
struct PendingChild(Option<Child>);

impl PendingChild {
    async fn wait_ready(mut self, target: &Path, deadline: Duration) -> Result<()> {
        let result = timeout(deadline, self.accept_readiness(target))
            .await
            .context("timed out waiting for link worker readiness")
            .and_then(|result| result);
        if let Err(error) = result {
            if let Some(child) = &mut self.0 {
                child
                    .start_kill()
                    .context("failed to terminate pending link worker")?;
                let status = child
                    .wait()
                    .await
                    .context("failed to reap pending link worker")?;
                return Err(error.context(format!("link worker exited with {status}")));
            }
            return Err(error);
        }
        self.0.take();
        Ok(())
    }

    async fn accept_readiness(&mut self, target: &Path) -> Result<()> {
        let child = self.0.as_mut().context("missing pending link worker")?;
        let pid = child.id().context("missing link worker PID")?;
        let mut stdout = child.stdout.take().context("missing readiness stream")?;
        let mut response = [0; 8];
        tokio::select! {
            biased;
            status = child.wait() => {
                bail!("link worker exited before readiness with {}", status?);
            }
            result = stdout.read_exact(&mut response) => {
                result.context("failed to read link worker readiness")?;
            }
        }
        let [l, i, n, k, a, b, c, d] = response;
        ensure!([l, i, n, k] == READY, "invalid link worker readiness");
        let fd = i32::from_be_bytes([a, b, c, d]);
        ensure!(fd >= MIN_FD, "invalid link worker descriptor {fd}");
        let source = PathBuf::from(format!("/proc/{pid}/fd/{fd}"));
        ensure!(
            owns_link(target, &source).await?,
            "link does not belong to worker {pid}"
        );
        if let Some(status) = child.try_wait().context("failed to check link worker")? {
            bail!("link worker exited before readiness with {status}");
        }
        Ok(())
    }
}

impl Drop for PendingChild {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            // Cancellation cannot await reaping. Tokio retains the terminated child for reaping.
            if let Err(error) = child.start_kill() {
                warn!("failed to terminate pending link worker: {error}");
            }
        }
    }
}

fn parent_dir(path: &Path) -> Result<&Path> {
    path.parent()
        .with_context(|| format!("failed to find parent directory for {}", path.display()))
}

async fn owns_link(target: &Path, source: &Path) -> Result<bool> {
    match fs::read_link(target).await {
        Ok(current) => Ok(current == source),
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::InvalidInput) => {
            Ok(false)
        }
        Err(error) => {
            Err(error).with_context(|| format!("failed to read link {}", target.display()))
        }
    }
}

fn inotify_init(path: &Path) -> Result<Inotify> {
    let parent = parent_dir(path)?;
    let inotify = Inotify::init().context("failed to initialize inotify")?;
    inotify
        .watches()
        .add(
            parent,
            WatchMask::DELETE | WatchMask::MOVED_FROM | WatchMask::MOVED_TO | WatchMask::CREATE,
        )
        .with_context(|| format!("failed to add watch for {}", parent.display()))?;
    Ok(inotify)
}

async fn wait_for_replacement(watcher: Inotify, target: &Path, source: &Path) -> Result<()> {
    if !owns_link(target, source).await? {
        return Ok(());
    }
    let file_name = target
        .file_name()
        .with_context(|| format!("failed to find file name for {}", target.display()))?;
    let mut buf = [0; 1024];
    let mut events = watcher
        .into_event_stream(&mut buf)
        .context("failed to get event stream")?;
    while let Some(event) = events.next().await {
        let event = event.context("failed to read event")?;
        if event.name.as_deref() == Some(file_name) && !owns_link(target, source).await? {
            return Ok(());
        }
    }
    bail!("failed to observe replacement of {}", target.display())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::sleep;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelling_startup_terminates_and_reaps_the_pending_child() {
        let child = Command::new("sleep")
            .arg("60")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id().unwrap();
        let target = tempfile::tempdir().unwrap().path().join("target");
        let result = timeout(
            Duration::from_millis(100),
            PendingChild(Some(child)).wait_ready(&target, STARTUP_TIMEOUT),
        )
        .await;
        assert!(result.is_err());
        timeout(Duration::from_secs(5), async {
            while fs::try_exists(format!("/proc/{pid}")).await.unwrap() {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("cancelled startup left its child behind");
    }
}
