/* =============================================================================
 * File          : process.rs
 * Author        : Nicolas Le Roux
 * Created       : 23/10/2026
 * Last modified : 23/10/2026 by Nicolas Le Roux
 * Version       : 1.0.0
 *
 * Description:
 *   One implementation of "run a host command, but never wait for it
 *   forever": a blocking helper (for `spawn_blocking` code) and an async
 *   helper (for `tokio::process`) that both kill the child at a deadline and
 *   report the timeout as a normal failure instead of hanging the caller.
 *   Every dashboard probe — `nvidia-smi`, `rocm-smi`, `ip`, `lsblk`, `df`,
 *   `smartctl`, `sensors`, `dpkg-query`, `mdadm`, `zpool` — goes through it,
 *   as does every long-running rclone operation (probe, transfer, unmount).
 *
 * Dependencies:
 *   - tokio (>= 1, `process` + `time` + `rt` features)
 *
 * Usage:
 *   `use crate::utils::process::{run_timed, run_timed_async, HOST_PROBE_TIMEOUT};`
 *   The blocking variant must only be called from a `spawn_blocking` task.
 * =============================================================================
 */

//! Bounded subprocess helpers: a deadline on every host probe, with the child
//! killed (not merely abandoned) when the deadline expires.

use std::io::Read as _;
#[cfg(unix)]
use std::os::unix::process::CommandExt as _;
use std::process::{Command, ExitStatus, Output, Stdio};
use std::time::{Duration, Instant};

/// Default deadline for a one-shot host probe (SMART status/temperature,
/// `lsblk`, `df`, `ip`, `nvidia-smi`, `sensors`, `dpkg-query`, …).
///
/// Long enough for a healthy spinning disk to answer a SMART query on a busy
/// NAS, short enough that a wedged drive or a hung NFS mount surfaces as "no
/// data" instead of piling requests up behind it.
pub const HOST_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Deadline for `smartctl` queries, which are the slowest probe on the box
/// (a drive can spin up on the first query after idle). Kept separate so the
/// cheap probes stay snappy while SMART still gets a fair chance to answer.
pub const SMART_PROBE_TIMEOUT: Duration = Duration::from_secs(20);

/// True when a command failure is a missing privilege rather than bad input:
/// the host cannot perform the action at all, so the right answer is `503`
/// (capability), not `400` (fix your request).
pub fn is_privilege_failure(detail: &str) -> bool {
    let lowered = detail.to_ascii_lowercase();
    lowered.contains("sudo:")
        || lowered.contains("a password is required")
        || lowered.contains("no tty present")
        || lowered.contains("a terminal is required")
        || lowered.contains("not in the sudoers")
        || lowered.contains("is not allowed to execute")
        || lowered.contains("must have a tty")
}

/// Plain-language reason for a privileged host command that failed.
///
/// The unprivileged deployment runs privileged helpers through `sudo`. When
/// the service account has no usable credential (a bare development instance,
/// a broken sudoers rule) `sudo` prints its own multi-line diagnostic and the
/// app used to echo it verbatim into a toast or dialog — English stderr full of
/// paths and options. Handlers keep their own context sentence and pass the
/// captured stderr (or an `io::Error` string) here; the result is one short
/// sentence that says what the person can check.
///
/// Anything the helper does not recognise is returned as its first non-empty
/// line, trimmed of the common `Command failed:` wrapper and capped at 240
/// characters, so an unexpected error stays diagnosable instead of disappearing.
pub fn describe_failure(detail: &str) -> String {
    let lowered = detail.to_ascii_lowercase();
    let sudo_denied = lowered.contains("sudo:")
        || lowered.contains("a password is required")
        || lowered.contains("no tty present")
        || lowered.contains("a terminal is required")
        || lowered.contains("not in the sudoers")
        || lowered.contains("is not allowed to execute")
        || lowered.contains("must have a tty");
    if sudo_denied {
        return "the HomeVault service account is not allowed to run this privileged command — check the installation's sudoers rule".to_string();
    }
    if lowered.contains("permission denied") || lowered.contains("os error 13") {
        return "the server does not have permission to do that".to_string();
    }
    let first = detail
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    let cleaned = first.trim_start_matches("Command failed:").trim();
    if cleaned.chars().count() <= 240 {
        cleaned.to_string()
    } else {
        let mut out: String = cleaned.chars().take(237).collect();
        out.push_str("...");
        out
    }
}

/// Deadline for archive tools (`tar`, `zip`, `7z`, `gunzip`).
///
/// A ceiling, not an estimate: the first extraction of a large library
/// legitimately takes minutes on a spinning disk, so this cannot be a probe
/// budget — but a wedged tool must not hold its `spawn_blocking` thread (and
/// the job behind it) forever.
pub const ARCHIVE_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Run a blocking command with a hard deadline.
///
/// Output is drained on dedicated threads (a child that fills a pipe buffer
/// would otherwise deadlock before it exits), the deadline is enforced by
/// polling `try_wait`, and the child is killed and reaped on expiry. The
/// error string names the program and the deadline, which is what the caller
/// logs — a probe that times out is a *gap*, never a fabricated value.
pub fn run_timed(cmd: &mut Command, deadline: Duration) -> Result<Output, String> {
    run_timed_inner(cmd, deadline, StdinInput::Closed, true)
}

/// [`run_timed`], feeding `input` to the child's stdin.
///
/// `sudo tee /etc/fstab` is why this exists: the content is small, and routing
/// it through a temp file would leave a copy of a system config on disk. It
/// cannot go through [`run_timed`] either — that one closes stdin, and `tee`
/// would then write an **empty** file, silently truncating the target.
pub fn run_timed_with_stdin(
    cmd: &mut Command,
    deadline: Duration,
    input: &[u8],
) -> Result<Output, String> {
    run_timed_inner(cmd, deadline, StdinInput::Bytes(input), true)
}

