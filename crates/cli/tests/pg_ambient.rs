//! A Postgres connection gets no password from `~/.pgpass` or `PGPASSWORD`. A fake server asks for
//! a clear-text password and keeps what it was sent. Alone in its file: it changes the environment.

use std::io::{Read, Write};

#[test]
fn ambient_postgres_passwords_are_not_sent() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("config/connections")).unwrap();
    std::fs::write(dir.path().join(".pgpass"), "*:*:*:*:from-pgpass\n").unwrap();
    unsafe {
        std::env::set_var("HOME", dir.path());
        std::env::set_var("PGPASSWORD", "from-env");
        std::env::set_var("SIESTA_CONFIG_DIR", dir.path().join("config"));
        std::env::set_var("SIESTA_DATA_DIR", dir.path().join("data"));
        db_exec::forget_pg_env();
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (mut c, _) = listener.accept().unwrap();
        // A message: an optional type byte, then a length that counts itself.
        let read = |c: &mut std::net::TcpStream, typed: bool| {
            let mut head = vec![0; if typed { 5 } else { 4 }];
            c.read_exact(&mut head).unwrap();
            let len = u32::from_be_bytes(head[head.len() - 4..].try_into().unwrap()) as usize;
            let mut body = vec![0; len - 4];
            c.read_exact(&mut body).unwrap();
            body
        };
        // SSLRequest → "no", then the startup message → AuthenticationCleartextPassword.
        read(&mut c, false);
        c.write_all(b"N").unwrap();
        read(&mut c, false);
        c.write_all(&[b'R', 0, 0, 0, 8, 0, 0, 0, 3]).unwrap();
        read(&mut c, true)
    });
    std::fs::write(dir.path().join("config/connections/fake.json"), format!(r#"{{"driver": "postgres", "host": "127.0.0.1", "port": {port}, "user": "u"}}"#)).unwrap();
    let args = ["siesta", "connections", "test", "fake", "--output", "json"].map(String::from);
    assert_eq!(siesta_cli::run_with(args, &mut vec![]), 2);
    assert_eq!(server.join().unwrap(), b"\0");
}
