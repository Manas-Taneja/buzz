//! Google Cloud Storage precondition dialect for the git object store.
//!
//! ## Why this module exists
//!
//! GCS exposes an S3-compatible endpoint (`storage.googleapis.com`), and
//! `rust-s3` talks to it happily for reads, writes, and deletes. What it does
//! **not** do is honor AWS-dialect preconditions. Verified empirically against
//! a real GCS bucket:
//!
//! | request                                    | expected | actual        |
//! |--------------------------------------------|----------|---------------|
//! | `If-None-Match: *` on an existing key       | 412      | 200, overwrote |
//! | `If-Match: "<garbage etag>"` on a live key  | 412      | 200, overwrote |
//!
//! The second case is the decisive one: no concurrency, no timing window, an
//! ETag that matches nothing, and the write still landed. The interop layer
//! does not weakly enforce preconditions — it discards them. That makes the
//! S3 path unusable for axiom A3 (`docs/git-on-object-storage.md`), and the
//! startup conformance probe correctly refuses to admit it.
//!
//! ## Why the fix is a separate auth path, not a header swap
//!
//! GCS *does* implement linearizable conditional writes, under its own header
//! (`x-goog-if-generation-match`). But it rejects any request carrying both
//! dialects:
//!
//! ```text
//! 400 ExcessHeaderValues
//! "Requests cannot specify both x-amz and x-goog headers."
//! ```
//!
//! AWS SigV4 unconditionally signs `x-amz-date` and `x-amz-content-sha256`.
//! So an S3-signed request can *never* legally carry a GCS precondition —
//! the two are mutually exclusive by construction, not by configuration.
//! Reaching GCS's real CAS primitive therefore requires dropping AWS-style
//! auth for exactly the requests that need a precondition, and using an OAuth
//! bearer token instead.
//!
//! That is all this module does. It is still a plain PUT/GET to
//! `https://storage.googleapis.com/<bucket>/<key>` — same endpoint, same
//! bucket, same objects, no JSON-API upload semantics, no additional crates.
//! Only the five conditional-write/CAS-read call sites in [`super::store`]
//! route through here; packs, manifests, media, and every unconditional read
//! keep using `rust-s3` + HMAC untouched.
//!
//! Verified against a real bucket before this module was written: create-only
//! on a fresh key returns 200 + a generation token; create-only on an existing
//! key returns 412; CAS with the current generation wins; CAS with a stale
//! generation returns 412; a GET's generation chains into the next CAS; and an
//! 8-way concurrent create-only race produced exactly 1×200 + 7×412.
//!
//! ## Credentials
//!
//! On Cloud Run / GCE the token comes from the instance metadata server, so
//! there is nothing to configure and no key material at rest. For local runs
//! and tests, `BUZZ_GIT_GCS_ACCESS_TOKEN` (e.g. the output of `gcloud auth
//! print-access-token`) takes precedence. The service account needs object
//! read/write on the bucket (`roles/storage.objectAdmin`); the HMAC keys the
//! S3 path uses are unaffected and still required.

use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use reqwest::Url;
use tokio::sync::Mutex;

/// Metadata-server endpoint for the instance service account's OAuth token.
///
/// Note the plural `service-accounts` and the explicit `default` account. The
/// singular form is a plausible-looking 404: the metadata server answers it
/// with a bare `404 page not found`, which surfaces here as an opaque backend
/// error at relay startup rather than anything mentioning credentials.
const METADATA_TOKEN_URL: &str = "http://metadata.google.internal/computeMetadata/v1/\
     instance/service-accounts/default/token";

/// Host that identifies a GCS endpoint for dialect auto-detection.
const GCS_HOST: &str = "storage.googleapis.com";

/// Refresh the cached token this long before it actually expires, so a
/// long-running CAS doesn't straddle the boundary.
const TOKEN_REFRESH_SKEW: Duration = Duration::from_secs(120);