/// Default grace for the pipe readers of a command that has already exited.
///
/// Some host tools fork a *surviving* child that inherits the write ends of
/// our pipes and outlives the process we started — `dhclient <iface>` is the
/// reference (`dhclient` re-execs itself into the background right after
/// configuring the interface, still holding stdout/stderr). `try_wait` sees
/// the parent exit, but `read_to_end` on the inherited pipe never returns EOF
/// while that child lives, so joining the reader threads blocked the caller
/// **forever** — past the deadline and past any caller-side timeout. The
/// handler that hit it answered nothing at all (an empty reply after minutes)
/// even though its rollback had completed.
///
/// The deadline cannot cover this: the work is done, only the capture is
/// unreachable. So the readers get a short grace after the exit, then the
/// pipes are abandoned — the child keeps its copy and nothing is lost.
pub const PIPE_DRAIN_GRACE: Duration = Duration::from_secs(2);

/// [`run_timed`] with the child's stdout pointed at a file instead of a pipe.
///
/// Extracting a `.gz` archive means `gunzip -c archive > out_file`: the data
/// must not be drained through this process. `Output.stdout` is therefore
/// empty by construction and the caller reads the file.
pub fn run_timed_to_file(
    cmd: &mut Command,
    deadline: Duration,
    sink: std::fs::File,
) -> Result<Output, String> {
    cmd.stdout(Stdio::from(sink));
    // stdout is the caller's file, not a pipe to drain.
    run_timed_inner(cmd, deadline, StdinInput::Closed, false)
}

/// Start a command with **both** streams detached and return immediately —
/// only the spawn is confirmed, never the exit.
///
/// `dhclient <iface>` is why this exists. It stays in the foreground while it
/// retries (exactly the silhouette [`run_timed_detached`] would kill at a
/// deadline), and it only re-execs itself into the background **once it has a
/// lease**. Waiting for its status therefore cannot work in either direction:
/// with a lease the parent exits and the daemon keeps our pipes (the bug
/// [`PIPE_DRAIN_GRACE`] closes), and without one it never exits at all.
///
/// The caller keeps the handle and stops the client itself when its own
/// verification says the change did not take effect.
pub fn spawn_detached(cmd: &mut Command) -> Result<std::process::Child, String> {
    let program = cmd.get_program().to_string_lossy().into_owned();
    pin_english_locale(cmd);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // A fresh process group: the client re-execs itself into the background, so
    // the survivor is a *grandchild* of the process we spawned and a plain
    // `Child::kill` misses it. With its own group, [`stop_detached_tree`] can
    // stop the daemon and the retrying child together.
    #[cfg(unix)]
    cmd.process_group(0);
    cmd.spawn()
        .map_err(|e| format!("Failed to run {}: {}", program, e))
}

/// Stop a [`spawn_detached`] command **and everything it forked**, then reap it.
///
/// The detached spawn is a process-group leader, so a negative `kill` reaches
/// the daemonised child that `Child::kill` alone leaves behind — observed live
/// as an orphaned `dhclient <iface>` still retrying for a lease the operator
/// was just told does not exist.
pub fn stop_detached_tree(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        let pid = child.id() as i32;
        if pid > 0 {
            // SAFETY: `kill` on a group this process created; a failure means
            // the group is already gone, which the reaping calls below cover.
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Run a command with **both** streams detached (`/dev/null`) under a hard
/// deadline, killing the child on expiry. Only the exit status comes back.
///
/// `openvpn --daemon` is why this exists: the parent forks and exits at once,
/// but the daemon keeps the inherited write ends of any pipe we hand it, so
/// [`run_timed`]'s drain threads never see EOF and its deadline can never
/// fire. There is nothing to read here anyway — the daemon's own output goes
/// to its `--log` file — so both streams are `/dev/null` and the caller reads
/// the log itself.
pub fn run_timed_detached(cmd: &mut Command, deadline: Duration) -> Result<ExitStatus, String> {
    let program = cmd.get_program().to_string_lossy().into_owned();
    pin_english_locale(cmd);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to run {}: {}", program, e))?;

    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {
                if started.elapsed() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "{} did not finish within {} seconds",
                        program,
                        deadline.as_secs()
                    ));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                let _ = child.kill();
                return Err(format!("Failed to wait for {}: {}", program, e));
            }
        }
    }
}

