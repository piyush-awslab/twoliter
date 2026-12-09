#![cfg(target_os = "linux")]

use nix::errno::Errno;
use nix::sys::signal::{kill, Signal};
use nix::unistd::{getsid, Pid};
use pipesys::server::Server;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tempfile::TempDir;
use tokio::fs;
use tokio::io::unix::AsyncFd;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use uds::tokio::{UnixSeqpacketConn, UnixSeqpacketListener};
use uds::UnixSocketAddr;

const BINARY: &str = env!("CARGO_BIN_EXE_pipesys");
const WAIT: Duration = Duration::from_secs(5);
static SOCKET_ID: AtomicUsize = AtomicUsize::new(0);

struct Fixture {
    root: TempDir,
    socket: String,
    server: Option<JoinHandle<()>>,
}

impl Fixture {
    async fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("source")).await.unwrap();
        fs::write(root.path().join("source/content"), b"shared contents")
            .await
            .unwrap();
        Self {
            root,
            socket: format!(
                "pipesys-test-{}-{}",
                std::process::id(),
                SOCKET_ID.fetch_add(1, Ordering::Relaxed)
            ),
            server: None,
        }
    }

    fn target(&self) -> PathBuf {
        self.root.path().join("target")
    }

    fn address(&self) -> UnixSocketAddr {
        UnixSocketAddr::from_abstract(self.socket.as_bytes()).unwrap()
    }

    async fn serve(&mut self, uid: u32) {
        let server = Server::for_path(&self.socket, uid, self.root.path().join("source"));
        self.server = Some(tokio::spawn(async move { server.serve().await.unwrap() }));
        timeout(WAIT, async {
            loop {
                if UnixSeqpacketConn::connect_addr(&self.address()).is_ok() {
                    return;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }

    fn command(&self, subcommand: &str, target: &Path) -> Command {
        let mut command = Command::new(BINARY);
        command
            .arg(subcommand)
            .arg("--fd-socket")
            .arg(&self.socket)
            .arg("--target")
            .arg(target)
            .current_dir(self.root.path())
            .env("TOKIO_WORKER_THREADS", "2")
            .kill_on_drop(true)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    async fn stalled(&self) -> (Child, UnixSeqpacketConn, Worker) {
        let mut listener = UnixSeqpacketListener::bind_addr(&self.address()).unwrap();
        let child = self.command("link", &self.target()).spawn().unwrap();
        let (conn, _) = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
        let pid = conn
            .initial_peer_credentials()
            .unwrap()
            .pid()
            .unwrap()
            .get();
        (child, conn, Worker::new(pid).await)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(server) = &self.server {
            server.abort();
        }
    }
}

struct Worker {
    pid: Pid,
    exit: AsyncFd<OwnedFd>,
    started: String,
}

impl Worker {
    async fn new(pid: u32) -> Self {
        let fd = unsafe { nix::libc::syscall(nix::libc::SYS_pidfd_open, pid, 0) };
        assert!(fd >= 0, "pidfd_open: {}", std::io::Error::last_os_error());
        let fd = i32::try_from(fd).unwrap();
        // SAFETY: pidfd_open returned a new descriptor owned by this test.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        // SAFETY: AsyncFd owns this descriptor, which cannot be closed or replaced through a borrow.
        let exit = unsafe { AsyncFd::register(fd) }.unwrap();
        let stat = fs::read_to_string(format!("/proc/{pid}/stat"))
            .await
            .unwrap();
        let (_, started) = process_state(&stat);
        Self {
            pid: Pid::from_raw(i32::try_from(pid).unwrap()),
            exit,
            started: started.to_owned(),
        }
    }

    async fn for_link(target: &Path) -> Self {
        let source = fs::read_link(target).await.unwrap();
        let pid = source
            .strip_prefix("/proc")
            .unwrap()
            .components()
            .next()
            .unwrap()
            .as_os_str()
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        Self::new(pid).await
    }

    async fn exited(&self) {
        timeout(WAIT, self.exit.readable())
            .await
            .expect("worker remained alive")
            .unwrap()
            .retain_ready();
    }

    async fn reaped(&self) {
        assert!(
            !fs::try_exists(format!("/proc/{}", self.pid)).await.unwrap(),
            "foreground did not reap pending worker {}",
            self.pid
        );
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{}/stat", self.pid)) {
            let (state, started) = process_state(&stat);
            if state != "Z" && started == self.started {
                match kill(self.pid, Signal::SIGKILL) {
                    Ok(()) | Err(Errno::ESRCH) => {}
                    Err(error) => eprintln!("failed to stop test worker {}: {error}", self.pid),
                }
            }
        }
    }
}

fn process_state(stat: &str) -> (&str, &str) {
    let fields: Vec<_> = stat
        .rsplit_once(')')
        .unwrap()
        .1
        .split_whitespace()
        .collect();
    (fields[0], fields[19])
}

async fn uid() -> u32 {
    fs::metadata("/proc/self").await.unwrap().uid()
}

async fn output(command: &mut Command) -> Output {
    timeout(WAIT, command.output()).await.unwrap().unwrap()
}

fn succeeded(output: &Output) {
    assert!(output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn link_survives_foreground_and_closes_captured_stdout() {
    let mut fixture = Fixture::new().await;
    fixture.serve(uid().await).await;
    let mut foreground = fixture.command("link", &fixture.target()).spawn().unwrap();
    let mut stdout = foreground.stdout.take().unwrap();
    assert!(timeout(WAIT, foreground.wait())
        .await
        .unwrap()
        .unwrap()
        .success());
    let worker = Worker::for_link(&fixture.target()).await;
    assert_eq!(getsid(Some(worker.pid)).unwrap(), worker.pid);
    let mut captured = Vec::new();
    timeout(WAIT, stdout.read_to_end(&mut captured))
        .await
        .unwrap()
        .unwrap();
    assert!(captured.is_empty());
    let read = output(Command::new("cat").arg(fixture.target().join("content"))).await;
    assert!(read.status.success());
    assert_eq!(read.stdout, b"shared contents");
    fs::remove_file(fixture.target()).await.unwrap();
    worker.exited().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nested_relative_paths_and_spaces_replace_dangling_links() {
    let mut fixture = Fixture::new().await;
    fixture.serve(uid().await).await;
    let relative = Path::new("nested directory/target with spaces");
    fs::create_dir(fixture.root.path().join("nested directory"))
        .await
        .unwrap();
    let target = fixture.root.path().join(relative);
    fs::symlink("missing old source", &target).await.unwrap();
    succeeded(&output(&mut fixture.command("link", relative)).await);
    let worker = Worker::for_link(&target).await;
    assert_eq!(
        fs::read(target.join("content")).await.unwrap(),
        b"shared contents"
    );
    fs::remove_file(target).await.unwrap();
    worker.exited().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replacing_a_link_stops_its_old_worker_and_preserves_the_replacement() {
    let mut fixture = Fixture::new().await;
    fixture.serve(uid().await).await;
    succeeded(&output(&mut fixture.command("link", &fixture.target())).await);
    let first = Worker::for_link(&fixture.target()).await;
    succeeded(&output(&mut fixture.command("link", &fixture.target())).await);
    let second = Worker::for_link(&fixture.target()).await;
    assert_ne!(first.pid, second.pid);
    first.exited().await;
    assert_eq!(
        fs::read(fixture.target().join("content")).await.unwrap(),
        b"shared contents"
    );
    let replacement = fixture.root.path().join("replacement");
    fs::symlink(fixture.root.path().join("source"), &replacement)
        .await
        .unwrap();
    fs::rename(&replacement, fixture.target()).await.unwrap();
    second.exited().await;
    assert_eq!(
        fs::read_link(fixture.target()).await.unwrap(),
        fixture.root.path().join("source")
    );
    assert_eq!(
        fs::read(fixture.target().join("content")).await.unwrap(),
        b"shared contents"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_errors_fail_without_replacing_files_or_directories() {
    let mut fixture = Fixture::new().await;
    let missing = output(&mut fixture.command("link", &fixture.target())).await;
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("pipesys-link.log"));
    assert!(!fs::try_exists(fixture.target()).await.unwrap());
    fixture.serve(uid().await.wrapping_add(1)).await;
    let denied = output(&mut fixture.command("link", &fixture.target())).await;
    assert!(!denied.status.success());
    assert!(!fs::try_exists(fixture.target()).await.unwrap());
    fs::write(fixture.target(), b"keep file").await.unwrap();
    assert!(!output(&mut fixture.command("link", &fixture.target()))
        .await
        .status
        .success());
    assert_eq!(fs::read(fixture.target()).await.unwrap(), b"keep file");
    fs::remove_file(fixture.target()).await.unwrap();
    fs::create_dir(fixture.target()).await.unwrap();
    assert!(!output(&mut fixture.command("link", &fixture.target()))
        .await
        .status
        .success());
    assert!(fs::metadata(fixture.target()).await.unwrap().is_dir());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worker_death_before_readiness_is_reaped() {
    let fixture = Fixture::new().await;
    let (foreground, _conn, worker) = fixture.stalled().await;
    kill(worker.pid, Signal::SIGKILL).unwrap();
    let result = timeout(WAIT, foreground.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("signal: 9"));
    worker.reaped().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stalled_startup_hits_the_deadline_and_is_reaped() {
    let fixture = Fixture::new().await;
    let (foreground, _conn, worker) = fixture.stalled().await;
    let result = timeout(Duration::from_secs(40), foreground.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("timed out"));
    worker.reaped().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn malformed_readiness_and_wrong_link_ownership_kill_and_reap_the_worker() {
    for response in [*b"notready", *b"LINK\0\0\0\x02", *b"LINK\0\0\0\x03"] {
        let fixture = Fixture::new().await;
        let (foreground, _conn, worker) = fixture.stalled().await;
        fs::symlink(fixture.root.path().join("source"), fixture.target())
            .await
            .unwrap();
        fs::write(format!("/proc/{}/fd/1", worker.pid), response)
            .await
            .unwrap();
        let result = timeout(WAIT, foreground.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("pipesys-link.log"));
        worker.reaped().await;
        assert_eq!(
            fs::read(fixture.target().join("content")).await.unwrap(),
            b"shared contents"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ready_worker_that_already_exited_is_rejected() {
    let fixture = Fixture::new().await;
    let (foreground, mut conn, worker) = fixture.stalled().await;
    let parent = Pid::from_raw(i32::try_from(foreground.id().unwrap()).unwrap());
    kill(parent, Signal::SIGSTOP).unwrap();
    timeout(WAIT, async {
        loop {
            let stat = fs::read_to_string(format!("/proc/{parent}/stat"))
                .await
                .unwrap();
            if process_state(&stat).0 == "T" {
                return;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let source = fs::File::open(fixture.root.path().join("source"))
        .await
        .unwrap();
    conn.send_fds(b"fds", &[source.as_raw_fd()]).await.unwrap();
    let pipe = format!("/proc/{}/fd/1", worker.pid);
    let mut readiness = fs::File::open(&pipe).await.unwrap();
    let mut response = [0; 8];
    timeout(WAIT, readiness.read_exact(&mut response))
        .await
        .unwrap()
        .unwrap();
    drop(readiness);
    assert_eq!(&response[..4], b"LINK");
    fs::write(pipe, response).await.unwrap();
    kill(worker.pid, Signal::SIGKILL).unwrap();
    worker.exited().await;
    kill(parent, Signal::SIGCONT).unwrap();
    let result = timeout(WAIT, foreground.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(!result.status.success());
    worker.reaped().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn readiness_write_failure_leaves_a_dangling_link_that_can_be_retried() {
    let mut fixture = Fixture::new().await;
    fixture.serve(uid().await).await;
    let mut child = fixture
        .command("link-worker", &fixture.target())
        .spawn()
        .unwrap();
    let pid = child.id().unwrap();
    drop(child.stdout.take());
    let result = timeout(WAIT, child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("Broken pipe"));
    let source = fs::read_link(fixture.target()).await.unwrap();
    assert!(source.starts_with(format!("/proc/{pid}/fd")));
    assert!(!fs::try_exists(&source).await.unwrap());
    assert!(!fs::try_exists(format!("/proc/{pid}")).await.unwrap());
    assert!(!fs::try_exists(fixture.target()).await.unwrap());
    succeeded(&output(&mut fixture.command("link", &fixture.target())).await);
    let worker = Worker::for_link(&fixture.target()).await;
    assert_eq!(
        fs::read(fixture.target().join("content")).await.unwrap(),
        b"shared contents"
    );
    fs::remove_file(fixture.target()).await.unwrap();
    worker.exited().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires strace with syscall injection and ptrace permission"]
async fn startup_failure_preserves_a_replacement_at_the_cleanup_syscall() {
    let fixture = Fixture::new().await;
    let mut listener = UnixSeqpacketListener::bind_addr(&fixture.address()).unwrap();
    let trace = fixture.root.path().join("trace.log");
    let mut child = Command::new("strace")
        .args(["-f", "-o"])
        .arg(&trace)
        .args(["-e", "trace=readlink,unlink,unlinkat,write,exit_group"])
        .args(["-e", "inject=unlink:delay_enter=1s"])
        .args(["-e", "inject=unlinkat:delay_enter=1s"])
        .args(["-e", "inject=exit_group:delay_enter=1s"])
        .arg(BINARY)
        .args(["link-worker", "--fd-socket"])
        .arg(&fixture.socket)
        .arg("--target")
        .arg(fixture.target())
        .env("TOKIO_WORKER_THREADS", "2")
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    let (mut conn, _) = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
    let pid = conn
        .initial_peer_credentials()
        .unwrap()
        .pid()
        .unwrap()
        .get();
    let worker = Worker::new(pid).await;
    let source = fixture.root.path().join("source");
    let descriptor = fs::File::open(&source).await.unwrap();
    conn.send_fds(b"fds", &[descriptor.as_raw_fd()])
        .await
        .unwrap();
    timeout(WAIT, async {
        loop {
            let calls = fs::read_to_string(&trace).await.unwrap();
            if ["unlink(", "unlinkat(", "exit_group("]
                .iter()
                .any(|call| calls.contains(call))
            {
                assert!(calls.contains("EPIPE"), "{calls}");
                return;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(fs::read_link(fixture.target())
        .await
        .unwrap()
        .starts_with(format!("/proc/{pid}/fd")));
    let replacement = fixture.root.path().join("replacement");
    fs::symlink(&source, &replacement).await.unwrap();
    fs::rename(replacement, fixture.target()).await.unwrap();
    let result = timeout(WAIT, child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("Broken pipe"));
    worker.exited().await;
    assert_eq!(fs::read_link(fixture.target()).await.unwrap(), source);
    assert_eq!(
        fs::read(fixture.target().join("content")).await.unwrap(),
        b"shared contents"
    );
}