/// How many times to re-send a conditional PUT that came back `429 SlowDown`
/// (or `503`), before giving up and reporting the outcome as unknown.
///
/// GCS enforces roughly **one mutation per second per object**, which S3 does
/// not. The manifest pointer is a single hot object by design, so a burst of
/// concurrent pushes to one repo — and the startup conformance probe, which
/// deliberately manufactures exactly that burst — will hit it.
///
/// Retrying here is explicitly sanctioned by `docs/git-on-object-storage.md`:
/// "retry, if added, lives in the store layer and retries *only*
/// pre-classification network errors — never `Ok(2xx)`, `LostRace(412)`, or
/// `NotFound(404)`." A 429 is pre-classification in the strict sense — GCS is
/// stating it did **not** perform the mutation — so retrying it cannot change
/// the TLA action or mask a CAS outcome. A 412 is never retried.
///
/// Sized against the startup probe, which is the worst burst this code will
/// ever see: 32 racers contending for one object, three rounds running back to
/// back. A 5-attempt budget was enough when the same probe ran from a laptop
/// (~200ms RTT naturally spread the racers out) but not from Cloud Run in the
/// bucket's own region, where all 32 requests land within a few milliseconds
/// and GCS throttles far harder — round 2 came back with 32/32 racers
/// exhausted and the probe correctly refused to admit a race it could not
/// observe.
const RATE_LIMIT_MAX_ATTEMPTS: u32 = 8;

/// Base for the jittered exponential backoff between rate-limited attempts.
/// Full-jitter (`random(0..ceiling)`) rather than fixed sleeps, so 32 racers
/// rejected together do not march back in lockstep.
const RATE_LIMIT_BACKOFF_BASE: Duration = Duration::from_millis(400);

/// Ceiling on a single backoff interval. Uncapped doubling would put the last
/// couple of attempts tens of seconds out, which turns a slow round into a
/// failed container start; capping keeps the worst-case retry chain bounded at
/// roughly twenty seconds while still spreading a 32-way burst.
const RATE_LIMIT_BACKOFF_MAX: Duration = Duration::from_secs(5);

/// Precondition for a conditional PUT.
#[derive(Debug, Clone)]
pub enum GcsPrecondition {
    /// Create-only: succeed iff the object does not exist. Wire form is
    /// `x-goog-if-generation-match: 0` — GCS's spelling of `If-None-Match: *`.
    DoesNotExist,
    /// CAS: succeed iff the live object is exactly this generation. The token
    /// is GCS's `x-goog-generation`, carried opaquely through
    /// [`super::store::ETag`].
    Generation(String),
}

/// Outcome of a conditional PUT.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GcsPutOutcome {
    /// Write committed; carries the new object generation.
    Written(String),
    /// Precondition failed (HTTP 412) — the standard losing-CAS outcome.
    PreconditionFailed,
}

/// Errors from the GCS precondition path.
///
/// The split matters for the conformance probe's drop-and-floor
/// classification: [`Self::Transport`] means the request never reached a
/// classified response (socket/send/token failure), so it is an *unknown*
/// observation rather than evidence against A3. [`Self::Http`] means GCS
/// answered, just not in the contract shape — a real conformance signal.
#[derive(Debug, thiserror::Error)]
pub enum GcsError {
    /// Pre-classification failure: no usable HTTP response was obtained.
    #[error("gcs transport error: {0}")]
    Transport(String),
    /// GCS returned a response outside the expected set.
    #[error("gcs http {status}: {body}")]
    Http {
        /// HTTP status code as returned by GCS.
        status: u16,
        /// Response body (truncated), for diagnostics.
        body: String,
    },
}

/// Lives here rather than in [`super::store`] so the S3 path's file carries as
/// little of this fork's diff as possible — the smaller its footprint, the
/// cheaper it is to merge upstream changes to `store.rs`.
impl From<GcsError> for super::store::StoreError {
    fn from(e: GcsError) -> Self {
        match e {
            // Preserved as a *transport* failure, not a backend status: the
            // conformance probe drops these from its observer set rather than
            // counting them as evidence against A3.
            GcsError::Transport(msg) => super::store::StoreError::Transport(msg),
            GcsError::Http { status, body } => super::store::StoreError::Backend(
                s3::error::S3Error::HttpFailWithBody(status, body),
            ),
        }
    }
}

#[derive(Debug, Clone)]
struct CachedToken {
    value: String,
    /// When this token stops being usable (already includes the skew).
    good_until: Instant,
}