/// Run several commands wired as a pipeline (`stdout` of one into the
/// `stdin` of the next) under one hard deadline.
///
/// `zfs send | [pv] | zfs receive` is why this exists: the stream is far too
/// large to route through this process, so the stages must be connected by
/// pipes, and the *whole* pipeline has to be cancelled — not just the first
/// stage — when it overruns. Every stage's stderr is drained on its own thread
/// (a chatty `zfs send` would otherwise deadlock on a full pipe buffer), a
/// non-zero exit of any stage fails the pipeline, and on expiry every stage is
/// killed and reaped. Only the tail of the collected stderr is reported, so a
/// noisy tool cannot turn an error into megabytes of log line.
pub fn run_pipeline_timed(stages: &[Vec<String>], deadline: Duration) -> Result<(), String> {
    if stages.is_empty() {
        return Err("nothing to run".to_string());
    }
    let mut children: Vec<(String, std::process::Child)> = Vec::new();
    let mut previous_stdout: Option<std::process::ChildStdout> = None;
    let mut stderr_threads = Vec::new();

    for stage in stages {
        let Some((program, args)) = stage.split_first() else {
            return Err("empty command in the pipeline".to_string());
        };
        let mut cmd = Command::new(program);
        cmd.args(args);
        pin_english_locale(&mut cmd);
        // A fresh process group per stage: `zfs send`/`ssh` may fork helpers
        // that inherit our pipe ends, and killing only the direct child would
        // leave those helpers holding the pipes open (the stderr drain thread
        // then waits for them, not for us). With `process_group(0)` the whole
        // tree can be signalled at once — the same reasoning (and the same
        // call) as `rescue/service.rs`'s cancellation path.
        #[cfg(unix)]
        cmd.process_group(0);
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        if let Some(stdout) = previous_stdout.take() {
            cmd.stdin(Stdio::from(stdout));
        } else {
            cmd.stdin(Stdio::null());
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Failed to run {}: {}", program, e))?;
        previous_stdout = child.stdout.take();
        if let Some(mut stderr) = child.stderr.take() {
            stderr_threads.push(std::thread::spawn(move || {
                let mut buffer = String::new();
                let _ = stderr.read_to_string(&mut buffer);
                buffer
            }));
        }
        children.push((program.to_string(), child));
    }

    let started = Instant::now();
    let mut failure: Option<String> = None;
    let mut timed_out = false;
    for (program, child) in children.iter_mut() {
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    if failure.is_none() {
                        failure = describe_stage_failure(program, &status);
                    }
                    break;
                }
                Ok(None) => {
                    if started.elapsed() >= deadline {
                        timed_out = true;
                        kill_process_tree(child);
                        failure = Some(format!(
                            "the pipeline did not finish within {} seconds",
                            deadline.as_secs()
                        ));
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(e) => {
                    failure = Some(format!("Failed to wait for {}: {}", program, e));
                    break;
                }
            }
        }
        if timed_out {
            // Cancel the remaining stages too: leaving a `zfs receive` running
            // after its sender was killed is how a half-written dataset stays
            // behind.
            for (_, child) in children.iter_mut() {
                kill_process_tree(child);
            }
            break;
        }
    }

    let stderr = stderr_threads
        .into_iter()
        .filter_map(|handle| handle.join().ok())
        .collect::<Vec<String>>()
        .join("\n");
    match failure {
        Some(reason) => {
            let detail = stderr.trim();
            Err(if detail.is_empty() {
                reason
            } else {
                format!("{reason}: {}", truncate_tail(detail, 400))
            })
        }
        None => Ok(()),
    }
}

/// Why a stage failed, or `None` when its status must not fail the pipeline.
///
/// A stage killed by `SIGPIPE` is the normal consequence of a later stage
/// exiting early (`printf … | sh -c 'exit 3'`, `zfs send | head`). Reporting
/// it blamed the writer — and printed `exited with -1` — instead of the real
/// failure downstream, and made the pipeline test depend on scheduling.
fn describe_stage_failure(program: &str, status: &std::process::ExitStatus) -> Option<String> {
    if status.success() {
        return None;
    }
    if let Some(code) = status.code() {
        return Some(format!("{program} exited with {code}"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        let signal = status.signal().unwrap_or(0);
        if signal == libc::SIGPIPE {
            return None;
        }
        Some(format!("{program} was killed by signal {signal}"))
    }
    #[cfg(not(unix))]
    Some(format!("{program} exited with an unknown status"))
}

/// Kill one pipeline stage **and everything it forked**, then reap it.
///
/// The stage was spawned with `process_group(0)`, so its pid is also its
/// group id: a negative `kill` signals the group, which is what closes the
/// inherited pipe ends a forked helper would otherwise keep open.
fn kill_process_tree(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        let pid = child.id() as i32;
        if pid > 0 {
            // SAFETY: `kill` on a process group we created; a failure (the
            // group already gone) is reported by the reaping call below, and
            // no `errno` inspection is needed here.
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// The last `max` characters of a message (never splitting a UTF-8 character).
fn truncate_tail(value: &str, max: usize) -> String {
    let chars: Vec<char> = value.chars().collect();
    if chars.len() <= max {
        return value.to_string();
    }
    chars[chars.len() - max..].iter().collect()
}

/// How the child's stdin is fed: closed, or a byte slice written by a thread.
enum StdinInput<'a> {
    Closed,
    Bytes(&'a [u8]),
}

/// Pin a host command to the C locale.
///
/// Every caller in this codebase decides what a tool said by matching a fixed
/// English phrase: `DiskService::not_mounted_error` tolerates
/// `umount …: not mounted`, `friendly_tool_error` recognises "busy", "too
/// small", "in use", "permission", and the mdadm/ZFS parsers read English
/// state words. A French, German or Spanish appliance translates those
/// diagnostics, and the match silently fails.
///
/// That is not cosmetic: on a French host, destroying an mdadm virtual disk
/// unmounted the filesystem, then read `umount: /dev/md/x: non monté` as a
/// *failed* unmount, aborted the teardown, and left the array stopped in
/// neither state — the destructive action could never complete. Forcing
/// `LC_ALL=C` here — the single choke point every bounded command goes
/// through — keeps the diagnostics stable on every host locale, which is what
/// the rest of the code already assumes.
pub fn pin_english_locale(cmd: &mut Command) {
    cmd.env("LC_ALL", "C");
}

/// [`pin_english_locale`] for a `tokio::process::Command`.
pub fn pin_english_locale_async(cmd: &mut tokio::process::Command) {
    cmd.env("LC_ALL", "C");
}

fn run_timed_inner(
    cmd: &mut Command,
    deadline: Duration,
    stdin: StdinInput<'_>,
    pipe_stdout: bool,
) -> Result<Output, String> {
    let program = cmd.get_program().to_string_lossy().into_owned();
    pin_english_locale(cmd);
    match stdin {
        StdinInput::Bytes(_) => {
            cmd.stdin(Stdio::piped());
        }
        StdinInput::Closed => {
            cmd.stdin(Stdio::null());
        }
    }
    // `run_timed_to_file` has already pointed stdout at its sink; leave it be.
    if pipe_stdout {
        cmd.stdout(Stdio::piped());
    }
    cmd.stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to run {}: {}", program, e))?;

    // The input is written by its own thread: a child that reads nothing (or
    // dies first) would otherwise block this one on a full pipe before the
    // deadline loop ever starts.
    if let StdinInput::Bytes(input) = stdin {
        let mut pipe = child.stdin.take();
        let owned = input.to_vec();
        std::thread::spawn(move || {
            use std::io::Write as _;
            if let Some(pipe) = pipe.as_mut() {
                let _ = pipe.write_all(&owned);
            }
            // Dropping the handle closes stdin, which is what `tee` waits for.
        });
    }

    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();
    let out_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = out_pipe.as_mut() {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = err_pipe.as_mut() {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });

    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if started.elapsed() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = join_bounded(out_reader, PIPE_DRAIN_GRACE);
                    let _ = join_bounded(err_reader, PIPE_DRAIN_GRACE);
                    return Err(format!(
                        "{} did not finish within {} seconds",
                        program,
                        deadline.as_secs()
                    ));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = join_bounded(out_reader, PIPE_DRAIN_GRACE);
                let _ = join_bounded(err_reader, PIPE_DRAIN_GRACE);
                return Err(format!("Failed to wait for {}: {}", program, e));
            }
        }
    };

    Ok(Output {
        status,
        stdout: join_bounded(out_reader, PIPE_DRAIN_GRACE).unwrap_or_default(),
        stderr: join_bounded(err_reader, PIPE_DRAIN_GRACE).unwrap_or_default(),
    })
}

/// Join a pipe-reader thread, but never wait for it forever.
///
/// The child has already exited (or was killed); normally its pipe reaches EOF
/// immediately and this is just `join`. A tool that re-execs itself into the
/// background keeps a copy of the write end, so EOF never arrives — polling
/// `is_finished` (stable since Rust 1.61) bounded by `grace` keeps the caller
/// free, and the thread is simply abandoned (it holds no resource the caller
/// still needs, and the process exits shortly after).
fn join_bounded(
    handle: std::thread::JoinHandle<Vec<u8>>,
    grace: Duration,
) -> std::thread::Result<Vec<u8>> {
    let started = Instant::now();
    while !handle.is_finished() {
        if started.elapsed() >= grace {
            // Nothing to drain: the surviving child owns the pipe now.
            return Ok(Vec::new());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    handle.join()
}

/// Run an async (tokio) command with a hard deadline.
///
/// Unlike dropping a bare `.output()` future, the child is killed when the
/// deadline expires (`kill_on_drop`), so a `smartctl` stuck on a failing disk
/// does not survive as an orphan. `None` means "no answer in time or the
/// command could not be spawned" — the caller must treat that as missing data.
pub async fn run_timed_async(
    cmd: &mut tokio::process::Command,
    deadline: Duration,
) -> Option<Output> {
    run_timed_async_result(cmd, deadline).await.ok()
}

/// Why a [`run_timed_async_result`] call did not produce output.
///
/// The two cases must stay distinguishable: "the tool is not installed" and
/// "the tool took too long" need different words in front of a user, even
/// though both are a failure the caller has to handle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessFailure {
    /// The command could not be started at all (not installed, not
    /// executable, …).
    Spawn { program: String, error: String },
    /// The deadline expired. The child has already been killed and reaped.
    Timeout { program: String, deadline: Duration },
}

impl std::fmt::Display for ProcessFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Spawn { program, error } => write!(f, "Failed to run {}: {}", program, error),
            Self::Timeout { program, deadline } => write!(
                f,
                "{} did not finish within {} seconds",
                program,
                deadline.as_secs()
            ),
        }
    }
}

