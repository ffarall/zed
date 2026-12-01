use std::{path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Context as _, Result, anyhow, bail};
use collections::HashMap;
use futures::{FutureExt as _, future::Shared};
use gpui::{
    App, AppContext as _, Context, Entity, EntityId, EventEmitter, Global, SharedString,
    Subscription, Task, WeakEntity,
};
use project::{
    Project,
    git_store::{GitStoreEvent, Repository, RepositoryEvent},
};
use util::ResultExt as _;

use crate::{
    api::{
        GithubClient, GithubHost, PullRequestDetails, PullRequestState, PullRequestSummary,
        RepositoryInfo, RepositoryName, SearchPage,
    },
    auth::{AuthEvent, AuthState, GithubAuth, Session},
    checkout::{self, CheckoutRequest},
    pull_request::PullRequest,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GithubRemote {
    pub remote_name: SharedString,
    pub repository: RepositoryName,
}

#[derive(Clone)]
pub struct RepositoryContext {
    pub host: GithubHost,
    pub git_repository: Entity<Repository>,
    pub work_directory: PathBuf,
    pub remotes: Vec<GithubRemote>,
    pub selected: RepositoryName,
    pub current_branch: Option<SharedString>,
    pub upstream: Option<(SharedString, SharedString)>,
    pub head_sha: Option<SharedString>,
}

impl RepositoryContext {
    pub fn remote_for_repository(&self, repository: &RepositoryName) -> Option<&GithubRemote> {
        self.remotes.iter().find(|remote| {
            remote
                .repository
                .owner
                .eq_ignore_ascii_case(&repository.owner)
                && remote
                    .repository
                    .name
                    .eq_ignore_ascii_case(&repository.name)
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PullRequestStoreEvent {
    ContextChanged,
    SessionChanged,
    CurrentBranchPullRequestChanged,
    PullRequestsChanged,
}

type SharedRepositoryInfo = Shared<Task<Result<RepositoryInfo, Arc<anyhow::Error>>>>;

pub struct PullRequestStore {
    project: Entity<Project>,
    auth: Entity<GithubAuth>,
    context: Option<RepositoryContext>,
    repository_infos: HashMap<RepositoryName, SharedRepositoryInfo>,
    pull_requests: HashMap<(RepositoryName, u64), WeakEntity<PullRequest>>,
    current_branch_pull_request: Option<PullRequestSummary>,
    current_branch_task: Option<Task<()>>,
    delayed_refresh_task: Option<Task<()>>,
    checking_out: Option<u64>,
    _subscriptions: Vec<Subscription>,
}

#[derive(Default)]
struct StoreRegistry(HashMap<EntityId, WeakEntity<PullRequestStore>>);

impl Global for StoreRegistry {}

impl EventEmitter<PullRequestStoreEvent> for PullRequestStore {}

impl PullRequestStore {
    /// Returns the store for the project, creating one if needed.
    pub fn for_project(project: &Entity<Project>, cx: &mut App) -> Option<Entity<Self>> {
        let auth = GithubAuth::global(cx)?;
        let project_id = project.entity_id();
        if let Some(store) = cx
            .default_global::<StoreRegistry>()
            .0
            .get(&project_id)
            .and_then(|store| store.upgrade())
        {
            return Some(store);
        }
        let store = cx.new(|cx| Self::new(project.clone(), auth, cx));
        let registry = cx.default_global::<StoreRegistry>();
        registry.0.retain(|_, store| store.upgrade().is_some());
        registry.0.insert(project_id, store.downgrade());
        Some(store)
    }

    fn new(project: Entity<Project>, auth: Entity<GithubAuth>, cx: &mut Context<Self>) -> Self {
        let git_store = project.read(cx).git_store().clone();
        let subscriptions = vec![
            cx.subscribe(&git_store, |this, _, event, cx| match event {
                GitStoreEvent::ActiveRepositoryChanged(_)
                | GitStoreEvent::RepositoryAdded
                | GitStoreEvent::RepositoryRemoved(_) => this.update_context(cx),
                GitStoreEvent::RepositoryUpdated(
                    _,
                    RepositoryEvent::HeadChanged | RepositoryEvent::BranchListChanged,
                    true,
                ) => this.update_context(cx),
                _ => {}
            }),
            cx.subscribe(&auth, |this, _, event, cx| {
                let AuthEvent::Changed(host) = event;
                if this
                    .context
                    .as_ref()
                    .is_some_and(|context| &context.host == host)
                {
                    this.repository_infos.clear();
                    cx.emit(PullRequestStoreEvent::SessionChanged);
                    this.refresh_current_branch_pull_request(cx);
                    cx.notify();
                }
            }),
        ];
        let mut this = Self {
            project,
            auth,
            context: None,
            repository_infos: HashMap::default(),
            pull_requests: HashMap::default(),
            current_branch_pull_request: None,
            current_branch_task: None,
            delayed_refresh_task: None,
            checking_out: None,
            _subscriptions: subscriptions,
        };
        this.update_context(cx);
        this
    }

    pub fn project(&self) -> &Entity<Project> {
        &self.project
    }

    pub fn auth(&self) -> &Entity<GithubAuth> {
        &self.auth
    }

    pub fn context(&self) -> Option<&RepositoryContext> {
        self.context.as_ref()
    }

    pub fn auth_state(&self, cx: &App) -> Option<AuthState> {
        let context = self.context.as_ref()?;
        self.auth.read(cx).state(&context.host).cloned()
    }

    pub fn session(&self, cx: &App) -> Option<Session> {
        let context = self.context.as_ref()?;
        self.auth.read(cx).session(&context.host).cloned()
    }

    pub fn client(&self, cx: &App) -> Option<GithubClient> {
        self.session(cx).map(|session| session.client)
    }

    pub fn current_branch_pull_request(&self) -> Option<&PullRequestSummary> {
        self.current_branch_pull_request.as_ref()
    }

    pub fn checking_out(&self) -> Option<u64> {
        self.checking_out
    }

    pub fn select_repository(&mut self, repository: RepositoryName, cx: &mut Context<Self>) {
        if let Some(context) = &mut self.context
            && context.selected != repository
        {
            context.selected = repository;
            cx.emit(PullRequestStoreEvent::ContextChanged);
            self.refresh_current_branch_pull_request(cx);
            cx.notify();
        }
    }

    fn update_context(&mut self, cx: &mut Context<Self>) {
        let new_context = self
            .project
            .read(cx)
            .active_repository(cx)
            .and_then(|repository| {
                let snapshot = repository.read(cx).snapshot();
                let mut remotes = Vec::new();
                let mut host = None;
                for (remote_name, url) in [
                    ("upstream", snapshot.remote_upstream_url.as_ref()),
                    ("origin", snapshot.remote_origin_url.as_ref()),
                ] {
                    let Some(url) = url else {
                        continue;
                    };
                    let Some((remote_host, repository_name)) = parse_github_remote_url(url) else {
                        continue;
                    };
                    if host.as_ref().is_some_and(|host| host != &remote_host) {
                        continue;
                    }
                    host = Some(remote_host);
                    remotes.push(GithubRemote {
                        remote_name: remote_name.into(),
                        repository: repository_name,
                    });
                }
                let host = host?;
                let previous_selection = self
                    .context
                    .as_ref()
                    .filter(|context| context.git_repository == repository)
                    .map(|context| context.selected.clone())
                    .filter(|selected| remotes.iter().any(|remote| &remote.repository == selected));
                let selected = previous_selection
                    .or_else(|| remotes.first().map(|remote| remote.repository.clone()))?;
                let branch = snapshot.branch.as_ref();
                let upstream = branch.and_then(|branch| {
                    let upstream = branch.upstream.as_ref()?;
                    let remote_name = upstream.remote_name()?;
                    let branch_name = upstream.branch_name()?;
                    Some((
                        SharedString::from(remote_name.to_string()),
                        SharedString::from(branch_name.to_string()),
                    ))
                });
                Some(RepositoryContext {
                    host,
                    git_repository: repository,
                    work_directory: snapshot.work_directory_abs_path.to_path_buf(),
                    remotes,
                    selected,
                    current_branch: branch.map(|branch| branch.name().to_string().into()),
                    upstream,
                    head_sha: snapshot
                        .head_commit
                        .as_ref()
                        .map(|commit| commit.sha.clone()),
                })
            });

        let context_changed = match (&self.context, &new_context) {
            (None, None) => false,
            (Some(old), Some(new)) => {
                old.host != new.host
                    || old.git_repository != new.git_repository
                    || old.remotes != new.remotes
                    || old.selected != new.selected
            }
            _ => true,
        };
        let branch_changed = match (&self.context, &new_context) {
            (Some(old), Some(new)) => {
                old.current_branch != new.current_branch
                    || old.upstream != new.upstream
                    || old.head_sha != new.head_sha
            }
            _ => context_changed,
        };

        if let Some(context) = &new_context {
            let host = context.host.clone();
            self.auth
                .update(cx, |auth, cx| auth.ensure_session(&host, cx));
        }
        self.context = new_context;

        if context_changed {
            self.repository_infos.clear();
            cx.emit(PullRequestStoreEvent::ContextChanged);
        }
        if context_changed || branch_changed {
            self.refresh_current_branch_pull_request(cx);
        }
        cx.notify();
    }

    pub fn repository_info(
        &mut self,
        repository: &RepositoryName,
        cx: &mut Context<Self>,
    ) -> Task<Result<RepositoryInfo>> {
        let Some(client) = self.client(cx) else {
            return Task::ready(Err(anyhow!("not signed in to GitHub")));
        };
        let task = self
            .repository_infos
            .entry(repository.clone())
            .or_insert_with(|| {
                let repository = repository.clone();
                cx.background_spawn(async move {
                    client.repository(&repository).await.map_err(Arc::new)
                })
                .shared()
            })
            .clone();
        cx.background_spawn(async move { task.await.map_err(|error| anyhow!("{error:#}")) })
    }

    pub fn search(
        &self,
        query: String,
        first: u32,
        after: Option<String>,
        cx: &App,
    ) -> Task<Result<SearchPage>> {
        let Some(client) = self.client(cx) else {
            return Task::ready(Err(anyhow!("not signed in to GitHub")));
        };
        cx.background_spawn(async move { client.search_pull_requests(&query, first, after).await })
    }

    /// Finds open pull requests whose head branch is checked out locally.
    pub fn local_pull_requests(&self, cx: &App) -> Task<Result<Vec<PullRequestSummary>>> {
        let Some(client) = self.client(cx) else {
            return Task::ready(Err(anyhow!("not signed in to GitHub")));
        };
        let Some(context) = self.context.clone() else {
            return Task::ready(Ok(Vec::new()));
        };
        let snapshot = context.git_repository.read(cx).snapshot();
        let default_branch = snapshot.remote_default_branch.clone();
        let mut branches: Vec<_> = snapshot
            .branch_list
            .iter()
            .filter(|branch| !branch.is_remote())
            .filter_map(|branch| {
                let commit_timestamp = branch
                    .most_recent_commit
                    .as_ref()
                    .map(|commit| commit.commit_timestamp)
                    .unwrap_or_default();
                match branch.upstream.as_ref() {
                    Some(upstream) => Some((
                        upstream.remote_name().map(str::to_string),
                        upstream.branch_name()?.to_string(),
                        commit_timestamp,
                    )),
                    None if !is_default_branch_name(branch.name(), default_branch.as_deref()) => {
                        Some((None, branch.name().to_string(), commit_timestamp))
                    }
                    None => None,
                }
            })
            .collect();
        branches.sort_by_key(|(_, _, timestamp)| std::cmp::Reverse(*timestamp));
        branches.truncate(50);
        let selected = context.selected.clone();
        cx.background_spawn(async move {
            let branch_names: Vec<String> = branches
                .iter()
                .map(|(_, branch, _)| branch.clone())
                .collect();
            let mut found = client
                .pull_requests_for_branches(&selected, &branch_names)
                .await?;
            let mut result = Vec::new();
            for (remote_name, branch, _) in &branches {
                let Some(candidates) = found.remove(branch) else {
                    continue;
                };
                let remote_owner = remote_name.as_ref().and_then(|remote_name| {
                    context
                        .remotes
                        .iter()
                        .find(|remote| remote.remote_name.as_ref() == remote_name)
                        .map(|remote| remote.repository.owner.clone())
                });
                let matching = candidates.into_iter().find(|pull_request| {
                    pull_request.state == PullRequestState::Open
                        && match (&remote_owner, &pull_request.head_repository) {
                            (Some(owner), Some(head)) => owner.eq_ignore_ascii_case(&head.owner),
                            _ => true,
                        }
                });
                if let Some(pull_request) = matching
                    && !result
                        .iter()
                        .any(|existing: &PullRequestSummary| existing.number == pull_request.number)
                {
                    result.push(pull_request);
                }
            }
            Ok(result)
        })
    }

    pub fn refresh_current_branch_pull_request(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client(cx) else {
            if self.current_branch_pull_request.take().is_some() {
                cx.emit(PullRequestStoreEvent::CurrentBranchPullRequestChanged);
            }
            return;
        };
        let Some(context) = self.context.clone() else {
            return;
        };
        let Some(branch) = context.current_branch.clone() else {
            if self.current_branch_pull_request.take().is_some() {
                cx.emit(PullRequestStoreEvent::CurrentBranchPullRequestChanged);
            }
            return;
        };
        let (remote_owner, remote_branch) = match &context.upstream {
            Some((remote_name, remote_branch)) => (
                context
                    .remotes
                    .iter()
                    .find(|remote| &remote.remote_name == remote_name)
                    .map(|remote| remote.repository.owner.clone()),
                remote_branch.clone(),
            ),
            None => {
                let default_branch = context
                    .git_repository
                    .read(cx)
                    .snapshot()
                    .remote_default_branch;
                if is_default_branch_name(&branch, default_branch.as_deref()) {
                    if self.current_branch_pull_request.take().is_some() {
                        cx.emit(PullRequestStoreEvent::CurrentBranchPullRequestChanged);
                    }
                    return;
                }
                (None, branch)
            }
        };
        let selected = context.selected;
        let head_sha = context.head_sha;
        self.current_branch_task = Some(cx.spawn(async move |this, cx| {
            let result = client
                .pull_requests_for_branches(&selected, &[remote_branch.to_string()])
                .await;
            let pull_request = match result {
                Ok(mut found) => found.remove(remote_branch.as_ref()).and_then(|candidates| {
                    let mut candidates: Vec<_> = candidates
                        .into_iter()
                        .filter(|pull_request| {
                            match (&remote_owner, &pull_request.head_repository) {
                                (Some(owner), Some(head)) => {
                                    owner.eq_ignore_ascii_case(&head.owner)
                                }
                                _ => true,
                            }
                        })
                        .collect();
                    // Prefer open pull requests, then the one matching the checked out commit.
                    candidates.sort_by_key(|pull_request| {
                        (
                            pull_request.state != PullRequestState::Open,
                            head_sha.as_ref() != Some(&pull_request.head_ref_oid),
                        )
                    });
                    candidates.into_iter().next()
                }),
                Err(error) => {
                    log::warn!("failed to find pull request for branch {remote_branch}: {error:#}");
                    None
                }
            };
            this.update(cx, |this, cx| {
                if this.current_branch_pull_request != pull_request {
                    this.current_branch_pull_request = pull_request;
                    cx.emit(PullRequestStoreEvent::CurrentBranchPullRequestChanged);
                    cx.notify();
                }
            })
            .ok();
        }));
    }

    /// Returns the shared model for a pull request, creating it if needed.
    pub fn pull_request(
        &mut self,
        repository: RepositoryName,
        number: u64,
        cx: &mut Context<Self>,
    ) -> Result<Entity<PullRequest>> {
        let key = (repository.clone(), number);
        if let Some(pull_request) = self
            .pull_requests
            .get(&key)
            .and_then(|entry| entry.upgrade())
        {
            return Ok(pull_request);
        }
        let client = match self.auth_state(cx) {
            Some(AuthState::SignedIn(session)) => session.client,
            Some(AuthState::Loading) | None => {
                bail!("Still connecting to GitHub. Try again in a moment.")
            }
            Some(AuthState::SignedOut { .. }) => bail!("Sign in to GitHub to view pull requests"),
        };
        let store = cx.weak_entity();
        let pull_request = cx.new(|cx| PullRequest::new(store, client, repository, number, cx));
        self.pull_requests
            .retain(|_, entry| entry.upgrade().is_some());
        self.pull_requests.insert(key, pull_request.downgrade());
        Ok(pull_request)
    }

    pub fn notify_pull_requests_changed(&mut self, cx: &mut Context<Self>) {
        cx.emit(PullRequestStoreEvent::PullRequestsChanged);
        self.refresh_current_branch_pull_request(cx);
    }

    /// GitHub's search index lags behind changes, so lists are refreshed again later.
    pub fn notify_pull_requests_changed_after(&mut self, delay: Duration, cx: &mut Context<Self>) {
        self.delayed_refresh_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            this.update(cx, |this, cx| this.notify_pull_requests_changed(cx))
                .log_err();
        }));
    }

    /// Whether the working copy has the pull request's head checked out.
    pub fn is_checked_out(&self, details: &PullRequestDetails) -> bool {
        let Some(context) = &self.context else {
            return false;
        };
        if let Some(current) = &self.current_branch_pull_request
            && current.number == details.number
            && current.repository == details.repository
        {
            return true;
        }
        context
            .head_sha
            .as_ref()
            .is_some_and(|sha| sha == &details.head_ref_oid)
    }

    pub fn checkout(
        &mut self,
        details: &PullRequestDetails,
        cx: &mut Context<Self>,
    ) -> Task<Result<String>> {
        let Some(context) = self.context.clone() else {
            return Task::ready(Err(anyhow!("No Git repository is open")));
        };
        if !self.project.read(cx).is_local() {
            return Task::ready(Err(anyhow!(
                "Checking out pull requests is only supported for local projects"
            )));
        }
        if self.checking_out.is_some() {
            return Task::ready(Err(anyhow!("A checkout is already in progress")));
        }
        let base_remote = context
            .remote_for_repository(&details.repository)
            .map(|remote| remote.remote_name.to_string());
        let request = CheckoutRequest {
            work_directory: context.work_directory.clone(),
            number: details.number,
            base_remote,
            head_ref_name: details.head_ref_name.to_string(),
            head_repository: details.head_repository.clone(),
            host: context.host.clone(),
        };
        self.checking_out = Some(details.number);
        cx.notify();
        let git_repository = context.git_repository.downgrade();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { checkout::checkout(request).await })
                .await;
            this.update(cx, |this, cx| {
                this.checking_out = None;
                cx.notify();
            })
            .log_err();
            if result.is_ok()
                && let Some(git_repository) = git_repository.upgrade()
            {
                // Rescan promptly instead of waiting for file system events.
                git_repository
                    .update(cx, |repository, _| repository.branches())
                    .await
                    .ok();
            }
            result
        })
    }

    pub fn checkout_default_branch(&mut self, cx: &mut Context<Self>) -> Task<Result<()>> {
        let Some(context) = self.context.clone() else {
            return Task::ready(Err(anyhow!("No Git repository is open")));
        };
        let repository = context.git_repository;
        cx.spawn(async move |_, cx| {
            let default_branch = repository
                .update(cx, |repository, _| repository.default_branch(false))
                .await??
                .context("Could not determine the default branch")?;
            let branch = default_branch
                .rsplit_once('/')
                .map(|(_, branch)| branch.to_string())
                .unwrap_or_else(|| default_branch.to_string());
            repository
                .update(cx, |repository, _| repository.change_branch(branch))
                .await??;
            Ok(())
        })
    }
}

