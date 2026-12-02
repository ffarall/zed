use std::{future::Future, time::Duration};

use anyhow::{Context as _, Result, anyhow};
use gpui::{AppContext as _, AsyncApp, Context, EventEmitter, SharedString, Task, WeakEntity};
use util::ResultExt as _;

use crate::{
    api::{
        Blob, ChangedFile, GithubClient, MergeMethod, MergeStateStatus, Mergeable, NewReviewThread,
        PullRequestDetails, PullRequestState, ReactionContent, RepositoryName, ReviewEvent,
        ViewedState,
    },
    store::PullRequestStore,
};

const MAX_MERGEABILITY_POLLS: usize = 10;
const MERGEABILITY_POLL_INTERVAL: Duration = Duration::from_secs(3);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PullRequestEvent {
    DetailsChanged,
    FilesChanged,
    OperationStarted,
    OperationFinished,
}

/// The base and head contents of a changed file.
#[derive(Clone, Debug)]
pub struct FileContents {
    pub file: ChangedFile,
    pub base: Option<Blob>,
    pub head: Option<Blob>,
}

pub struct PullRequest {
    store: WeakEntity<PullRequestStore>,
    client: GithubClient,
    repository: RepositoryName,
    number: u64,
    details: Option<PullRequestDetails>,
    files: Option<Vec<ChangedFile>>,
    merge_base: Option<SharedString>,
    error: Option<SharedString>,
    loading_details: bool,
    loading_files: bool,
    pending_operations: usize,
    details_task: Option<Task<()>>,
    mergeability_polls: usize,
    mergeability_poll_task: Option<Task<()>>,
    files_task: Option<Task<()>>,
}

impl EventEmitter<PullRequestEvent> for PullRequest {}

impl PullRequest {
    pub(crate) fn new(
        store: WeakEntity<PullRequestStore>,
        client: GithubClient,
        repository: RepositoryName,
        number: u64,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut this = Self {
            store,
            client,
            repository,
            number,
            details: None,
            files: None,
            merge_base: None,
            error: None,
            loading_details: false,
            loading_files: false,
            pending_operations: 0,
            details_task: None,
            mergeability_polls: 0,
            mergeability_poll_task: None,
            files_task: None,
        };
        this.refresh(cx);
        this
    }

    pub fn repository(&self) -> &RepositoryName {
        &self.repository
    }

    pub fn number(&self) -> u64 {
        self.number
    }

    pub fn details(&self) -> Option<&PullRequestDetails> {
        self.details.as_ref()
    }

    pub fn files(&self) -> Option<&[ChangedFile]> {
        self.files.as_deref()
    }

    pub fn merge_base(&self) -> Option<&SharedString> {
        self.merge_base.as_ref()
    }

    pub fn error(&self) -> Option<&SharedString> {
        self.error.as_ref()
    }

    pub fn is_loading(&self) -> bool {
        self.loading_details || self.loading_files
    }

    pub fn is_busy(&self) -> bool {
        self.pending_operations > 0
    }

    pub fn store(&self) -> &WeakEntity<PullRequestStore> {
        &self.store
    }

    pub fn client(&self) -> &GithubClient {
        &self.client
    }

