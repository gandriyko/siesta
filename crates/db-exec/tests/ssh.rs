//! SSH tunnel tests. Need the sshd container and Postgres / MariaDB: `scripts/test-db.sh`.
//! `SIESTA_SSH_CONFIG` is process-wide, so every test holds `LOCK` and sets its own config.
mod common;

use std::process::Command;
use std::time::{Duration, Instant};

use common::*;
use db_conn::Driver;
use db_exec::Session;

static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const KEY: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/ssh/siesta_test_only_ed25519");


/// A temp dir with the test key (mode 0600), an empty known_hosts and an ssh config (dropping it deletes them).
/// `extra` lines go into the `Host siesta-test` block; the process env points at the config.
fn setup(user: &str, strict: &str, extra: &str) -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("key");
    std::fs::copy(KEY, &key).unwrap();
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
    let known = dir.path().join("known_hosts");
    std::fs::write(&known, "").unwrap();
    let cfg = format!(
        "Host siesta-test\n  HostName 127.0.0.1\n  Port 22222\n  User {user}\n  IdentityFile {}\n  IdentitiesOnly yes\n  UserKnownHostsFile {}\n  StrictHostKeyChecking {strict}\n{extra}",
        key.display(),
        known.display()
    );
    std::fs::write(dir.path().join("config"), cfg).unwrap();
    unsafe { std::env::set_var("SIESTA_SSH_CONFIG", dir.path().join("config")) };
    dir
}

fn tunnel_conn(driver: Driver) -> db_conn::Connection {
    let mut c = connection(driver);
    let (host, port, scheme) = if driver == Driver::Postgres { ("postgres", 5432, "postgres") } else { ("mariadb", 3306, "mysql") };
    c.url = Some(format!("{scheme}://siesta:siesta@{host}:{port}/siesta"));
    c.ssh = Some("siesta-test".into());
    c
}

/// Process ids of the `ssh -L` children that forward to `target` (`host:port`).
fn ssh_pids(target: &str) -> Vec<u32> {
    let out = Command::new("pgrep").args(["-f", &format!("127\\.0\\.0\\.1:[0-9]+:{target}")]).output().unwrap();
    String::from_utf8_lossy(&out.stdout).lines().filter_map(|l| l.trim().parse().ok()).collect()
}

async fn wait_gone(target: &str) {
    let t = Instant::now();
    while !ssh_pids(target).is_empty() {
        assert!(t.elapsed() < Duration::from_secs(3), "ssh for {target} is still running: {:?}", ssh_pids(target));
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn open_tunnel(driver: Driver) -> Session {
    Session::open(&tunnel_conn(driver)).await.unwrap_or_else(|e| panic!("open through the tunnel: {e}"))
}

#[tokio::test]
#[ignore = "needs docker: scripts/test-db.sh"]
async fn postgres_through_the_tunnel_shares_and_ends_the_ssh_process() {
    let _g = LOCK.lock().await;
    let _s = setup("siesta", "accept-new", "");
    wait_gone("postgres:5432").await;
    let mut a = open_tunnel(Driver::Postgres).await;
    assert_eq!(texts(&run(&mut a, "SELECT 40 + 2").await), ["42"]);
    let mut b = open_tunnel(Driver::Postgres).await;
    assert_eq!(texts(&run(&mut b, "SELECT 'x'").await), ["x"]);
    assert_eq!(ssh_pids("postgres:5432").len(), 1, "two sessions share one ssh");
    a.close().await;
    assert_eq!(ssh_pids("postgres:5432").len(), 1, "still used by the other session");
    assert_eq!(texts(&run(&mut b, "SELECT 1").await), ["1"]);
    b.close().await;
    wait_gone("postgres:5432").await;
}

#[tokio::test]
#[ignore = "needs docker: scripts/test-db.sh"]
async fn mariadb_through_the_tunnel() {
    let _g = LOCK.lock().await;
    let _s = setup("siesta", "accept-new", "");
    let mut s = open_tunnel(Driver::MySql).await;
    assert_eq!(texts(&run(&mut s, "SELECT 40 + 2").await), ["42"]);
    drop(s);
    wait_gone("mariadb:3306").await;
}

#[tokio::test]
#[ignore = "needs docker: scripts/test-db.sh"]
async fn cancel_through_the_tunnel() {
    let _g = LOCK.lock().await;
    let _s = setup("siesta", "accept-new", "");
    let mut s = open_tunnel(Driver::Postgres).await;
    let handle = s.cancel_handle();
    let started = Instant::now();
    let (res, cancelled) = tokio::join!(try_run(&mut s, "SELECT pg_sleep(30)"), async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        handle.cancel().await
    });
    cancelled.unwrap();
    assert!(started.elapsed() < Duration::from_secs(5), "took {:?}", started.elapsed());
    assert_eq!(res.unwrap_err().code.as_deref(), Some("57014"));
    assert_eq!(texts(&run(&mut s, "SELECT 1").await), ["1"]);
}

#[tokio::test]
#[ignore = "needs docker: scripts/test-db.sh"]
async fn killed_ssh_reopens_through_a_new_tunnel_and_the_old_cancel_handle_works() {
    let _g = LOCK.lock().await;
    let _s = setup("siesta", "accept-new", "");
    wait_gone("postgres:5432").await;
    let mut s = open_tunnel(Driver::Postgres).await;
    let handle = s.cancel_handle();
    assert_eq!(texts(&run(&mut s, "SELECT 1").await), ["1"]);
    let old = ssh_pids("postgres:5432");
    assert_eq!(old.len(), 1);
    assert!(Command::new("pkill").args(["-f", "127\\.0\\.0\\.1:[0-9]+:postgres:5432"]).status().unwrap().success());
    wait_gone("postgres:5432").await;
    let out = run(&mut s, "SELECT 2").await;
    assert_eq!(texts(&out), ["2"]);
    assert!(out.notices.iter().any(|n| n.contains("Connection was lost and reopened; session state")), "{:?}", out.notices);
    let new = ssh_pids("postgres:5432");
    assert_eq!(new.len(), 1);
    assert_ne!(new, old, "a new ssh process");
    // The handle taken before the kill follows the new connection.
    let started = Instant::now();
    let (res, cancelled) = tokio::join!(try_run(&mut s, "SELECT pg_sleep(30)"), async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        handle.cancel().await
    });
    cancelled.unwrap();
    assert!(started.elapsed() < Duration::from_secs(5), "took {:?}", started.elapsed());
    assert_eq!(res.unwrap_err().code.as_deref(), Some("57014"));
}

#[tokio::test]
#[ignore = "needs docker: scripts/test-db.sh"]
async fn unknown_host_key_names_the_fix() {
    let _g = LOCK.lock().await;
    let _s = setup("siesta", "yes", "");
    let e = Session::open(&tunnel_conn(Driver::Postgres)).await.err().expect("unknown host key is refused");
    assert!(e.message.contains("Host key verification failed") && e.message.contains("Run `ssh siesta-test` once in a terminal"), "{e}");
}

#[tokio::test]
#[ignore = "needs docker: scripts/test-db.sh"]
async fn wrong_user_names_the_key_hint() {
    let _g = LOCK.lock().await;
    let _s = setup("nobody", "accept-new", "");
    let e = Session::open(&tunnel_conn(Driver::Postgres)).await.err().expect("a wrong user is refused");
    assert!(e.message.contains("Permission denied") && e.message.contains("passwords are not supported"), "{e}");
}
