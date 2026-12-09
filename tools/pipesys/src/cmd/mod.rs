#[cfg_attr(target_os = "linux", path = "link.rs")]
#[cfg_attr(not(target_os = "linux"), path = "non_linux_link.rs")]
mod link;

#[cfg(target_os = "linux")]
use std::os::fd::{FromRawFd, OwnedFd};

use self::link::Link;
use pipesys::server::Server as Serve;

use anyhow::Result;
#[cfg(target_os = "linux")]
use anyhow::{ensure, Context};
use clap::Parser;
use log::LevelFilter;

const DEFAULT_LEVEL_FILTER: LevelFilter = LevelFilter::Info;

/// A tool for sharing file descriptors over abstract Unix domain sockets.
#[derive(Debug, Parser)]
#[clap(about, long_about = None, version)]
pub(crate) struct Args {
    /// Set the logging level. One of [off|error|warn|info|debug|trace]. Defaults to warn. You can
    /// also leave this unset and use the RUST_LOG env variable. See
    /// https://github.com/rust-cli/env_logger/
    #[clap(long = "log-level")]
    pub(crate) log_level: Option<LevelFilter>,

    #[clap(subcommand)]
    pub(crate) subcommand: Subcommand,
}

#[derive(Debug, Parser)]
pub(crate) enum Subcommand {
    /// Serve file descriptors to clients.
    Serve(Serve),

    /// Link a directory file descriptor to the target path.
    Link(Link),

    #[cfg(target_os = "linux")]
    #[clap(hide = true)]
    LinkWorker(Link),
}

/// Entrypoint for the `pipesys` command line program.
pub(super) async fn run(args: Args) -> Result<()> {
    match args.subcommand {
        Subcommand::Serve(serve_args) => serve_args.serve().await,
        Subcommand::Link(link_args) => link_args.execute().await,
        #[cfg(target_os = "linux")]
        Subcommand::LinkWorker(link_args) => link_args.run_worker().await,
    }
}

/// use `level` if present, or else use `RUST_LOG` if present, or else use a default.
pub(super) fn init_logger(level: Option<LevelFilter>) {
    match (std::env::var(env_logger::DEFAULT_FILTER_ENV).ok(), level) {
        (Some(_), None) => {
            // RUST_LOG exists and level does not; use the environment variable.
            env_logger::Builder::from_default_env().init();
        }
        _ => {
            // use provided log level or default for this crate only.
            env_logger::Builder::new()
                .filter(
                    Some(env!("CARGO_CRATE_NAME")),
                    level.unwrap_or(DEFAULT_LEVEL_FILTER),
                )
                .init();
        }
    }
}

// Don't accept file descriptors 0, 1, or 2 since those correspond to the well-known stdin, stdout,
// and stderr which could confuse the calling process or its children.
#[cfg(target_os = "linux")]
const MIN_FD: i32 = 3;

/// Helper function to retrieve a file descriptor via an abstract socket.
#[cfg(target_os = "linux")]
fn fetch_fd(socket: &str) -> Result<OwnedFd> {
    let addr = uds::UnixSocketAddr::from_abstract(socket.as_bytes())
        .with_context(|| format!("failed to create socket {socket}"))?;
    let client = uds::UnixSeqpacketConn::connect_unix_addr(&addr)
        .with_context(|| format!("failed to connect to socket {socket}"))?;

    let mut fd_buf = [-1; 1];
    let (_, _, fds) = client
        .recv_fds(&mut [0u8; 1], &mut fd_buf)
        .with_context(|| format!("failed to receive file descriptor from socket {socket}"))?;

    ensure!(
        fds == 1,
        format!("received {fds} file descriptors, expected 1")
    );

    let fd = fd_buf
        .first()
        .filter(|fd| **fd >= MIN_FD)
        .with_context(|| format!("did not receive valid file descriptor from socket {socket}"))?;

    // SAFETY: The file descriptor received over UDS via SCM_RIGHTS is duplicated by the kernel
    // and thus we own it. See the SCM_RIGHTS section of https://man7.org/linux/man-pages/man7/unix.7.html
    Ok(unsafe { OwnedFd::from_raw_fd(*fd) })
}
