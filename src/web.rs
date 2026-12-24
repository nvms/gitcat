use std::collections::HashMap;
use std::sync::Arc;

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get;
use maud::Markup;
use tokio::sync::Semaphore;

use crate::config::Config;
use crate::view::repository::{Context, Older, Summary, TreeView};
use crate::{git, repo, view};

pub type AppState = Arc<Config>;

/// Bounds on how many requests may read repositories and render at once. The
/// actual number follows the CPU count; the ceiling is there because each one
/// can hold tens of megabytes.
const MIN_WORKERS: usize = 2;
const MAX_WORKERS: usize = 8;

#[derive(Clone)]
struct Server {
    config: AppState,
    workers: Arc<Semaphore>,
}

impl Server {
    fn new(config: AppState) -> Self {
        let cpus = std::thread::available_parallelism().map_or(MIN_WORKERS, |n| n.get());

        Self {
            config,
            workers: Arc::new(Semaphore::new(cpus.clamp(MIN_WORKERS, MAX_WORKERS))),
        }
    }

    /// Runs git and rendering work off the async runtime, which it would
    /// otherwise stall for every other connection.
    async fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Config) -> Result<T, AppError> + Send + 'static,
    ) -> Result<T, AppError> {
        let config = self.config.clone();
        let permit = self
            .workers
            .clone()
            .acquire_owned()
            .await
            .map_err(|e| AppError::Internal(e.to_string()))?;

        tokio::task::spawn_blocking(move || {
            // held by the work itself, which runs on even if the client hangs up
            let _permit = permit;
            work(&config)
        })
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?
    }
}

/// Commits per page in the log view.
const LOG_PAGE_SIZE: usize = 50;

/// Commits shown on a repository summary page.
const SUMMARY_COMMITS: usize = 10;

#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error("Not Found")]
    NotFound,
    #[error("Internal Server Error")]
    Internal(String),
}

impl From<repo::RepoError> for AppError {
    fn from(e: repo::RepoError) -> Self {
        match e {
            repo::RepoError::InvalidName | repo::RepoError::NotFound => AppError::NotFound,
            other => AppError::Internal(other.to_string()),
        }
    }
}

impl From<git::GitError> for AppError {
    fn from(e: git::GitError) -> Self {
        match e {
            git::GitError::UnknownRevision | git::GitError::UnknownPath => AppError::NotFound,
            git::GitError::Read(message) => AppError::Internal(message),
        }
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let status = match self {
            AppError::NotFound => StatusCode::NOT_FOUND,
            AppError::Internal(ref message) => {
                tracing::error!(error = %message, "request failed");
                StatusCode::INTERNAL_SERVER_ERROR
            }
        };

        (status, view::error(status, &self.to_string())).into_response()
    }
}

pub fn router(config: AppState) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/static/{version}/style.css", get(stylesheet))
        .route("/{repo}", get(summary))
        .route("/{repo}/log/{rev}", get(log))
        .route("/{repo}/commit/{rev}", get(commit))
        .route("/{repo}/tree/{rev}", get(tree_root))
        .route("/{repo}/tree/{rev}/{*path}", get(tree))
        .route("/{repo}/blob/{rev}/{*path}", get(blob))
        .route("/{repo}/raw/{rev}/{*path}", get(raw))
        .fallback(not_found)
        .with_state(Server::new(config))
}

async fn index(State(server): State<Server>) -> Result<Markup, AppError> {
    server
        .run(move |config| {
            let repos = repo::discover(&config.repos)?;
            Ok(view::index::render(config, &repos))
        })
        .await
}