/// Conditional-write client for a single GCS bucket.
#[derive(Debug)]
pub struct GcsPrecond {
    http: reqwest::Client,
    /// `https://storage.googleapis.com/<bucket>` — object keys are appended
    /// as percent-encoded path segments.
    base: Url,
    /// Static token from `BUZZ_GIT_GCS_ACCESS_TOKEN`, if set (local/dev/test).
    static_token: Option<String>,
    cached: Mutex<Option<CachedToken>>,
}

impl GcsPrecond {
    /// Build a client if (and only if) this deployment should use the GCS
    /// precondition dialect.
    ///
    /// Selection is auto-detected from the configured S3 endpoint, because a
    /// deployment that points the git store at `storage.googleapis.com` and
    /// forgets a second env var would otherwise come up with silently
    /// unenforced preconditions — the exact failure this module exists to
    /// close. `BUZZ_GIT_PRECOND_DIALECT` overrides in both directions
    /// (`gcs` forces it on, `s3` forces upstream behavior) for the
    /// S3-compatible-proxy-in-front-of-GCS case and for bisecting.
    pub fn maybe_for(endpoint: &str, bucket: &str) -> Result<Option<Arc<Self>>, GcsError> {
        let enabled = match std::env::var("BUZZ_GIT_PRECOND_DIALECT")
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str()
        {
            "gcs" => true,
            "s3" => false,
            "" => endpoint.contains(GCS_HOST),
            other => {
                return Err(GcsError::Transport(format!(
                    "BUZZ_GIT_PRECOND_DIALECT must be 'gcs' or 's3', got {other:?}"
                )))
            }
        };
        if !enabled {
            return Ok(None);
        }

        let base = Url::parse(&format!("https://{GCS_HOST}/{bucket}"))
            .map_err(|e| GcsError::Transport(format!("invalid bucket name {bucket:?}: {e}")))?;
        let http = reqwest::Client::builder()
            .build()
            .map_err(|e| GcsError::Transport(format!("building http client: {e}")))?;
        let static_token = std::env::var("BUZZ_GIT_GCS_ACCESS_TOKEN")
            .ok()
            .filter(|t| !t.is_empty());

        tracing::info!(
            bucket,
            source = if static_token.is_some() {
                "BUZZ_GIT_GCS_ACCESS_TOKEN"
            } else {
                "instance metadata server"
            },
            "git object-store precondition dialect: gcs \
             (x-goog-if-generation-match; AWS-dialect preconditions are ignored by GCS)"
        );
        Ok(Some(Arc::new(Self {
            http,
            base,
            static_token,
            cached: Mutex::new(None),
        })))
    }

    /// Full object URL for `key`, percent-encoding each path segment.
    fn url_for(&self, key: &str) -> Result<Url, GcsError> {
        let mut url = self.base.clone();
        url.path_segments_mut()
            .map_err(|_| GcsError::Transport("bucket url cannot be a base".into()))?
            .extend(key.split('/'));
        Ok(url)
    }