/// Branches like `main` are the base of pull requests, so a local branch with
/// that name and no upstream is not associated with a pull request.
pub(crate) fn is_default_branch_name(name: &str, remote_default_branch: Option<&str>) -> bool {
    let remote_default_branch =
        remote_default_branch.map(|branch| branch.rsplit('/').next().unwrap_or(branch));
    remote_default_branch == Some(name) || matches!(name, "main" | "master" | "develop" | "trunk")
}

/// Parses `git@host:owner/repo.git`, `ssh://git@host/owner/repo` and
/// `https://host/owner/repo` style URLs that point at a GitHub instance.
pub fn parse_github_remote_url(url: &str) -> Option<(GithubHost, RepositoryName)> {
    let url = url.trim();
    let (host, path) = if let Some(rest) = url.strip_prefix("git@") {
        let (host, path) = rest.split_once(':')?;
        (host.to_string(), path.to_string())
    } else {
        let parsed = url::Url::parse(url).ok()?;
        let host = parsed.host_str()?.to_string();
        (host, parsed.path().to_string())
    };
    let host = host.to_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host).to_string();
    if host != "github.com" && !host.contains("github") {
        return None;
    }
    let mut segments = path
        .trim_matches('/')
        .split('/')
        .filter(|segment| !segment.is_empty());
    let owner = segments.next()?;
    let name = segments.next()?;
    if segments.next().is_some() {
        return None;
    }
    let name = name.strip_suffix(".git").unwrap_or(name);
    if owner.is_empty() || name.is_empty() {
        return None;
    }
    Some((
        GithubHost::new(host),
        RepositoryName::new(owner.to_string(), name.to_string()),
    ))
}

pub(crate) fn ensure_signed_in(store: &Entity<PullRequestStore>, cx: &App) -> Result<()> {
    let store = store.read(cx);
    if store.context().is_none() {
        bail!("The active repository has no GitHub remote");
    }
    if store.session(cx).is_none() {
        bail!("Sign in to GitHub first");
    }
    Ok(())
}