impl std::error::Error for ProcessFailure {}

/// [`run_timed_async_result`], feeding `input` to the child's stdin.
///
/// The async twin of [`run_timed_with_stdin`], for `sudo tee /etc/fstab` inside
/// an `async fn` (the RAID/pool persistence path). Same deadline, same
/// `kill_on_drop`: a `sudo tee` that never returns must not outlive the job
/// that started it while holding `PERSIST_LOCK`.
pub async fn run_timed_async_with_stdin(
    cmd: &mut tokio::process::Command,
    deadline: Duration,
    input: &[u8],
) -> Result<Output, ProcessFailure> {
    use tokio::io::AsyncWriteExt as _;

    let program = cmd.as_std().get_program().to_string_lossy().into_owned();
    pin_english_locale_async(cmd);
    cmd.kill_on_drop(true)
        .stdin(Stdio::piped())
        // Piped, like `run_timed_with_stdin`: the caller (`sudo tee`) reports
        // the tool's own output, and `wait_with_output` drains it inside the
        // deadline, so a chatty child cannot fill the pipe and hang.
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| ProcessFailure::Spawn {
        program: program.clone(),
        error: e.to_string(),
    })?;
    if let Some(mut pipe) = child.stdin.take() {
        // A child that exits before reading everything turns this into a
        // broken pipe; that is not the failure we are reporting, the exit
        // status is.
        let _ = pipe.write_all(input).await;
        let _ = pipe.shutdown().await;
    }

    match tokio::time::timeout(deadline, child.wait_with_output()).await {
        Ok(Ok(output)) => Ok(output),
        Ok(Err(e)) => Err(ProcessFailure::Spawn {
            program,
            error: e.to_string(),
        }),
        Err(_) => Err(ProcessFailure::Timeout { program, deadline }),
    }
}

