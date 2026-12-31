use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use std::sync::Arc;

use crate::handlers::extract::{JsonBody, Path};
use crate::handlers::models::*;
use crate::jobs::JobOutcome;
use crate::locking::FileLock;
use crate::models::{AppState, AuthType, JobKind};
use crate::models::{
    RegisterRepoRequest, RegisterRepoResponse, RepoEntry, RepoListResponse, RepoView,
};
use crate::registry::JobRequest;

#[utoipa::path(
    get,
    path = "/api/repos",
    tag = "Repositories",
    responses(
        (status = 200, description = "List of all registered repositories", body = RepoListResponse),
    ),
    description = "List all registered Git repositories with their current status and metadata. Webhook secrets are never returned: `has_webhook_secret` tells whether one is configured. Any credentials in a `url` are returned as `***`. `last_full_rebuild_knot_version` is the knot version that last rebuilt a repository's index from scratch (a clean sync, or the clone after registration), null when unknown: use it to track which repositories still need the clean sync an upgrade note asks for. It records provenance only, not that the index is current.",
)]
pub async fn list_repos_handler(State(state): State<Arc<AppState>>) -> Response {
    let response = RepoListResponse {
        repositories: state.registry.list().iter().map(RepoView::from).collect(),
    };
    (StatusCode::OK, Json(response)).into_response()
}

#[utoipa::path(
    get,
    path = "/api/repos/{id}",
    tag = "Repositories",
    params(
        ("id" = String, Path, description = "Repository ID"),
    ),
    responses(
        (status = 200, description = "Repository details", body = RepoView),
        (status = 404, description = "Repository not found", body = ErrorResponse),
    ),
    description = "Get detailed information about a single registered repository: its status, `last_error` (why the last job failed, until a job succeeds), `resync_pending`, `clean_pending` and `last_full_rebuild_knot_version` (the knot version that last rebuilt its index from scratch, null when unknown). The webhook secret is never returned, and any credentials in the `url` are returned as `***`.",
)]
pub async fn get_repo_handler(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Response {
    match state.registry.get(&id) {
        Some(entry) => (StatusCode::OK, Json(RepoView::from(&entry))).into_response(),
        None => error_response(
            StatusCode::NOT_FOUND,
            format!("Repository '{}' not found", id),
        ),
    }
}

#[utoipa::path(
    post,
    path = "/api/repos",
    tag = "Repositories",
    request_body = RegisterRepoRequest,
    responses(
        (status = 202, description = "Repository registered (or re-registered) and clone job enqueued", body = RegisterRepoResponse),
        (status = 400, description = "A body that is not the JSON of a registration, or is not sent as `application/json`, an empty URL, a local path that does not exist, an `auth_type` that contradicts the URL scheme, a URL whose derived id cannot name a directory of its own in the workspace (`.`, `..`, a trailing `.`, more than 245 bytes, or one of the server's own workspace entries), or a local source that is the workspace, or is or lies inside the repository's directory in it (`<workspace>/<id>`, which jobs wipe), or a `webhook_secret` that is empty, or starts or ends with whitespace", body = ErrorResponse),
        (status = 429, description = "Indexing queue is full", body = ErrorResponse),
    ),
    description = "Register a new Git repository, or re-register an existing one. The endpoint is idempotent: if a repository with the same derived id already exists, it is re-registered and a fresh Clone job is enqueued. The destructive cleanup (wiping the Neo4j/Qdrant data and the local directory) is performed by the indexing worker under its file lock — not by this endpoint — so a re-registration never races with in-flight indexing. Before wiping, the worker checks that the source is reachable (`git ls-remote` for a remote URL); if it is not, the job fails and a previously indexed repository keeps its index. A local path that does not exist is rejected with 400. `auth_type` is inferred from the URL when omitted (`https` for `https://`/`http://`, `ssh` otherwise); an explicit `auth_type` that contradicts the URL (`ssh` with an `https://`/`http://` URL, `https` with `git@host:path`/`ssh://`) is rejected with 400 (local paths and `file://` skip the check). A re-registration while a job runs does not interrupt it: the new Clone runs once that job ends. A re-registration that only swaps a local working tree for its own `.git`, or back, keeps the index: its Clone replaces the checkout and indexes only the files whose content differs, provided the repository was indexed, no clean sync is pending and its saved index state loads. Until that Clone succeeds, registering the same URL again keeps the index too. The response message indicates whether the call was a fresh registration or a re-registration."
)]
#[tracing::instrument(
    name = "register_repo",
    skip_all,
    fields(repo_id = tracing::field::Empty)
)]
pub async fn register_repo_handler(
    State(state): State<Arc<AppState>>,
    JsonBody(body): JsonBody<RegisterRepoRequest>,
) -> Response {
    let (id, auth_type, local_path) = match validate_register_request(&body, &state.workspace_dir) {
        Ok(v) => v,
        Err(e) => return e.into_response(),
    };

    let mut registry = state.registry.lock().unwrap();
    // `register` keeps `last_indexed` and the status of a queued or running
    // job, and requests a Clone job. The worker is the sole owner of
    // destructive cleanup: when it runs the Clone it wipes the databases and
    // the local directory *under the file lock*, then clones from scratch
    // (see `worker::decide_job_plan`). The handler deliberately does NOT
    // touch `local_path` here — doing so in a background task raced with the
    // worker and left previously-healthy repos corrupted (Bug A).
    let entry = RepoEntry {
        id: id.clone(),
        url: body.url.clone(),
        auth_type: auth_type.clone(),
        local_path,
        branch: body.branch.clone(),
        webhook_secret: body.webhook_secret.clone(),
        last_indexed: None,
        status: crate::models::RepoStatus::Pending,
        last_error: None,
        queued_job: None,
        pending_job: None,
        clean_generation: None,
        last_full_rebuild_knot_version: None,
        source_revision: None,
        keep_index: false,
        vectors_seen_in: None,
        registration: None,
        last_run: None,
    };

    let registration = match registry.register(entry) {
        Ok(registration) => registration,
        Err(e) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    if registration.request.needs_job(state.job_tx.has_job_of(&id)) {
        let job = crate::models::IndexJob::Clone {
            repo_id: id.clone(),
        };
        let sent = state.job_tx.try_send(job);
        // The scheduler enqueues a `Pending` repository later. One queued on
        // another node stays so, or that node would drop its job as stale.
        if sent.is_err() && matches!(registration.request, JobRequest::Enqueue { .. }) {
            let _ = registry.update_status(&id, crate::models::RepoStatus::Pending);
        }
        match sent {
            Ok(()) => {}
            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                return error_response(
                    StatusCode::TOO_MANY_REQUESTS,
                    "Server is at maximum capacity: indexing queue is full",
                );
            }
            Err(e) => tracing::error!("Failed to enqueue Clone job for {}: {e}", id),
        }
    } else if let JobRequest::Deferred { status } = &registration.request {
        tracing::info!(
            "Repository '{}' is {}: its Clone job will run once the current job ends",
            id,
            status
        );
    }

    let was_replaced = registration.replaced;
    tracing::info!(
        "{} repository '{}' (url: {}, auth: {:?})",
        if was_replaced {
            "Re-registered"
        } else {
            "Registered"
        },
        id,
        crate::redact::redact_urls(&body.url),
        auth_type
    );

    let response = RegisterRepoResponse {
        id,
        message: if was_replaced {
            "Repository re-registered successfully".into()
        } else {
            "Repository registered successfully".into()
        },
    };
    (StatusCode::ACCEPTED, Json(response)).into_response()
}