    /// Current OAuth bearer token, refreshing from the metadata server when
    /// the cached one is within [`TOKEN_REFRESH_SKEW`] of expiry.
    async fn token(&self) -> Result<String, GcsError> {
        if let Some(t) = &self.static_token {
            return Ok(t.clone());
        }
        let mut guard = self.cached.lock().await;
        if let Some(tok) = guard.as_ref() {
            if Instant::now() < tok.good_until {
                return Ok(tok.value.clone());
            }
        }

        let resp = self
            .http
            .get(METADATA_TOKEN_URL)
            .header("Metadata-Flavor", "Google")
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(|e| GcsError::Transport(format!("metadata token fetch: {e}")))?;
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            return Err(GcsError::Http {
                status,
                body: truncate(resp.text().await.unwrap_or_default()),
            });
        }
        let body: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| GcsError::Transport(format!("metadata token decode: {e}")))?;
        let value = body
            .get("access_token")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                GcsError::Transport("metadata token response had no access_token".into())
            })?
            .to_string();
        // Missing/short expiry degrades to "refresh next call", never to a
        // token we keep using past its life.
        let expires_in = body
            .get("expires_in")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        let good_until =
            Instant::now() + Duration::from_secs(expires_in).saturating_sub(TOKEN_REFRESH_SKEW);

        *guard = Some(CachedToken {
            value: value.clone(),
            good_until,
        });
        Ok(value)
    }

    /// Conditional PUT. Returns [`GcsPutOutcome::PreconditionFailed`] on 412
    /// (a semantic result, not an error) and the new generation on success.
    ///
    /// A 2xx without an `x-goog-generation` header is treated as a failure
    /// rather than a win: the caller needs that token to chain the next CAS,
    /// and the same fail-closed rule the S3 path applies to a missing ETag
    /// applies here.
    pub async fn put(
        &self,
        key: &str,
        bytes: &[u8],
        content_type: &str,
        precond: GcsPrecondition,
    ) -> Result<GcsPutOutcome, GcsError> {
        let generation_match = match &precond {
            GcsPrecondition::DoesNotExist => "0".to_string(),
            GcsPrecondition::Generation(g) => g.clone(),
        };
        let url = self.url_for(key)?;

        for attempt in 0..RATE_LIMIT_MAX_ATTEMPTS {
            let token = self.token().await?;
            let resp = self
                .http
                .put(url.clone())
                .bearer_auth(token)
                .header(reqwest::header::CONTENT_TYPE, content_type)
                .header("x-goog-if-generation-match", &generation_match)
                .body(bytes.to_vec())
                .send()
                .await
                .map_err(|e| GcsError::Transport(format!("PUT {key}: {e}")))?;

            let status = resp.status().as_u16();
            // Classified outcomes first: never retried, never reordered.
            if status == 412 {
                return Ok(GcsPutOutcome::PreconditionFailed);
            }
            if (200..300).contains(&status) {
                let generation =
                    header_str(resp.headers(), "x-goog-generation").ok_or_else(|| {
                        GcsError::Http {
                            status,
                            body: "conditional PUT succeeded but response had no \
                                   x-goog-generation header (backend does not satisfy \
                                   token consistency)"
                                .into(),
                        }
                    })?;
                return Ok(GcsPutOutcome::Written(generation));
            }
            // Per-object mutation rate limit (or a transient backend stall):
            // the write did not happen, so this is not a CAS outcome.
            if matches!(status, 429 | 503) && attempt + 1 < RATE_LIMIT_MAX_ATTEMPTS {
                let ceiling =
                    (RATE_LIMIT_BACKOFF_BASE * 2u32.pow(attempt)).min(RATE_LIMIT_BACKOFF_MAX);
                let jittered = Duration::from_millis(
                    rand::random::<u64>() % (ceiling.as_millis() as u64).max(1),
                );
                tracing::debug!(
                    key,
                    status,
                    attempt,
                    backoff_ms = jittered.as_millis() as u64,
                    "gcs per-object mutation rate limit; backing off"
                );
                tokio::time::sleep(jittered).await;
                continue;
            }
            let body = truncate(resp.text().await.unwrap_or_default());
            // Still rate-limited after the full backoff budget. Report it as
            // *transport* rather than a backend status: GCS has told us the
            // mutation did not occur, so this racer observed neither a win nor
            // a loss. Classifying it as `Http` would make the conformance
            // probe count a throttled racer as evidence against A3, which it
            // is not — as `Transport` the probe drops it from the observer set
            // and still requires exactly one winner among those that did
            // observe an outcome.
            if matches!(status, 429 | 503) {
                return Err(GcsError::Transport(format!(
                    "PUT {key}: still rate-limited after {RATE_LIMIT_MAX_ATTEMPTS} attempts \
                     (gcs allows ~1 mutation/sec per object): {body}"
                )));
            }
            return Err(GcsError::Http { status, body });
        }
        unreachable!("loop either returns or exhausts attempts into the error path")
    }

    /// GET an object with its generation token, read from the *same* response.
    ///
    /// Returns `Ok(None)` for 404. Taking both fields off one response is the
    /// same atomic-snapshot requirement documented on
    /// [`super::store::GitStore::get_pointer`]: a separate HEAD could observe a
    /// different version than the body that follows it.
    pub async fn get_with_generation(
        &self,
        key: &str,
    ) -> Result<Option<(String, Bytes)>, GcsError> {
        let token = self.token().await?;
        let resp = self
            .http
            .get(self.url_for(key)?)
            .bearer_auth(token)
            .send()
            .await
            .map_err(|e| GcsError::Transport(format!("GET {key}: {e}")))?;

        let status = resp.status().as_u16();
        if status == 404 {
            return Ok(None);
        }
        if !(200..300).contains(&status) {
            return Err(GcsError::Http {
                status,
                body: truncate(resp.text().await.unwrap_or_default()),
            });
        }
        let generation =
            header_str(resp.headers(), "x-goog-generation").ok_or_else(|| GcsError::Http {
                status,
                body: "GET succeeded but response had no x-goog-generation header".into(),
            })?;
        let body = resp
            .bytes()
            .await
            .map_err(|e| GcsError::Transport(format!("GET {key} body: {e}")))?;
        Ok(Some((generation, body)))
    }
}

