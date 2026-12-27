//! The adapter's ends on Unix: its tool's socket in a folder of its own, and the signals that
//! end it.

use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use tokio::net::UnixListener;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::process::Child;
use tokio::signal::unix::{Signal, SignalKind, signal};

use super::super::{Agent, Error};

/// Where the adapter reads one of the tool's calls, and answers it.
pub(in crate::acp) type ToolRead = OwnedReadHalf;
pub(in crate::acp) type ToolWrite = OwnedWriteHalf;

/// The session's folder in the runtime folder, for the messaging tool's socket, removed when
/// dropped.
#[derive(Debug)]
pub(in crate::acp) struct Own {
    folder: PathBuf,
}

impl Own {
    pub(in crate::acp) fn make(agent: Agent) -> Result<Self, Error> {
        let runtime = crate::ipc::runtime_dir().ok_or(Error::NoRuntime)?;
        let folder = runtime.join(format!("warte-{agent}-{}", std::process::id()));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&folder)
            .map_err(Error::Folder)?;
        Ok(Self { folder })
    }

    /// Returns where the tool reaches the adapter.
    pub(in crate::acp) fn tool(&self) -> PathBuf {
        self.folder.join("tool")
    }
}

impl Drop for Own {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.folder) {
            tracing::debug!(%error, "the session's folder stays");
        }
    }
}

/// Where the tool's calls come in.
#[derive(Debug)]
pub(in crate::acp) struct ToolListener(UnixListener);

impl ToolListener {
    pub(in crate::acp) fn bind(own: &Own) -> Result<Self, Error> {
        UnixListener::bind(own.tool())
            .map(Self)
            .map_err(Error::Folder)
    }

    /// Waits for the tool's next call.
    pub(in crate::acp) async fn accept(&self) -> std::io::Result<(ToolRead, ToolWrite)> {
        let (stream, _) = self.0.accept().await?;
        Ok(stream.into_split())
    }
}

/// The signals that end the adapter: the daemon's end, a terminal's.
#[derive(Debug)]
pub(in crate::acp) struct Ending {
    terminate: Signal,
    interrupt: Signal,
    hangup: Signal,
}

impl Ending {
    pub(in crate::acp) fn listen() -> std::io::Result<Self> {
        Ok(Self {
            terminate: signal(SignalKind::terminate())?,
            interrupt: signal(SignalKind::interrupt())?,
            hangup: signal(SignalKind::hangup())?,
        })
    }

    pub(in crate::acp) async fn told(&mut self) {
        tokio::select! {
            _ = self.terminate.recv() => {}
            _ = self.interrupt.recv() => {}
            _ = self.hangup.recv() => {}
        }
    }
}

/// Nothing holds the agent's processes on Unix: the agent ends as its input closes, or is killed.
#[derive(Debug)]
pub(in crate::acp) struct Contained;

impl Contained {
    pub(in crate::acp) fn agents() -> std::io::Result<Self> {
        Ok(Self)
    }

    pub(in crate::acp) fn end_with_adapter(self) {}
}

/// Kills a `!` shell command's entire process group if dropped before [`Self::disarm`] (for
/// example on user interrupt or adapter shutdown), so children started by `sh` don't outlive
/// an interrupted command.
#[derive(Debug)]
pub(in crate::acp) struct ShellGuard {
    pgid: Option<rustix::process::Pid>,
}

impl ShellGuard {
    /// Marks the foreground shell as exited normally so any intentionally backgrounded process
    /// isn't killed when the guard drops.
    pub(in crate::acp) fn disarm(&mut self) {
        self.pgid = None;
    }
}

impl Drop for ShellGuard {
    fn drop(&mut self) {
        let Some(pgid) = self.pgid.take() else {
            return;
        };
        if let Err(error) = rustix::process::kill_process_group(pgid, rustix::process::Signal::KILL)
            && error != rustix::io::Errno::SRCH
        {
            tracing::debug!(%error, "couldn't kill the interrupted shell process group");
        }
    }
}

/// Starts a user-typed `!` shell command in `cwd` in its own process group.
pub(in crate::acp) fn spawn_shell(
    cwd: &Path,
    command: &str,
) -> std::io::Result<(Child, ShellGuard)> {
    let child = crate::spawn::command("sh")
        .args(["-c", command])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()?;
    let pgid = child
        .id()
        .and_then(|pid| i32::try_from(pid).ok())
        .and_then(rustix::process::Pid::from_raw);
    Ok((child, ShellGuard { pgid }))
}