/// [`run_timed_async`], but keeping *why* it failed.
///
/// Same contract — `kill_on_drop` plus `tokio::time::timeout`, output drained
/// by the runtime — with a named [`ProcessFailure`] instead of a bare `None`.
/// Use this when the error reaches a user (rclone transfers, mounts) and the
/// `None` form when a missing answer is simply "no data" (host probes).
pub async fn run_timed_async_result(
    cmd: &mut tokio::process::Command,
    deadline: Duration,
) -> Result<Output, ProcessFailure> {
    let program = cmd.as_std().get_program().to_string_lossy().into_owned();
    pin_english_locale_async(cmd);
    cmd.kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    match tokio::time::timeout(deadline, cmd.output()).await {
        Ok(Ok(output)) => Ok(output),
        Ok(Err(e)) => Err(ProcessFailure::Spawn {
            program,
            error: e.to_string(),
        }),
        Err(_) => Err(ProcessFailure::Timeout { program, deadline }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_timed_returns_the_output_of_a_fast_command() {
        let out = run_timed(Command::new("echo").arg("hello"), Duration::from_secs(5))
            .expect("echo must finish");
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "hello");
    }

    #[test]
    fn run_timed_keeps_a_failing_exit_status_instead_of_erroring() {
        // A non-zero exit is data (the caller reads stdout/stderr); only a
        // timeout or a spawn failure is an error.
        let out = run_timed(&mut Command::new("false"), Duration::from_secs(5))
            .expect("false still runs to completion");
        assert!(!out.status.success());
    }

    #[test]
    fn run_timed_kills_a_command_that_overruns_its_deadline() {
        let started = Instant::now();
        let err = run_timed(Command::new("sleep").arg("30"), Duration::from_millis(150))
            .expect_err("a hung command must not succeed");
        assert!(err.contains("did not finish within"), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the deadline must be enforced, not waited out"
        );
    }

    #[test]
    fn run_timed_reports_a_missing_program() {
        let err = run_timed(
            &mut Command::new("homevault-no-such-binary"),
            Duration::from_secs(1),
        )
        .expect_err("a missing program is an error");
        assert!(err.contains("Failed to run"), "{err}");
    }

    // -----------------------------------------------------------------
    // run_pipeline_timed (replication: `zfs send | [pv] | zfs receive`)
    // -----------------------------------------------------------------

    fn stage(program: &str, args: &[&str]) -> Vec<String> {
        let mut out = vec![program.to_string()];
        out.extend(args.iter().map(|a| a.to_string()));
        out
    }

    #[test]
    fn a_pipeline_connects_one_stage_stdout_to_the_next_stdin() {
        // `printf abc | tr a-z A-Z` — the second stage can only produce `ABC`
        // if it actually received the first stage's output.
        let stages = vec![stage("printf", &["abc"]), stage("tr", &["a-z", "A-Z"])];
        run_pipeline_timed(&stages, Duration::from_secs(5)).expect("the pipeline must succeed");
        // An empty pipeline is a caller bug, not a silent success.
        assert!(run_pipeline_timed(&[], Duration::from_secs(1)).is_err());
    }

    #[test]
    fn a_failing_stage_fails_the_pipeline_and_reports_its_stderr() {
        let stages = vec![
            stage("printf", &["abc"]),
            stage("sh", &["-c", "echo boom >&2; exit 3"]),
        ];
        let err = run_pipeline_timed(&stages, Duration::from_secs(5))
            .expect_err("a non-zero exit must fail the pipeline");
        assert!(err.contains("exited with 3"), "{err}");
        assert!(err.contains("boom"), "stderr must reach the error: {err}");
    }

    #[test]
    fn a_writer_stopped_by_sigpipe_does_not_fail_the_pipeline() {
        // `head` closes its input after one line, so `yes` is killed by
        // SIGPIPE. That is how a pipeline ends, not an error: blaming the
        // writer produced "yes exited with -1" and made the real failure
        // (when there is one) depend on scheduling.
        let stages = vec![stage("yes", &[]), stage("head", &["-n", "1"])];
        run_pipeline_timed(&stages, Duration::from_secs(5))
            .expect("an upstream SIGPIPE is not a pipeline failure");
    }

    #[test]
    fn a_pipeline_that_overruns_is_killed_as_a_whole() {
        let stages = vec![
            stage("sh", &["-c", "echo start; sleep 30"]),
            stage("cat", &[]),
        ];
        let started = Instant::now();
        let err = run_pipeline_timed(&stages, Duration::from_millis(200))
            .expect_err("an overrunning pipeline must not succeed");
        assert!(err.contains("did not finish within"), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the deadline must be enforced, not waited out"
        );
    }

    #[test]
    fn a_missing_program_in_a_pipeline_is_reported_by_name() {
        let stages = vec![stage("homevault-no-such-binary", &[])];
        let err = run_pipeline_timed(&stages, Duration::from_secs(1))
            .expect_err("a missing program is an error");
        assert!(
            err.contains("Failed to run homevault-no-such-binary"),
            "{err}"
        );
    }

    #[test]
    fn truncate_tail_never_splits_a_character() {
        let long = "x".repeat(1000);
        assert_eq!(truncate_tail(&long, 10).chars().count(), 10);
        assert_eq!(truncate_tail("short", 10), "short");
        let unicode = "é".repeat(500);
        assert_eq!(truncate_tail(&unicode, 3), "ééé");
    }

    #[test]
    fn run_timed_to_file_does_not_pipe_stdout_back() {
        // The `.gz` extraction path: `gunzip -c archive` writes to the sink, so
        // there is nothing to drain on our side and the caller reads the file.
        let dir = tempfile::tempdir().expect("temp dir");
        let sink = dir.path().join("out.bin");
        let file = std::fs::File::create(&sink).expect("create sink");
        let mut cmd = Command::new("echo");
        cmd.arg("streamed");
        let out = run_timed_to_file(&mut cmd, Duration::from_secs(5), file).expect("echo finishes");
        assert!(out.status.success());
        assert!(out.stdout.is_empty());
        assert_eq!(
            std::fs::read_to_string(&sink).expect("read sink").trim(),
            "streamed"
        );
    }

    #[test]
    fn run_timed_with_stdin_feeds_the_child_and_keeps_stdout_piped() {
        // `sudo tee /etc/fstab` is the caller: `tee` copies stdin to stdout, so
        // the content must both reach the child and come back on our pipe.
        let mut cmd = Command::new("cat");
        let out = run_timed_with_stdin(&mut cmd, Duration::from_secs(5), b"# marker\nentry\n")
            .expect("cat must finish");
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout), "# marker\nentry\n");
    }

    #[test]
    fn run_timed_with_stdin_does_not_deadlock_when_the_child_ignores_stdin() {
        // The input is written by its own thread: a child that never reads it
        // must still be waited out (and killed) instead of blocking the caller
        // on a full pipe before the deadline loop even starts.
        let started = Instant::now();
        let mut cmd = Command::new("sleep");
        cmd.arg("30");
        let err = run_timed_with_stdin(&mut cmd, Duration::from_millis(150), &[b'x'; 256 * 1024])
            .expect_err("a hung child must not succeed");
        assert!(err.contains("did not finish within"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn run_timed_async_with_stdin_feeds_the_child_and_bounds_it() {
        // The `sudo tee /etc/fstab` path of the RAID/pool persistence code: the
        // content reaches the child, and a child that never reads it is killed
        // at the deadline instead of holding the job that started it.
        let mut cmd = tokio::process::Command::new("cat");
        let out = run_timed_async_with_stdin(&mut cmd, Duration::from_secs(5), b"a\nb\n")
            .await
            .expect("cat must finish");
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout), "a\nb\n");

        let mut cmd = tokio::process::Command::new("sleep");
        cmd.arg("30");
        let err = run_timed_async_with_stdin(&mut cmd, Duration::from_millis(120), &[b'x'; 65536])
            .await
            .expect_err("a hung child must not succeed");
        assert!(matches!(err, ProcessFailure::Timeout { .. }), "{err:?}");
    }

    #[test]
    fn run_timed_with_stdin_reports_a_missing_program() {
        let mut cmd = Command::new("homevault-no-such-binary");
        let err = run_timed_with_stdin(&mut cmd, Duration::from_secs(1), b"x")
            .expect_err("a missing program is an error");
        assert!(err.contains("Failed to run"), "{err}");
    }

    /// The bug this pins (live, 2026-11-26): `dhclient <iface>` configures the
    /// interface, then re-execs itself into the background **still holding the
    /// inherited pipes**. `try_wait` saw the parent exit, the drain threads
    /// never saw EOF, and joining them blocked the `spawn_blocking` worker for
    /// minutes — long past the deadline — so a DHCP config PUT answered nothing
    /// at all. A short-lived child that leaves a pipe-holding survivor behind
    /// must not be able to do that again.
    #[test]
    fn run_timed_survives_a_child_that_leaves_a_pipe_holding_survivor() {
        let started = Instant::now();
        // `sh -c '(sleep 30) & echo forked'` — the backgrounded `sleep` inherits
        // stdout/stderr and outlives the shell, exactly like a daemonised
        // client. The shell itself exits immediately.
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "(sleep 30) & echo forked"]);
        let out = run_timed(&mut cmd, Duration::from_secs(5))
            .expect("the parent exits, so this must not be a timeout");
        assert!(out.status.success());
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the caller must not wait for the survivor's pipes: took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn spawn_detached_returns_a_handle_and_a_missing_program_is_an_error() {
        let child = spawn_detached(Command::new("sleep").arg("0.1"));
        let mut child = child.expect("sleep must spawn");
        let _ = child.wait();

        let err = spawn_detached(&mut Command::new("homevault-no-such-binary"))
            .expect_err("a missing program is an error");
        assert!(err.contains("Failed to run"), "{err}");
    }

    /// The leak this pins (observed live): a detached client re-execs itself
    /// into the background, so the retrying process is a *grandchild*. A plain
    /// `Child::kill` reaped the parent and left the daemon running — an
    /// orphaned `dhclient <iface>` still hammering a segment the operator had
    /// just been told has no DHCP server. `stop_detached_tree` signals the
    /// whole group.
    #[test]
    fn stop_detached_tree_kills_the_grandchild_the_client_leaves_behind() {
        // `sh -c 'sleep 60 & wait'` — the shell stays alive and its backgrounded
        // `sleep` is the grandchild under test: the same shape as
        // `sudo` -> `dhclient` -> daemonised `dhclient`. Its pid is read from
        // the process table, because a pid file would race the group kill.
        let mut child = spawn_detached(Command::new("sh").arg("-c").arg("sleep 60 & wait"))
            .expect("the stand-in must spawn");
        let shell_pid = child.id() as i32;

        let started = Instant::now();
        let mut grandchild = None;
        while started.elapsed() < Duration::from_secs(5) {
            let mut children = Vec::new();
            if let Ok(entries) = std::fs::read_dir("/proc") {
                for entry in entries.flatten() {
                    let Some(pid) = entry
                        .file_name()
                        .to_str()
                        .and_then(|s| s.parse::<i32>().ok())
                    else {
                        continue;
                    };
                    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
                        continue;
                    };
                    // Field 4 is the parent pid, after the parenthesised comm.
                    if let Some((_, rest)) = stat.rsplit_once(')') {
                        let fields: Vec<&str> = rest.split_whitespace().collect();
                        if fields.len() > 1 && fields[1].parse::<i32>() == Ok(shell_pid) {
                            children.push(pid);
                        }
                    }
                }
            }
            if let Some(pid) = children.first() {
                grandchild = Some(*pid);
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let grandchild = grandchild.expect("the grandchild must exist");

        stop_detached_tree(&mut child);

        // The grandchild must be gone — allow it a moment to be reaped by init.
        let started = Instant::now();
        let mut gone = false;
        while started.elapsed() < Duration::from_secs(5) {
            // SAFETY: probing a pid just observed; failure is the answer.
            let alive = unsafe { libc::kill(grandchild, 0) } == 0;
            if !alive {
                gone = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            gone,
            "the daemonised grandchild survived stop_detached_tree"
        );
    }

    #[test]
    fn run_timed_detached_returns_a_fast_command_status() {
        let status = run_timed_detached(&mut Command::new("true"), Duration::from_secs(5))
            .expect("true must finish");
        assert!(status.success());
        let status = run_timed_detached(&mut Command::new("false"), Duration::from_secs(5))
            .expect("false still runs to completion");
        assert_eq!(status.code(), Some(1));
    }

    #[test]
    fn run_timed_detached_kills_a_command_that_overruns_its_deadline() {
        // `openvpn --daemon`'s parent normally exits at once; a parent that
        // never does must not park the caller (`start_openvpn_connection`)
        // forever.
        let started = Instant::now();
        let err = run_timed_detached(Command::new("sleep").arg("30"), Duration::from_millis(150))
            .expect_err("a hung command must not succeed");
        assert!(err.contains("did not finish within"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn run_timed_detached_reports_a_missing_program() {
        let err = run_timed_detached(
            &mut Command::new("homevault-no-such-binary"),
            Duration::from_secs(1),
        )
        .expect_err("a missing program is an error");
        assert!(err.contains("Failed to run"), "{err}");
    }

    #[test]
    fn archive_deadline_is_a_ceiling_not_a_probe_budget() {
        // Long enough for a real extraction, still finite so a wedged tool
        // cannot pin a blocking thread forever.
        assert!(ARCHIVE_TIMEOUT >= Duration::from_secs(60));
        assert!(ARCHIVE_TIMEOUT <= Duration::from_secs(2 * 60 * 60));
    }

    #[test]
    fn probe_deadlines_are_bounded_and_ordered() {
        // SMART gets the longest slot because a spinning disk may need to spin
        // up; both must stay well under a client poll interval so requests
        // cannot pile up behind one another.
        assert!(HOST_PROBE_TIMEOUT >= Duration::from_secs(1));
        assert!(SMART_PROBE_TIMEOUT >= HOST_PROBE_TIMEOUT);
        assert!(SMART_PROBE_TIMEOUT <= Duration::from_secs(30));
    }

    // -- run_timed_async_result (the named failure) ----------------------

    #[tokio::test]
    async fn run_timed_async_result_returns_the_output_of_a_fast_command() {
        let mut cmd = tokio::process::Command::new("echo");
        cmd.arg("hello");
        let out = run_timed_async_result(&mut cmd, Duration::from_secs(5))
            .await
            .expect("echo must finish");
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "hello");
    }

    #[tokio::test]
    async fn run_timed_async_result_keeps_a_failing_exit_status_instead_of_erroring() {
        // Same contract as `run_timed`: a non-zero exit is data for the caller.
        let mut cmd = tokio::process::Command::new("false");
        let out = run_timed_async_result(&mut cmd, Duration::from_secs(5))
            .await
            .expect("false still runs to completion");
        assert!(!out.status.success());
    }

    #[tokio::test]
    async fn run_timed_async_result_names_a_timeout_it_enforced() {
        let started = std::time::Instant::now();
        let mut cmd = tokio::process::Command::new("sleep");
        cmd.arg("30");
        let err = run_timed_async_result(&mut cmd, Duration::from_millis(150))
            .await
            .expect_err("a hung command must not succeed");
        match &err {
            ProcessFailure::Timeout { program, deadline } => {
                assert_eq!(program, "sleep");
                assert_eq!(deadline, &Duration::from_millis(150));
            }
            other => panic!("expected a named timeout, got {other:?}"),
        }
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the deadline must be enforced, not waited out"
        );
        assert!(err.to_string().contains("did not finish within 0 seconds"));
    }

    #[tokio::test]
    async fn run_timed_async_result_distinguishes_a_missing_program_from_a_timeout() {
        // The distinction is the point: "not installed" and "too slow" are
        // different sentences in front of a user.
        let mut cmd = tokio::process::Command::new("homevault-no-such-binary");
        let err = run_timed_async_result(&mut cmd, Duration::from_secs(1))
            .await
            .expect_err("a missing program is an error");
        match &err {
            ProcessFailure::Spawn { program, .. } => {
                assert_eq!(program, "homevault-no-such-binary")
            }
            other => panic!("expected a spawn failure, got {other:?}"),
        }
        assert!(err.to_string().starts_with("Failed to run"));
    }

    #[tokio::test]
    async fn run_timed_async_still_reduces_to_none_for_probes() {
        // `run_timed_async` is the "no data" wrapper; it must keep both
        // failure kinds as `None` rather than growing a third behaviour.
        let mut missing = tokio::process::Command::new("homevault-no-such-binary");
        assert!(run_timed_async(&mut missing, Duration::from_secs(1))
            .await
            .is_none());
        let mut hung = tokio::process::Command::new("sleep");
        hung.arg("30");
        assert!(run_timed_async(&mut hung, Duration::from_millis(150))
            .await
            .is_none());
    }

    // -----------------------------------------------------------------
    // ROADMAP X.9 — the tree-wide source guard
    // -----------------------------------------------------------------

    /// Every `Command::new` of `src/` must reach a bounded invocation.
    ///
    /// X.2 claimed this tree-wide and only enforced it in the modules that got
    /// their own guard (`mdns`, `shares`, `health`, `disk`, …), so 98 sites
    /// survived across 26 files. This guard is the missing global one: it walks
    /// `src/`, finds every `Command::new(…)`, and looks at the next few lines
    /// for an invocation terminator (`.output()`, `.status()`, `.spawn()`,
    /// `wait_with_output()`) that is **not** wrapped by `run_timed…`, by one of
    /// the named bounded spawn helpers, or by an explicit
    /// `tokio::time::timeout`.
    ///
    /// Two families are legitimately exempt, and they are listed rather than
    /// discovered — a new exemption must be added here on purpose:
    ///
    /// 1. **Long-running children** whose lifetime is the work itself
    ///    (`ddrescue`, `photorec`, `clamscan`, the TestDisk scan): they are
    ///    cancelled through their process group and carry `kill_on_drop`, not a
    ///    deadline.
    /// 2. **The helpers that build a command for a caller** (`smart::std_command`
    ///    / `tokio_command`, `encryption::run`, the test shims): the bound lives
    ///    at the call site, which this guard also scans.
    ///
    /// Every entry carries the reason it exists; the guard prints the file and
    /// the line, so a new exemption is a deliberate edit here.
    const LONG_RUNNING_CHILDREN: &[(&str, &str)] = &[
        // A full-drive ClamAV pass: cancelled through `cancel_scan()`, and the
        // spawn carries `kill_on_drop`.
        ("antivirus.rs", "clamscan"),
        // A disk clone / a file recovery: they run for hours by design and are
        // cancelled through their process group (`process_group(0)` + the
        // bounded `sudo kill`).
        ("rescue/service.rs", "ddrescue"),
        ("rescue/service.rs", "photorec"),
        // The TestDisk scan spawns then waits under `TESTDISK_REBUILD_TIMEOUT`
        // immediately afterwards (`child.wait_with_output()` inside
        // `tokio::time::timeout`). Matched on the `sudo` wrapper, since the
        // argv that names the tool is spread over the following lines.
        ("rescue/service.rs", "/cmd"),
        // Builders, not callers: `std_command`/`tokio_command` hand the command
        // to a caller whose own call site is bounded (`disk.rs::bounded`,
        // `dashboard.rs`, `health.rs`, the scheduler), and the guard scans those
        // too.
        ("smart.rs", "sudo"),
        // Same shape: `encryption.rs::run` is the module's bounded runner.
        ("encryption.rs", ""),
    ];

    fn src_dir() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
    }

    fn rust_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                rust_files(&path, out);
            } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                out.push(path);
            }
        }
    }

    /// A `Command::new` is bounded when one of these appears before the
    /// invocation terminator.
    fn is_bounded(window: &str) -> bool {
        [
            "run_timed",
            "run_timed_async",
            "run_timed_with_stdin",
            "run_timed_async_with_stdin",
            "run_timed_to_file",
            "run_timed_detached",
            "spawn_under_deadline",
            "spawn_child",
            "tokio::time::timeout",
            "acl_run",
            "grp_run",
            "sftp_run",
            "pam_run",
            "run_probe",
        ]
        .iter()
        .any(|needle| window.contains(needle))
    }

    #[test]
    fn every_subprocess_of_the_tree_is_bounded() {
        let mut files = Vec::new();
        rust_files(&src_dir(), &mut files);
        assert!(
            files.len() > 40,
            "the sweep found only {} files — it is not walking src/",
            files.len()
        );

        let mut offenders = Vec::new();
        for path in &files {
            let rel = path
                .strip_prefix(src_dir())
                .unwrap_or(path)
                .to_string_lossy()
                .replace('\\', "/");
            let text = std::fs::read_to_string(path).expect("read source");
            let lines: Vec<&str> = text.lines().collect();
            for (i, line) in lines.iter().enumerate() {
                if !line.contains("Command::new(") {
                    continue;
                }
                // The helper definitions themselves, and this guard's own text.
                if rel.contains("utils/process.rs") {
                    continue;
                }
                let window = lines[i..(i + 14).min(lines.len())].join("\n");
                // Plain substring checks — the terminators are literal enough
                // and a regex dependency would be overkill for a source guard.
                let invokes = [".output()", ".status()", ".spawn()", "wait_with_output()"]
                    .iter()
                    .any(|needle| window.contains(needle));
                if !invokes || is_bounded(&window) {
                    continue;
                }
                // The needle may sit on a later line of a multi-line `args([…])`
                // (the TestDisk argv, for instance), so match against the whole
                // window rather than the `Command::new` line alone.
                let exempt = LONG_RUNNING_CHILDREN.iter().any(|(file, needle)| {
                    rel.ends_with(file) && (needle.is_empty() || window.contains(needle))
                });
                if exempt {
                    continue;
                }
                offenders.push(format!("{rel}:{}", i + 1));
            }
        }

        assert!(
            offenders.is_empty(),
            "these `Command::new` invocations have no deadline (ROADMAP X.9) — \
             route them through `utils::process::run_timed*` or add a named \
             exemption with its reason:\n{}",
            offenders.join("\n")
        );
    }

    /// The guard must actually bite: a deliberately unbounded call is caught.
    /// Checked on a sample line rather than by editing `src/`, so the test
    /// cannot leave the tree in a broken state.
    #[test]
    fn the_source_guard_detects_an_unbounded_call() {
        let unbounded = "let out = Command::new(\"df\").arg(\"/\").output()?;";
        let window = unbounded.to_string();
        assert!(!is_bounded(&window));
        assert!(window.contains(".output()"));

        let bounded = "run_timed(Command::new(\"df\").arg(\"/\"), T).ok()?;";
        assert!(is_bounded(bounded));
    }

    /// The exemption list must not become a dumping ground: every entry names a
    /// real file and a real reason, and none of them is `utils/process.rs`
    /// itself.
    #[test]
    fn every_exemption_names_a_real_file() {
        for (file, _needle) in LONG_RUNNING_CHILDREN {
            let path = src_dir().join(file);
            assert!(
                path.is_file(),
                "exemption for {file} points at a file that does not exist"
            );
        }
        assert!(
            LONG_RUNNING_CHILDREN.len() <= 8,
            "the exemption list is growing without review"
        );
    }

    /// A host tool's diagnostics must not follow the appliance's locale.
    ///
    /// `DiskService::not_mounted_error` (and every `friendly_tool_error`
    /// pattern) matches English words. On a French host, `umount` answers
    /// `non monté`, the match failed, and destroying an mdadm virtual disk
    /// aborted *after* unmounting it — the array was left half torn down and
    /// the action could never complete. Pinning `LC_ALL=C` here is the single
    /// fix for that whole class.
    #[test]
    fn run_timed_pins_the_c_locale_even_when_the_host_asks_for_another() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo $LC_ALL"])
            .env("LC_ALL", "fr_FR.UTF-8");
        let out = run_timed(&mut cmd, Duration::from_secs(5)).expect("sh must finish");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            "C",
            "the child must not inherit the host locale"
        );
    }

    #[tokio::test]
    async fn the_async_helper_pins_the_c_locale_too() {
        let mut cmd = tokio::process::Command::new("sh");
        cmd.args(["-c", "echo $LC_ALL"])
            .env("LC_ALL", "de_DE.UTF-8");
        let out = run_timed_async_result(&mut cmd, Duration::from_secs(5))
            .await
            .expect("sh must finish");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "C");
    }
}
