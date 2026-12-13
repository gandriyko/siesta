//! SSH tunnels: the system `ssh -N -L` as a child process (keys, ssh-agent, `~/.ssh/config`,
//! known_hosts work as in a terminal; no password, never a prompt).
//!
//! [`open`] returns an `Arc<Tunnel>`: the same one for the same target while it lives and its
//! `ssh` has not exited. The last drop kills `ssh`. If Siesta is killed hard, the `ssh` child may
//! stay until its ServerAlive probes find the far side gone.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use db_conn::SshDest;
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, Command};

use crate::{ConnectReason, DbError};

/// Keeps the tail of the `ssh` stderr: enough for the reason, bounded for a chatty `-v` config.
const STDERR_LIMIT: usize = 8 * 1024;
const POLL: Duration = Duration::from_millis(50);
/// Env var for tests (and odd setups): an ssh config file passed as `-F`.
pub(crate) const CONFIG_ENV: &str = "SIESTA_SSH_CONFIG";

/// A running `ssh -L`. Connect to `127.0.0.1:local_port` to reach the remote target.
#[derive(Debug)]
pub(crate) struct Tunnel {
    local_port: u16,
    child: Mutex<Child>,
}

impl Tunnel {
    pub(crate) fn local_port(&self) -> u16 {
        self.local_port
    }

    /// Whether `ssh` still runs.
    fn alive(&self) -> bool {
        matches!(self.child.lock().unwrap().try_wait(), Ok(None))
    }

    #[cfg(test)]
    fn pid(&self) -> Option<u32> {
        self.child.lock().unwrap().id()
    }
}

/// (program, ssh destination, remote host, remote port, config file)
type Key = (PathBuf, String, String, u16, Option<String>);
type Slot = Arc<tokio::sync::Mutex<Weak<Tunnel>>>;

fn registry() -> &'static Mutex<HashMap<Key, Slot>> {
    static R: OnceLock<Mutex<HashMap<Key, Slot>>> = OnceLock::new();
    R.get_or_init(Default::default)
}

/// `ssh` from `PATH`, else `/usr/bin/ssh` (an app started from Finder has a minimal `PATH`).
fn find_ssh(path: Option<OsString>) -> PathBuf {
    path.into_iter()
        .flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .map(|d| d.join("ssh"))
        .find(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from("/usr/bin/ssh"))
}

/// The tunnel to `remote_host:remote_port` (as the SSH server sees it) through `dest`: reuses a
/// live one, else starts `ssh`. `timeout` covers `ssh` auth and the forward becoming ready.
pub(crate) async fn open(dest: &SshDest, remote_host: &str, remote_port: u16, timeout: Duration) -> Result<Arc<Tunnel>, DbError> {
    let config = std::env::var(CONFIG_ENV).ok().filter(|c| !c.is_empty());
    open_with_program(&find_ssh(std::env::var_os("PATH")), config.as_deref(), dest, remote_host, remote_port, timeout).await
}

/// [`open`] with an explicit `ssh` program and config file (tests point it at a fake).
pub(crate) async fn open_with_program(program: &Path, config: Option<&str>, dest: &SshDest, remote_host: &str, remote_port: u16, timeout: Duration) -> Result<Arc<Tunnel>, DbError> {
    let key: Key = (program.to_path_buf(), dest.destination(), remote_host.to_string(), remote_port, config.map(str::to_string));
    let slot = registry().lock().unwrap().entry(key).or_default().clone();
    // One start at a time per target: a second caller waits and then reuses the first one's tunnel.
    let mut live = slot.lock().await;
    if let Some(t) = live.upgrade().filter(|t| t.alive()) {
        return Ok(t);
    }
    let deadline = Instant::now() + timeout;
    let mut attempt = start(program, config, dest, remote_host, remote_port, timeout, deadline).await;
    if matches!(&attempt, Err(Failure::Exited(err)) if forward_failed(err)) {
        attempt = start(program, config, dest, remote_host, remote_port, timeout, deadline).await;
    }
    let tunnel = attempt.map_err(|f| f.into_error(&dest.destination(), timeout))?;
    let tunnel = Arc::new(tunnel);
    *live = Arc::downgrade(&tunnel);
    Ok(tunnel)
}

