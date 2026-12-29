use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use std::sync::Arc;

use crate::handlers::extract::{Path, Query};
use crate::handlers::models::*;
use crate::handlers::scope::{ResolvedScope, registered_ids, scope_or_error, unknown_repos_error};
use crate::models::AppState;
use crate::rebuild::{RebuildRun, RepoDependencies, RunRefusal};

#[utoipa::path(
    post,
    path = "/api/repos/{id}/sync",
    tag = "Indexing",
    params(
        ("id" = String, Path, description = "Repository ID"),
        SyncParams,
    ),
    responses(
        (status = 202, description = "Sync job enqueued, already queued, or deferred until the running job ends", body = serde_json::Value),
        (status = 400, description = "Invalid query parameter", body = ErrorResponse),
        (status = 403, description = "`clean=true` while the server does not allow clean syncs (`KNOT_SERVER_ALLOW_CLEAN_SYNC`)", body = ErrorResponse),
        (status = 404, description = "Repository not found", body = ErrorResponse),
        (status = 409, description = "`clean=true` for a repository without a checkout to rebuild the index from", body = ErrorResponse),
        (status = 429, description = "Indexing queue is full", body = ErrorResponse),
    ),
    description = "Manually trigger a sync (incremental pull + re-index) for a repository. If the local checkout is missing (e.g. the repo is in `error` with no directory), incomplete, or a clone of another URL than the registered one, the worker clones the repository again once it has checked that the source is reachable. A sync requested while a job is running is not lost: the status keeps showing the running job, `resync_pending` becomes `true`, and one extra sync runs when the job ends (several requests collapse into one).\n\nWith `clean=true` (allowed by `KNOT_SERVER_ALLOW_CLEAN_SYNC=true`), the job fetches the existing checkout, then deletes the repository's index and rebuilds it from every file: use it after a knot upgrade whose fixes only reach re-indexed files. It only clones again a checkout that a plain sync would, and the webhook secret and every other registration field stay. Search and callers return partial results for the repository until it completes. `clean_pending` stays `true` until a clean pass succeeds; a failed one is retried by the next job.",
)]
pub async fn sync_repo_handler(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(params): Query<SyncParams>,
) -> Response {
    let message = if params.clean {
        clean_sync(&state, &id)
    } else {
        let outcome = crate::jobs::request_job(&state, &id, crate::models::JobKind::Pull);
        job_outcome_message(&outcome, &id, "Sync job")
    };
    let message = match message {
        Ok(message) => message,
        Err(e) => return e.into_response(),
    };
    tracing::info!("Sync requested for '{}': {}", id, message);
    (
        StatusCode::ACCEPTED,
        Json(serde_json::json!({
            "message": message,
            "repo_id": id
        })),
    )
        .into_response()
}

/// How long Neo4j has to say which repositories depend on which.
const DEPENDENCIES_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