    pub fn title(&self) -> SharedString {
        match &self.details {
            Some(details) => details.title.clone(),
            None => format!("Pull Request #{}", self.number).into(),
        }
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.loading_details = true;
        cx.notify();
        let client = self.client.clone();
        let repository = self.repository.clone();
        let number = self.number;
        self.details_task = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { client.pull_request(&repository, number).await })
                .await;
            this.update(cx, |this, cx| {
                this.loading_details = false;
                match result {
                    Ok(details) => {
                        let head_changed = this
                            .details
                            .as_ref()
                            .is_some_and(|previous| previous.head_ref_oid != details.head_ref_oid);
                        // GitHub computes mergeability in the background after
                        // changes, so check back until it's known.
                        let mergeability_pending = details.state == PullRequestState::Open
                            && (details.mergeable == Mergeable::Unknown
                                || details.merge_state_status == MergeStateStatus::Unknown);
                        if !mergeability_pending {
                            this.mergeability_polls = 0;
                        } else if this.mergeability_polls < MAX_MERGEABILITY_POLLS {
                            this.mergeability_polls += 1;
                            this.mergeability_poll_task = Some(cx.spawn(async move |this, cx| {
                                cx.background_executor()
                                    .timer(MERGEABILITY_POLL_INTERVAL)
                                    .await;
                                this.update(cx, |this, cx| this.refresh(cx)).log_err();
                            }));
                        }
                        this.details = Some(details);
                        this.error = None;
                        cx.emit(PullRequestEvent::DetailsChanged);
                        if head_changed || this.files.is_some() {
                            this.load_files(cx);
                        }
                    }
                    Err(error) => {
                        log::error!("failed to load pull request: {error:#}");
                        this.error = Some(format!("{error:#}").into());
                    }
                }
                cx.notify();
            })
            .log_err();
        }));
    }

    /// Loads the list of changed files and the merge base used to display diffs.
    pub fn load_files(&mut self, cx: &mut Context<Self>) {
        let Some(details) = &self.details else {
            return;
        };
        self.loading_files = true;
        cx.notify();
        let client = self.client.clone();
        let repository = self.repository.clone();
        let number = self.number;
        let base_oid = details.base_ref_oid.to_string();
        let head_oid = details.head_ref_oid.to_string();
        self.files_task = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    let (files, merge_base) = futures::try_join!(
                        client.pull_request_files(&repository, number),
                        client.merge_base(&repository, &base_oid, &head_oid),
                    )?;
                    anyhow::Ok((files, merge_base))
                })
                .await;
            this.update(cx, |this, cx| {
                this.loading_files = false;
                match result {
                    Ok((files, merge_base)) => {
                        this.files = Some(files);
                        this.merge_base = Some(merge_base.into());
                        cx.emit(PullRequestEvent::FilesChanged);
                    }
                    Err(error) => {
                        log::error!("failed to load pull request files: {error:#}");
                        this.error = Some(format!("{error:#}").into());
                    }
                }
                cx.notify();
            })
            .log_err();
        }));
    }

    pub fn ensure_files_loaded(&mut self, cx: &mut Context<Self>) {
        if self.files.is_none() && !self.loading_files && self.details.is_some() {
            self.load_files(cx);
        }
    }

    /// Fetches the merge base and head contents for the given files.
    pub fn load_file_contents(
        &self,
        files: Vec<ChangedFile>,
        cx: &mut Context<Self>,
    ) -> Task<Result<Vec<FileContents>>> {
        let (Some(details), Some(merge_base)) = (&self.details, &self.merge_base) else {
            return Task::ready(Err(anyhow!("pull request files are not loaded yet")));
        };
        let client = self.client.clone();
        let repository = self.repository.clone();
        let head_oid = details.head_ref_oid.to_string();
        let merge_base = merge_base.to_string();
        cx.background_spawn(async move {
            let mut requests = Vec::with_capacity(files.len() * 2);
            for file in &files {
                let base_path = file.previous_path.as_ref().unwrap_or(&file.path);
                requests.push((merge_base.clone(), base_path.to_string()));
                requests.push((head_oid.clone(), file.path.to_string()));
            }
            let mut blobs = client
                .file_contents(&repository, &requests)
                .await?
                .into_iter();
            let mut contents = Vec::with_capacity(files.len());
            for file in files {
                let base = blobs.next().flatten();
                let head = blobs.next().flatten();
                contents.push(FileContents { file, base, head });
            }
            Ok(contents)
        })
    }

    fn pull_request_id(&self) -> Result<String> {
        self.details
            .as_ref()
            .map(|details| details.id.to_string())
            .context("the pull request has not loaded yet")
    }

    fn pending_review_id(&self) -> Option<String> {
        self.details
            .as_ref()
            .and_then(|details| details.pending_review.as_ref())
            .map(|review| review.id.to_string())
    }

    /// Runs a GitHub operation and refreshes the pull request afterwards.
    fn run<F, Fut>(&mut self, operation: F, cx: &mut Context<Self>) -> Task<Result<()>>
    where
        F: FnOnce(GithubClient) -> Fut + Send + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        self.pending_operations += 1;
        cx.emit(PullRequestEvent::OperationStarted);
        cx.notify();
        let client = self.client.clone();
        cx.spawn(async move |this, cx: &mut AsyncApp| {
            let result = cx
                .background_spawn(async move { operation(client).await })
                .await;
            this.update(cx, |this, cx| {
                this.pending_operations = this.pending_operations.saturating_sub(1);
                cx.emit(PullRequestEvent::OperationFinished);
                this.refresh(cx);
                if let Some(store) = this.store.upgrade() {
                    store.update(cx, |store, cx| store.notify_pull_requests_changed(cx));
                }
            })
            .log_err();
            result
        })
    }

    pub fn add_comment(&mut self, body: String, cx: &mut Context<Self>) -> Task<Result<()>> {
        let id = match self.pull_request_id() {
            Ok(id) => id,
            Err(error) => return Task::ready(Err(error)),
        };
        self.run(
            move |client| async move { client.add_comment(&id, &body).await },
            cx,
        )
    }

    pub fn edit_issue_comment(
        &mut self,
        comment_id: SharedString,
        body: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.run(
            move |client| async move { client.update_issue_comment(&comment_id, &body).await },
            cx,
        )
    }

    pub fn delete_issue_comment(
        &mut self,
        comment_id: SharedString,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.run(
            move |client| async move { client.delete_issue_comment(&comment_id).await },
            cx,
        )
    }

    pub fn edit_review_comment(
        &mut self,
        comment_id: SharedString,
        body: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.run(
            move |client| async move { client.update_review_comment(&comment_id, &body).await },
            cx,
        )
    }

    pub fn delete_review_comment(
        &mut self,
        comment_id: SharedString,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.run(
            move |client| async move { client.delete_review_comment(&comment_id).await },
            cx,
        )
    }

    pub fn edit_review_body(
        &mut self,
        review_id: SharedString,
        body: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.run(
            move |client| async move { client.update_review_body(&review_id, &body).await },
            cx,
        )
    }

    /// Adds a new review thread. When `start_review` is false and no review is
    /// pending, the comment is published immediately.
    pub fn add_review_thread(
        &mut self,
        thread: NewReviewThread,
        start_review: bool,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let id = match self.pull_request_id() {
            Ok(id) => id,
            Err(error) => return Task::ready(Err(error)),
        };
        let pending_review_id = self.pending_review_id();
        self.run(
            move |client| async move {
                match pending_review_id {
                    Some(review_id) => client.add_review_thread(&review_id, &thread).await,
                    None if start_review => {
                        client.add_review(&id, None, None, &[thread]).await?;
                        Ok(())
                    }
                    None => {
                        client
                            .add_review(&id, None, Some(ReviewEvent::Comment), &[thread])
                            .await?;
                        Ok(())
                    }
                }
            },
            cx,
        )
    }

    pub fn reply_to_thread(
        &mut self,
        thread_id: SharedString,
        body: String,
        start_review: bool,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let id = match self.pull_request_id() {
            Ok(id) => id,
            Err(error) => return Task::ready(Err(error)),
        };
        let pending_review_id = self.pending_review_id();
        self.run(
            move |client| async move {
                let review_id = match pending_review_id {
                    Some(review_id) => Some(review_id),
                    None if start_review => {
                        Some(client.add_review(&id, None, None, &[]).await?.to_string())
                    }
                    None => None,
                };
                client
                    .reply_to_thread(&thread_id, &body, review_id.as_deref())
                    .await
            },
            cx,
        )
    }

    pub fn set_thread_resolved(
        &mut self,
        thread_id: SharedString,
        resolved: bool,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.run(
            move |client| async move { client.set_thread_resolved(&thread_id, resolved).await },
            cx,
        )
    }

    pub fn submit_review(
        &mut self,
        event: ReviewEvent,
        body: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let id = match self.pull_request_id() {
            Ok(id) => id,
            Err(error) => return Task::ready(Err(error)),
        };
        let pending_review_id = self.pending_review_id();
        self.run(
            move |client| async move {
                match pending_review_id {
                    Some(review_id) => client.submit_review(&review_id, event, &body).await,
                    None => {
                        client
                            .add_review(&id, Some(&body), Some(event), &[])
                            .await?;
                        Ok(())
                    }
                }
            },
            cx,
        )
    }

    pub fn discard_pending_review(&mut self, cx: &mut Context<Self>) -> Task<Result<()>> {
        let Some(review_id) = self.pending_review_id() else {
            return Task::ready(Ok(()));
        };
        self.run(
            move |client| async move { client.delete_review(&review_id).await },
            cx,
        )
    }

    pub fn merge(
        &mut self,
        method: MergeMethod,
        commit_headline: Option<String>,
        commit_body: Option<String>,
        delete_branch: bool,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let Some(details) = &self.details else {
            return Task::ready(Err(anyhow!("the pull request has not loaded yet")));
        };
        let id = details.id.to_string();
        let head_oid = details.head_ref_oid.to_string();
        let head_ref_id = details
            .head_ref_id
            .as_ref()
            .filter(|_| delete_branch)
            .map(|id| id.to_string());
        self.run(
            move |client| async move {
                client
                    .merge(
                        &id,
                        method,
                        &head_oid,
                        commit_headline.as_deref(),
                        commit_body.as_deref(),
                    )
                    .await?;
                if let Some(head_ref_id) = head_ref_id {
                    client
                        .delete_ref(&head_ref_id)
                        .await
                        .context("the pull request was merged, but its branch was not deleted")?;
                }
                Ok(())
            },
            cx,
        )
    }

    pub fn set_auto_merge(
        &mut self,
        method: Option<MergeMethod>,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let id = match self.pull_request_id() {
            Ok(id) => id,
            Err(error) => return Task::ready(Err(error)),
        };
        self.run(
            move |client| async move { client.set_auto_merge(&id, method).await },
            cx,
        )
    }

    pub fn delete_head_branch(&mut self, cx: &mut Context<Self>) -> Task<Result<()>> {
        let Some(head_ref_id) = self
            .details
            .as_ref()
            .and_then(|details| details.head_ref_id.clone())
        else {
            return Task::ready(Err(anyhow!("the pull request's branch no longer exists")));
        };
        self.run(
            move |client| async move { client.delete_ref(&head_ref_id).await },
            cx,
        )
    }

    pub fn set_open(&mut self, open: bool, cx: &mut Context<Self>) -> Task<Result<()>> {
        let id = match self.pull_request_id() {
            Ok(id) => id,
            Err(error) => return Task::ready(Err(error)),
        };
        self.run(
            move |client| async move { client.set_state(&id, open).await },
            cx,
        )
    }

    pub fn set_draft(&mut self, draft: bool, cx: &mut Context<Self>) -> Task<Result<()>> {
        let id = match self.pull_request_id() {
            Ok(id) => id,
            Err(error) => return Task::ready(Err(error)),
        };
        self.run(
            move |client| async move { client.set_draft(&id, draft).await },
            cx,
        )
    }

    pub fn update(
        &mut self,
        title: Option<String>,
        body: Option<String>,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let id = match self.pull_request_id() {
            Ok(id) => id,
            Err(error) => return Task::ready(Err(error)),
        };
        self.run(
            move |client| async move {
                client
                    .update_pull_request(&id, title.as_deref(), body.as_deref())
                    .await
            },
            cx,
        )
    }

    pub fn request_reviewers(
        &mut self,
        logins: Vec<String>,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let id = match self.pull_request_id() {
            Ok(id) => id,
            Err(error) => return Task::ready(Err(error)),
        };
        self.run(
            move |client| async move {
                let mut user_ids = Vec::new();
                for login in logins {
                    let login = login.trim().trim_start_matches('@').to_string();
                    if login.is_empty() {
                        continue;
                    }
                    user_ids.push(client.user_id(&login).await?.to_string());
                }
                client.request_reviews(&id, &user_ids).await
            },
            cx,
        )
    }

    pub fn remove_review_request(
        &mut self,
        login: SharedString,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let repository = self.repository.clone();
        let number = self.number;
        self.run(
            move |client| async move {
                client
                    .remove_review_request(&repository, number, &login)
                    .await
            },
            cx,
        )
    }

    pub fn set_assignees(
        &mut self,
        logins: Vec<String>,
        add: bool,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let id = match self.pull_request_id() {
            Ok(id) => id,
            Err(error) => return Task::ready(Err(error)),
        };
        self.run(
            move |client| async move {
                let mut user_ids = Vec::new();
                for login in logins {
                    let login = login.trim().trim_start_matches('@').to_string();
                    if login.is_empty() {
                        continue;
                    }
                    user_ids.push(client.user_id(&login).await?.to_string());
                }
                client.set_assignees(&id, &user_ids, add).await
            },
            cx,
        )
    }

    pub fn set_labels(
        &mut self,
        label_ids: Vec<String>,
        add: bool,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let id = match self.pull_request_id() {
            Ok(id) => id,
            Err(error) => return Task::ready(Err(error)),
        };
        self.run(
            move |client| async move { client.set_labels(&id, &label_ids, add).await },
            cx,
        )
    }

    pub fn toggle_reaction(
        &mut self,
        subject_id: SharedString,
        content: ReactionContent,
        add: bool,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.run(
            move |client| async move { client.set_reaction(&subject_id, content, add).await },
            cx,
        )
    }

    /// Marks a file as viewed, updating local state immediately.
    pub fn set_file_viewed(
        &mut self,
        path: SharedString,
        viewed: bool,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.set_files_viewed(vec![path], viewed, cx)
    }

    /// Marks files as viewed or not viewed, updating local state immediately and restoring
    /// the state of the files that fail to update.
    pub fn set_files_viewed(
        &mut self,
        paths: Vec<SharedString>,
        viewed: bool,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let id = match self.pull_request_id() {
            Ok(id) => id,
            Err(error) => return Task::ready(Err(error)),
        };
        let new_state = if viewed {
            ViewedState::Viewed
        } else {
            ViewedState::Unviewed
        };
        let mut previous_states = Vec::new();
        if let Some(files) = self.files.as_mut() {
            for file in files.iter_mut().filter(|file| paths.contains(&file.path)) {
                previous_states.push((file.path.clone(), file.viewed_state));
                file.viewed_state = new_state;
            }
        }
        cx.emit(PullRequestEvent::FilesChanged);
        cx.notify();
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let failures = cx
                .background_spawn(async move {
                    let mut failures = Vec::new();
                    // GitHub limits concurrent mutations, so the files are updated one at a time.
                    for path in paths {
                        if let Err(error) = client.set_file_viewed(&id, &path, viewed).await {
                            failures.push((path, error));
                        }
                    }
                    failures
                })
                .await;
            if failures.is_empty() {
                return Ok(());
            }
            this.update(cx, |this, cx| {
                if let Some(files) = this.files.as_mut() {
                    for (path, previous_state) in &previous_states {
                        if failures.iter().any(|(failed_path, _)| failed_path == path)
                            && let Some(file) = files.iter_mut().find(|file| &file.path == path)
                        {
                            file.viewed_state = *previous_state;
                        }
                    }
                }
                cx.emit(PullRequestEvent::FilesChanged);
                cx.notify();
            })
            .log_err();
            let failure_count = failures.len();
            let state = if viewed { "viewed" } else { "not viewed" };
            let mut failures = failures.into_iter();
            match failures.next() {
                Some((path, error)) if failure_count == 1 => {
                    Err(error.context(format!("failed to mark {path} as {state}")))
                }
                Some((_, error)) => {
                    Err(error.context(format!("failed to mark {failure_count} files as {state}")))
                }
                None => Ok(()),
            }
        })
    }
}
