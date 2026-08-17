#!/bin/bash
set -euo pipefail

# Deploys the buzz-relay dev-preview to Cloud Run, alongside legal-agent-
# harness in the same GCP project. Deploys the PUBLIC prebuilt image
# (ghcr.io/block/buzz:main, published by this repo's own docker.yml CI) --
# no local build step, no Docker required on the deploying machine.
#
# Prerequisites (in order):
#   1. legal-agent-harness/scripts/provision-gcp.sh (shared Cloud SQL
#      instance + buzz_relay database + GCS media bucket + Secret Manager
#      entries for shared-pg-db-password / buzz-relay-redis-url)
#   2. gcloud storage hmac create <compute-SA-email> --project <PROJECT_ID>
#      (provision-gcp.sh prints the exact command -- HMAC keys are only
#      shown once, so this has to be a manual step) -- then store the two
#      halves as Secret Manager secrets buzz-s3-access-key / buzz-s3-secret-key
#   3. DATABASE_URL=... ./scripts/apply-relay-migrations.sh against the
#      buzz_relay database (through the Cloud SQL Auth Proxy, or against a
#      local/test Postgres first)
#
# Verified LOCALLY end-to-end (Docker containers standing in for each real
# dependency: throwaway postgres:16 for Cloud SQL, the real Upstash Redis
# for REDIS_URL, a local MinIO for the S3 media backend) -- full boot
# sequence confirmed: Postgres connected, Redis pub/sub connected, media
# storage connected, git object-store conformance probe passed, WebSocket
# upgrade handshake returned the expected NIP-42 AUTH challenge frame. NOT
# yet run against real GCP (no gcloud on the machine this was written on).
#
# A few knobs below are best-effort, not independently verified against
# real GCS interop or a real public Cloud Run URL -- flagged inline where
# that's true. Sanity-check the relay's boot logs after first deploy
# (`gcloud run services logs read buzz-relay ...`) the same way this was
# checked locally: look for "Postgres connected", "Redis pub/sub connected",
# "Media storage connected", "git object-store backend admitted", and
# "buzz-relay TCP listening" in order, with no ERROR lines after them.

PROJECT_ID="gen-lang-client-0879319491"
SERVICE_NAME="buzz-relay"
REGION="asia-south1"
IMAGE="ghcr.io/block/buzz:main"
SQL_INSTANCE_CONNECTION_NAME="${SQL_INSTANCE_CONNECTION_NAME:-${PROJECT_ID}:${REGION}:shared-pg}"
GCS_BUCKET="${PROJECT_ID}-buzz-media"

if [ -z "${DB_PASSWORD:-}" ]; then
  echo "ERROR: export DB_PASSWORD (the shared app_user Postgres password from" \
       "provision-gcp.sh / Secret Manager's shared-pg-db-password)." >&2
  exit 1
fi

DATABASE_URL="postgresql://app_user:${DB_PASSWORD}@/buzz_relay?host=/cloudsql/${SQL_INSTANCE_CONNECTION_NAME}"

echo "Deploying to Cloud Run (image: ${IMAGE}, no local build)..."
gcloud run deploy "${SERVICE_NAME}" \
  --image "${IMAGE}" \
  --region "${REGION}" \
  --project "${PROJECT_ID}" \
  --port 3000 \
  --add-cloudsql-instances "${SQL_INSTANCE_CONNECTION_NAME}" \
  --set-env-vars "DATABASE_URL=${DATABASE_URL}" \
  --set-secrets "REDIS_URL=buzz-relay-redis-url:latest,BUZZ_S3_ACCESS_KEY=buzz-s3-access-key:latest,BUZZ_S3_SECRET_KEY=buzz-s3-secret-key:latest" \
  --set-env-vars "BUZZ_S3_ENDPOINT=https://storage.googleapis.com,BUZZ_S3_BUCKET=${GCS_BUCKET},BUZZ_S3_ADDRESSING_STYLE=path" \
  --allow-unauthenticated \
  --memory 1Gi \
  --timeout 300 \
  --min-instances 1 \
  --max-instances 1

# NOTE (unverified specifics, sanity-check after first deploy):
#   - BUZZ_S3_REGION: left unset (defaults to whatever config.rs falls back
#     to). GCS's S3-interop mode doesn't use AWS region semantics the same
#     way; if the relay's S3 client rejects a missing/empty region, set
#     BUZZ_S3_REGION=auto and redeploy (`gcloud run services update
#     ${SERVICE_NAME} --region ${REGION} --project ${PROJECT_ID}
#     --set-env-vars BUZZ_S3_REGION=auto`).
#   - RELAY_URL (what the relay tells clients its own address is, e.g. for
#     invite links): defaults to ws://localhost:3000, which is wrong once
#     this has a real Cloud Run URL. Can't set it before the first deploy
#     assigns that URL -- get it from the command below, then:
#     `gcloud run services update ${SERVICE_NAME} --region ${REGION}
#     --project ${PROJECT_ID} --set-env-vars RELAY_URL=wss://<url>`.
#   - BUZZ_REQUIRE_AUTH_TOKEN defaults false (REST API bypasses token auth;
#     WebSocket protocol auth is unaffected per the relay's own startup
#     WARN). Left as default for this dev preview -- revisit before this is
#     anything more than a demo.

echo "Getting deployed service URL..."
SERVICE_URL=$(gcloud run services describe "${SERVICE_NAME}" --region "${REGION}" --project "${PROJECT_ID}" --format 'value(status.url)')
echo "✓ Deployed to: ${SERVICE_URL}"
echo "WebSocket clients connect to: ${SERVICE_URL/https:/wss:}"
echo ""
echo "Check boot health (Cloud Run only routes external traffic to --port 3000 above --"
echo "the relay's separate health(8080)/metrics(9102) ports aren't externally reachable"
echo "in this single-port setup, so check via logs instead of curling them directly):"
echo "  gcloud run services logs read ${SERVICE_NAME} --region ${REGION} --project ${PROJECT_ID} --limit 50"
echo "Look for the same boot sequence confirmed in local testing: \"Postgres connected\","
echo "\"Redis pub/sub connected\", \"Media storage connected\", \"git object-store backend"
echo "admitted\", \"buzz-relay TCP listening\" -- no ERROR lines after them."