#[utoipa::path(
    post,
    path = "/api/sync/outdated",
    tag = "Indexing",
    params(SyncOutdatedParams),
    responses(
        (status = 200, description = "`dry_run=true`: what the run would do", body = RebuildRun),
        (status = 202, description = "Run started, as planned", body = RebuildRun),
        (status = 400, description = "`repo` is missing, or names a repository that is not registered, or a query parameter is invalid", body = ErrorResponse),
        (status = 403, description = "The server does not allow clean syncs (`KNOT_SERVER_ALLOW_CLEAN_SYNC`)", body = ErrorResponse),
        (status = 409, description = "A run is active, on this node or another, or the job queue holds a single job", body = ErrorResponse),
        (status = 503, description = "Neo4j does not say which repositories depend on which", body = ErrorResponse),
    ),
    description = "Clean-sync, one at a time, those of the repositories in `repo` whose index an older knot than this server's built (`last_full_rebuild_knot_version` older or null), each library before the repositories depending on it, as an upgrade note may ask. The order comes from the dependencies their manifests declare. A repository that is not outdated, or has no checkout to rebuild from, is `skipped` with the reason. When a library fails, or is skipped while outdated, those depending on it are `blocked` and the others go on. `cycles` lists the repositories that depend on each other, for which no order is right. The run lives in the memory of the node that accepted it: if that node stops, the rest is not requested, and the same request goes on with what is left. `dry_run=true` returns the plan and requests nothing; it adds two fields to each repository, to choose which ones to send in `repo` when an upgrade note names some languages only: `extensions`, the number of files by extension in its last index (`{\"java\": 120, \"ts\": 34}`, null when unknown), and `last_full_rebuild_knot_version`. Allowed by `KNOT_SERVER_ALLOW_CLEAN_SYNC=true`.",
)]
pub async fn sync_outdated_handler(
    State(state): State<Arc<AppState>>,
    Query(params): Query<SyncOutdatedParams>,
) -> Result<Response, HandlerError> {
    check_clean_sync_allowed(&state)?;
    let selected = selected_repos(&state, params.repo.as_deref())?;
    let dependencies = registered_dependencies(&state).await.map_err(|reason| {
        error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            format!(
                "Neo4j does not say which repositories depend on which, so nothing was \
                 requested: {reason}"
            ),
        )
    })?;
    let (code, run) = if params.dry_run {
        let plan = crate::rebuild::describe_plan(&state, &selected, &dependencies).await;
        (StatusCode::OK, plan)
    } else {
        let run = crate::rebuild::start(&state, &selected, &dependencies);
        (StatusCode::ACCEPTED, run)
    };
    match run {
        Ok(run) => Ok((code, Json(run)).into_response()),
        Err(RunRefusal::Conflict(reason)) => {
            Err(error_response(StatusCode::CONFLICT, reason).into())
        }
        Err(RunRefusal::Failed(reason)) => {
            Err(error_response(StatusCode::INTERNAL_SERVER_ERROR, reason).into())
        }
    }
}

#[utoipa::path(
    get,
    path = "/api/sync/outdated",
    tag = "Indexing",
    responses(
        (status = 200, description = "The last run, active while `finished_at` is null", body = RebuildRun),
        (status = 404, description = "This node has accepted no run since it started", body = ErrorResponse),
    ),
    description = "The last run of `POST /api/sync/outdated` this node accepted, with each repository `waiting`, `running`, `done`, `failed`, `skipped` or `blocked`. Another node does not know of it.",
)]
pub async fn outdated_run_handler(State(state): State<Arc<AppState>>) -> Response {
    match state.last_rebuild_run.get() {
        Some(run) => (StatusCode::OK, Json(run)).into_response(),
        None => error_response(
            StatusCode::NOT_FOUND,
            "This node has accepted no run since it started",
        ),
    }
}

/// The registered repositories the required parameter `repo` names.
fn selected_repos(state: &AppState, raw: Option<&str>) -> Result<Vec<String>, HandlerError> {
    let raw = raw.unwrap_or_default();
    // Read as `all` by the scopes of the search routes.
    if raw.split(',').all(|id| id.trim().is_empty()) {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            "Missing 'repo': the ids of the repositories, comma-separated, or 'all'",
        )
        .into());
    }
    match scope_or_error(state, Some(raw)) {
        Ok(ResolvedScope::Scope(scope)) => Ok(scope.filter_names()),
        Ok(ResolvedScope::NoRepositories) => Ok(Vec::new()),
        Err(unknown) => Err(unknown_repos_error(&unknown).into()),
    }
}

/// The dependencies between the registered repositories, or why Neo4j does
/// not tell them.
async fn registered_dependencies(state: &AppState) -> Result<RepoDependencies, String> {
    use crate::handlers::repo_graph::{depends_on_edges, repositories_with_node};
    let graph = neo4rs::Graph::new(&state.neo4j_uri, &state.neo4j_user, &state.neo4j_password)
        .map_err(|e| e.to_string())?;
    let ids = registered_ids(state);
    let read = async {
        let edges = depends_on_edges(&graph, ids.clone()).await?;
        let known = repositories_with_node(&graph, ids.clone()).await?;
        let unknown = ids.into_iter().filter(|id| !known.contains(id)).collect();
        Ok::<_, neo4rs::Error>(RepoDependencies { edges, unknown })
    };
    match tokio::time::timeout(DEPENDENCIES_TIMEOUT, read).await {
        Ok(dependencies) => dependencies.map_err(|e| e.to_string()),
        Err(_) => Err(format!(
            "no answer within {}s",
            DEPENDENCIES_TIMEOUT.as_secs()
        )),
    }
}