/// Validate a registration request and return the derived repository id, the
/// `auth_type` to store and the repository's directory in `workspace_dir`, or
/// the 400 response to send.
fn validate_register_request(
    body: &RegisterRepoRequest,
    workspace_dir: &str,
) -> Result<(String, AuthType, String), HandlerError> {
    if body.url.trim().is_empty() {
        return Err(HandlerError::from(error_response(
            StatusCode::BAD_REQUEST,
            "Repository URL cannot be empty",
        )));
    }
    // git would read it as an option: `--upload-pack=<command>` runs a command.
    if body.url.starts_with('-') {
        return Err(HandlerError::from(error_response(
            StatusCode::BAD_REQUEST,
            "Invalid repository URL: it cannot start with '-'",
        )));
    }

    let auth_type = body
        .resolve_auth_type()
        .map_err(|msg| HandlerError::from(error_response(StatusCode::BAD_REQUEST, msg)))?;

    // Anyone can sign a delivery with a blank secret (issue #38).
    if body
        .webhook_secret
        .as_deref()
        .is_some_and(crate::models::is_blank_secret)
    {
        return Err(HandlerError::from(error_response(
            StatusCode::BAD_REQUEST,
            "webhook_secret cannot be empty or only whitespace; omit it to register \
             without webhooks",
        )));
    }
    // HTTP drops it from the header GitLab's token comes in (issue #108).
    if body
        .webhook_secret
        .as_deref()
        .is_some_and(|secret| secret.trim() != secret)
    {
        return Err(HandlerError::from(error_response(
            StatusCode::BAD_REQUEST,
            "webhook_secret cannot start or end with whitespace: no GitLab token would match it",
        )));
    }

    // Reject a missing local source up front: re-registering it would enqueue
    // a job that can only fail.
    if let Some(path) = crate::local_sync::local_source_path(&body.url)
        && !path.exists()
    {
        return Err(HandlerError::from(error_response(
            StatusCode::BAD_REQUEST,
            format!("Local repository path '{}' does not exist", path.display()),
        )));
    }

    let id = body.generate_id();
    tracing::Span::current().record("repo_id", id.as_str());
    let local_path = crate::models::repo_local_path(workspace_dir, &id);
    if let Err(reason) = crate::models::validate_repo_id(&id)
        .and_then(|()| crate::models::check_repo_id_length(&id))
        .and_then(|()| {
            crate::models::check_source_outside(&body.url, std::path::Path::new(&local_path))
        })
    {
        return Err(HandlerError::from(error_response(
            StatusCode::BAD_REQUEST,
            // Not the URL itself: it may carry credentials.
            format!("Invalid repository URL: {reason}"),
        )));
    }
    Ok((id, auth_type, local_path))
}

#[utoipa::path(
    delete,
    path = "/api/repos/{id}",
    tag = "Repositories",
    params(
        ("id" = String, Path, description = "Repository ID"),
    ),
    responses(
        (status = 200, description = "Repository deleted successfully", body = serde_json::Value),
        (status = 404, description = "Repository not found", body = ErrorResponse),
        (status = 503, description = "Neo4j or Qdrant does not answer, or failed to delete the index: the repository is still registered, and the DELETE can be repeated", body = ErrorResponse),
    ),
    description = "Delete a repository and clean up its databases and local files. \
        While Neo4j or Qdrant does not answer, nothing is deleted and the answer is 503. \
        If the repository is registered again meanwhile, its new job waits for this to end. \
        When a job of the repository is running, on this node or another, the node running \
        it removes what the job wrote once it ends.",
)]
#[tracing::instrument(name = "delete_repo", skip_all, fields(repo_id = %id))]
pub async fn delete_repo_handler(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Response {
    use tracing::Instrument as _;
    // In a task of its own: a client that gives up waiting would otherwise
    // cut it short, with the repository unregistered and its data left.
    let delete = async move { delete_repo(&state, &id).await }.in_current_span();
    match tokio::spawn(delete).await {
        Ok(response) => response,
        Err(e) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("The delete failed: {e}"),
        ),
    }
}

/// Delete the repository `id`. It leaves the registry before its data goes:
/// that is how a job running on any node learns that it must remove what it
/// writes (issue #52). A DELETE whose data stays in a store must not answer
/// `200`, nor leave nothing to repeat it on (issue #96): it does not start
/// while a store is down, and puts the repository back if one fails since.
/// It holds the repository's lock to the end, unless a running job has it: the
/// job of a registration made meanwhile waits for it, or the deletes still to
/// come would take what it writes (issue #130).
async fn delete_repo(state: &Arc<AppState>, id: &str) -> Response {
    if state.registry.get(id).is_none() {
        return error_response(
            StatusCode::NOT_FOUND,
            format!("Repository '{id}' not found"),
        );
    }
    if let Err(reason) = crate::handlers::health::stores_answer(state).await {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("{reason}: nothing of '{id}' was deleted, repeat the DELETE later"),
        );
    }
    let lock = lock_for_delete(state, id).await;
    let removed = state.registry.lock().unwrap().remove(id);
    let entry = match removed {
        Ok(entry) => entry,
        Err(e) => {
            if lock.is_some() {
                remove_repo_lock_file(state, id, lock);
            }
            let msg = e.to_string();
            let status = if msg.contains("not found") {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };
            return error_response(status, msg);
        }
    };
    if !crate::cleanup::delete_repo_from_databases(state, id).await {
        return restore_undeleted(state, entry);
    }
    finish_delete(state, &entry, lock).await
}

