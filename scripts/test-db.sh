#!/usr/bin/env bash
# Starts Postgres, MySQL 5.7 and 8.4, MariaDB, Elasticsearch, MongoDB and an sshd in Docker for the db-exec and siesta-cli integration tests.
# Containers stay running afterwards; `scripts/test-db.sh --down` stops and removes them.
set -euo pipefail
cd "$(dirname "$0")/.."

if [[ "${1:-}" == "--down" ]]; then
    exec docker compose down -v
fi

# The emulated MySQL 5.7 (no arm64 image) sometimes crashes at start: a fresh container, a few tries.
for try in 1 2 3 4 5; do
    docker compose up -d --wait mysql57 && break
    [[ $try == 5 ]] && exit 1
    docker compose rm -sfv mysql57
done
docker compose up -d --build --wait
# A second database per server for the per-file database tests (idempotent: containers outlive runs).
docker compose exec -T postgres psql -U siesta -d siesta -tAc "SELECT 1 FROM pg_database WHERE datname = 'siesta_b'" | grep -q 1 \
    || docker compose exec -T postgres psql -U siesta -d siesta -c "CREATE DATABASE siesta_b"
docker compose exec -T mariadb mariadb -uroot -psiesta -e "CREATE DATABASE IF NOT EXISTS siesta_b; GRANT ALL ON siesta_b.* TO 'siesta'@'%'"
for old in mysql57 mariadb103; do
    docker compose exec -T "$old" mysql -uroot -psiesta -e "CREATE DATABASE IF NOT EXISTS siesta_b; GRANT ALL ON siesta_b.* TO 'siesta'@'%'"
done
export SIESTA_TEST_PG_URL="postgres://siesta:siesta@127.0.0.1:25432/siesta"
export SIESTA_TEST_MYSQL_URL="mysql://siesta:siesta@127.0.0.1:23306/siesta"
export SIESTA_TEST_ES_URL="http://elastic:siesta@127.0.0.1:29200"
export SIESTA_TEST_MONGO_URL="mongodb://siesta:siesta@127.0.0.1:27018/siesta?authSource=admin"
cargo test -p db-exec -p siesta-cli -- --include-ignored "$@"

# Compare MySQL agent reads and exports with native syntax on both server generations.
# The main run above already exercises these cases on MariaDB.
for url in "mysql://siesta:siesta@127.0.0.1:23384/siesta?ssl-mode=REQUIRED" "mysql://siesta:siesta@127.0.0.1:23357/siesta?ssl-mode=DISABLED"; do
    SIESTA_TEST_MYSQL_URL="$url" cargo test -p siesta-cli --test db -- --ignored mysql_compat:: --test-threads=1
done

# The MySQL tests again on the old servers. MySQL 5.7 has no TLS cipher in common with rustls.
for url in "mysql://siesta:siesta@127.0.0.1:23357/siesta?ssl-mode=DISABLED" "mysql://siesta:siesta@127.0.0.1:23303/siesta"; do
    echo "== $url"
    SIESTA_TEST_MYSQL_URL="$url" cargo test -p db-exec --test mysql --test export --test schema -- --include-ignored --skip elastic --skip mongo "$@"
done