fn check_clean_sync_allowed(state: &AppState) -> Result<(), HandlerError> {
    if state.allow_clean_sync {
        return Ok(());
    }
    Err(HandlerError::from(error_response(
        StatusCode::FORBIDDEN,
        "Clean syncs are not allowed on this server: start it with \
         KNOT_SERVER_ALLOW_CLEAN_SYNC=true to allow them",
    )))
}

/// Request a clean sync of `id` (issue #44), once the server allows it and
/// the repository has a checkout to rebuild the index from. Returns the 202
/// message, or the error response to send instead.
fn clean_sync(state: &AppState, id: &str) -> Result<String, HandlerError> {
    check_clean_sync_allowed(state)?;
    let Some(entry) = state.registry.get(id) else {
        return Err(HandlerError::from(error_response(
            StatusCode::NOT_FOUND,
            format!("Repository '{id}' not found"),
        )));
    };
    crate::rebuild::check_clean_sync(state, &entry).map_err(|reason| {
        HandlerError::from(error_response(
            StatusCode::CONFLICT,
            format!("Cannot rebuild the index of '{id}': {reason}"),
        ))
    })?;
    match crate::jobs::request_clean_sync(state, id) {
        crate::jobs::JobOutcome::AlreadyQueued => Ok(
            "Clean sync job not enqueued: the job already queued for this repository runs it"
                .to_string(),
        ),
        outcome => job_outcome_message(&outcome, id, "Clean sync job"),
    }
}

