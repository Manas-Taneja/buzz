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
#   4. IAM on the Cloud Run runtime service account (<PROJECT_NUMBER>-compute@
#      developer.gserviceaccount.com). Each of these was a real deploy failure,
#      not a precaution -- none are granted by default:
#        roles/cloudsql.client              (else the container dies at boot
#                                            with a Cloud SQL 403)
#        roles/secretmanager.secretAccessor (else --set-secrets is denied)
#        roles/cloudbuild.builds.builder    (else `gcloud builds submit` 403s
#                                            on its own staging bucket)
#        roles/storage.objectAdmin on the media bucket -- required by the GCS
#          precondition path specifically. That path authenticates with an
#          OAuth token from the metadata server, NOT the HMAC keys above, so a
#          bucket that works fine for media can still 403 every git pointer
#          CAS. The HMAC keys are still needed; the two are additive.
#
# Now run for real against GCP (it was previously only verified locally
# against a throwaway postgres:16 + MinIO). Two things that only surfaced
# against the real thing, both fixed below:
#   - sqlx rejects libpq's "?host=/socket/dir" Unix-socket spelling ("empty
#     host"); it wants the percent-encoded socket dir as the URL host.
#   - GCS's S3-compatible endpoint discards conditional-write preconditions
#     outright, so the git conformance probe refused to admit it. Fixed in
#     the relay itself, not worked around here -- see the IMAGE note below.
#
# Sanity-check the boot logs after deploying (`gcloud run services logs read
# buzz-relay ...`): look for "Postgres connected", "Redis pub/sub connected",
# "Media storage connected", "git object-store backend admitted", and
# "buzz-relay TCP listening" in order, with no ERROR lines after them.

PROJECT_ID="zeusip-legal-agent-harness"
SERVICE_NAME="buzz-relay"
REGION="asia-south1"
# Built from this fork's `relay/gcs-precondition-dialect` branch, NOT the
# upstream ghcr.io/block/buzz:main image. The relay needs that branch's
# api/git/gcs_precond.rs to come up against GCS at all: GCS's S3-compatible
# endpoint silently discards `If-None-Match`/`If-Match`, so the startup
# conformance probe (correctly) refuses to admit the backend. See that
# module's header comment for the evidence.
#
# Consequence to keep in mind: pulling an upstream Buzz release now means
# rebuilding this image (rebase the branch, `gcloud builds submit`), not just
# repointing a tag.
IMAGE="${IMAGE:-us-docker.pkg.dev/${PROJECT_ID}/legal/buzz-relay:gcs-precond}"
SQL_INSTANCE_CONNECTION_NAME="${SQL_INSTANCE_CONNECTION_NAME:-${PROJECT_ID}:${REGION}:shared-pg}"
GCS_BUCKET="${PROJECT_ID}-buzz-media"

if [ -z "${DB_PASSWORD:-}" ]; then
  echo "ERROR: export DB_PASSWORD (the shared app_user Postgres password from" \
       "provision-gcp.sh / Secret Manager's shared-pg-db-password)." >&2
  exit 1
fi

# sqlx (buzz-relay's Rust Postgres client) doesn't parse libpq/psycopg2's
# "?host=/socket/dir" convention for Unix sockets -- it errored "empty host"
# against that form during real testing. sqlx instead wants the percent-
# encoded socket directory AS the URL's host component directly.
SOCKET_DIR_ENCODED=$(python3 -c "import urllib.parse,sys; print(urllib.parse.quote(sys.argv[1], safe=''))" "/cloudsql/${SQL_INSTANCE_CONNECTION_NAME}")
DATABASE_URL="postgresql://app_user:${DB_PASSWORD}@${SOCKET_DIR_ENCODED}/buzz_relay"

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

# NOTE:
#   - BUZZ_S3_REGION: left unset, and confirmed fine against real GCS -- the
#     client did not reject the empty region.
#   - Keep the media bucket in the same region as this service. Both are
#     asia-south1 today. GCS's per-object mutation rate limit (~1/sec, which
#     S3 does not have) is absorbed by a bounded backoff in the relay's
#     gcs_precond module; a cross-region bucket would stretch every retry
#     window and make git pushes to a hot repo visibly slow.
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