/// The lock of the repository `id`, for its DELETE. `None` when a running job
/// has it, or it cannot be taken: the DELETE goes on without it.
async fn lock_for_delete(state: &AppState, id: &str) -> Option<FileLock> {
    let lock_path = crate::locking::repo_lock_path(std::path::Path::new(&state.workspace_dir), id);
    let lock = crate::locking::try_file_lock_with_retry(&lock_path).await;
    lock.unwrap_or_else(|e| {
        tracing::warn!("Deleting '{id}' without its lock: {e:#}");
        None
    })
}

/// Put back a repository some data of which could not be deleted, and say so.
fn restore_undeleted(state: &AppState, entry: RepoEntry) -> Response {
    let id = entry.id.clone();
    let reason = "Part of its index could not be deleted (the server's log says why): \
                  repeat the DELETE, or sync it to index it again";
    let restored = state.registry.lock().unwrap().restore(entry, reason.into());
    match restored {
        Ok(true) => error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("'{id}' is still registered. {reason}"),
        ),
        Ok(false) => {
            clone_new_registration(state, &id);
            error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                format!(
                    "Part of the index of '{id}' could not be deleted, and it has been registered \
                     again meanwhile: its new job replaces that index"
                ),
            )
        }
        Err(e) => {
            tracing::error!("Cannot register '{id}' again after its delete failed: {e:#}");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!(
                    "Part of the index of '{id}' could not be deleted, and it is no longer \
                     registered: register it again and delete it to remove that part ({e})"
                ),
            )
        }
    }
}

/// Request a `Clone` of the repository registered as `id` during a DELETE of
/// it that did not hold its lock, if there is one: the DELETE may have taken
/// part of what its first job wrote. A job still to run covers the request.
fn clone_new_registration(state: &AppState, id: &str) {
    if state.registry.get(id).is_none() {
        return;
    }
    match crate::jobs::request_job(state, id, JobKind::Clone) {
        JobOutcome::QueueFull | JobOutcome::Failed(_) => tracing::warn!(
            "'{id}' was registered again during its DELETE and may lack part of its index: \
             register it again"
        ),
        _ => tracing::info!("'{id}' was registered again during its DELETE: cloning it again"),
    }
}

/// Remove what is left of a repository no longer registered, once the
/// databases have nothing of it. `lock` is that of [`lock_for_delete`].
async fn finish_delete(
    state: &Arc<AppState>,
    entry: &RepoEntry,
    lock: Option<FileLock>,
) -> Response {
    let id = &entry.id;
    crate::cleanup::cleanup_repo_artifacts(
        state,
        id,
        Some(&entry.url),
        crate::cleanup::CleanupScope {
            databases: false,
            local_dir: true,
            progress: true,
        },
    )
    .await;
    crate::repo_gauges::global().forget(id);
    if lock.is_none() {
        clone_new_registration(state, id);
    }
    remove_repo_lock_file(state, id, lock);

    tracing::info!("Deleted repository '{}'", id);
    (
        StatusCode::OK,
        Json(serde_json::json!({"message": "Repository deleted"})),
    )
        .into_response()
}