/// The 202 message for a job request (`what` names the job, e.g. "Sync
/// job"), or the error response to send instead.
pub(crate) fn job_outcome_message(
    outcome: &crate::jobs::JobOutcome,
    repo_id: &str,
    what: &str,
) -> Result<String, HandlerError> {
    use crate::jobs::JobOutcome;
    match outcome {
        JobOutcome::Enqueued => Ok(format!("{what} enqueued")),
        JobOutcome::AlreadyQueued => Ok(format!(
            "{what} not enqueued: a job is already queued for this repository"
        )),
        JobOutcome::Deferred { status } => Ok(format!(
            "{what} deferred: the repository is {status}; it will run once the current job ends"
        )),
        JobOutcome::NotFound => Err(HandlerError::from(error_response(
            StatusCode::NOT_FOUND,
            format!("Repository '{repo_id}' not found"),
        ))),
        JobOutcome::QueueFull => Err(HandlerError::from(error_response(
            StatusCode::TOO_MANY_REQUESTS,
            "Server is at maximum capacity: indexing queue is full",
        ))),
        JobOutcome::Failed(e) => {
            tracing::error!("Failed to enqueue {what} for '{repo_id}': {e}");
            Err(HandlerError::from(error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to enqueue {}", what.to_lowercase()),
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::tests_common::{
        create_test_state_with_capacity, create_test_state_with_rx, make_test_repo,
    };
    use crate::models::{IndexJob, RepoEntry, RepoStatus, RepoView};
    use tempfile::TempDir;

    /// The status and message (or error) of a sync of `id`.
    async fn sync(state: &Arc<AppState>, id: &str, clean: bool) -> (StatusCode, String) {
        let response = sync_repo_handler(
            State(state.clone()),
            Path(id.to_string()),
            Query(SyncParams { clean }),
        )
        .await;
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let text = json["message"].as_str().or(json["error"].as_str());
        (status, text.unwrap_or_default().to_string())
    }

    /// An indexed repository `id` at `local`, with a checkout when `checkout`.
    fn add_repo(state: &Arc<AppState>, id: &str, local: &std::path::Path, checkout: bool) {
        std::fs::create_dir_all(local).unwrap();
        if checkout {
            std::fs::create_dir_all(local.join(".git")).unwrap();
        }
        let mut repo = make_test_repo(id, local, RepoStatus::Indexed);
        repo.last_indexed = Some("2026-12-01T00:00:00Z".into());
        state.registry.lock().unwrap().add_or_replace(repo).unwrap();
    }

    fn entry(state: &Arc<AppState>, id: &str) -> RepoEntry {
        state.registry.lock().unwrap().get(id).unwrap().clone()
    }

    /// Issue #44: a clean sync enqueues a Pull and leaves a clean pass
    /// pending; one requested while that job is queued is covered by it, and
    /// a plain sync leaves it pending.
    #[tokio::test]
    async fn test_clean_sync_enqueues_a_clean_pass() {
        let dir = TempDir::new().unwrap();
        let workspace = dir.path().join("ws");
        let (state, mut job_rx) = create_test_state_with_rx(&workspace).await;
        add_repo(&state, "app", &workspace.join("app"), true);

        assert_eq!(
            sync(&state, "app", true).await,
            (StatusCode::ACCEPTED, "Clean sync job enqueued".to_string())
        );
        assert!(matches!(job_rx.try_recv(), Ok(IndexJob::Pull { .. })));
        let (status, message) = sync(&state, "app", true).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert!(message.contains("already queued for this repository runs it"));
        let (status, _) = sync(&state, "app", false).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert!(job_rx.try_recv().is_err(), "the queued job covers both");
        assert!(RepoView::from(&entry(&state, "app")).clean_pending);
        assert_eq!(entry(&state, "app").clean_generation, Some(2));
    }

    /// Issue #44: a clean sync is refused while the server does not allow
    /// it, for an unknown repository, and for one without a checkout to
    /// rebuild from or outside the workspace. A plain sync is unaffected.
    #[tokio::test]
    async fn test_clean_sync_refusals_leave_nothing_pending() {
        let dir = TempDir::new().unwrap();
        let workspace = dir.path().join("ws");
        let (mut state, mut job_rx) = create_test_state_with_rx(&workspace).await;
        add_repo(&state, "app", &workspace.join("app"), true);
        add_repo(&state, "nockout", &workspace.join("nockout"), false);
        add_repo(&state, "away", &dir.path().join("away"), true);

        Arc::get_mut(&mut state).unwrap().allow_clean_sync = false;
        let (status, error) = sync(&state, "app", true).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(
            error.contains("KNOT_SERVER_ALLOW_CLEAN_SYNC=true"),
            "{error}"
        );
        assert_eq!(sync(&state, "app", false).await.0, StatusCode::ACCEPTED);
        assert!(matches!(job_rx.try_recv(), Ok(IndexJob::Pull { .. })));

        Arc::get_mut(&mut state).unwrap().allow_clean_sync = true;
        assert_eq!(sync(&state, "ghost", true).await.0, StatusCode::NOT_FOUND);
        let (status, error) = sync(&state, "nockout", true).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(error.contains("has none"), "{error}");
        let (status, error) = sync(&state, "away", true).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(error.contains("not"), "{error}");

        assert!(job_rx.try_recv().is_err());
        for id in ["app", "nockout", "away"] {
            assert_eq!(entry(&state, id).clean_generation, None, "{id}");
        }
    }

    /// Issue #44: a clean sync whose job cannot be enqueued leaves no clean
    /// pass pending for a later job.
    #[tokio::test]
    async fn test_clean_sync_with_a_full_queue_leaves_nothing_pending() {
        let dir = TempDir::new().unwrap();
        let workspace = dir.path().join("ws");
        let (state, _job_rx) = create_test_state_with_capacity(&workspace, 1).await;
        add_repo(&state, "app", &workspace.join("app"), true);
        state
            .job_tx
            .try_send(IndexJob::Pull {
                repo_id: "other".into(),
            })
            .unwrap();

        assert_eq!(
            sync(&state, "app", true).await.0,
            StatusCode::TOO_MANY_REQUESTS
        );
        let entry = entry(&state, "app");
        assert_eq!(entry.status, RepoStatus::Indexed);
        assert_eq!(entry.clean_generation, None);
    }
}