enum Failure {
    /// `ssh` exited; its stderr.
    Exited(String),
    TimedOut,
    Spawn(String),
}

impl Failure {
    fn into_error(self, dest: &str, timeout: Duration) -> DbError {
        let (message, connect_reason) = match self {
            Failure::Exited(stderr) => (failure_message(dest, &stderr), ConnectReason::network(&stderr)),
            Failure::TimedOut => (timeout_message(dest, timeout), ConnectReason::Timeout),
            Failure::Spawn(e) => (format!("SSH tunnel via {dest} failed: can't run ssh: {e}"), ConnectReason::Other),
        };
        DbError { message, connect_reason: Some(connect_reason), connection_lost: true, ..Default::default() }
    }
}

/// Whether the stderr says the local forward could not be set up (the port was taken in the gap).
fn forward_failed(stderr: &str) -> bool {
    ["Address already in use", "Could not request local forwarding", "cannot listen to port", "forwarding failed"].iter().any(|m| stderr.contains(m))
}

/// A free local port: bound, read, released.
async fn pick_port() -> std::io::Result<u16> {
    Ok(TcpListener::bind("127.0.0.1:0").await?.local_addr()?.port())
}

/// One `ssh` start: port pick, spawn, readiness polling until `deadline`.
async fn start(program: &Path, config: Option<&str>, dest: &SshDest, remote_host: &str, remote_port: u16, timeout: Duration, deadline: Instant) -> Result<Tunnel, Failure> {
    let local_port = pick_port().await.map_err(|e| Failure::Spawn(e.to_string()))?;
    let secs = timeout.as_millis().div_ceil(1000).max(1) as u64;
    let mut child = Command::new(program)
        .args(argv(dest, remote_host, remote_port, local_port, secs, config))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| Failure::Spawn(e.to_string()))?;
    let (stderr, reader) = capture(child.stderr.take());
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            return Err(Failure::Exited(exit_text(&stderr, reader, status).await));
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(Failure::TimedOut);
        }
        if let Ok(Ok(probe)) = tokio::time::timeout(left, TcpStream::connect(("127.0.0.1", local_port))).await {
            drop(probe);
            // A listener that is not ours (the port taken in the gap) must not pass as the tunnel.
            if let Ok(Some(status)) = child.try_wait() {
                return Err(Failure::Exited(exit_text(&stderr, reader, status).await));
            }
            return Ok(Tunnel { local_port, child: Mutex::new(child) });
        }
        tokio::time::sleep(POLL.min(left)).await;
    }
}

/// Reads `ssh`'s stderr in a task into a buffer that keeps the last [`STDERR_LIMIT`] bytes.
fn capture(pipe: Option<tokio::process::ChildStderr>) -> (Arc<Mutex<Vec<u8>>>, Option<tokio::task::JoinHandle<()>>) {
    let buf = Arc::new(Mutex::new(Vec::new()));
    let task = pipe.map(|mut p| {
        let buf = buf.clone();
        tokio::spawn(async move {
            let mut chunk = [0u8; 1024];
            while let Ok(n) = p.read(&mut chunk).await {
                if n == 0 {
                    break;
                }
                let mut b = buf.lock().unwrap();
                b.extend_from_slice(&chunk[..n]);
                if b.len() > STDERR_LIMIT {
                    let cut = b.len() - STDERR_LIMIT;
                    b.drain(..cut);
                }
            }
        })
    });
    (buf, task)
}

/// The stderr of an exited `ssh` (waits briefly for the reader to reach EOF), or its exit status when silent.
async fn exit_text(buf: &Mutex<Vec<u8>>, reader: Option<tokio::task::JoinHandle<()>>, status: ExitStatus) -> String {
    if let Some(r) = reader {
        let _ = tokio::time::timeout(Duration::from_millis(500), r).await;
    }
    let text = String::from_utf8_lossy(&buf.lock().unwrap()).into_owned();
    if text.trim().is_empty() { format!("ssh exited with {status}") } else { text }
}