/// Remove the repository's lock file on delete. It lives outside the local
/// directory, so the cleanup above no longer takes it along. A lock file a
/// running job holds stays: unlinked, a re-registration's job would lock a
/// new file at the same path while that job still writes. The job removes
/// it, with what it wrote, once it ends (issue #52). The lock is taken
/// before the unlink, unless the DELETE holds it already, as `lock`, so that
/// no job can take it in between.
fn remove_repo_lock_file(state: &AppState, id: &str, lock: Option<FileLock>) {
    let lock_path = crate::locking::repo_lock_path(std::path::Path::new(&state.workspace_dir), id);
    if !lock_path.exists() {
        return;
    }
    let Some(_held) = lock.or_else(|| crate::locking::acquire_file_lock(&lock_path).ok()) else {
        tracing::info!(
            "A job of '{}' holds its lock: the node running it removes what it writes once it ends",
            id
        );
        return;
    };
    if let Err(e) = std::fs::remove_file(&lock_path)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!("Failed to remove lock file {}: {e}", lock_path.display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::tests_common::{
        create_test_state_with_capacity, create_test_state_with_rx,
    };
    use crate::models::AuthType;
    use crate::registry::CompletedJob;
    use std::sync::Arc;
    use tempfile::TempDir;

    async fn create_test_state(workspace: &std::path::Path) -> Arc<AppState> {
        create_test_state_with_rx(workspace).await.0
    }

    #[tokio::test]
    async fn test_reregister_does_not_delete_local_dir_in_handler() {
        let dir = TempDir::new().unwrap();
        let workspace = dir.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let (state, mut job_rx) = create_test_state_with_rx(&workspace).await;

        let url = "git@github.com:org/reg-test.git";
        let id = RegisterRepoRequest {
            url: url.into(),
            auth_type: Some(AuthType::Ssh),
            branch: "main".into(),
            webhook_secret: None,
        }
        .generate_id();

        // Pre-existing, healthy local checkout: a .git dir and a file that a
        // stray background cleanup would have deleted.
        let local_path = crate::models::repo_local_path(&state.workspace_dir, &id);
        std::fs::create_dir_all(std::path::Path::new(&local_path).join(".git")).unwrap();
        std::fs::write(std::path::Path::new(&local_path).join("keep.txt"), b"keep").unwrap();

        // Register the same repo once so the second call is a re-registration.
        let entry = RepoEntry {
            id: id.clone(),
            url: url.into(),
            auth_type: AuthType::Ssh,
            local_path: local_path.clone(),
            branch: "main".into(),
            webhook_secret: None,
            last_indexed: Some("2026-07-06T00:00:00Z".into()),
            status: crate::models::RepoStatus::Indexed,
            last_error: None,
            queued_job: None,
            pending_job: None,
            clean_generation: None,
            last_full_rebuild_knot_version: None,
            source_revision: None,
            keep_index: false,
            vectors_seen_in: None,
            registration: None,
            last_run: None,
        };
        state
            .registry
            .lock()
            .unwrap()
            .add_or_replace(entry)
            .unwrap();

        let body = RegisterRepoRequest {
            url: url.into(),
            auth_type: Some(AuthType::Ssh),
            branch: "main".into(),
            webhook_secret: None,
        };
        let response = register_repo_handler(State(state.clone()), JsonBody(body)).await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);

        // Give any (now-removed) background task a chance to run.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        assert!(
            std::path::Path::new(&local_path).join("keep.txt").exists(),
            "handler must NOT delete the local dir on re-registration (worker does it)"
        );

        // Exactly one Clone job was enqueued.
        match job_rx.try_recv() {
            Ok(crate::models::IndexJob::Clone { repo_id }) => assert_eq!(repo_id, id),
            other => panic!("expected exactly one Clone job, got {other:?}"),
        }
        assert!(job_rx.try_recv().is_err(), "no extra jobs expected");
    }

    fn indexed_entry(id: &str, url: &str, local_path: &str) -> RepoEntry {
        RepoEntry {
            id: id.into(),
            url: url.into(),
            auth_type: AuthType::Ssh,
            local_path: local_path.into(),
            branch: "main".into(),
            webhook_secret: None,
            last_indexed: Some("2026-07-06T00:00:00Z".into()),
            status: crate::models::RepoStatus::Indexed,
            last_error: None,
            queued_job: None,
            pending_job: None,
            clean_generation: None,
            last_full_rebuild_knot_version: None,
            source_revision: None,
            keep_index: false,
            vectors_seen_in: None,
            registration: None,
            last_run: None,
        }
    }

    /// Issue #129: a `file://` URL names the directory git reads.
    #[tokio::test]
    async fn test_register_decodes_the_path_of_a_file_url() {
        let dir = TempDir::new().unwrap();
        let (state, _job_rx) = create_test_state_with_rx(&dir.path().join("ws")).await;
        std::fs::create_dir(dir.path().join("my app")).unwrap();
        for (name, status) in [
            ("my%20app", StatusCode::ACCEPTED),
            ("my%2520app", StatusCode::BAD_REQUEST),
        ] {
            let url = format!("file://{}/{name}", dir.path().display());
            let response =
                register_repo_handler(State(state.clone()), JsonBody(request(&url, None))).await;
            assert_eq!(response.status(), status, "{url}");
        }
        assert!(state.registry.get("my-app").is_some());
    }

    #[tokio::test]
    async fn test_register_missing_local_path_is_rejected_without_touching_entry() {
        let dir = TempDir::new().unwrap();
        let workspace = dir.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let (state, mut job_rx) = create_test_state_with_rx(&workspace).await;

        let missing = dir.path().join("deleted").join("puppeteer");
        let missing_url = missing.to_string_lossy().into_owned();
        let local_path = crate::models::repo_local_path(&state.workspace_dir, "puppeteer");
        state
            .registry
            .lock()
            .unwrap()
            .add_or_replace(indexed_entry("puppeteer", &missing_url, &local_path))
            .unwrap();

        let body = RegisterRepoRequest {
            url: missing_url,
            auth_type: Some(AuthType::Ssh),
            branch: "main".into(),
            webhook_secret: None,
        };
        let response = register_repo_handler(State(state.clone()), JsonBody(body)).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(job_rx.try_recv().is_err(), "no job may be enqueued");

        let entry = state
            .registry
            .lock()
            .unwrap()
            .get("puppeteer")
            .unwrap()
            .clone();
        assert_eq!(entry.status, crate::models::RepoStatus::Indexed);
        assert!(entry.last_indexed.is_some());
    }

    /// Issue #79: a re-registration of a repository only another node has
    /// queued gets a job here; the next one is covered by it. A queue without
    /// room leaves the repository to that node, and an idle one to the
    /// scheduler, its `Clone` recorded.
    #[tokio::test]
    async fn test_reregister_of_a_repository_queued_elsewhere_queues_a_clone() {
        let dir = TempDir::new().unwrap();
        let workspace = dir.path().join("workspace");
        let (state, mut job_rx) = create_test_state_with_capacity(&workspace, 1).await;
        let (queued, pending) = (
            crate::models::RepoStatus::Queued,
            crate::models::RepoStatus::Pending,
        );
        let add = |id: &str, status: &crate::models::RepoStatus| {
            let url = format!("git@github.com:org/{id}.git");
            let local_path = crate::models::repo_local_path(&state.workspace_dir, id);
            let mut entry = indexed_entry(id, &url, &local_path);
            entry.status = status.clone();
            let mut registry = state.registry.lock().unwrap();
            registry.add_or_replace(entry).unwrap();
        };
        let register = async |id: &str| {
            let body = RegisterRepoRequest {
                url: format!("git@github.com:org/{id}.git"),
                auth_type: None,
                branch: "main".into(),
                webhook_secret: None,
            };
            register_repo_handler(State(state.clone()), JsonBody(body))
                .await
                .status()
        };
        add("taken", &queued);
        assert_eq!(register("taken").await, StatusCode::ACCEPTED);
        assert_eq!(register("taken").await, StatusCode::ACCEPTED);
        for (id, before, after) in [
            ("elsewhere", &queued, &queued),
            ("idle", &crate::models::RepoStatus::Indexed, &pending),
        ] {
            add(id, before);
            assert_eq!(register(id).await, StatusCode::TOO_MANY_REQUESTS);
            let entry = state.registry.lock().unwrap().get(id).unwrap().clone();
            assert_eq!(&entry.status, after, "{id}");
            let job = crate::scheduler::recovery_job(&entry);
            assert!(matches!(job, crate::models::IndexJob::Clone { .. }));
        }

        let job = job_rx.try_recv().expect("a job on this node");
        assert!(matches!(job, crate::models::IndexJob::Clone { repo_id } if repo_id == "taken"));
        assert!(job_rx.try_recv().is_err(), "one job is enough");
    }

    #[tokio::test]
    async fn test_reregister_keeps_last_indexed() {
        let dir = TempDir::new().unwrap();
        let workspace = dir.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let (state, _job_rx) = create_test_state_with_rx(&workspace).await;

        let url = "git@github.com:org/kept.git";
        let local_path = crate::models::repo_local_path(&state.workspace_dir, "kept");
        state
            .registry
            .lock()
            .unwrap()
            .add_or_replace(indexed_entry("kept", url, &local_path))
            .unwrap();

        let body = RegisterRepoRequest {
            url: url.into(),
            auth_type: Some(AuthType::Ssh),
            branch: "main".into(),
            webhook_secret: None,
        };
        let response = register_repo_handler(State(state.clone()), JsonBody(body)).await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);

        let entry = state.registry.lock().unwrap().get("kept").unwrap().clone();
        assert_eq!(entry.status, crate::models::RepoStatus::Queued);
        assert_eq!(entry.last_indexed.as_deref(), Some("2026-07-06T00:00:00Z"));
    }

    /// Issue #60: a re-registration that swaps a working tree for its own
    /// `.git`, or back, marks the repository's `Clone` to keep the index, and
    /// so does the same URL again until a job succeeds; any other
    /// registration does not.
    #[tokio::test]
    async fn test_reregister_as_the_own_git_keeps_the_index() {
        let dir = TempDir::new().unwrap();
        let workspace = dir.path().join("workspace");
        let tree = dir.path().join("src").join("app");
        std::fs::create_dir_all(tree.join(".git")).unwrap();
        let (state, _job_rx) = create_test_state_with_rx(&workspace).await;
        let tree_url = tree.to_string_lossy().into_owned();
        let git_url = tree.join(".git").to_string_lossy().into_owned();

        // (URL, whether its Clone keeps the index, whether that Clone succeeds)
        for (url, kept, succeeds) in [
            (&tree_url, false, true),
            (&git_url, true, true),
            (&git_url, false, true),
            (&tree_url, true, false),
            (&tree_url, true, true),
            (&tree_url, false, true),
        ] {
            let response =
                register_repo_handler(State(state.clone()), JsonBody(request(url, None))).await;
            assert_eq!(response.status(), StatusCode::ACCEPTED);
            let mut registry = state.registry.lock().unwrap();
            assert_eq!(
                registry.get("app").unwrap().keep_index,
                kept,
                "registered as {url}"
            );
            // Idle again, so that the next registration requests a Clone.
            if succeeds {
                registry
                    .complete_job("app", CompletedJob::default())
                    .unwrap();
            } else {
                registry.fail_job("app", "failed".into()).unwrap();
            }
        }
    }

    async fn json_body(response: Response) -> serde_json::Value {
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn request(url: &str, auth_type: Option<AuthType>) -> RegisterRepoRequest {
        RegisterRepoRequest {
            url: url.into(),
            auth_type,
            branch: "main".into(),
            webhook_secret: None,
        }
    }

    /// Issue #13: the secret is accepted on registration and never returned.
    #[tokio::test]
    async fn test_get_and_list_never_return_webhook_secret() {
        let dir = TempDir::new().unwrap();
        let (state, _job_rx) = create_test_state_with_rx(dir.path()).await;

        let mut body = request("git@github.com:org/secretive.git", None);
        body.webhook_secret = Some("s3cret".into());
        let response = register_repo_handler(State(state.clone()), JsonBody(body)).await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        assert_eq!(
            state
                .registry
                .lock()
                .unwrap()
                .get("secretive")
                .unwrap()
                .webhook_secret
                .as_deref(),
            Some("s3cret"),
            "the registry keeps the secret for webhook validation"
        );

        let one =
            json_body(get_repo_handler(State(state.clone()), Path("secretive".into())).await).await;
        let all = json_body(list_repos_handler(State(state.clone())).await).await;
        for json in [&one, &all["repositories"][0]] {
            assert!(json.get("webhook_secret").is_none(), "{json}");
            assert_eq!(json["has_webhook_secret"], true);
        }
        assert!(!one.to_string().contains("s3cret"));
        assert!(!all.to_string().contains("s3cret"));
    }

    /// Issue #122: the token of a URL without a path was the repository's id.
    #[tokio::test]
    async fn test_url_credentials_are_in_no_answer() {
        let dir = TempDir::new().unwrap();
        let (state, _job_rx) = create_test_state_with_rx(dir.path()).await;
        let body = request("http://FAKE@127.0.0.1:1/.git", None);
        let response = register_repo_handler(State(state.clone()), JsonBody(body)).await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        assert_eq!(json_body(response).await["id"], "127.0.0.1-1");

        let all = json_body(list_repos_handler(State(state.clone())).await).await;
        assert_eq!(all["repositories"][0]["url"], "http://***@127.0.0.1:1/.git");
        assert!(!all.to_string().contains("FAKE"), "{all}");
    }

    /// A URL git would read as an option is rejected before anything is
    /// stored or enqueued.
    #[tokio::test]
    async fn test_url_starting_with_a_dash_is_rejected() {
        let dir = TempDir::new().unwrap();
        let (state, mut job_rx) = create_test_state_with_rx(dir.path()).await;
        let body = request("--upload-pack=touch${IFS}pwned:x", None);
        let response = register_repo_handler(State(state.clone()), JsonBody(body)).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let json = json_body(response).await;
        assert!(json["error"].as_str().unwrap().contains("'-'"), "{json}");
        assert!(job_rx.try_recv().is_err(), "no job may be enqueued");
        assert!(state.registry.lock().unwrap().list().is_empty());
    }

    /// Issue #38: a blank webhook secret is rejected before anything is
    /// stored or enqueued; one an earlier version stored counts as none.
    #[tokio::test]
    async fn test_blank_webhook_secret_is_no_secret() {
        let dir = TempDir::new().unwrap();
        let (state, mut job_rx) = create_test_state_with_rx(dir.path()).await;

        for blank in ["", " ", "\t\n"] {
            let mut body = request("git@github.com:org/blank.git", None);
            body.webhook_secret = Some(blank.into());
            let response = register_repo_handler(State(state.clone()), JsonBody(body)).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{blank:?}");
            let json = json_body(response).await;
            assert!(
                json["error"].as_str().unwrap().contains("webhook_secret"),
                "{json}"
            );
        }
        assert!(job_rx.try_recv().is_err(), "no job may be enqueued");
        assert!(state.registry.lock().unwrap().list().is_empty());

        let local_path = crate::models::repo_local_path(&state.workspace_dir, "blank");
        let mut entry = indexed_entry("blank", "git@github.com:org/blank.git", &local_path);
        entry.webhook_secret = Some(String::new());
        state
            .registry
            .lock()
            .unwrap()
            .add_or_replace(entry)
            .unwrap();
        let one =
            json_body(get_repo_handler(State(state.clone()), Path("blank".into())).await).await;
        assert_eq!(one["has_webhook_secret"], false);
    }

    /// Issue #108: a secret that no GitLab token could match is rejected; one
    /// with spaces or letters beyond ASCII inside is not.
    #[tokio::test]
    async fn test_webhook_secret_has_no_outer_whitespace() {
        let dir = TempDir::new().unwrap();
        let (state, mut job_rx) = create_test_state_with_rx(dir.path()).await;
        for (value, want) in [
            (" padded ", StatusCode::BAD_REQUEST),
            ("newline\n", StatusCode::BAD_REQUEST),
            ("\ttab", StatusCode::BAD_REQUEST),
            ("contraseña con espacios", StatusCode::ACCEPTED),
        ] {
            let mut body = request("git@github.com:org/padded.git", None);
            body.webhook_secret = Some(value.into());
            let response = register_repo_handler(State(state.clone()), JsonBody(body)).await;
            assert_eq!(response.status(), want, "{value:?}");
            if want == StatusCode::BAD_REQUEST {
                let json = json_body(response).await;
                let error = json["error"].as_str().unwrap();
                assert!(error.contains("whitespace"), "{json}");
                assert!(!error.contains(value.trim()), "the secret is shown: {json}");
                assert!(job_rx.try_recv().is_err(), "no job may be enqueued");
            }
        }
    }

    /// Issue #51: both routes report the knot version of the last rebuild,
    /// as null while it is unknown.
    #[tokio::test]
    async fn test_repos_report_the_last_full_rebuild_knot_version() {
        let dir = TempDir::new().unwrap();
        let (state, _job_rx) = create_test_state_with_rx(dir.path()).await;
        for (id, version) in [("rebuilt", Some("1.24.2")), ("legacy", None)] {
            let local_path = crate::models::repo_local_path(&state.workspace_dir, id);
            let mut entry = indexed_entry(id, &format!("git@github.com:org/{id}.git"), &local_path);
            entry.last_full_rebuild_knot_version = version.map(String::from);
            state
                .registry
                .lock()
                .unwrap()
                .add_or_replace(entry)
                .unwrap();
        }

        let one =
            json_body(get_repo_handler(State(state.clone()), Path("rebuilt".into())).await).await;
        assert_eq!(one["last_full_rebuild_knot_version"], "1.24.2");
        let all = json_body(list_repos_handler(State(state.clone())).await).await;
        let legacy = all["repositories"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == "legacy")
            .unwrap();
        assert_eq!(
            legacy.get("last_full_rebuild_knot_version"),
            Some(&serde_json::Value::Null)
        );
    }

    /// Issue #14: an `auth_type` that contradicts the URL is rejected before
    /// anything is stored or enqueued.
    #[tokio::test]
    async fn test_register_rejects_auth_type_mismatch() {
        let dir = TempDir::new().unwrap();
        let (state, mut job_rx) = create_test_state_with_rx(dir.path()).await;

        for (url, auth) in [
            ("https://github.com/org/private.git", AuthType::Ssh),
            ("git@github.com:org/private.git", AuthType::Https),
        ] {
            let response =
                register_repo_handler(State(state.clone()), JsonBody(request(url, Some(auth))))
                    .await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let json = json_body(response).await;
            assert!(
                json["error"].as_str().unwrap().contains("auth_type"),
                "{json}"
            );
        }
        assert!(job_rx.try_recv().is_err(), "no job may be enqueued");
        assert!(state.registry.lock().unwrap().get("private").is_none());
    }

    /// Issue #34: an id that is not a directory of its own in the workspace
    /// is rejected before anything is stored or enqueued.
    #[tokio::test]
    async fn test_register_rejects_ids_without_a_directory_of_their_own() {
        let dir = TempDir::new().unwrap();
        let (state, mut job_rx) = create_test_state_with_rx(&dir.path().join("ws")).await;
        let src = dir.path().join("src");
        std::fs::create_dir_all(src.join("app").join("sub")).unwrap();
        std::fs::create_dir_all(src.join(".locks")).unwrap();
        let src = src.to_string_lossy();

        for (url, id) in [
            (format!("{src}/app/."), "."),
            (format!("{src}/app/sub/.."), ".."),
            ("http://host/x/..".to_string(), ".."),
            (format!("{src}/.locks"), ".locks"),
        ] {
            let response =
                register_repo_handler(State(state.clone()), JsonBody(request(&url, None))).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{url}");
            let json = json_body(response).await;
            let error = json["error"].as_str().unwrap();
            assert!(error.contains(&format!("ID '{id}'")), "{error}");
        }
        // Issue #127: one too long for the names of its files.
        let long = request(&format!("https://host/o/{}.git", "a".repeat(246)), None);
        let response = register_repo_handler(State(state.clone()), JsonBody(long)).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let error = json_body(response).await["error"].to_string();
        assert!(error.contains("ID is too long"), "{error}");
        assert!(job_rx.try_recv().is_err(), "no job may be enqueued");
        assert!(state.registry.lock().unwrap().list().is_empty());
    }

    /// Issue #37: a local source that the job's wipe would delete (the
    /// repository's own directory in the workspace, or a directory inside
    /// it) is rejected before anything is stored or enqueued.
    #[tokio::test]
    async fn test_register_rejects_a_local_source_in_its_own_workspace_dir() {
        let dir = TempDir::new().unwrap();
        let workspace = dir.path().join("ws");
        let (state, mut job_rx) = create_test_state_with_rx(&workspace).await;
        let nested = workspace.join("outer").join("x").join("outer");
        std::fs::create_dir_all(workspace.join("insrc").join(".git")).unwrap();
        std::fs::create_dir_all(&nested).unwrap();

        for url in [
            workspace.join("insrc").to_string_lossy().into_owned(),
            format!("file://{}", workspace.join("insrc").display()),
            nested.to_string_lossy().into_owned(),
            workspace.to_string_lossy().into_owned(),
        ] {
            let response =
                register_repo_handler(State(state.clone()), JsonBody(request(&url, None))).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{url}");
            let json = json_body(response).await;
            let error = json["error"].as_str().unwrap();
            assert!(error.contains("the local source"), "{error}");
        }
        assert!(job_rx.try_recv().is_err(), "no job may be enqueued");
        assert!(state.registry.lock().unwrap().list().is_empty());
        assert!(workspace.join("insrc").join(".git").exists());
    }

    /// Issue #14: an omitted `auth_type` is inferred from the URL.
    #[tokio::test]
    async fn test_register_infers_auth_type_from_url() {
        let dir = TempDir::new().unwrap();
        let (state, _job_rx) = create_test_state_with_rx(dir.path()).await;

        for (url, id, want) in [
            ("https://github.com/org/web.git", "web", AuthType::Https),
            ("git@github.com:org/key.git", "key", AuthType::Ssh),
        ] {
            let response =
                register_repo_handler(State(state.clone()), JsonBody(request(url, None))).await;
            assert_eq!(response.status(), StatusCode::ACCEPTED);
            let stored = state.registry.lock().unwrap().get(id).unwrap().clone();
            assert_eq!(stored.auth_type, want, "{url}");
        }
    }

    /// Issue #14: a failed job's reason is visible through the API, not
    /// only in the server logs.
    #[tokio::test]
    async fn test_failed_job_error_is_exposed_by_repo_endpoints() {
        let dir = TempDir::new().unwrap();
        let (state, _job_rx) = create_test_state_with_rx(dir.path()).await;
        let local_path = crate::models::repo_local_path(&state.workspace_dir, "private");
        let mut entry = indexed_entry("private", "https://github.com/org/private.git", &local_path);
        entry.status = crate::models::RepoStatus::Cloning;
        state
            .registry
            .lock()
            .unwrap()
            .add_or_replace(entry.clone())
            .unwrap();

        let reason = "source https://github.com/org/private.git is unreachable \
                      (git ls-remote exit code Some(128)): fatal: could not read Username";
        crate::worker::handle_job_failure(&state, &entry, reason.into()).await;

        let one =
            json_body(get_repo_handler(State(state.clone()), Path("private".into())).await).await;
        let all = json_body(list_repos_handler(State(state.clone())).await).await;
        let progress =
            json_body(crate::handlers::batch_progress_handler(State(state.clone())).await).await;
        assert_eq!(one["status"], "error");
        assert_eq!(one["last_error"], reason);
        assert_eq!(all["repositories"][0]["last_error"], reason);
        assert_eq!(progress["repos"][0]["status"], "error");
        assert_eq!(progress["repos"][0]["error"], reason);
    }

    /// A delete once the databases have nothing of `id`: there are none here.
    async fn delete_with_clean_stores(state: &Arc<AppState>, id: &str) -> Response {
        let lock = lock_for_delete(state, id).await;
        let entry = state.registry.lock().unwrap().remove(id).unwrap();
        finish_delete(state, &entry, lock).await
    }

    /// Issue #130: a DELETE holds the repository's lock until all is gone, so
    /// that the job of a new registration waits. When a running job has it,
    /// the new registration is cloned again once the DELETE has ended.
    #[tokio::test]
    async fn test_a_registration_during_its_delete_keeps_its_index() {
        let dir = TempDir::new().unwrap();
        let workspace = dir.path().join("workspace");
        let (state, mut job_rx) = create_test_state_with_rx(&workspace).await;
        let local_path = crate::models::repo_local_path(&state.workspace_dir, "again");
        let entry = indexed_entry("again", "git@github.com:org/again.git", &local_path);
        let lock_path = crate::locking::repo_lock_path(&workspace, "again");
        let register = || {
            let added = state.registry.lock().unwrap().add_or_replace(entry.clone());
            added.unwrap();
        };

        let lock = lock_for_delete(&state, "again").await;
        assert!(crate::locking::is_lock_held(&lock_path));
        register();
        finish_delete(&state, &entry, lock).await;
        assert!(!lock_path.exists(), "its lock file is gone, and the lock");
        assert!(job_rx.try_recv().is_err(), "its own job does the work");

        let _running = crate::locking::acquire_file_lock(&lock_path).unwrap();
        let lock = lock_for_delete(&state, "again").await;
        assert!(lock.is_none(), "a running job has it");
        finish_delete(&state, &entry, lock).await;
        assert!(matches!(
            job_rx.try_recv(),
            Ok(crate::models::IndexJob::Clone { repo_id }) if repo_id == "again"
        ));
        assert!(lock_path.exists(), "the running job's lock file stays");
    }

    /// Issue #127: a repository an earlier version registered under an id too
    /// long to lock can be deleted.
    #[tokio::test]
    async fn test_delete_of_an_id_that_cannot_be_locked() {
        let dir = TempDir::new().unwrap();
        let state = create_test_state(dir.path()).await;
        let id = "a".repeat(251);
        let local_path = crate::models::repo_local_path(&state.workspace_dir, &id);
        let added = state.registry.lock().unwrap().add_or_replace(indexed_entry(
            &id,
            "/src/app",
            &local_path,
        ));
        added.unwrap();
        std::fs::create_dir(&local_path).unwrap();

        let response = delete_with_clean_stores(&state, &id).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(!std::path::Path::new(&local_path).exists());
    }

    /// Issue #96: while a store does not answer, a DELETE is refused, leaves
    /// the repository as it was and can be repeated.
    #[tokio::test]
    async fn test_delete_during_an_outage_deletes_nothing() {
        let dir = TempDir::new().unwrap();
        let workspace = dir.path().join("workspace");
        let state = create_test_state(&workspace).await;
        let checkout = workspace.join("app").join("a.py");
        std::fs::create_dir_all(checkout.parent().unwrap()).unwrap();
        std::fs::write(&checkout, b"keep").unwrap();
        let entry = indexed_entry("app", "/src/app", "app");
        let added = state.registry.lock().unwrap().add_or_replace(entry);
        added.unwrap();

        let delete = |id: &str| delete_repo_handler(State(state.clone()), Path(id.into()));
        for _ in 0..2 {
            let response = delete("app").await;
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            let error = json_body(response).await["error"].to_string();
            for store in ["Neo4j", "Qdrant"] {
                assert!(error.contains(store), "{error}");
            }
        }
        let entry = state.registry.get("app").unwrap();
        assert_eq!(entry.status, crate::models::RepoStatus::Indexed);
        assert!(entry.last_indexed.is_some());
        assert!(checkout.exists());
        assert_eq!(delete("ghost").await.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn test_delete_removes_tracker_from_state() {
        let dir = TempDir::new().unwrap();
        let workspace = dir.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();

        let state = create_test_state(&workspace).await;

        let entry = RepoEntry {
            id: "delete-test".into(),
            url: "git@github.com:org/delete-test.git".into(),
            local_path: "/tmp/delete-test".into(),
            auth_type: AuthType::Ssh,
            branch: "main".into(),
            webhook_secret: None,
            last_indexed: None,
            status: crate::models::RepoStatus::Indexed,
            last_error: None,
            queued_job: None,
            pending_job: None,
            clean_generation: None,
            last_full_rebuild_knot_version: None,
            source_revision: None,
            keep_index: false,
            vectors_seen_in: None,
            registration: None,
            last_run: None,
        };
        state
            .registry
            .lock()
            .unwrap()
            .add_or_replace(entry)
            .unwrap();

        state
            .progress_trackers
            .lock()
            .unwrap()
            .insert("delete-test".into(), crate::models::TrackedRun::start());

        let response = delete_with_clean_stores(&state, "delete-test").await;

        assert_eq!(response.status(), StatusCode::OK);

        let map = state.progress_trackers.lock().unwrap();
        assert!(
            !map.contains_key("delete-test"),
            "tracker should be removed after delete"
        );
    }

    #[tokio::test]
    async fn test_delete_removes_repo_lock_file() {
        let dir = TempDir::new().unwrap();
        let workspace = dir.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();

        let state = create_test_state(&workspace).await;

        let entry = RepoEntry {
            id: "lock-test".into(),
            url: "git@github.com:org/lock-test.git".into(),
            local_path: workspace.join("lock-test").to_string_lossy().into_owned(),
            auth_type: AuthType::Ssh,
            branch: "main".into(),
            webhook_secret: None,
            last_indexed: None,
            status: crate::models::RepoStatus::Indexed,
            last_error: None,
            queued_job: None,
            pending_job: None,
            clean_generation: None,
            last_full_rebuild_knot_version: None,
            source_revision: None,
            keep_index: false,
            vectors_seen_in: None,
            registration: None,
            last_run: None,
        };
        state
            .registry
            .lock()
            .unwrap()
            .add_or_replace(entry)
            .unwrap();

        let lock_path = crate::locking::repo_lock_path(&workspace, "lock-test");
        drop(crate::locking::acquire_file_lock(&lock_path).unwrap());
        assert!(lock_path.exists());

        let response = delete_with_clean_stores(&state, "lock-test").await;

        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            !lock_path.exists(),
            "lock file should be removed after delete"
        );
    }

    /// Issue #52: the lock file of a running job stays, so that no other
    /// job can lock the same path while it writes; the job removes it.
    #[tokio::test]
    async fn test_delete_keeps_the_lock_file_of_a_running_job() {
        let dir = TempDir::new().unwrap();
        let workspace = dir.path().join("workspace");
        let state = create_test_state(&workspace).await;
        let entry = crate::handlers::tests_common::make_test_repo(
            "running",
            &workspace.join("running"),
            crate::models::RepoStatus::Indexing,
        );
        state
            .registry
            .lock()
            .unwrap()
            .add_or_replace(entry)
            .unwrap();
        let lock_path = crate::locking::repo_lock_path(&workspace, "running");
        let held = crate::locking::acquire_file_lock(&lock_path).unwrap();

        let response = delete_with_clean_stores(&state, "running").await;

        assert_eq!(response.status(), StatusCode::OK);
        assert!(state.registry.lock().unwrap().get("running").is_none());
        assert!(lock_path.exists(), "the running job's lock file stays");
        drop(held);
    }

    /// Issue #34: a repository an earlier version registered under `.` or
    /// `..` can be deleted, and the delete leaves the workspace alone.
    #[tokio::test]
    async fn test_delete_of_an_id_without_a_directory_of_its_own_keeps_the_workspace() {
        let dir = TempDir::new().unwrap();
        let workspace = dir.path().join("workspace");
        let kept = [
            workspace.join("victim").join("a.py"),
            dir.path().join("outside.txt"),
        ];
        for file in &kept {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, b"keep").unwrap();
        }
        let state = create_test_state(&workspace).await;

        for id in [".", ".."] {
            let local_path = crate::models::repo_local_path(&state.workspace_dir, id);
            state
                .registry
                .lock()
                .unwrap()
                .add_or_replace(indexed_entry(id, "/src/app", &local_path))
                .unwrap();
            let response = delete_with_clean_stores(&state, id).await;
            assert_eq!(response.status(), StatusCode::OK, "{id}");
        }
        assert!(state.registry.lock().unwrap().list().is_empty());
        for file in &kept {
            assert!(file.exists(), "{} was removed", file.display());
        }
    }

    /// Issue #37: deleting a repository an earlier version registered with
    /// its local source at its own workspace directory keeps the source.
    #[tokio::test]
    async fn test_delete_keeps_a_local_source_in_the_repo_dir() {
        let dir = TempDir::new().unwrap();
        let workspace = dir.path().join("workspace");
        let source = workspace.join("insrc");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join("a.py"), b"keep").unwrap();
        let state = create_test_state(&workspace).await;
        let url = source.to_string_lossy().into_owned();
        state
            .registry
            .lock()
            .unwrap()
            .add_or_replace(indexed_entry("insrc", &url, &url))
            .unwrap();

        let response = delete_with_clean_stores(&state, "insrc").await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(state.registry.lock().unwrap().list().is_empty());
        assert!(source.join("a.py").exists());
    }
}
