#!/bin/bash
set -euo pipefail

# Applies migrations/*.sql (buzz-relay's own schema, 31 files as of this
# writing) in order against DATABASE_URL. Verified locally against a
# throwaway postgres:16 Docker container -- no Supabase-specific
# dependencies (unlike legal-agent-harness's Native-AI schema copy, which
# needed an auth-schema shim; buzz-relay's own migrations don't reference
# Supabase's auth.* at all), but 0007_nip_rs_retention.sql does a
# `LOCK TABLE ... IN SHARE ROW EXCLUSIVE MODE` that only makes sense (and
# only succeeds) inside a real transaction -- each file below runs via
# --single-transaction, matching how sqlx migrate (the tool this repo's own
# CI presumably uses) wraps each migration in its own transaction by
# default. Confirmed: plain `psql -f` without this let that LOCK TABLE
# statement fail *silently* (psql doesn't exit non-zero on a mid-script
# statement failure unless ON_ERROR_STOP is set) -- worth knowing if anyone
# ever applies these some other way.
#
# For the shared Cloud SQL instance from legal-agent-harness's
# scripts/provision-gcp.sh, connect through the Cloud SQL Auth Proxy first
# (this script doesn't manage that):
#   cloud-sql-proxy <INSTANCE_CONNECTION_NAME> &
#   DATABASE_URL=postgresql://app_user:<password>@127.0.0.1:5432/buzz_relay ./scripts/apply-relay-migrations.sh

if [ -z "${DATABASE_URL:-}" ]; then
  echo "ERROR: export DATABASE_URL first, e.g.:" >&2
  echo "  DATABASE_URL=postgres://buzz:buzz_dev@127.0.0.1:5433/buzz $0" >&2
  exit 1
fi

cd "$(dirname "$0")/.."

for f in migrations/*.sql; do
  echo "Applying ${f}..."
  psql "${DATABASE_URL}" -v ON_ERROR_STOP=1 --single-transaction -f "${f}"
done

echo "Done."
