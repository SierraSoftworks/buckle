//! Running OpenTofu: what it is given, how its output is followed, and how
//! it is stopped.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio_util::sync::CancellationToken;

/// How long OpenTofu has, once interrupted, to finish what is in flight and
/// save its state. An agent that is stopping has 90 seconds in all.
const GRACE: Duration = Duration::from_secs(60);

/// How much of stderr is kept: its end.
const STDERR_LIMIT: usize = 64 * 1024;

/// What of the agent's environment OpenTofu and its providers get.
const PASSED_ON: &[&str] = &[
    "PATH",
    "LANG",
    "TZ",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    // Windows programs need these to start.
    "SystemRoot",
    "SystemDrive",
];

/// The user OpenTofu runs as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct User {
    pub uid: u32,
    pub gid: u32,
}

/// One OpenTofu command. Its environment holds secrets, so there is no
/// `Debug`.
pub(crate) struct Invocation<'a> {
    pub program: &'a Path,
    pub args: &'a [&'a str],
    pub dir: &'a Path,
    pub home: PathBuf,
    pub env: &'a BTreeMap<String, String>,
    /// Only Unix can run it as someone else.
    #[cfg_attr(not(unix), expect(dead_code))]
    pub user: Option<User>,
    pub timeout: Duration,
    pub cancel: &'a CancellationToken,
}

/// How an OpenTofu command ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum End {
    Success,
    Failed,
    /// It was interrupted because it took longer than this.
    TimedOut(Duration),
    /// It was interrupted because the run was cancelled.
    Cancelled,
}

pub(crate) struct Exit {
    pub end: End,
    /// As printed: it may hold secrets.
    pub stderr: String,
}

/// Runs the command, handing each line it prints to `on_line`.
pub(crate) async fn run(
    invocation: Invocation<'_>,
    on_line: &mut (dyn FnMut(&str) + Send),
) -> buckle_core::Result<Exit> {
    let Invocation { dir, env, .. } = invocation;
    let mut command = Command::new(invocation.program);
    command
        .args(invocation.args)
        .current_dir(dir)
        .env_clear()
        .envs(PASSED_ON.iter().filter_map(|k| {
            let value: OsString = std::env::var_os(k)?;
            Some((k, value))
        }))
        .env("HOME", &invocation.home)
        .env("TMPDIR", &invocation.home)
        .env("TF_IN_AUTOMATION", "1")
        .env("TF_INPUT", "0")
        .env("CHECKPOINT_DISABLE", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    {
        // Its own group, so that its providers can be stopped with it.
        command.process_group(0);
        if let Some(user) = invocation.user {
            command.uid(user.uid).gid(user.gid);
        }
    }
    let mut child = command.spawn().map_err(|e| {
        buckle_core::error::wrap_user(
            e,
            format!(
                "OpenTofu ({}) could not be started.",
                invocation.program.display()
            ),
            &["Check that every user of the host may run it: Buckle does not run it as root."],
        )
    })?;

    let mut stdout = BufReader::new(child.stdout.take().expect("stdout is piped"));
    let mut stderr = child.stderr.take().expect("stderr is piped");
    let stderr = tokio::spawn(async move {
        let mut kept = Vec::new();
        let mut buffer = [0; 8192];
        while let Ok(n) = stderr.read(&mut buffer).await {
            if n == 0 {
                break;
            }
            kept.extend_from_slice(&buffer[..n]);
            if kept.len() > 2 * STDERR_LIMIT {
                kept.drain(..kept.len() - STDERR_LIMIT);
            }
        }
        let from = kept.len().saturating_sub(STDERR_LIMIT);
        String::from_utf8_lossy(&kept[from..]).into_owned()
    });

    let deadline = tokio::time::sleep(invocation.timeout);
    tokio::pin!(deadline);
    let mut stopped: Option<End> = None;
    let mut line = Vec::new();
    loop {
        let read = stdout.read_until(b'\n', &mut line);
        tokio::select! {
            read = read => match read {
                Ok(n) if n > 0 => {
                    // A line cut short by an interrupt is read on in the
                    // next turn, so only a whole one is handed over.
                    on_line(String::from_utf8_lossy(&line).trim_end_matches(['\r', '\n']));
                    line.clear();
                }
                _ => break,
            },
            _ = invocation.cancel.cancelled(), if stopped.is_none() => {
                stopped = Some(End::Cancelled);
                interrupt(&child);
                deadline.as_mut().reset(tokio::time::Instant::now() + GRACE);
            }
            _ = &mut deadline => {
                if stopped.is_some() {
                    kill(&mut child);
                    break;
                }
                stopped = Some(End::TimedOut(invocation.timeout));
                interrupt(&child);
                deadline.as_mut().reset(tokio::time::Instant::now() + GRACE);
            }
        }
    }
    // Its output has closed, so it is on its way out; if not, it is made to.
    let status = match tokio::time::timeout(GRACE, child.wait()).await {
        Ok(status) => status,
        Err(_) => {
            kill(&mut child);
            child.wait().await
        }
    }
    .map_err(|e| {
        buckle_core::error::wrap_system(
            e,
            "OpenTofu could not be waited for.",
            &["Please report this."],
        )
    })?;
    let stderr = match tokio::time::timeout(Duration::from_secs(5), stderr).await {
        Ok(Ok(text)) => text,
        _ => String::new(),
    };
    let end = match stopped {
        // It finished before the interrupt mattered.
        Some(_) | None if status.success() => End::Success,
        Some(end) => end,
        None => End::Failed,
    };
    Ok(Exit { end, stderr })
}

/// Asks OpenTofu to stop: it finishes the resources in flight and saves its
/// state. Its providers are left for it to stop.
fn interrupt(child: &Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        use nix::sys::signal::{Signal, kill};
        let _ = kill(nix::unistd::Pid::from_raw(pid as i32), Signal::SIGINT);
    }
    #[cfg(not(unix))]
    let _ = child;
}

/// Ends OpenTofu and its providers at once.
fn kill(child: &mut Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        use nix::sys::signal::{Signal, killpg};
        let _ = killpg(nix::unistd::Pid::from_raw(pid as i32), Signal::SIGKILL);
    }
    let _ = child.start_kill();
}
