#!/usr/bin/env bash
# Installs PostgreSQL on Raspberry Pi OS (Raspbian / Debian) for the streambot
# user database. Safe to run multiple times.
#
# The streambot connects through the local unix socket with peer auth, so no
# password is created or stored: the database role has the same name as the
# Linux user that runs the streambot service.
#
# Usage: bash install_postgres.sh [linux-user] [database]
set -euo pipefail

DB_USER="${1:-$USER}"
DB_NAME="${2:-streambot}"

if [[ ! "$DB_USER" =~ ^[a-z_][a-z0-9_-]*$ ]]; then
  echo "invalid user name: $DB_USER" >&2
  exit 1
fi

if [[ ! "$DB_NAME" =~ ^[a-z_][a-z0-9_]*$ ]]; then
  echo "invalid database name: $DB_NAME" >&2
  exit 1
fi

echo "[1/5] Installing PostgreSQL..."
sudo apt-get update -qq
sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -qq postgresql postgresql-contrib

echo "[2/5] Enabling PostgreSQL service..."
sudo systemctl enable --now postgresql

# Wait until the server accepts connections (first start initialises the cluster).
for _ in $(seq 1 30); do
  if sudo -u postgres pg_isready -q; then
    break
  fi
  sleep 1
done

if ! sudo -u postgres pg_isready -q; then
  echo "PostgreSQL did not become ready" >&2
  exit 1
fi

echo "[3/5] Creating role '$DB_USER'..."
if ! sudo -u postgres psql -tAc "SELECT 1 FROM pg_roles WHERE rolname = '$DB_USER'" | grep -q 1; then
  sudo -u postgres psql -q -c "CREATE ROLE \"$DB_USER\" LOGIN"
else
  echo "role already exists"
fi

echo "[4/5] Creating database '$DB_NAME'..."
if ! sudo -u postgres psql -tAc "SELECT 1 FROM pg_database WHERE datname = '$DB_NAME'" | grep -q 1; then
  sudo -u postgres createdb -O "$DB_USER" "$DB_NAME"
else
  echo "database already exists"
fi

echo "[5/5] Applying Raspberry Pi friendly settings..."
# Keep memory usage low; the Pi also runs OBS helpers, redis, ollama, ...
sudo -u postgres psql -q <<'SQL'
ALTER SYSTEM SET shared_buffers = '64MB';
ALTER SYSTEM SET work_mem = '4MB';
ALTER SYSTEM SET maintenance_work_mem = '32MB';
ALTER SYSTEM SET max_connections = '30';
-- Fewer SD card writes. A crash can lose the last few hundred ms of commits,
-- but never corrupts the database.
ALTER SYSTEM SET synchronous_commit = 'off';
ALTER SYSTEM SET wal_writer_delay = '500ms';
SQL
sudo systemctl restart postgresql

echo "Done."
echo
echo "Verify:"
echo "  sudo -u $DB_USER psql -d $DB_NAME -c 'SELECT version();'"
echo
echo "The streambot connects automatically (socket /var/run/postgresql, database 'streambot',"
echo "user = the Linux user running the bot). Other settings can be set in integrations.json under \"postgres\"."