fn header_str(headers: &reqwest::header::HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

fn truncate(mut s: String) -> String {
    const MAX: usize = 512;
    if s.len() > MAX {
        // Back off to a char boundary: `String::truncate` panics mid-codepoint,
        // and an error body is exactly the place we must not add a second
        // failure on top of the one we're trying to report.
        let mut cut = MAX;
        while cut > 0 && !s.is_char_boundary(cut) {
            cut -= 1;
        }
        s.truncate(cut);
        s.push('…');
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Merge tripwire for the one hazard a merge tool cannot catch.
    ///
    /// Every textual conflict between this fork and upstream is loud and
    /// mechanical. The dangerous case is the *silent* one: an upstream commit
    /// that adds a new AWS-dialect conditional write to `store.rs` merges
    /// perfectly cleanly, compiles, passes every test — and is a no-op
    /// precondition on GCS, because nothing routed it through this module.
    /// That is exactly the class of bug this whole module exists to fix, and
    /// it would come back invisibly.
    ///
    /// So: pin the counts. `store.rs` holds six `IF_NONE_MATCH`/`IF_MATCH`
    /// mentions — five production sites, each guarded by a `self.gcs`
    /// dispatch, plus one in the `#[cfg(test)] mod probe` MinIO helper that
    /// bypasses `GitStore`'s methods and deliberately talks to `bucket`
    /// directly. If a merge changes either number, stop and check whether the
    /// new site needs a guard.
    #[test]
    fn every_conditional_write_in_store_rs_is_routed_through_this_module() {
        const STORE_RS: &str = include_str!("store.rs");
        let preconditions =
            STORE_RS.matches("IF_NONE_MATCH").count() + STORE_RS.matches("IF_MATCH").count();
        let guards = STORE_RS.matches("if let Some(gcs) = &self.gcs").count();
        assert_eq!(
            (preconditions, guards),
            (6, 5),
            "store.rs conditional-write sites changed (preconditions={preconditions}, \
             guards={guards}; expected 6 and 5). An upstream merge probably added or \
             moved a conditional write. A new *production* site must dispatch through \
             GcsPrecond, or it silently loses its precondition on GCS -- see this \
             module's header. Update these counts only after confirming that."
        );
    }

    /// Serialize env-var mutation across tests in this module.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn with_dialect<T>(value: Option<&str>, f: impl FnOnce() -> T) -> T {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev = std::env::var("BUZZ_GIT_PRECOND_DIALECT").ok();
        match value {
            Some(v) => std::env::set_var("BUZZ_GIT_PRECOND_DIALECT", v),
            None => std::env::remove_var("BUZZ_GIT_PRECOND_DIALECT"),
        }
        let out = f();
        match prev {
            Some(v) => std::env::set_var("BUZZ_GIT_PRECOND_DIALECT", v),
            None => std::env::remove_var("BUZZ_GIT_PRECOND_DIALECT"),
        }
        out
    }

    #[test]
    fn autodetects_gcs_endpoint() {
        with_dialect(None, || {
            assert!(GcsPrecond::maybe_for("https://storage.googleapis.com", "b")
                .unwrap()
                .is_some());
        });
    }

    #[test]
    fn leaves_non_gcs_endpoints_on_the_s3_path() {
        with_dialect(None, || {
            for endpoint in ["http://minio:9000", "https://s3.amazonaws.com"] {
                assert!(
                    GcsPrecond::maybe_for(endpoint, "b").unwrap().is_none(),
                    "{endpoint} must not take the gcs dialect"
                );
            }
        });
    }

    #[test]
    fn explicit_override_wins_in_both_directions() {
        with_dialect(Some("s3"), || {
            assert!(
                GcsPrecond::maybe_for("https://storage.googleapis.com", "b")
                    .unwrap()
                    .is_none(),
                "explicit s3 must disable the gcs dialect even on a gcs endpoint"
            );
        });
        with_dialect(Some("gcs"), || {
            assert!(
                GcsPrecond::maybe_for("http://minio:9000", "b")
                    .unwrap()
                    .is_some(),
                "explicit gcs must enable the dialect on a proxied endpoint"
            );
        });
    }

    #[test]
    fn rejects_unknown_dialect_rather_than_guessing() {
        with_dialect(Some("azure"), || {
            assert!(GcsPrecond::maybe_for("https://storage.googleapis.com", "b").is_err());
        });
    }

    /// Live admission test against a real GCS bucket. Ignored by default —
    /// it needs credentials and network, so CI must not pick it up.
    ///
    /// This deliberately asserts nothing of its own: it runs the **upstream**
    /// conformance probe (`run_conformance_probe`) unmodified, at its
    /// production default of 32 racers × 3 rounds, and requires it to admit
    /// the backend. That is the point of the whole change — the spec's own
    /// deployment gate is what certifies GCS, rather than us arguing the
    /// safety case ourselves. It exercises all four phases: `sequential`,
    /// `if_match_race`, `if_none_match_race`, and `etag_consistency`.
    ///
    /// Run with:
    /// ```sh
    /// BUZZ_GIT_GCS_ACCESS_TOKEN=$(gcloud auth print-access-token) \
    /// BUZZ_S3_BUCKET=... BUZZ_S3_ACCESS_KEY=... BUZZ_S3_SECRET_KEY=... \
    ///   cargo test -p buzz-relay --lib gcs_precond::tests::live -- \
    ///   --ignored --nocapture
    /// ```
    #[tokio::test]
    #[ignore = "requires real GCS credentials and network"]
    async fn live_gcs_passes_the_upstream_conformance_probe() {
        let bucket = std::env::var("BUZZ_S3_BUCKET").expect("BUZZ_S3_BUCKET");
        let access = std::env::var("BUZZ_S3_ACCESS_KEY").expect("BUZZ_S3_ACCESS_KEY");
        let secret = std::env::var("BUZZ_S3_SECRET_KEY").expect("BUZZ_S3_SECRET_KEY");
        assert!(
            std::env::var("BUZZ_GIT_GCS_ACCESS_TOKEN").is_ok(),
            "set BUZZ_GIT_GCS_ACCESS_TOKEN (gcloud auth print-access-token)"
        );

        let store = super::super::store::GitStore::new(
            &format!("https://{GCS_HOST}"),
            &access,
            &secret,
            &bucket,
            "auto",
            buzz_media::config::S3AddressingStyle::Path,
        )
        .expect("build GitStore against GCS");

        let report = store
            .run_conformance_probe(super::super::store::ProbeConfig::default())
            .await
            .expect("GCS must be admitted by the A3 conformance probe");

        println!(
            "admitted: race_width={} race_rounds={} transport_drops={}",
            report.race_width, report.race_rounds, report.transport_drops
        );
        assert_eq!(report.race_width, 32);
        assert_eq!(report.race_rounds, 3);
    }

    /// Regression fence: the singular `service-account` form 404s on the real
    /// metadata server, and does so as a generic "404 page not found" that
    /// looks like a storage error rather than a credentials one. Cost a
    /// deploy cycle to diagnose; asserted here so it cannot come back quietly.
    #[test]
    fn metadata_token_url_uses_the_plural_default_account_path() {
        assert_eq!(
            METADATA_TOKEN_URL,
            "http://metadata.google.internal/computeMetadata/v1/instance/\
             service-accounts/default/token"
        );
    }

    #[test]
    fn object_keys_are_percent_encoded_per_segment() {
        with_dialect(Some("gcs"), || {
            let c = GcsPrecond::maybe_for("https://storage.googleapis.com", "my-bucket")
                .unwrap()
                .unwrap();
            // Slashes stay structural; a space inside a segment gets encoded.
            let u = c.url_for("packs/ab cd").unwrap();
            assert_eq!(u.path(), "/my-bucket/packs/ab%20cd");
        });
    }
}