async fn summary(
    State(server): State<Server>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Result<Markup, AppError> {
    server
        .run(move |config| {
            let git_repo = repo::open(&config.repos, &name)?;
            let name = repo::validate_name(&name)?.to_owned();
            let rev = git::default_branch(&git_repo);

            let commits = match git::resolve(&git_repo, &rev) {
                Ok(head) => git::history(&git_repo, head, 0, SUMMARY_COMMITS)?.0,
                Err(_) => Vec::new(),
            };

            let (entries, readme) = match git::resolve(&git_repo, &rev) {
                Ok(head) => (
                    git::tree(&git_repo, head, "").unwrap_or_default(),
                    git::readme(&git_repo, head, ""),
                ),
                Err(_) => (Vec::new(), None),
            };

            let host = headers.get(header::HOST).and_then(|h| h.to_str().ok());
            let clone_url = format!("git clone {}/{}.git", config.origin_for(host), name);
            let branches = git::branches(&git_repo);
            let tags = git::tags(&git_repo);

            let ctx = Context {
                repo: &name,
                rev: &rev,
            };

            Ok(view::repository::summary(
                &ctx,
                &Summary {
                    clone_url: &clone_url,
                    branches: &branches,
                    tags: &tags,
                    commits: &commits,
                    entries: &entries,
                    readme: readme.as_ref(),
                },
            ))
        })
        .await
}

async fn log(
    State(server): State<Server>,
    Path((name, rev)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Markup, AppError> {
    let skip = query
        .get("skip")
        .and_then(|skip| skip.parse().ok())
        .unwrap_or(0);

    server
        .run(move |config| {
            let git_repo = repo::open(&config.repos, &name)?;
            let name = repo::validate_name(&name)?.to_owned();
            let start = git::resolve(&git_repo, &rev)?;
            let (commits, more) = git::history(&git_repo, start, skip, LOG_PAGE_SIZE)?;
            let older = more.then(|| Older {
                start: start.to_string(),
                skip: skip + commits.len(),
            });

            let ctx = Context {
                repo: &name,
                rev: &rev,
            };

            Ok(view::repository::log(&ctx, &commits, older.as_ref()))
        })
        .await
}

async fn commit(
    State(server): State<Server>,
    Path((name, rev)): Path<(String, String)>,
) -> Result<Markup, AppError> {
    server
        .run(move |config| {
            let git_repo = repo::open(&config.repos, &name)?;
            let name = repo::validate_name(&name)?.to_owned();
            let id = git::resolve(&git_repo, &rev)?;
            let commit = git::commit(&git_repo, id)?;
            let diff = git::commit_diff(&git_repo, id)?;

            let ctx = Context {
                repo: &name,
                rev: &rev,
            };

            Ok(view::repository::commit(&ctx, &commit, &diff))
        })
        .await
}

async fn tree_root(
    state: State<Server>,
    Path((name, rev)): Path<(String, String)>,
) -> Result<Markup, AppError> {
    tree(state, Path((name, rev, String::new()))).await
}

async fn tree(
    State(server): State<Server>,
    Path((name, rev, path)): Path<(String, String, String)>,
) -> Result<Markup, AppError> {
    server
        .run(move |config| {
            let git_repo = repo::open(&config.repos, &name)?;
            let name = repo::validate_name(&name)?.to_owned();
            let id = git::resolve(&git_repo, &rev)?;
            let items = git::tree(&git_repo, id, &path)?;
            let readme = git::readme(&git_repo, id, &path);

            let ctx = Context {
                repo: &name,
                rev: &rev,
            };

            Ok(view::repository::tree(
                &ctx,
                &TreeView {
                    path: &path,
                    items: &items,
                    readme: readme.as_ref(),
                },
            ))
        })
        .await
}

async fn blob(
    State(server): State<Server>,
    Path((name, rev, path)): Path<(String, String, String)>,
) -> Result<Response, AppError> {
    server
        .run(move |config| {
            let git_repo = repo::open(&config.repos, &name)?;
            let name = repo::validate_name(&name)?.to_owned();
            let id = git::resolve(&git_repo, &rev)?;
            let ctx = Context {
                repo: &name,
                rev: &rev,
            };

            // links in markdown cannot always tell a directory from a file
            if git::is_directory(&git_repo, id, &path) {
                return Ok(Redirect::temporary(&ctx.at("tree", &path)).into_response());
            }
            let blob = git::blob(&git_repo, id, &path)?;

            Ok(view::repository::blob(&ctx, &path, &blob).into_response())
        })
        .await
}

/// Raw blobs are served as plain text with sniffing disabled. Serving them as
/// their guessed content type would let a pushed HTML file run script under
/// this origin.
async fn raw(
    State(server): State<Server>,
    Path((name, rev, path)): Path<(String, String, String)>,
) -> Result<Response, AppError> {
    server
        .run(move |config| {
            let git_repo = repo::open(&config.repos, &name)?;
            let id = git::resolve(&git_repo, &rev)?;
            let blob = git::blob(&git_repo, id, &path)?;

            Ok((
                [
                    (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
                    (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                    (header::CONTENT_DISPOSITION, "inline"),
                ],
                blob.bytes,
            )
                .into_response())
        })
        .await
}

/// The URL carries a fingerprint of the content, so this can be cached hard -
/// a new build links a new URL rather than being shadowed by a stale copy.
async fn stylesheet() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/css; charset=utf-8"),
            (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
        ],
        view::STYLE,
    )
}

async fn not_found() -> AppError {
    AppError::NotFound
}
