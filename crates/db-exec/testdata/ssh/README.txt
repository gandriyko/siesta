Test-only ed25519 keypair for the SSH tunnel tests (crates/db-exec/tests/ssh.rs).
It is accepted only by the sshd container of docker-compose.yml, published on 127.0.0.1:22222.
Never use it anywhere else.