/// The `ssh` arguments (without the program), see the plan: no prompts, fail on a failed forward,
/// keepalive, no multiplexing (a ControlMaster from the user's config would outlive the child), `-F` when a config file is given, a local-only forward, `--` before the destination.
pub(crate) fn argv(dest: &SshDest, remote_host: &str, remote_port: u16, local_port: u16, connect_timeout_secs: u64, config: Option<&str>) -> Vec<String> {
    let mut a: Vec<String> = ["-N", "-T", "-o", "BatchMode=yes", "-o", "ExitOnForwardFailure=yes", "-o", "ServerAliveInterval=30", "-o", "ServerAliveCountMax=3", "-o", "ControlPath=none"].map(String::from).into();
    a.extend(["-o".into(), format!("ConnectTimeout={connect_timeout_secs}")]);
    if let Some(c) = config {
        a.extend(["-F".into(), c.into()]);
    }
    let host = if remote_host.contains(':') && !remote_host.starts_with('[') { format!("[{remote_host}]") } else { remote_host.to_string() };
    a.extend(["-L".into(), format!("127.0.0.1:{local_port}:{host}:{remote_port}"), "--".into(), dest.destination()]);
    a
}

/// The last few non-empty stderr lines, joined.
fn tail(stderr: &str) -> String {
    let lines: Vec<&str> = stderr.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    lines[lines.len().saturating_sub(5)..].join("\n")
}

/// The error text for an `ssh` that exited, with a hint for the two common causes.
fn failure_message(dest: &str, stderr: &str) -> String {
    let mut m = format!("SSH tunnel via {dest} failed: {}", tail(stderr));
    if stderr.contains("Host key verification failed") {
        m.push_str(&format!("\nRun `ssh {dest}` once in a terminal to check and accept the host key."));
    }
    if stderr.contains("Permission denied") {
        m.push_str("\nSiesta uses your SSH keys and ssh-agent; passwords are not supported.");
    }
    m
}

fn timeout_message(dest: &str, timeout: Duration) -> String {
    let ms = timeout.as_millis();
    let secs = if ms.is_multiple_of(1000) { (ms / 1000).to_string() } else { format!("{:.1}", ms as f64 / 1000.0) };
    format!("SSH tunnel via {dest} did not open in {secs} s")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn dest(spec: &str) -> SshDest {
        db_conn::ssh_destination(spec).unwrap()
    }

    #[test]
    fn argv_is_exact() {
        let base = |extra: &[&str], l: &str, d: &str| -> Vec<String> {
            let mut v: Vec<String> = ["-N", "-T", "-o", "BatchMode=yes", "-o", "ExitOnForwardFailure=yes", "-o", "ServerAliveInterval=30", "-o", "ServerAliveCountMax=3", "-o", "ControlPath=none", "-o", "ConnectTimeout=10"].map(String::from).into();
            v.extend(extra.iter().map(|s| s.to_string()));
            v.extend(["-L".into(), l.into(), "--".into(), d.into()]);
            v
        };
        assert_eq!(argv(&dest("bastion"), "db", 5432, 40000, 10, None), base(&[], "127.0.0.1:40000:db:5432", "bastion"));
        assert_eq!(argv(&dest("deploy@b.example.com:2222"), "localhost", 3306, 1, 10, None), base(&[], "127.0.0.1:1:localhost:3306", "ssh://deploy@b.example.com:2222"));
        assert_eq!(argv(&dest("u@b"), "2001:db8::5", 5432, 7, 10, None), base(&[], "127.0.0.1:7:[2001:db8::5]:5432", "u@b"));
        assert_eq!(argv(&dest("u@b"), "[::1]", 5432, 7, 10, None), base(&[], "127.0.0.1:7:[::1]:5432", "u@b"));
        assert_eq!(argv(&dest("b"), "db", 5432, 7, 10, Some("/tmp/c")), base(&["-F", "/tmp/c"], "127.0.0.1:7:db:5432", "b"));
        // The destination stays after `--`.
        let a = argv(&dest("b"), "db", 1, 2, 10, None);
        assert_eq!(&a[a.len() - 2..], ["--", "b"]);
    }

    #[test]
    fn error_texts() {
        let hk = failure_message("b", "Warning: x\nHost key verification failed.\n");
        assert!(hk.starts_with("SSH tunnel via b failed: Warning: x\nHost key verification failed."), "{hk}");
        assert!(hk.contains("Run `ssh b` once in a terminal to check and accept the host key."), "{hk}");
        let pd = failure_message("u@b", "u@b: Permission denied (publickey).\n");
        assert!(pd.contains("passwords are not supported") && !pd.contains("host key"), "{pd}");
        assert_eq!(failure_message("b", "ssh: Could not resolve hostname b\n"), "SSH tunnel via b failed: ssh: Could not resolve hostname b");
        let long: String = (1..=20).map(|i| format!("line{i}\n")).collect();
        assert_eq!(tail(&long), "line16\nline17\nline18\nline19\nline20");
        assert_eq!(timeout_message("b", Duration::from_secs(5)), "SSH tunnel via b did not open in 5 s");
        assert_eq!(timeout_message("b", Duration::from_millis(1500)), "SSH tunnel via b did not open in 1.5 s");
        assert!(forward_failed("bind [127.0.0.1]:1: Address already in use\nchannel_setup_fwd_listener_tcpip: cannot listen to port: 1"));
        assert!(!forward_failed("Permission denied"));
    }

    #[test]
    fn binary_lookup() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(find_ssh(Some(dir.path().as_os_str().to_owned())), PathBuf::from("/usr/bin/ssh"));
        assert_eq!(find_ssh(None), PathBuf::from("/usr/bin/ssh"));
        std::fs::write(dir.path().join("ssh"), "").unwrap();
        assert_eq!(find_ssh(Some(dir.path().as_os_str().to_owned())), dir.path().join("ssh"));
    }

    fn have(cmd: &str) -> bool {
        std::process::Command::new(cmd).arg("--version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok()
    }

    /// Writes an executable `/bin/sh` script (a fake `ssh`).
    fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    /// Finds the local port in `-L 127.0.0.1:<port>:host:port`, then `exec`s a python TCP listener on it.
    const LISTEN: &str = r#"
while [ $# -gt 0 ]; do
  if [ "$1" = "-L" ]; then spec="$2"; fi
  shift
done
port=$(echo "$spec" | cut -d: -f2)
exec python3 -c 'import socket,sys,time
s=socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind(("127.0.0.1", int(sys.argv[1]))); s.listen(5)
while True:
    c,_=s.accept(); c.close()' "$port"
"#;

    fn gone(pid: u32) -> bool {
        // A killed child may stay a zombie until tokio reaps it: that counts as gone.
        for _ in 0..100 {
            let out = std::process::Command::new("ps").args(["-o", "stat=", "-p", &pid.to_string()]).output().unwrap();
            let stat = String::from_utf8_lossy(&out.stdout);
            if stat.trim().is_empty() || stat.trim().starts_with('Z') {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }

    const T: Duration = Duration::from_secs(5);

    #[tokio::test]
    async fn ready_reuse_replace_and_kill_on_drop() {
        if !have("python3") {
            eprintln!("skipped: python3 missing");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let ssh = script(dir.path(), "ssh", LISTEN);
        let d = dest("fake-ready");
        let a = open_with_program(&ssh, None, &d, "db", 5432, T).await.unwrap();
        assert!(TcpStream::connect(("127.0.0.1", a.local_port())).await.is_ok());
        // Same target while alive: the same tunnel. Another target: another one.
        let b = open_with_program(&ssh, None, &d, "db", 5432, T).await.unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        let other = open_with_program(&ssh, None, &d, "db", 5433, T).await.unwrap();
        assert!(!Arc::ptr_eq(&a, &other));
        let (pid_a, pid_other) = (a.pid().unwrap(), other.pid().unwrap());
        // A dead ssh is replaced.
        a.child.lock().unwrap().start_kill().unwrap();
        for _ in 0..100 {
            if !a.alive() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!a.alive());
        let c = open_with_program(&ssh, None, &d, "db", 5432, T).await.unwrap();
        assert!(!Arc::ptr_eq(&a, &c) && c.alive());
        assert!(TcpStream::connect(("127.0.0.1", c.local_port())).await.is_ok());
        // The last drop kills ssh.
        let pid_c = c.pid().unwrap();
        drop((a, b, c, other));
        assert!(gone(pid_c) && gone(pid_other) && gone(pid_a));
        // A dropped tunnel is not reused.
        let again = open_with_program(&ssh, None, &d, "db", 5432, T).await.unwrap();
        assert_ne!(again.pid().unwrap(), pid_c);
    }

    #[tokio::test]
    async fn failure_has_the_text_and_the_hint() {
        let dir = tempfile::tempdir().unwrap();
        let ssh = script(dir.path(), "ssh", "echo 'Host key verification failed.' >&2\nexit 255");
        let e = open_with_program(&ssh, None, &dest("u@fake-fail"), "db", 1, T).await.unwrap_err();
        assert!(e.connection_lost);
        assert!(e.message.starts_with("SSH tunnel via u@fake-fail failed: Host key verification failed."), "{}", e.message);
        assert!(e.message.contains("Run `ssh u@fake-fail` once in a terminal"), "{}", e.message);
        // A silent failure reports the exit status.
        let silent = script(dir.path(), "silent", "exit 3");
        let e = open_with_program(&silent, None, &dest("fake-silent"), "db", 1, T).await.unwrap_err();
        assert!(e.message.contains("exit status: 3"), "{}", e.message);
        // A missing program.
        let e = open_with_program(&dir.path().join("none"), None, &dest("fake-none"), "db", 1, T).await.unwrap_err();
        assert!(e.message.contains("can't run ssh"), "{}", e.message);
    }

    #[tokio::test]
    async fn no_listener_times_out_and_ssh_is_killed() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let ssh = script(dir.path(), "ssh", &format!("echo $$ > '{}'\nexec sleep 1000", pidfile.display()));
        let t0 = Instant::now();
        let e = open_with_program(&ssh, None, &dest("fake-hang"), "db", 1, Duration::from_millis(600)).await.unwrap_err();
        assert!(t0.elapsed() < Duration::from_secs(3));
        assert!(e.connection_lost);
        assert_eq!(e.message, "SSH tunnel via fake-hang did not open in 0.6 s");
        let pid: u32 = std::fs::read_to_string(&pidfile).unwrap().trim().parse().unwrap();
        assert!(gone(pid));
    }

    #[tokio::test]
    async fn forward_failure_retries_once() {
        if !have("python3") {
            eprintln!("skipped: python3 missing");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("tried");
        let body = format!("if [ ! -e '{m}' ]; then touch '{m}'; echo 'bind [127.0.0.1]:1: Address already in use' >&2; exit 255; fi\n{LISTEN}", m = marker.display());
        let ssh = script(dir.path(), "ssh", &body);
        let t = open_with_program(&ssh, None, &dest("fake-retry"), "db", 1, T).await.unwrap();
        assert!(TcpStream::connect(("127.0.0.1", t.local_port())).await.is_ok());
        // Twice in a row is an error.
        let always = script(dir.path(), "always", "echo 'Address already in use' >&2; exit 255");
        let e = open_with_program(&always, None, &dest("fake-retry2"), "db", 1, T).await.unwrap_err();
        assert!(e.message.contains("Address already in use"), "{}", e.message);
    }

    #[tokio::test]
    async fn config_file_is_passed_to_ssh() {
        let dir = tempfile::tempdir().unwrap();
        let args = dir.path().join("args");
        let ssh = script(dir.path(), "ssh", &format!("echo \"$@\" > '{}'\necho boom >&2\nexit 1", args.display()));
        let _ = open_with_program(&ssh, Some("/x/conf"), &dest("fake-cfg"), "db", 1, T).await.unwrap_err();
        assert!(std::fs::read_to_string(&args).unwrap().contains("-F /x/conf -L 127.0.0.1:"));
    }
}
