use std::{fmt, sync::Arc};

use anyhow::{Context as _, Result, anyhow, bail};
use collections::HashMap;
use futures::{AsyncReadExt as _, future::try_join_all};
use gpui::SharedString;
use http_client::{AsyncBody, HttpClient, Method, Request};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use time::OffsetDateTime;

const MAX_PAGES: usize = 20;
const BLOBS_PER_QUERY: usize = 20;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RepositoryName {
    pub owner: SharedString,
    pub name: SharedString,
}

impl RepositoryName {
    pub fn new(owner: impl Into<SharedString>, name: impl Into<SharedString>) -> Self {
        Self {
            owner: owner.into(),
            name: name.into(),
        }
    }
}

impl fmt::Display for RepositoryName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}/{}", self.owner, self.name)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct GithubHost {
    pub hostname: SharedString,
}

impl GithubHost {
    pub fn github_com() -> Self {
        Self {
            hostname: "github.com".into(),
        }
    }

    pub fn new(hostname: impl Into<SharedString>) -> Self {
        Self {
            hostname: hostname.into(),
        }
    }

    pub fn is_github_com(&self) -> bool {
        self.hostname.as_ref() == "github.com"
    }

    pub fn web_url(&self) -> String {
        format!("https://{}", self.hostname)
    }

    pub fn api_url(&self) -> String {
        if self.is_github_com() {
            "https://api.github.com".to_string()
        } else {
            format!("https://{}/api/v3", self.hostname)
        }
    }

    pub fn graphql_url(&self) -> String {
        if self.is_github_com() {
            "https://api.github.com/graphql".to_string()
        } else {
            format!("https://{}/api/graphql", self.hostname)
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Actor {
    pub login: SharedString,
    #[serde(default)]
    pub avatar_url: Option<SharedString>,
}

impl Actor {
    pub fn ghost() -> Self {
        Self {
            login: "ghost".into(),
            avatar_url: None,
        }
    }
}

fn actor_or_ghost(actor: Option<Actor>) -> Actor {
    actor.unwrap_or_else(Actor::ghost)
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Viewer {
    pub login: SharedString,
    #[serde(default)]
    pub name: Option<SharedString>,
    #[serde(default)]
    pub avatar_url: Option<SharedString>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PullRequestState {
    Open,
    Closed,
    Merged,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ReviewDecision {
    Approved,
    ChangesRequested,
    ReviewRequired,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ReviewState {
    Pending,
    Commented,
    Approved,
    ChangesRequested,
    Dismissed,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum MergeMethod {
    Merge,
    Squash,
    Rebase,
}

impl MergeMethod {
    pub fn as_graphql(&self) -> &'static str {
        match self {
            MergeMethod::Merge => "MERGE",
            MergeMethod::Squash => "SQUASH",
            MergeMethod::Rebase => "REBASE",
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            MergeMethod::Merge => "Create a Merge Commit",
            MergeMethod::Squash => "Squash and Merge",
            MergeMethod::Rebase => "Rebase and Merge",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Mergeable {
    Mergeable,
    Conflicting,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum MergeStateStatus {
    Behind,
    Blocked,
    Clean,
    Dirty,
    Draft,
    HasHooks,
    Unstable,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CheckStatus {
    Success,
    Failure,
    Pending,
    Neutral,
    Skipped,
}

impl CheckStatus {
    fn from_rollup_state(state: &str) -> Self {
        match state {
            "SUCCESS" => CheckStatus::Success,
            "FAILURE" | "ERROR" => CheckStatus::Failure,
            "PENDING" | "EXPECTED" => CheckStatus::Pending,
            _ => CheckStatus::Neutral,
        }
    }

    fn from_check_run(status: &str, conclusion: Option<&str>) -> Self {
        if status != "COMPLETED" {
            return CheckStatus::Pending;
        }
        match conclusion {
            Some("SUCCESS") => CheckStatus::Success,
            Some("SKIPPED") => CheckStatus::Skipped,
            Some("NEUTRAL") | Some("STALE") => CheckStatus::Neutral,
            Some(_) => CheckStatus::Failure,
            None => CheckStatus::Pending,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum DiffSide {
    Left,
    Right,
}

impl DiffSide {
    pub fn as_graphql(&self) -> &'static str {
        match self {
            DiffSide::Left => "LEFT",
            DiffSide::Right => "RIGHT",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ReactionContent {
    ThumbsUp,
    ThumbsDown,
    Laugh,
    Hooray,
    Confused,
    Heart,
    Rocket,
    Eyes,
}

impl ReactionContent {
    pub const ALL: [ReactionContent; 8] = [
        ReactionContent::ThumbsUp,
        ReactionContent::ThumbsDown,
        ReactionContent::Laugh,
        ReactionContent::Hooray,
        ReactionContent::Confused,
        ReactionContent::Heart,
        ReactionContent::Rocket,
        ReactionContent::Eyes,
    ];

    pub fn emoji(&self) -> &'static str {
        match self {
            ReactionContent::ThumbsUp => "👍",
            ReactionContent::ThumbsDown => "👎",
            ReactionContent::Laugh => "😄",
            ReactionContent::Hooray => "🎉",
            ReactionContent::Confused => "😕",
            ReactionContent::Heart => "❤️",
            ReactionContent::Rocket => "🚀",
            ReactionContent::Eyes => "👀",
        }
    }

    pub fn as_graphql(&self) -> &'static str {
        match self {
            ReactionContent::ThumbsUp => "THUMBS_UP",
            ReactionContent::ThumbsDown => "THUMBS_DOWN",
            ReactionContent::Laugh => "LAUGH",
            ReactionContent::Hooray => "HOORAY",
            ReactionContent::Confused => "CONFUSED",
            ReactionContent::Heart => "HEART",
            ReactionContent::Rocket => "ROCKET",
            ReactionContent::Eyes => "EYES",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reaction {
    pub content: ReactionContent,
    pub count: u32,
    pub viewer_has_reacted: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Label {
    #[serde(default)]
    pub id: Option<SharedString>,
    pub name: SharedString,
    pub color: SharedString,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepositoryInfo {
    pub id: SharedString,
    pub name: RepositoryName,
    pub url: SharedString,
    pub is_fork: bool,
    pub parent: Option<RepositoryName>,
    pub default_branch: Option<SharedString>,
    pub viewer_permission: Option<SharedString>,
    pub merge_commit_allowed: bool,
    pub squash_merge_allowed: bool,
    pub rebase_merge_allowed: bool,
    pub delete_branch_on_merge: bool,
    pub viewer_default_merge_method: Option<MergeMethod>,
}

impl RepositoryInfo {
    pub fn allowed_merge_methods(&self) -> Vec<MergeMethod> {
        let mut methods = Vec::new();
        if self.merge_commit_allowed {
            methods.push(MergeMethod::Merge);
        }
        if self.squash_merge_allowed {
            methods.push(MergeMethod::Squash);
        }
        if self.rebase_merge_allowed {
            methods.push(MergeMethod::Rebase);
        }
        methods
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PullRequestSummary {
    pub id: SharedString,
    pub number: u64,
    pub title: SharedString,
    pub url: SharedString,
    pub state: PullRequestState,
    pub is_draft: bool,
    pub author: Actor,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
    pub head_ref_name: SharedString,
    pub base_ref_name: SharedString,
    pub head_ref_oid: SharedString,
    pub head_repository: Option<RepositoryName>,
    pub is_cross_repository: bool,
    pub additions: u64,
    pub deletions: u64,
    pub changed_files: u64,
    pub review_decision: Option<ReviewDecision>,
    pub comment_count: u64,
    pub checks: Option<CheckStatus>,
    pub labels: Vec<Label>,
    pub repository: RepositoryName,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchPage {
    pub total_count: u64,
    pub pull_requests: Vec<PullRequestSummary>,
    pub end_cursor: Option<String>,
    pub has_next_page: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reviewer {
    User(Actor),
    Team { name: SharedString },
}

impl Reviewer {
    pub fn display_name(&self) -> SharedString {
        match self {
            Reviewer::User(actor) => actor.login.clone(),
            Reviewer::Team { name } => name.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewRequest {
    pub id: Option<SharedString>,
    pub reviewer: Reviewer,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LatestReview {
    pub author: Actor,
    pub state: ReviewState,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingReview {
    pub id: SharedString,
    pub body: SharedString,
    pub comment_count: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Check {
    pub name: SharedString,
    pub description: Option<SharedString>,
    pub status: CheckStatus,
    pub url: Option<SharedString>,
    pub avatar_url: Option<SharedString>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeadRepository {
    pub id: SharedString,
    pub name: RepositoryName,
    pub url: SharedString,
    pub ssh_url: SharedString,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutoMerge {
    pub merge_method: Option<MergeMethod>,
    pub enabled_by: Option<Actor>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PullRequestDetails {
    pub id: SharedString,
    pub repository: RepositoryName,
    pub number: u64,
    pub title: SharedString,
    pub body: SharedString,
    pub url: SharedString,
    pub state: PullRequestState,
    pub is_draft: bool,
    pub author: Actor,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
    pub merged_at: Option<OffsetDateTime>,
    pub closed_at: Option<OffsetDateTime>,
    pub merged_by: Option<Actor>,
    pub head_ref_name: SharedString,
    pub base_ref_name: SharedString,
    pub head_ref_oid: SharedString,
    pub base_ref_oid: SharedString,
    pub head_ref_id: Option<SharedString>,
    pub head_repository: Option<HeadRepository>,
    pub is_cross_repository: bool,
    pub maintainer_can_modify: bool,
    pub additions: u64,
    pub deletions: u64,
    pub changed_files: u64,
    pub commit_count: u64,
    pub mergeable: Mergeable,
    pub merge_state_status: MergeStateStatus,
    pub review_decision: Option<ReviewDecision>,
    pub viewer_can_update: bool,
    pub viewer_did_author: bool,
    pub viewer_can_enable_auto_merge: bool,
    pub viewer_can_disable_auto_merge: bool,
    pub auto_merge: Option<AutoMerge>,
    pub milestone: Option<SharedString>,
    pub labels: Vec<Label>,
    pub assignees: Vec<Actor>,
    pub review_requests: Vec<ReviewRequest>,
    pub latest_reviews: Vec<LatestReview>,
    pub pending_review: Option<PendingReview>,
    pub checks_state: Option<CheckStatus>,
    pub checks: Vec<Check>,
    pub timeline: Vec<TimelineItem>,
    pub review_threads: Vec<ReviewThread>,
}

impl PullRequestDetails {
    pub fn summary(&self) -> PullRequestSummary {
        PullRequestSummary {
            id: self.id.clone(),
            number: self.number,
            title: self.title.clone(),
            url: self.url.clone(),
            state: self.state,
            is_draft: self.is_draft,
            author: self.author.clone(),
            created_at: self.created_at,
            updated_at: self.updated_at,
            head_ref_name: self.head_ref_name.clone(),
            base_ref_name: self.base_ref_name.clone(),
            head_ref_oid: self.head_ref_oid.clone(),
            head_repository: self
                .head_repository
                .as_ref()
                .map(|repository| repository.name.clone()),
            is_cross_repository: self.is_cross_repository,
            additions: self.additions,
            deletions: self.deletions,
            changed_files: self.changed_files,
            review_decision: self.review_decision,
            comment_count: self
                .timeline
                .iter()
                .filter(|item| matches!(item, TimelineItem::Comment(_)))
                .count() as u64,
            checks: self.checks_state,
            labels: self.labels.clone(),
            repository: self.repository.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IssueComment {
    pub id: SharedString,
    pub body: SharedString,
    pub created_at: OffsetDateTime,
    pub last_edited_at: Option<OffsetDateTime>,
    pub url: SharedString,
    pub author: Actor,
    pub viewer_can_update: bool,
    pub viewer_can_delete: bool,
    pub viewer_can_react: bool,
    pub reactions: Vec<Reaction>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Review {
    pub id: SharedString,
    pub body: SharedString,
    pub state: ReviewState,
    pub created_at: OffsetDateTime,
    pub url: SharedString,
    pub author: Actor,
    pub viewer_can_update: bool,
    pub comment_count: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimelineCommit {
    pub oid: SharedString,
    pub abbreviated_oid: SharedString,
    pub message_headline: SharedString,
    pub committed_at: Option<OffsetDateTime>,
    pub author_name: Option<SharedString>,
    pub author: Option<Actor>,
    pub url: SharedString,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TimelineEventKind {
    Merged {
        commit: Option<SharedString>,
        into: SharedString,
    },
    Closed,
    Reopened,
    ForcePushed {
        before: Option<SharedString>,
        after: Option<SharedString>,
    },
    HeadRefDeleted {
        branch: SharedString,
    },
    ReviewRequested {
        reviewer: Option<SharedString>,
    },
    ReadyForReview,
    ConvertedToDraft,
    Labeled {
        label: Label,
    },
    Unlabeled {
        label: Label,
    },
    Assigned {
        assignee: Option<SharedString>,
    },
    Unassigned {
        assignee: Option<SharedString>,
    },
    Renamed {
        previous_title: SharedString,
        current_title: SharedString,
    },
    CrossReferenced {
        number: u64,
        title: SharedString,
        url: SharedString,
        is_pull_request: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimelineEvent {
    pub id: SharedString,
    pub created_at: OffsetDateTime,
    pub actor: Actor,
    pub kind: TimelineEventKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TimelineItem {
    Comment(IssueComment),
    Review(Review),
    Commit(TimelineCommit),
    Event(TimelineEvent),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ReviewCommentState {
    Pending,
    Submitted,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewComment {
    pub id: SharedString,
    pub database_id: Option<u64>,
    pub body: SharedString,
    pub created_at: OffsetDateTime,
    pub last_edited_at: Option<OffsetDateTime>,
    pub url: SharedString,
    pub state: ReviewCommentState,
    pub author: Actor,
    pub viewer_can_update: bool,
    pub viewer_can_delete: bool,
    pub viewer_can_react: bool,
    pub diff_hunk: SharedString,
    pub review_id: Option<SharedString>,
    pub reactions: Vec<Reaction>,
}

impl ReviewComment {
    pub fn is_pending(&self) -> bool {
        self.state == ReviewCommentState::Pending
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewThread {
    pub id: SharedString,
    pub path: SharedString,
    pub is_resolved: bool,
    pub is_outdated: bool,
    pub is_file_level: bool,
    pub line: Option<u32>,
    pub original_line: Option<u32>,
    pub start_line: Option<u32>,
    pub original_start_line: Option<u32>,
    pub diff_side: DiffSide,
    pub start_diff_side: Option<DiffSide>,
    pub viewer_can_resolve: bool,
    pub viewer_can_unresolve: bool,
    pub viewer_can_reply: bool,
    pub resolved_by: Option<Actor>,
    pub comments: Vec<ReviewComment>,
}

impl ReviewThread {
    pub fn is_pending(&self) -> bool {
        self.comments.iter().all(|comment| comment.is_pending())
    }

    /// The line the thread is attached to in the latest version of the diff,
    /// falling back to its original position when the thread is outdated.
    pub fn display_line(&self) -> Option<u32> {
        self.line.or(self.original_line)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FileChangeStatus {
    Added,
    Removed,
    Modified,
    Renamed,
    Copied,
    Changed,
    Unchanged,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ViewedState {
    Viewed,
    Unviewed,
    Dismissed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangedFile {
    pub path: SharedString,
    pub previous_path: Option<SharedString>,
    pub status: FileChangeStatus,
    pub additions: u64,
    pub deletions: u64,
    pub viewed_state: ViewedState,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Blob {
    pub text: Option<String>,
    pub is_binary: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReviewEvent {
    Comment,
    Approve,
    RequestChanges,
}

impl ReviewEvent {
    pub fn as_graphql(&self) -> &'static str {
        match self {
            ReviewEvent::Comment => "COMMENT",
            ReviewEvent::Approve => "APPROVE",
            ReviewEvent::RequestChanges => "REQUEST_CHANGES",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewReviewThread {
    pub path: String,
    pub body: String,
    pub line: u32,
    pub side: DiffSide,
    pub start_line: Option<u32>,
    pub start_side: Option<DiffSide>,
}

impl NewReviewThread {
    fn to_graphql_draft(&self) -> Value {
        let mut draft = json!({
            "path": self.path,
            "body": self.body,
            "line": self.line,
            "side": self.side.as_graphql(),
        });
        if let Some(start_line) = self.start_line
            && start_line != self.line
        {
            draft["startLine"] = json!(start_line);
            draft["startSide"] = json!(self.start_side.unwrap_or(self.side).as_graphql());
        }
        draft
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewPullRequest {
    pub repository_id: String,
    pub base_ref_name: String,
    pub head_ref_name: String,
    pub head_repository_id: Option<String>,
    pub title: String,
    pub body: String,
    pub draft: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreatedPullRequest {
    pub number: u64,
    pub url: SharedString,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssignableUser {
    pub id: SharedString,
    pub login: SharedString,
    pub name: Option<SharedString>,
    pub avatar_url: Option<SharedString>,
}

#[derive(Debug, Deserialize)]
struct GraphQlResponse<T> {
    data: Option<T>,
    #[serde(default)]
    errors: Vec<GraphQlError>,
}

#[derive(Debug, Deserialize)]
struct GraphQlError {
    message: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageInfo {
    has_next_page: bool,
    end_cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Nodes<T> {
    #[serde(default = "Vec::new")]
    nodes: Vec<Option<T>>,
}

impl<T> Nodes<T> {
    fn into_vec(self) -> Vec<T> {
        self.nodes.into_iter().flatten().collect()
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PagedNodes<T> {
    page_info: PageInfo,
    #[serde(default = "Vec::new")]
    nodes: Vec<Option<T>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TotalCount {
    total_count: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawRepositoryOwner {
    login: SharedString,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawRepositoryRef {
    name: SharedString,
    owner: RawRepositoryOwner,
}

impl RawRepositoryRef {
    fn into_name(self) -> RepositoryName {
        RepositoryName::new(self.owner.login, self.name)
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawReactionGroup {
    content: ReactionContent,
    viewer_has_reacted: bool,
    reactors: TotalCount,
}

fn convert_reactions(groups: Vec<RawReactionGroup>) -> Vec<Reaction> {
    groups
        .into_iter()
        .filter(|group| group.reactors.total_count > 0 || group.viewer_has_reacted)
        .map(|group| Reaction {
            content: group.content,
            count: group.reactors.total_count as u32,
            viewer_has_reacted: group.viewer_has_reacted,
        })
        .collect()
}

const PULL_REQUEST_SUMMARY_FRAGMENT: &str = r#"
fragment PullRequestSummaryFields on PullRequest {
  id number title url state isDraft createdAt updatedAt
  author { login avatarUrl }
  headRefName baseRefName headRefOid
  headRepository { name owner { login } }
  isCrossRepository
  additions deletions changedFiles
  reviewDecision
  comments { totalCount }
  commits(last: 1) { nodes { commit { statusCheckRollup { state } } } }
  labels(first: 10) { nodes { name color } }
  repository { name owner { login } }
}
"#;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawStatusCheckRollup {
    state: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawRollupCommit {
    status_check_rollup: Option<RawStatusCheckRollup>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawRollupCommitNode {
    commit: RawRollupCommit,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPullRequestSummary {
    id: SharedString,
    number: u64,
    title: SharedString,
    url: SharedString,
    state: PullRequestState,
    is_draft: bool,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    updated_at: OffsetDateTime,
    author: Option<Actor>,
    head_ref_name: SharedString,
    base_ref_name: SharedString,
    head_ref_oid: SharedString,
    head_repository: Option<RawRepositoryRef>,
    is_cross_repository: bool,
    additions: u64,
    deletions: u64,
    changed_files: u64,
    review_decision: Option<ReviewDecision>,
    comments: TotalCount,
    commits: Nodes<RawRollupCommitNode>,
    labels: Nodes<Label>,
    repository: RawRepositoryRef,
}

impl RawPullRequestSummary {
    fn convert(self) -> PullRequestSummary {
        let checks = self
            .commits
            .into_vec()
            .into_iter()
            .next()
            .and_then(|node| node.commit.status_check_rollup)
            .map(|rollup| CheckStatus::from_rollup_state(&rollup.state));
        PullRequestSummary {
            id: self.id,
            number: self.number,
            title: self.title,
            url: self.url,
            state: self.state,
            is_draft: self.is_draft,
            author: actor_or_ghost(self.author),
            created_at: self.created_at,
            updated_at: self.updated_at,
            head_ref_name: self.head_ref_name,
            base_ref_name: self.base_ref_name,
            head_ref_oid: self.head_ref_oid,
            head_repository: self.head_repository.map(RawRepositoryRef::into_name),
            is_cross_repository: self.is_cross_repository,
            additions: self.additions,
            deletions: self.deletions,
            changed_files: self.changed_files,
            review_decision: self.review_decision,
            comment_count: self.comments.total_count,
            checks,
            labels: self.labels.into_vec(),
            repository: self.repository.into_name(),
        }
    }
}

const PULL_REQUEST_DETAILS_QUERY: &str = r#"
query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      id number title body url state isDraft createdAt updatedAt closedAt mergedAt
      author { login avatarUrl }
      headRefName baseRefName headRefOid baseRefOid
      headRef { id }
      headRepository { id name url sshUrl owner { login } }
      isCrossRepository maintainerCanModify
      additions deletions changedFiles
      mergeable mergeStateStatus reviewDecision
      viewerCanUpdate viewerDidAuthor viewerCanEnableAutoMerge viewerCanDisableAutoMerge
      autoMergeRequest { mergeMethod enabledBy { login avatarUrl } }
      mergedBy { login avatarUrl }
      milestone { title }
      labels(first: 50) { nodes { id name color } }
      assignees(first: 20) { nodes { login avatarUrl } }
      reviewRequests(first: 30) {
        nodes {
          requestedReviewer {
            __typename
            ... on User { id login avatarUrl }
            ... on Team { id name }
            ... on Bot { id login avatarUrl }
            ... on Mannequin { id login avatarUrl }
          }
        }
      }
      latestReviews(first: 30) { nodes { state author { login avatarUrl } } }
      pendingReviews: reviews(first: 1, states: [PENDING]) { nodes { id body comments { totalCount } } }
      commits(last: 1) {
        totalCount
        nodes {
          commit {
            statusCheckRollup {
              state
              contexts(first: 100) {
                nodes {
                  __typename
                  ... on CheckRun { name status conclusion detailsUrl title checkSuite { app { name logoUrl } workflowRun { workflow { name } } } }
                  ... on StatusContext { context state description targetUrl avatarUrl }
                }
              }
            }
          }
        }
      }
    }
  }
}
"#;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawId {
    id: SharedString,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawHeadRepository {
    id: SharedString,
    name: SharedString,
    url: SharedString,
    ssh_url: SharedString,
    owner: RawRepositoryOwner,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawAutoMerge {
    merge_method: Option<MergeMethod>,
    enabled_by: Option<Actor>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawMilestone {
    title: SharedString,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "__typename")]
enum RawRequestedReviewer {
    User {
        id: SharedString,
        login: SharedString,
        #[serde(rename = "avatarUrl")]
        avatar_url: Option<SharedString>,
    },
    Bot {
        id: SharedString,
        login: SharedString,
        #[serde(rename = "avatarUrl")]
        avatar_url: Option<SharedString>,
    },
    Mannequin {
        id: SharedString,
        login: SharedString,
        #[serde(rename = "avatarUrl")]
        avatar_url: Option<SharedString>,
    },
    Team {
        id: SharedString,
        name: SharedString,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawReviewRequest {
    requested_reviewer: Option<RawRequestedReviewer>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawLatestReview {
    state: ReviewState,
    author: Option<Actor>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPendingReview {
    id: SharedString,
    body: SharedString,
    comments: TotalCount,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawCheckApp {
    name: Option<SharedString>,
    logo_url: Option<SharedString>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawWorkflow {
    name: SharedString,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawWorkflowRun {
    workflow: RawWorkflow,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawCheckSuite {
    app: Option<RawCheckApp>,
    workflow_run: Option<RawWorkflowRun>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "__typename")]
enum RawCheckContext {
    CheckRun {
        name: SharedString,
        status: String,
        conclusion: Option<String>,
        #[serde(rename = "detailsUrl")]
        details_url: Option<SharedString>,
        title: Option<SharedString>,
        #[serde(rename = "checkSuite")]
        check_suite: Option<RawCheckSuite>,
    },
    StatusContext {
        context: SharedString,
        state: String,
        description: Option<SharedString>,
        #[serde(rename = "targetUrl")]
        target_url: Option<SharedString>,
        #[serde(rename = "avatarUrl")]
        avatar_url: Option<SharedString>,
    },
    #[serde(other)]
    Unknown,
}

impl RawCheckContext {
    fn convert(self) -> Option<Check> {
        match self {
            RawCheckContext::CheckRun {
                name,
                status,
                conclusion,
                details_url,
                title,
                check_suite,
            } => {
                let workflow_name = check_suite
                    .as_ref()
                    .and_then(|suite| suite.workflow_run.as_ref())
                    .map(|run| run.workflow.name.clone());
                let app = check_suite.and_then(|suite| suite.app);
                let name = match workflow_name {
                    Some(workflow_name) => format!("{workflow_name} / {name}").into(),
                    None => name,
                };
                Some(Check {
                    name,
                    description: title.or_else(|| app.as_ref().and_then(|app| app.name.clone())),
                    status: CheckStatus::from_check_run(&status, conclusion.as_deref()),
                    url: details_url,
                    avatar_url: app.and_then(|app| app.logo_url),
                })
            }
            RawCheckContext::StatusContext {
                context,
                state,
                description,
                target_url,
                avatar_url,
            } => Some(Check {
                name: context,
                description,
                status: CheckStatus::from_rollup_state(&state),
                url: target_url,
                avatar_url,
            }),
            RawCheckContext::Unknown => None,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawDetailedRollup {
    state: String,
    contexts: Nodes<RawCheckContext>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawDetailedCommit {
    status_check_rollup: Option<RawDetailedRollup>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawDetailedCommitNode {
    commit: RawDetailedCommit,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawDetailedCommits {
    total_count: u64,
    #[serde(default = "Vec::new")]
    nodes: Vec<Option<RawDetailedCommitNode>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPullRequestDetails {
    id: SharedString,
    number: u64,
    title: SharedString,
    body: SharedString,
    url: SharedString,
    state: PullRequestState,
    is_draft: bool,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    updated_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    closed_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    merged_at: Option<OffsetDateTime>,
    author: Option<Actor>,
    head_ref_name: SharedString,
    base_ref_name: SharedString,
    head_ref_oid: SharedString,
    base_ref_oid: SharedString,
    head_ref: Option<RawId>,
    head_repository: Option<RawHeadRepository>,
    is_cross_repository: bool,
    maintainer_can_modify: bool,
    additions: u64,
    deletions: u64,
    changed_files: u64,
    mergeable: Mergeable,
    merge_state_status: Option<MergeStateStatus>,
    review_decision: Option<ReviewDecision>,
    viewer_can_update: bool,
    viewer_did_author: bool,
    viewer_can_enable_auto_merge: bool,
    viewer_can_disable_auto_merge: bool,
    auto_merge_request: Option<RawAutoMerge>,
    merged_by: Option<Actor>,
    milestone: Option<RawMilestone>,
    labels: Nodes<Label>,
    assignees: Nodes<Actor>,
    review_requests: Nodes<RawReviewRequest>,
    latest_reviews: Nodes<RawLatestReview>,
    pending_reviews: Nodes<RawPendingReview>,
    commits: RawDetailedCommits,
}

impl RawPullRequestDetails {
    fn convert(
        self,
        repository: RepositoryName,
        timeline: Vec<TimelineItem>,
        review_threads: Vec<ReviewThread>,
    ) -> PullRequestDetails {
        let rollup = self
            .commits
            .nodes
            .into_iter()
            .flatten()
            .next()
            .and_then(|node| node.commit.status_check_rollup);
        let (checks_state, checks) = match rollup {
            Some(rollup) => (
                Some(CheckStatus::from_rollup_state(&rollup.state)),
                rollup
                    .contexts
                    .into_vec()
                    .into_iter()
                    .filter_map(RawCheckContext::convert)
                    .collect(),
            ),
            None => (None, Vec::new()),
        };

        let review_requests = self
            .review_requests
            .into_vec()
            .into_iter()
            .filter_map(|request| match request.requested_reviewer? {
                RawRequestedReviewer::User {
                    id,
                    login,
                    avatar_url,
                }
                | RawRequestedReviewer::Bot {
                    id,
                    login,
                    avatar_url,
                }
                | RawRequestedReviewer::Mannequin {
                    id,
                    login,
                    avatar_url,
                } => Some(ReviewRequest {
                    id: Some(id),
                    reviewer: Reviewer::User(Actor { login, avatar_url }),
                }),
                RawRequestedReviewer::Team { id, name } => Some(ReviewRequest {
                    id: Some(id),
                    reviewer: Reviewer::Team { name },
                }),
                RawRequestedReviewer::Unknown => None,
            })
            .collect();

        PullRequestDetails {
            id: self.id,
            repository,
            number: self.number,
            title: self.title,
            body: self.body,
            url: self.url,
            state: self.state,
            is_draft: self.is_draft,
            author: actor_or_ghost(self.author),
            created_at: self.created_at,
            updated_at: self.updated_at,
            merged_at: self.merged_at,
            closed_at: self.closed_at,
            merged_by: self.merged_by,
            head_ref_name: self.head_ref_name,
            base_ref_name: self.base_ref_name,
            head_ref_oid: self.head_ref_oid,
            base_ref_oid: self.base_ref_oid,
            head_ref_id: self.head_ref.map(|head_ref| head_ref.id),
            head_repository: self.head_repository.map(|repository| HeadRepository {
                id: repository.id,
                name: RepositoryName::new(repository.owner.login, repository.name),
                url: repository.url,
                ssh_url: repository.ssh_url,
            }),
            is_cross_repository: self.is_cross_repository,
            maintainer_can_modify: self.maintainer_can_modify,
            additions: self.additions,
            deletions: self.deletions,
            changed_files: self.changed_files,
            commit_count: self.commits.total_count,
            mergeable: self.mergeable,
            merge_state_status: self.merge_state_status.unwrap_or(MergeStateStatus::Unknown),
            review_decision: self.review_decision,
            viewer_can_update: self.viewer_can_update,
            viewer_did_author: self.viewer_did_author,
            viewer_can_enable_auto_merge: self.viewer_can_enable_auto_merge,
            viewer_can_disable_auto_merge: self.viewer_can_disable_auto_merge,
            auto_merge: self.auto_merge_request.map(|request| AutoMerge {
                merge_method: request.merge_method,
                enabled_by: request.enabled_by,
            }),
            milestone: self.milestone.map(|milestone| milestone.title),
            labels: self.labels.into_vec(),
            assignees: self.assignees.into_vec(),
            review_requests,
            latest_reviews: self
                .latest_reviews
                .into_vec()
                .into_iter()
                .map(|review| LatestReview {
                    author: actor_or_ghost(review.author),
                    state: review.state,
                })
                .collect(),
            pending_review: self
                .pending_reviews
                .into_vec()
                .into_iter()
                .next()
                .map(|review| PendingReview {
                    id: review.id,
                    body: review.body,
                    comment_count: review.comments.total_count,
                }),
            checks_state,
            checks,
            timeline,
            review_threads,
        }
    }
}

const REVIEW_THREADS_QUERY: &str = r#"
query($owner: String!, $name: String!, $number: Int!, $after: String) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      reviewThreads(first: 50, after: $after) {
        pageInfo { hasNextPage endCursor }
        nodes {
          id isResolved isOutdated path line originalLine startLine originalStartLine
          diffSide startDiffSide subjectType viewerCanResolve viewerCanUnresolve viewerCanReply
          resolvedBy { login avatarUrl }
          comments(first: 100) {
            nodes {
              id databaseId body createdAt lastEditedAt url state
              author { login avatarUrl }
              viewerCanUpdate viewerCanDelete viewerCanReact
              diffHunk
              pullRequestReview { id }
              reactionGroups { content viewerHasReacted reactors { totalCount } }
            }
          }
        }
      }
    }
  }
}
"#;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawReviewComment {
    id: SharedString,
    database_id: Option<u64>,
    body: SharedString,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    last_edited_at: Option<OffsetDateTime>,
    url: SharedString,
    state: ReviewCommentState,
    author: Option<Actor>,
    viewer_can_update: bool,
    viewer_can_delete: bool,
    viewer_can_react: bool,
    diff_hunk: SharedString,
    pull_request_review: Option<RawId>,
    #[serde(default)]
    reaction_groups: Option<Vec<RawReactionGroup>>,
}

impl RawReviewComment {
    fn convert(self) -> ReviewComment {
        ReviewComment {
            id: self.id,
            database_id: self.database_id,
            body: self.body,
            created_at: self.created_at,
            last_edited_at: self.last_edited_at,
            url: self.url,
            state: self.state,
            author: actor_or_ghost(self.author),
            viewer_can_update: self.viewer_can_update,
            viewer_can_delete: self.viewer_can_delete,
            viewer_can_react: self.viewer_can_react,
            diff_hunk: self.diff_hunk,
            review_id: self.pull_request_review.map(|review| review.id),
            reactions: convert_reactions(self.reaction_groups.unwrap_or_default()),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawReviewThread {
    id: SharedString,
    is_resolved: bool,
    is_outdated: bool,
    path: SharedString,
    line: Option<u32>,
    original_line: Option<u32>,
    start_line: Option<u32>,
    original_start_line: Option<u32>,
    diff_side: DiffSide,
    start_diff_side: Option<DiffSide>,
    subject_type: Option<String>,
    viewer_can_resolve: bool,
    viewer_can_unresolve: bool,
    viewer_can_reply: bool,
    resolved_by: Option<Actor>,
    comments: Nodes<RawReviewComment>,
}

impl RawReviewThread {
    fn convert(self) -> ReviewThread {
        ReviewThread {
            id: self.id,
            path: self.path,
            is_resolved: self.is_resolved,
            is_outdated: self.is_outdated,
            is_file_level: self.subject_type.as_deref() == Some("FILE"),
            line: self.line,
            original_line: self.original_line,
            start_line: self.start_line,
            original_start_line: self.original_start_line,
            diff_side: self.diff_side,
            start_diff_side: self.start_diff_side,
            viewer_can_resolve: self.viewer_can_resolve,
            viewer_can_unresolve: self.viewer_can_unresolve,
            viewer_can_reply: self.viewer_can_reply,
            resolved_by: self.resolved_by,
            comments: self
                .comments
                .into_vec()
                .into_iter()
                .map(RawReviewComment::convert)
                .collect(),
        }
    }
}

const TIMELINE_QUERY: &str = r#"
query($owner: String!, $name: String!, $number: Int!, $after: String) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      timelineItems(first: 100, after: $after, itemTypes: [ISSUE_COMMENT, PULL_REQUEST_REVIEW, PULL_REQUEST_COMMIT, MERGED_EVENT, CLOSED_EVENT, REOPENED_EVENT, HEAD_REF_FORCE_PUSHED_EVENT, HEAD_REF_DELETED_EVENT, REVIEW_REQUESTED_EVENT, READY_FOR_REVIEW_EVENT, CONVERT_TO_DRAFT_EVENT, LABELED_EVENT, UNLABELED_EVENT, ASSIGNED_EVENT, UNASSIGNED_EVENT, RENAMED_TITLE_EVENT, CROSS_REFERENCED_EVENT]) {
        pageInfo { hasNextPage endCursor }
        nodes {
          __typename
          ... on IssueComment { id body createdAt lastEditedAt url author { login avatarUrl } viewerCanUpdate viewerCanDelete viewerCanReact reactionGroups { content viewerHasReacted reactors { totalCount } } }
          ... on PullRequestReview { id body state createdAt url author { login avatarUrl } viewerCanUpdate comments { totalCount } }
          ... on PullRequestCommit { url commit { oid abbreviatedOid messageHeadline committedDate author { name user { login avatarUrl } } } }
          ... on MergedEvent { id createdAt actor { login avatarUrl } mergeRefName commit { abbreviatedOid } }
          ... on ClosedEvent { id createdAt actor { login avatarUrl } }
          ... on ReopenedEvent { id createdAt actor { login avatarUrl } }
          ... on HeadRefForcePushedEvent { id createdAt actor { login avatarUrl } beforeCommit { abbreviatedOid } afterCommit { abbreviatedOid } }
          ... on HeadRefDeletedEvent { id createdAt actor { login avatarUrl } headRefName }
          ... on ReviewRequestedEvent { id createdAt actor { login avatarUrl } requestedReviewer { __typename ... on User { login } ... on Team { name } ... on Bot { login } ... on Mannequin { login } } }
          ... on ReadyForReviewEvent { id createdAt actor { login avatarUrl } }
          ... on ConvertToDraftEvent { id createdAt actor { login avatarUrl } }
          ... on LabeledEvent { id createdAt actor { login avatarUrl } label { name color } }
          ... on UnlabeledEvent { id createdAt actor { login avatarUrl } label { name color } }
          ... on AssignedEvent { id createdAt actor { login avatarUrl } assignee { __typename ... on User { login } ... on Bot { login } ... on Mannequin { login } ... on Organization { login } } }
          ... on UnassignedEvent { id createdAt actor { login avatarUrl } assignee { __typename ... on User { login } ... on Bot { login } ... on Mannequin { login } ... on Organization { login } } }
          ... on RenamedTitleEvent { id createdAt actor { login avatarUrl } previousTitle currentTitle }
          ... on CrossReferencedEvent { id createdAt actor { login avatarUrl } source { __typename ... on Issue { number title url } ... on PullRequest { number title url } } }
        }
      }
    }
  }
}
"#;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawAbbreviatedCommit {
    abbreviated_oid: SharedString,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawCommitAuthor {
    name: Option<SharedString>,
    user: Option<Actor>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawCommit {
    oid: SharedString,
    abbreviated_oid: SharedString,
    message_headline: SharedString,
    #[serde(default, with = "time::serde::rfc3339::option")]
    committed_date: Option<OffsetDateTime>,
    author: Option<RawCommitAuthor>,
}

#[derive(Debug, Deserialize)]
struct RawNamed {
    #[serde(alias = "name")]
    login: Option<SharedString>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "__typename")]
enum RawCrossReferenceSource {
    Issue {
        number: u64,
        title: SharedString,
        url: SharedString,
    },
    PullRequest {
        number: u64,
        title: SharedString,
        url: SharedString,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "__typename")]
enum RawTimelineItem {
    IssueComment {
        id: SharedString,
        body: SharedString,
        #[serde(rename = "createdAt", with = "time::serde::rfc3339")]
        created_at: OffsetDateTime,
        #[serde(rename = "lastEditedAt", with = "time::serde::rfc3339::option")]
        last_edited_at: Option<OffsetDateTime>,
        url: SharedString,
        author: Option<Actor>,
        #[serde(rename = "viewerCanUpdate")]
        viewer_can_update: bool,
        #[serde(rename = "viewerCanDelete")]
        viewer_can_delete: bool,
        #[serde(rename = "viewerCanReact")]
        viewer_can_react: bool,
        #[serde(rename = "reactionGroups", default)]
        reaction_groups: Option<Vec<RawReactionGroup>>,
    },
    PullRequestReview {
        id: SharedString,
        body: SharedString,
        state: ReviewState,
        #[serde(rename = "createdAt", with = "time::serde::rfc3339")]
        created_at: OffsetDateTime,
        url: SharedString,
        author: Option<Actor>,
        #[serde(rename = "viewerCanUpdate")]
        viewer_can_update: bool,
        comments: TotalCount,
    },
    PullRequestCommit {
        url: SharedString,
        commit: RawCommit,
    },
    MergedEvent {
        id: SharedString,
        #[serde(rename = "createdAt", with = "time::serde::rfc3339")]
        created_at: OffsetDateTime,
        actor: Option<Actor>,
        #[serde(rename = "mergeRefName")]
        merge_ref_name: SharedString,
        commit: Option<RawAbbreviatedCommit>,
    },
    ClosedEvent {
        id: SharedString,
        #[serde(rename = "createdAt", with = "time::serde::rfc3339")]
        created_at: OffsetDateTime,
        actor: Option<Actor>,
    },
    ReopenedEvent {
        id: SharedString,
        #[serde(rename = "createdAt", with = "time::serde::rfc3339")]
        created_at: OffsetDateTime,
        actor: Option<Actor>,
    },
    HeadRefForcePushedEvent {
        id: SharedString,
        #[serde(rename = "createdAt", with = "time::serde::rfc3339")]
        created_at: OffsetDateTime,
        actor: Option<Actor>,
        #[serde(rename = "beforeCommit")]
        before_commit: Option<RawAbbreviatedCommit>,
        #[serde(rename = "afterCommit")]
        after_commit: Option<RawAbbreviatedCommit>,
    },
    HeadRefDeletedEvent {
        id: SharedString,
        #[serde(rename = "createdAt", with = "time::serde::rfc3339")]
        created_at: OffsetDateTime,
        actor: Option<Actor>,
        #[serde(rename = "headRefName")]
        head_ref_name: SharedString,
    },
    ReviewRequestedEvent {
        id: SharedString,
        #[serde(rename = "createdAt", with = "time::serde::rfc3339")]
        created_at: OffsetDateTime,
        actor: Option<Actor>,
        #[serde(rename = "requestedReviewer")]
        requested_reviewer: Option<RawNamed>,
    },
    ReadyForReviewEvent {
        id: SharedString,
        #[serde(rename = "createdAt", with = "time::serde::rfc3339")]
        created_at: OffsetDateTime,
        actor: Option<Actor>,
    },
    ConvertToDraftEvent {
        id: SharedString,
        #[serde(rename = "createdAt", with = "time::serde::rfc3339")]
        created_at: OffsetDateTime,
        actor: Option<Actor>,
    },
    LabeledEvent {
        id: SharedString,
        #[serde(rename = "createdAt", with = "time::serde::rfc3339")]
        created_at: OffsetDateTime,
        actor: Option<Actor>,
        label: Label,
    },
    UnlabeledEvent {
        id: SharedString,
        #[serde(rename = "createdAt", with = "time::serde::rfc3339")]
        created_at: OffsetDateTime,
        actor: Option<Actor>,
        label: Label,
    },
    AssignedEvent {
        id: SharedString,
        #[serde(rename = "createdAt", with = "time::serde::rfc3339")]
        created_at: OffsetDateTime,
        actor: Option<Actor>,
        assignee: Option<RawNamed>,
    },
    UnassignedEvent {
        id: SharedString,
        #[serde(rename = "createdAt", with = "time::serde::rfc3339")]
        created_at: OffsetDateTime,
        actor: Option<Actor>,
        assignee: Option<RawNamed>,
    },
    RenamedTitleEvent {
        id: SharedString,
        #[serde(rename = "createdAt", with = "time::serde::rfc3339")]
        created_at: OffsetDateTime,
        actor: Option<Actor>,
        #[serde(rename = "previousTitle")]
        previous_title: SharedString,
        #[serde(rename = "currentTitle")]
        current_title: SharedString,
    },
    CrossReferencedEvent {
        id: SharedString,
        #[serde(rename = "createdAt", with = "time::serde::rfc3339")]
        created_at: OffsetDateTime,
        actor: Option<Actor>,
        source: RawCrossReferenceSource,
    },
    #[serde(other)]
    Unknown,
}

impl RawTimelineItem {
    fn convert(self) -> Option<TimelineItem> {
        let event = |id, created_at, actor, kind| {
            Some(TimelineItem::Event(TimelineEvent {
                id,
                created_at,
                actor: actor_or_ghost(actor),
                kind,
            }))
        };
        match self {
            RawTimelineItem::IssueComment {
                id,
                body,
                created_at,
                last_edited_at,
                url,
                author,
                viewer_can_update,
                viewer_can_delete,
                viewer_can_react,
                reaction_groups,
            } => Some(TimelineItem::Comment(IssueComment {
                id,
                body,
                created_at,
                last_edited_at,
                url,
                author: actor_or_ghost(author),
                viewer_can_update,
                viewer_can_delete,
                viewer_can_react,
                reactions: convert_reactions(reaction_groups.unwrap_or_default()),
            })),
            RawTimelineItem::PullRequestReview {
                id,
                body,
                state,
                created_at,
                url,
                author,
                viewer_can_update,
                comments,
            } => {
                // Pending reviews are surfaced through the review threads instead.
                if state == ReviewState::Pending {
                    return None;
                }
                Some(TimelineItem::Review(Review {
                    id,
                    body,
                    state,
                    created_at,
                    url,
                    author: actor_or_ghost(author),
                    viewer_can_update,
                    comment_count: comments.total_count,
                }))
            }
            RawTimelineItem::PullRequestCommit { url, commit } => {
                let (author_name, author) = match commit.author {
                    Some(author) => (author.name, author.user),
                    None => (None, None),
                };
                Some(TimelineItem::Commit(TimelineCommit {
                    oid: commit.oid,
                    abbreviated_oid: commit.abbreviated_oid,
                    message_headline: commit.message_headline,
                    committed_at: commit.committed_date,
                    author_name,
                    author,
                    url,
                }))
            }
            RawTimelineItem::MergedEvent {
                id,
                created_at,
                actor,
                merge_ref_name,
                commit,
            } => event(
                id,
                created_at,
                actor,
                TimelineEventKind::Merged {
                    commit: commit.map(|commit| commit.abbreviated_oid),
                    into: merge_ref_name,
                },
            ),
            RawTimelineItem::ClosedEvent {
                id,
                created_at,
                actor,
            } => event(id, created_at, actor, TimelineEventKind::Closed),
            RawTimelineItem::ReopenedEvent {
                id,
                created_at,
                actor,
            } => event(id, created_at, actor, TimelineEventKind::Reopened),
            RawTimelineItem::HeadRefForcePushedEvent {
                id,
                created_at,
                actor,
                before_commit,
                after_commit,
            } => event(
                id,
                created_at,
                actor,
                TimelineEventKind::ForcePushed {
                    before: before_commit.map(|commit| commit.abbreviated_oid),
                    after: after_commit.map(|commit| commit.abbreviated_oid),
                },
            ),
            RawTimelineItem::HeadRefDeletedEvent {
                id,
                created_at,
                actor,
                head_ref_name,
            } => event(
                id,
                created_at,
                actor,
                TimelineEventKind::HeadRefDeleted {
                    branch: head_ref_name,
                },
            ),
            RawTimelineItem::ReviewRequestedEvent {
                id,
                created_at,
                actor,
                requested_reviewer,
            } => event(
                id,
                created_at,
                actor,
                TimelineEventKind::ReviewRequested {
                    reviewer: requested_reviewer.and_then(|reviewer| reviewer.login),
                },
            ),
            RawTimelineItem::ReadyForReviewEvent {
                id,
                created_at,
                actor,
            } => event(id, created_at, actor, TimelineEventKind::ReadyForReview),
            RawTimelineItem::ConvertToDraftEvent {
                id,
                created_at,
                actor,
            } => event(id, created_at, actor, TimelineEventKind::ConvertedToDraft),
            RawTimelineItem::LabeledEvent {
                id,
                created_at,
                actor,
                label,
            } => event(id, created_at, actor, TimelineEventKind::Labeled { label }),
            RawTimelineItem::UnlabeledEvent {
                id,
                created_at,
                actor,
                label,
            } => event(
                id,
                created_at,
                actor,
                TimelineEventKind::Unlabeled { label },
            ),
            RawTimelineItem::AssignedEvent {
                id,
                created_at,
                actor,
                assignee,
            } => event(
                id,
                created_at,
                actor,
                TimelineEventKind::Assigned {
                    assignee: assignee.and_then(|assignee| assignee.login),
                },
            ),
            RawTimelineItem::UnassignedEvent {
                id,
                created_at,
                actor,
                assignee,
            } => event(
                id,
                created_at,
                actor,
                TimelineEventKind::Unassigned {
                    assignee: assignee.and_then(|assignee| assignee.login),
                },
            ),
            RawTimelineItem::RenamedTitleEvent {
                id,
                created_at,
                actor,
                previous_title,
                current_title,
            } => event(
                id,
                created_at,
                actor,
                TimelineEventKind::Renamed {
                    previous_title,
                    current_title,
                },
            ),
            RawTimelineItem::CrossReferencedEvent {
                id,
                created_at,
                actor,
                source,
            } => {
                let (number, title, url, is_pull_request) = match source {
                    RawCrossReferenceSource::Issue { number, title, url } => {
                        (number, title, url, false)
                    }
                    RawCrossReferenceSource::PullRequest { number, title, url } => {
                        (number, title, url, true)
                    }
                    RawCrossReferenceSource::Unknown => return None,
                };
                event(
                    id,
                    created_at,
                    actor,
                    TimelineEventKind::CrossReferenced {
                        number,
                        title,
                        url,
                        is_pull_request,
                    },
                )
            }
            RawTimelineItem::Unknown => None,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RepositoryData<T> {
    repository: Option<T>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PullRequestData<T> {
    pull_request: Option<T>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReviewThreadsData {
    review_threads: PagedNodes<RawReviewThread>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TimelineData {
    timeline_items: PagedNodes<RawTimelineItem>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ViewedFile {
    path: SharedString,
    viewer_viewed_state: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FilesData {
    files: Option<PagedNodes<ViewedFile>>,
}

#[derive(Debug, Deserialize)]
struct RestChangedFile {
    filename: SharedString,
    status: String,
    #[serde(default)]
    previous_filename: Option<SharedString>,
    #[serde(default)]
    additions: u64,
    #[serde(default)]
    deletions: u64,
}

#[derive(Debug, Deserialize)]
struct RestCompare {
    merge_base_commit: RestCommitSha,
}

#[derive(Debug, Deserialize)]
struct RestCommitSha {
    sha: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawBlob {
    #[serde(default)]
    is_binary: Option<bool>,
    #[serde(default)]
    is_truncated: bool,
    #[serde(default)]
    text: Option<String>,
}

/// Escapes a string for embedding in a GitHub search query.
pub fn quote_search_term(term: &str) -> String {
    if term
        .chars()
        .all(|character| character.is_alphanumeric() || "-_./:".contains(character))
    {
        term.to_string()
    } else {
        format!("\"{}\"", term.replace('"', "\\\""))
    }
}

#[derive(Clone)]
pub struct GithubClient {
    http: Arc<dyn HttpClient>,
    host: GithubHost,
    token: Arc<str>,
}

impl GithubClient {
    pub fn new(http: Arc<dyn HttpClient>, host: GithubHost, token: impl Into<Arc<str>>) -> Self {
        Self {
            http,
            host,
            token: token.into(),
        }
    }

    pub fn host(&self) -> &GithubHost {
        &self.host
    }

    async fn send(&self, method: Method, url: &str, body: Option<&Value>) -> Result<Vec<u8>> {
        let request_body = match body {
            Some(body) => AsyncBody::from(serde_json::to_vec(body)?),
            None => AsyncBody::empty(),
        };
        let request = Request::builder()
            .method(method)
            .uri(url)
            .header("Authorization", format!("Bearer {}", self.token))
            .header("Accept", "application/vnd.github+json")
            .header("Content-Type", "application/json")
            .header("User-Agent", "Zed-GitHub-Pull-Requests")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .body(request_body)?;
        let mut response = self
            .http
            .send(request)
            .await
            .with_context(|| format!("failed to reach {}", self.host.hostname))?;
        let mut response_body = Vec::new();
        response
            .body_mut()
            .read_to_end(&mut response_body)
            .await
            .context("failed to read GitHub response")?;

        let status = response.status();
        if status.is_success() {
            return Ok(response_body);
        }

        let message = serde_json::from_slice::<Value>(&response_body)
            .ok()
            .and_then(|value| {
                let message = value.get("message")?.as_str()?.to_string();
                let details = value
                    .get("errors")
                    .and_then(|errors| errors.as_array())
                    .map(|errors| {
                        errors
                            .iter()
                            .filter_map(|error| {
                                error
                                    .get("message")
                                    .and_then(|message| message.as_str())
                                    .map(str::to_string)
                            })
                            .collect::<Vec<_>>()
                            .join("; ")
                    })
                    .filter(|details| !details.is_empty());
                Some(match details {
                    Some(details) => format!("{message}: {details}"),
                    None => message,
                })
            })
            .unwrap_or_else(|| String::from_utf8_lossy(&response_body).into_owned());

        match status.as_u16() {
            401 => bail!(
                "GitHub rejected the credentials for {} ({message}). Sign in again with a valid token.",
                self.host.hostname
            ),
            403 if message.to_lowercase().contains("rate limit") => {
                bail!("GitHub API rate limit exceeded: {message}")
            }
            _ => bail!("GitHub request failed with status {status}: {message}"),
        }
    }

    pub async fn graphql<T: DeserializeOwned>(&self, query: &str, variables: Value) -> Result<T> {
        let body = json!({ "query": query, "variables": variables });
        let response = self
            .send(Method::POST, &self.host.graphql_url(), Some(&body))
            .await?;
        let response: GraphQlResponse<T> =
            serde_json::from_slice(&response).context("failed to parse GitHub GraphQL response")?;
        if !response.errors.is_empty() {
            let messages = response
                .errors
                .into_iter()
                .map(|error| error.message)
                .collect::<Vec<_>>()
                .join("; ");
            bail!("{messages}");
        }
        response
            .data
            .ok_or_else(|| anyhow!("GitHub GraphQL response contained no data"))
    }

    async fn rest<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<T> {
        let url = format!("{}/{}", self.host.api_url(), path.trim_start_matches('/'));
        let response = self.send(method, &url, body).await?;
        serde_json::from_slice(&response)
            .with_context(|| format!("failed to parse GitHub response for {path}"))
    }

    pub async fn viewer(&self) -> Result<Viewer> {
        #[derive(Deserialize)]
        struct Data {
            viewer: Viewer,
        }
        let data: Data = self
            .graphql("query { viewer { login name avatarUrl } }", json!({}))
            .await?;
        Ok(data.viewer)
    }

    pub async fn repository(&self, repository: &RepositoryName) -> Result<RepositoryInfo> {
        const QUERY: &str = r#"
query($owner: String!, $name: String!) {
  repository(owner: $owner, name: $name) {
    id name url isFork viewerPermission
    owner { login }
    defaultBranchRef { name }
    parent { name owner { login } }
    mergeCommitAllowed squashMergeAllowed rebaseMergeAllowed deleteBranchOnMerge
    viewerDefaultMergeMethod
  }
}
"#;
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct BranchRef {
            name: SharedString,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Raw {
            id: SharedString,
            name: SharedString,
            url: SharedString,
            is_fork: bool,
            viewer_permission: Option<SharedString>,
            owner: RawRepositoryOwner,
            default_branch_ref: Option<BranchRef>,
            parent: Option<RawRepositoryRef>,
            merge_commit_allowed: bool,
            squash_merge_allowed: bool,
            rebase_merge_allowed: bool,
            delete_branch_on_merge: bool,
            viewer_default_merge_method: Option<MergeMethod>,
        }
        let data: RepositoryData<Raw> = self
            .graphql(
                QUERY,
                json!({ "owner": repository.owner, "name": repository.name }),
            )
            .await?;
        let raw = data
            .repository
            .ok_or_else(|| anyhow!("repository {repository} was not found"))?;
        Ok(RepositoryInfo {
            id: raw.id,
            name: RepositoryName::new(raw.owner.login, raw.name),
            url: raw.url,
            is_fork: raw.is_fork,
            parent: raw.parent.map(RawRepositoryRef::into_name),
            default_branch: raw.default_branch_ref.map(|branch| branch.name),
            viewer_permission: raw.viewer_permission,
            merge_commit_allowed: raw.merge_commit_allowed,
            squash_merge_allowed: raw.squash_merge_allowed,
            rebase_merge_allowed: raw.rebase_merge_allowed,
            delete_branch_on_merge: raw.delete_branch_on_merge,
            viewer_default_merge_method: raw.viewer_default_merge_method,
        })
    }

    pub async fn search_pull_requests(
        &self,
        query: &str,
        first: u32,
        after: Option<String>,
    ) -> Result<SearchPage> {
        let document = format!(
            r#"
query($searchQuery: String!, $first: Int!, $after: String) {{
  search(query: $searchQuery, type: ISSUE, first: $first, after: $after) {{
    issueCount
    pageInfo {{ hasNextPage endCursor }}
    nodes {{ ... on PullRequest {{ ...PullRequestSummaryFields }} }}
  }}
}}
{PULL_REQUEST_SUMMARY_FRAGMENT}"#
        );
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Search {
            issue_count: u64,
            page_info: PageInfo,
            nodes: Vec<Value>,
        }
        #[derive(Deserialize)]
        struct Data {
            search: Search,
        }
        let data: Data = self
            .graphql(
                &document,
                json!({ "searchQuery": query, "first": first, "after": after }),
            )
            .await?;
        let pull_requests = data
            .search
            .nodes
            .into_iter()
            .filter(|node| node.get("number").is_some())
            .map(|node| {
                serde_json::from_value::<RawPullRequestSummary>(node)
                    .map(RawPullRequestSummary::convert)
            })
            .collect::<Result<Vec<_>, _>>()
            .context("failed to parse pull request search results")?;
        Ok(SearchPage {
            total_count: data.search.issue_count,
            pull_requests,
            end_cursor: data.search.page_info.end_cursor,
            has_next_page: data.search.page_info.has_next_page,
        })
    }

    /// Finds pull requests whose head branch matches each of the given branch names.
    pub async fn pull_requests_for_branches(
        &self,
        repository: &RepositoryName,
        branches: &[String],
    ) -> Result<HashMap<String, Vec<PullRequestSummary>>> {
        let mut result = HashMap::default();
        if branches.is_empty() {
            return Ok(result);
        }
        for chunk in branches.chunks(25) {
            let mut variable_declarations = String::new();
            let mut selections = String::new();
            let mut variables = serde_json::Map::new();
            variables.insert("owner".into(), json!(repository.owner));
            variables.insert("name".into(), json!(repository.name));
            for (index, branch) in chunk.iter().enumerate() {
                variable_declarations.push_str(&format!(", $branch{index}: String!"));
                selections.push_str(&format!(
                    "branch{index}: pullRequests(headRefName: $branch{index}, first: 5, orderBy: {{field: UPDATED_AT, direction: DESC}}) {{ nodes {{ ...PullRequestSummaryFields }} }}\n"
                ));
                variables.insert(format!("branch{index}"), json!(branch));
            }
            let document = format!(
                "query($owner: String!, $name: String!{variable_declarations}) {{\n  repository(owner: $owner, name: $name) {{\n{selections}  }}\n}}\n{PULL_REQUEST_SUMMARY_FRAGMENT}"
            );
            let data: RepositoryData<HashMap<String, Nodes<RawPullRequestSummary>>> =
                self.graphql(&document, Value::Object(variables)).await?;
            let Some(mut repository_data) = data.repository else {
                bail!("repository {repository} was not found");
            };
            for (index, branch) in chunk.iter().enumerate() {
                if let Some(nodes) = repository_data.remove(&format!("branch{index}")) {
                    let pull_requests = nodes
                        .into_vec()
                        .into_iter()
                        .map(RawPullRequestSummary::convert)
                        .collect::<Vec<_>>();
                    if !pull_requests.is_empty() {
                        result.insert(branch.clone(), pull_requests);
                    }
                }
            }
        }
        Ok(result)
    }

    pub async fn pull_request(
        &self,
        repository: &RepositoryName,
        number: u64,
    ) -> Result<PullRequestDetails> {
        let variables = json!({
            "owner": repository.owner,
            "name": repository.name,
            "number": number,
        });
        let (details, timeline, review_threads) = futures::try_join!(
            self.graphql::<RepositoryData<PullRequestData<RawPullRequestDetails>>>(
                PULL_REQUEST_DETAILS_QUERY,
                variables.clone()
            ),
            self.timeline(&variables),
            self.review_threads(repository, number),
        )?;
        let details = details
            .repository
            .and_then(|repository| repository.pull_request)
            .ok_or_else(|| anyhow!("pull request #{number} was not found in {repository}"))?;
        Ok(details.convert(repository.clone(), timeline, review_threads))
    }

    async fn timeline(&self, variables: &Value) -> Result<Vec<TimelineItem>> {
        let mut items = Vec::new();
        let mut after: Option<String> = None;
        for _ in 0..MAX_PAGES {
            let mut variables = variables.clone();
            variables["after"] = json!(after);
            let data: RepositoryData<PullRequestData<TimelineData>> =
                self.graphql(TIMELINE_QUERY, variables).await?;
            let Some(page) = data
                .repository
                .and_then(|repository| repository.pull_request)
                .map(|pull_request| pull_request.timeline_items)
            else {
                break;
            };
            items.extend(
                page.nodes
                    .into_iter()
                    .flatten()
                    .filter_map(RawTimelineItem::convert),
            );
            if !page.page_info.has_next_page {
                break;
            }
            after = page.page_info.end_cursor;
        }
        Ok(items)
    }

    pub async fn review_threads(
        &self,
        repository: &RepositoryName,
        number: u64,
    ) -> Result<Vec<ReviewThread>> {
        let mut threads = Vec::new();
        let mut after: Option<String> = None;
        for _ in 0..MAX_PAGES {
            let variables = json!({
                "owner": repository.owner,
                "name": repository.name,
                "number": number,
                "after": after,
            });
            let data: RepositoryData<PullRequestData<ReviewThreadsData>> =
                self.graphql(REVIEW_THREADS_QUERY, variables).await?;
            let Some(page) = data
                .repository
                .and_then(|repository| repository.pull_request)
                .map(|pull_request| pull_request.review_threads)
            else {
                break;
            };
            threads.extend(
                page.nodes
                    .into_iter()
                    .flatten()
                    .map(RawReviewThread::convert),
            );
            if !page.page_info.has_next_page {
                break;
            }
            after = page.page_info.end_cursor;
        }
        Ok(threads)
    }

    pub async fn pull_request_files(
        &self,
        repository: &RepositoryName,
        number: u64,
    ) -> Result<Vec<ChangedFile>> {
        let rest_files = async {
            let mut files = Vec::new();
            for page in 1..=30 {
                let page_files: Vec<RestChangedFile> = self
                    .rest(
                        Method::GET,
                        &format!(
                            "repos/{}/{}/pulls/{number}/files?per_page=100&page={page}",
                            repository.owner, repository.name
                        ),
                        None,
                    )
                    .await?;
                let is_last_page = page_files.len() < 100;
                files.extend(page_files);
                if is_last_page {
                    break;
                }
            }
            anyhow::Ok(files)
        };
        let (rest_files, viewed_states) =
            futures::try_join!(rest_files, self.viewed_states(repository, number))?;

        Ok(rest_files
            .into_iter()
            .map(|file| {
                let status = match file.status.as_str() {
                    "added" => FileChangeStatus::Added,
                    "removed" => FileChangeStatus::Removed,
                    "renamed" => FileChangeStatus::Renamed,
                    "copied" => FileChangeStatus::Copied,
                    "changed" => FileChangeStatus::Changed,
                    "unchanged" => FileChangeStatus::Unchanged,
                    _ => FileChangeStatus::Modified,
                };
                let viewed_state = viewed_states
                    .get(&file.filename)
                    .copied()
                    .unwrap_or(ViewedState::Unviewed);
                ChangedFile {
                    path: file.filename,
                    previous_path: file.previous_filename,
                    status,
                    additions: file.additions,
                    deletions: file.deletions,
                    viewed_state,
                }
            })
            .collect())
    }

    async fn viewed_states(
        &self,
        repository: &RepositoryName,
        number: u64,
    ) -> Result<HashMap<SharedString, ViewedState>> {
        const QUERY: &str = r#"
query($owner: String!, $name: String!, $number: Int!, $after: String) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      files(first: 100, after: $after) {
        pageInfo { hasNextPage endCursor }
        nodes { path viewerViewedState }
      }
    }
  }
}
"#;
        let mut states = HashMap::default();
        let mut after: Option<String> = None;
        for _ in 0..MAX_PAGES * 2 {
            let data: RepositoryData<PullRequestData<FilesData>> = self
                .graphql(
                    QUERY,
                    json!({
                        "owner": repository.owner,
                        "name": repository.name,
                        "number": number,
                        "after": after,
                    }),
                )
                .await?;
            let Some(page) = data
                .repository
                .and_then(|repository| repository.pull_request)
                .and_then(|pull_request| pull_request.files)
            else {
                break;
            };
            for file in page.nodes.into_iter().flatten() {
                let state = match file.viewer_viewed_state.as_deref() {
                    Some("VIEWED") => ViewedState::Viewed,
                    Some("DISMISSED") => ViewedState::Dismissed,
                    _ => ViewedState::Unviewed,
                };
                states.insert(file.path, state);
            }
            if !page.page_info.has_next_page {
                break;
            }
            after = page.page_info.end_cursor;
        }
        Ok(states)
    }

    pub async fn merge_base(
        &self,
        repository: &RepositoryName,
        base: &str,
        head: &str,
    ) -> Result<String> {
        let compare: RestCompare = self
            .rest(
                Method::GET,
                &format!(
                    "repos/{}/{}/compare/{base}...{head}?per_page=1",
                    repository.owner, repository.name
                ),
                None,
            )
            .await?;
        Ok(compare.merge_base_commit.sha)
    }

    /// Loads file contents at the given revisions. Missing files resolve to `None`.
    pub async fn file_contents(
        &self,
        repository: &RepositoryName,
        requests: &[(String, String)],
    ) -> Result<Vec<Option<Blob>>> {
        let chunks = requests.chunks(BLOBS_PER_QUERY).map(|chunk| async move {
            let mut variable_declarations = String::new();
            let mut selections = String::new();
            let mut variables = serde_json::Map::new();
            variables.insert("owner".into(), json!(repository.owner));
            variables.insert("name".into(), json!(repository.name));
            for (index, (revision, path)) in chunk.iter().enumerate() {
                variable_declarations.push_str(&format!(", $expression{index}: String!"));
                selections.push_str(&format!(
                    "file{index}: object(expression: $expression{index}) {{ ... on Blob {{ isBinary isTruncated text }} }}\n"
                ));
                variables.insert(
                    format!("expression{index}"),
                    json!(format!("{revision}:{path}")),
                );
            }
            let document = format!(
                "query($owner: String!, $name: String!{variable_declarations}) {{\n  repository(owner: $owner, name: $name) {{\n{selections}  }}\n}}"
            );
            let data: RepositoryData<HashMap<String, Option<RawBlob>>> =
                self.graphql(&document, Value::Object(variables)).await?;
            let mut repository_data = data
                .repository
                .ok_or_else(|| anyhow!("repository {repository} was not found"))?;
            anyhow::Ok(
                (0..chunk.len())
                    .map(|index| {
                        let blob = repository_data.remove(&format!("file{index}")).flatten()?;
                        let is_binary = blob.is_binary.unwrap_or(false);
                        let text = if is_binary || blob.is_truncated {
                            None
                        } else {
                            blob.text
                        };
                        Some(Blob {
                            text,
                            is_binary: is_binary || blob.is_truncated,
                        })
                    })
                    .collect::<Vec<_>>(),
            )
        });
        Ok(try_join_all(chunks).await?.into_iter().flatten().collect())
    }

    pub async fn labels(&self, repository: &RepositoryName) -> Result<Vec<Label>> {
        const QUERY: &str = r#"
query($owner: String!, $name: String!) {
  repository(owner: $owner, name: $name) {
    labels(first: 100, orderBy: {field: NAME, direction: ASC}) { nodes { id name color } }
  }
}
"#;
        #[derive(Deserialize)]
        struct Raw {
            labels: Nodes<Label>,
        }
        let data: RepositoryData<Raw> = self
            .graphql(
                QUERY,
                json!({ "owner": repository.owner, "name": repository.name }),
            )
            .await?;
        Ok(data
            .repository
            .map(|repository| repository.labels.into_vec())
            .unwrap_or_default())
    }

    pub async fn assignable_users(
        &self,
        repository: &RepositoryName,
        query: &str,
    ) -> Result<Vec<AssignableUser>> {
        const QUERY: &str = r#"
query($owner: String!, $name: String!, $query: String) {
  repository(owner: $owner, name: $name) {
    assignableUsers(first: 30, query: $query) { nodes { id login name avatarUrl } }
  }
}
"#;
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct RawUser {
            id: SharedString,
            login: SharedString,
            name: Option<SharedString>,
            avatar_url: Option<SharedString>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Raw {
            assignable_users: Nodes<RawUser>,
        }
        let data: RepositoryData<Raw> = self
            .graphql(
                QUERY,
                json!({
                    "owner": repository.owner,
                    "name": repository.name,
                    "query": if query.is_empty() { None } else { Some(query) },
                }),
            )
            .await?;
        Ok(data
            .repository
            .map(|repository| {
                repository
                    .assignable_users
                    .into_vec()
                    .into_iter()
                    .map(|user| AssignableUser {
                        id: user.id,
                        login: user.login,
                        name: user.name,
                        avatar_url: user.avatar_url,
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    async fn mutate(&self, document: &str, variables: Value) -> Result<Value> {
        self.graphql::<Value>(document, variables).await
    }

    pub async fn add_comment(&self, subject_id: &str, body: &str) -> Result<()> {
        self.mutate(
            "mutation($subjectId: ID!, $body: String!) { addComment(input: {subjectId: $subjectId, body: $body}) { clientMutationId } }",
            json!({ "subjectId": subject_id, "body": body }),
        )
        .await?;
        Ok(())
    }

    pub async fn update_issue_comment(&self, comment_id: &str, body: &str) -> Result<()> {
        self.mutate(
            "mutation($id: ID!, $body: String!) { updateIssueComment(input: {id: $id, body: $body}) { clientMutationId } }",
            json!({ "id": comment_id, "body": body }),
        )
        .await?;
        Ok(())
    }

    pub async fn delete_issue_comment(&self, comment_id: &str) -> Result<()> {
        self.mutate(
            "mutation($id: ID!) { deleteIssueComment(input: {id: $id}) { clientMutationId } }",
            json!({ "id": comment_id }),
        )
        .await?;
        Ok(())
    }

    pub async fn update_review_comment(&self, comment_id: &str, body: &str) -> Result<()> {
        self.mutate(
            "mutation($id: ID!, $body: String!) { updatePullRequestReviewComment(input: {pullRequestReviewCommentId: $id, body: $body}) { clientMutationId } }",
            json!({ "id": comment_id, "body": body }),
        )
        .await?;
        Ok(())
    }

    pub async fn delete_review_comment(&self, comment_id: &str) -> Result<()> {
        self.mutate(
            "mutation($id: ID!) { deletePullRequestReviewComment(input: {id: $id}) { clientMutationId } }",
            json!({ "id": comment_id }),
        )
        .await?;
        Ok(())
    }

    pub async fn update_review_body(&self, review_id: &str, body: &str) -> Result<()> {
        self.mutate(
            "mutation($id: ID!, $body: String!) { updatePullRequestReview(input: {pullRequestReviewId: $id, body: $body}) { clientMutationId } }",
            json!({ "id": review_id, "body": body }),
        )
        .await?;
        Ok(())
    }

    /// Creates a review. Without an event the review stays pending.
    pub async fn add_review(
        &self,
        pull_request_id: &str,
        body: Option<&str>,
        event: Option<ReviewEvent>,
        threads: &[NewReviewThread],
    ) -> Result<SharedString> {
        let mut input = json!({ "pullRequestId": pull_request_id });
        if let Some(body) = body {
            input["body"] = json!(body);
        }
        if let Some(event) = event {
            input["event"] = json!(event.as_graphql());
        }
        if !threads.is_empty() {
            input["threads"] = Value::Array(
                threads
                    .iter()
                    .map(NewReviewThread::to_graphql_draft)
                    .collect(),
            );
        }
        let response = self
            .mutate(
                "mutation($input: AddPullRequestReviewInput!) { addPullRequestReview(input: $input) { pullRequestReview { id } } }",
                json!({ "input": input }),
            )
            .await?;
        response
            .pointer("/addPullRequestReview/pullRequestReview/id")
            .and_then(Value::as_str)
            .map(|id| SharedString::from(id.to_string()))
            .ok_or_else(|| anyhow!("GitHub did not return the created review"))
    }

    pub async fn add_review_thread(
        &self,
        pending_review_id: &str,
        thread: &NewReviewThread,
    ) -> Result<()> {
        let mut input = thread.to_graphql_draft();
        input["pullRequestReviewId"] = json!(pending_review_id);
        self.mutate(
            "mutation($input: AddPullRequestReviewThreadInput!) { addPullRequestReviewThread(input: $input) { thread { id } } }",
            json!({ "input": input }),
        )
        .await?;
        Ok(())
    }

    pub async fn reply_to_thread(
        &self,
        thread_id: &str,
        body: &str,
        pending_review_id: Option<&str>,
    ) -> Result<()> {
        let mut input = json!({ "pullRequestReviewThreadId": thread_id, "body": body });
        if let Some(pending_review_id) = pending_review_id {
            input["pullRequestReviewId"] = json!(pending_review_id);
        }
        self.mutate(
            "mutation($input: AddPullRequestReviewThreadReplyInput!) { addPullRequestReviewThreadReply(input: $input) { comment { id } } }",
            json!({ "input": input }),
        )
        .await?;
        Ok(())
    }

    pub async fn set_thread_resolved(&self, thread_id: &str, resolved: bool) -> Result<()> {
        let document = if resolved {
            "mutation($threadId: ID!) { resolveReviewThread(input: {threadId: $threadId}) { thread { id } } }"
        } else {
            "mutation($threadId: ID!) { unresolveReviewThread(input: {threadId: $threadId}) { thread { id } } }"
        };
        self.mutate(document, json!({ "threadId": thread_id }))
            .await?;
        Ok(())
    }

    pub async fn submit_review(
        &self,
        pending_review_id: &str,
        event: ReviewEvent,
        body: &str,
    ) -> Result<()> {
        self.mutate(
            "mutation($input: SubmitPullRequestReviewInput!) { submitPullRequestReview(input: $input) { pullRequestReview { id } } }",
            json!({ "input": {
                "pullRequestReviewId": pending_review_id,
                "event": event.as_graphql(),
                "body": body,
            }}),
        )
        .await?;
        Ok(())
    }

    pub async fn delete_review(&self, review_id: &str) -> Result<()> {
        self.mutate(
            "mutation($id: ID!) { deletePullRequestReview(input: {pullRequestReviewId: $id}) { clientMutationId } }",
            json!({ "id": review_id }),
        )
        .await?;
        Ok(())
    }

    pub async fn merge(
        &self,
        pull_request_id: &str,
        method: MergeMethod,
        expected_head_oid: &str,
        commit_headline: Option<&str>,
        commit_body: Option<&str>,
    ) -> Result<()> {
        let mut input = json!({
            "pullRequestId": pull_request_id,
            "mergeMethod": method.as_graphql(),
            "expectedHeadOid": expected_head_oid,
        });
        if let Some(commit_headline) = commit_headline {
            input["commitHeadline"] = json!(commit_headline);
        }
        if let Some(commit_body) = commit_body {
            input["commitBody"] = json!(commit_body);
        }
        self.mutate(
            "mutation($input: MergePullRequestInput!) { mergePullRequest(input: $input) { pullRequest { id } } }",
            json!({ "input": input }),
        )
        .await?;
        Ok(())
    }

    pub async fn set_auto_merge(
        &self,
        pull_request_id: &str,
        method: Option<MergeMethod>,
    ) -> Result<()> {
        match method {
            Some(method) => {
                self.mutate(
                    "mutation($id: ID!, $method: PullRequestMergeMethod!) { enablePullRequestAutoMerge(input: {pullRequestId: $id, mergeMethod: $method}) { clientMutationId } }",
                    json!({ "id": pull_request_id, "method": method.as_graphql() }),
                )
                .await?;
            }
            None => {
                self.mutate(
                    "mutation($id: ID!) { disablePullRequestAutoMerge(input: {pullRequestId: $id}) { clientMutationId } }",
                    json!({ "id": pull_request_id }),
                )
                .await?;
            }
        }
        Ok(())
    }

    pub async fn set_state(&self, pull_request_id: &str, open: bool) -> Result<()> {
        let document = if open {
            "mutation($id: ID!) { reopenPullRequest(input: {pullRequestId: $id}) { clientMutationId } }"
        } else {
            "mutation($id: ID!) { closePullRequest(input: {pullRequestId: $id}) { clientMutationId } }"
        };
        self.mutate(document, json!({ "id": pull_request_id }))
            .await?;
        Ok(())
    }

    pub async fn set_draft(&self, pull_request_id: &str, draft: bool) -> Result<()> {
        let document = if draft {
            "mutation($id: ID!) { convertPullRequestToDraft(input: {pullRequestId: $id}) { clientMutationId } }"
        } else {
            "mutation($id: ID!) { markPullRequestReadyForReview(input: {pullRequestId: $id}) { clientMutationId } }"
        };
        self.mutate(document, json!({ "id": pull_request_id }))
            .await?;
        Ok(())
    }

    pub async fn update_pull_request(
        &self,
        pull_request_id: &str,
        title: Option<&str>,
        body: Option<&str>,
    ) -> Result<()> {
        let mut input = json!({ "pullRequestId": pull_request_id });
        if let Some(title) = title {
            input["title"] = json!(title);
        }
        if let Some(body) = body {
            input["body"] = json!(body);
        }
        self.mutate(
            "mutation($input: UpdatePullRequestInput!) { updatePullRequest(input: $input) { clientMutationId } }",
            json!({ "input": input }),
        )
        .await?;
        Ok(())
    }

    pub async fn request_reviews(&self, pull_request_id: &str, user_ids: &[String]) -> Result<()> {
        self.mutate(
            "mutation($input: RequestReviewsInput!) { requestReviews(input: $input) { clientMutationId } }",
            json!({ "input": {
                "pullRequestId": pull_request_id,
                "userIds": user_ids,
                "union": true,
            }}),
        )
        .await?;
        Ok(())
    }

    pub async fn remove_review_request(
        &self,
        repository: &RepositoryName,
        number: u64,
        login: &str,
    ) -> Result<()> {
        self.rest::<Value>(
            Method::DELETE,
            &format!(
                "repos/{}/{}/pulls/{number}/requested_reviewers",
                repository.owner, repository.name
            ),
            Some(&json!({ "reviewers": [login] })),
        )
        .await?;
        Ok(())
    }

    pub async fn set_labels(
        &self,
        labelable_id: &str,
        label_ids: &[String],
        add: bool,
    ) -> Result<()> {
        let document = if add {
            "mutation($id: ID!, $labelIds: [ID!]!) { addLabelsToLabelable(input: {labelableId: $id, labelIds: $labelIds}) { clientMutationId } }"
        } else {
            "mutation($id: ID!, $labelIds: [ID!]!) { removeLabelsFromLabelable(input: {labelableId: $id, labelIds: $labelIds}) { clientMutationId } }"
        };
        self.mutate(
            document,
            json!({ "id": labelable_id, "labelIds": label_ids }),
        )
        .await?;
        Ok(())
    }

    pub async fn set_assignees(
        &self,
        assignable_id: &str,
        assignee_ids: &[String],
        add: bool,
    ) -> Result<()> {
        let document = if add {
            "mutation($id: ID!, $assigneeIds: [ID!]!) { addAssigneesToAssignable(input: {assignableId: $id, assigneeIds: $assigneeIds}) { clientMutationId } }"
        } else {
            "mutation($id: ID!, $assigneeIds: [ID!]!) { removeAssigneesFromAssignable(input: {assignableId: $id, assigneeIds: $assigneeIds}) { clientMutationId } }"
        };
        self.mutate(
            document,
            json!({ "id": assignable_id, "assigneeIds": assignee_ids }),
        )
        .await?;
        Ok(())
    }

    pub async fn user_id(&self, login: &str) -> Result<SharedString> {
        #[derive(Deserialize)]
        struct Data {
            user: Option<RawId>,
        }
        let data: Data = self
            .graphql(
                "query($login: String!) { user(login: $login) { id } }",
                json!({ "login": login }),
            )
            .await?;
        data.user
            .map(|user| user.id)
            .ok_or_else(|| anyhow!("GitHub user {login} was not found"))
    }

    pub async fn set_reaction(
        &self,
        subject_id: &str,
        content: ReactionContent,
        add: bool,
    ) -> Result<()> {
        let document = if add {
            "mutation($id: ID!, $content: ReactionContent!) { addReaction(input: {subjectId: $id, content: $content}) { clientMutationId } }"
        } else {
            "mutation($id: ID!, $content: ReactionContent!) { removeReaction(input: {subjectId: $id, content: $content}) { clientMutationId } }"
        };
        self.mutate(
            document,
            json!({ "id": subject_id, "content": content.as_graphql() }),
        )
        .await?;
        Ok(())
    }

    pub async fn set_file_viewed(
        &self,
        pull_request_id: &str,
        path: &str,
        viewed: bool,
    ) -> Result<()> {
        let document = if viewed {
            "mutation($id: ID!, $path: String!) { markFileAsViewed(input: {pullRequestId: $id, path: $path}) { clientMutationId } }"
        } else {
            "mutation($id: ID!, $path: String!) { unmarkFileAsViewed(input: {pullRequestId: $id, path: $path}) { clientMutationId } }"
        };
        self.mutate(document, json!({ "id": pull_request_id, "path": path }))
            .await?;
        Ok(())
    }

    pub async fn delete_ref(&self, ref_id: &str) -> Result<()> {
        self.mutate(
            "mutation($id: ID!) { deleteRef(input: {refId: $id}) { clientMutationId } }",
            json!({ "id": ref_id }),
        )
        .await?;
        Ok(())
    }

    pub async fn create_pull_request(
        &self,
        pull_request: &NewPullRequest,
    ) -> Result<CreatedPullRequest> {
        let mut input = json!({
            "repositoryId": pull_request.repository_id,
            "baseRefName": pull_request.base_ref_name,
            "headRefName": pull_request.head_ref_name,
            "title": pull_request.title,
            "body": pull_request.body,
            "draft": pull_request.draft,
        });
        if let Some(head_repository_id) = &pull_request.head_repository_id {
            input["headRepositoryId"] = json!(head_repository_id);
        }
        let response = self
            .mutate(
                "mutation($input: CreatePullRequestInput!) { createPullRequest(input: $input) { pullRequest { number url } } }",
                json!({ "input": input }),
            )
            .await?;
        let pull_request = response
            .pointer("/createPullRequest/pullRequest")
            .ok_or_else(|| anyhow!("GitHub did not return the created pull request"))?;
        Ok(CreatedPullRequest {
            number: pull_request
                .get("number")
                .and_then(Value::as_u64)
                .context("missing pull request number")?,
            url: pull_request
                .get("url")
                .and_then(Value::as_str)
                .map(|url| SharedString::from(url.to_string()))
                .context("missing pull request url")?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_client::{FakeHttpClient, Response};
    use pretty_assertions::assert_eq;

    type Handler = Arc<dyn Fn(&str, &Value) -> (u16, Value) + Send + Sync>;

    fn fake_client(handler: Handler) -> GithubClient {
        let http = FakeHttpClient::create(move |request| {
            let handler = handler.clone();
            async move {
                let uri = request.uri().to_string();
                let mut body = String::new();
                request.into_body().read_to_string(&mut body).await?;
                let body: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                let (status, response) = handler(&uri, &body);
                Ok(Response::builder()
                    .status(status)
                    .body(AsyncBody::from(response.to_string()))?)
            }
        });
        GithubClient::new(http, GithubHost::github_com(), "test-token")
    }

    fn summary_json(number: u64, title: &str) -> Value {
        json!({
            "id": format!("PR_{number}"),
            "number": number,
            "title": title,
            "url": format!("https://github.com/owner/repo/pull/{number}"),
            "state": "OPEN",
            "isDraft": false,
            "createdAt": "2026-11-30T10:00:00Z",
            "updatedAt": "2026-12-01T10:00:00Z",
            "author": { "login": "octocat", "avatarUrl": "https://avatars.example/octocat" },
            "headRefName": "feature",
            "baseRefName": "main",
            "headRefOid": "abc123",
            "headRepository": { "name": "repo", "owner": { "login": "octocat" } },
            "isCrossRepository": true,
            "additions": 10,
            "deletions": 2,
            "changedFiles": 3,
            "reviewDecision": "APPROVED",
            "comments": { "totalCount": 4 },
            "commits": { "nodes": [{ "commit": { "statusCheckRollup": { "state": "FAILURE" } } }] },
            "labels": { "nodes": [{ "name": "bug", "color": "d73a4a" }] },
            "repository": { "name": "repo", "owner": { "login": "owner" } }
        })
    }

    #[test]
    fn test_search_pull_requests() {
        let client = fake_client(Arc::new(|uri, body| {
            assert_eq!(uri, "https://api.github.com/graphql");
            assert_eq!(
                body["variables"]["searchQuery"],
                json!("repo:owner/repo is:pr is:open")
            );
            (
                200,
                json!({ "data": { "search": {
                    "issueCount": 2,
                    "pageInfo": { "hasNextPage": false, "endCursor": "cursor" },
                    "nodes": [summary_json(1, "First"), {}, summary_json(2, "Second")]
                }}}),
            )
        }));
        let page = futures::executor::block_on(client.search_pull_requests(
            "repo:owner/repo is:pr is:open",
            20,
            None,
        ))
        .unwrap();
        assert_eq!(page.total_count, 2);
        assert_eq!(page.pull_requests.len(), 2);
        let first = &page.pull_requests[0];
        assert_eq!(first.number, 1);
        assert_eq!(first.title.as_ref(), "First");
        assert_eq!(first.author.login.as_ref(), "octocat");
        assert_eq!(first.checks, Some(CheckStatus::Failure));
        assert_eq!(first.review_decision, Some(ReviewDecision::Approved));
        assert_eq!(first.comment_count, 4);
        assert_eq!(first.repository, RepositoryName::new("owner", "repo"));
        assert_eq!(
            first.head_repository,
            Some(RepositoryName::new("octocat", "repo"))
        );
    }

    #[test]
    fn test_pull_request_details() {
        let client = fake_client(Arc::new(|_, body| {
            let query = body["query"].as_str().unwrap_or_default();
            let pull_request = if query.contains("timelineItems") {
                json!({ "timelineItems": {
                    "pageInfo": { "hasNextPage": false, "endCursor": null },
                    "nodes": [
                        {
                            "__typename": "IssueComment",
                            "id": "IC_1",
                            "body": "Looks **great**",
                            "createdAt": "2026-12-01T10:00:00Z",
                            "lastEditedAt": null,
                            "url": "https://github.com/owner/repo/pull/7#issuecomment-1",
                            "author": null,
                            "viewerCanUpdate": true,
                            "viewerCanDelete": true,
                            "viewerCanReact": true,
                            "reactionGroups": [
                                { "content": "HEART", "viewerHasReacted": true, "reactors": { "totalCount": 2 } },
                                { "content": "EYES", "viewerHasReacted": false, "reactors": { "totalCount": 0 } }
                            ]
                        },
                        {
                            "__typename": "PullRequestReview",
                            "id": "PRR_pending",
                            "body": "",
                            "state": "PENDING",
                            "createdAt": "2026-12-01T10:00:00Z",
                            "url": "https://github.com/owner/repo/pull/7",
                            "author": { "login": "me" },
                            "viewerCanUpdate": true,
                            "comments": { "totalCount": 1 }
                        },
                        {
                            "__typename": "LabeledEvent",
                            "id": "LE_1",
                            "createdAt": "2026-12-01T11:00:00Z",
                            "actor": { "login": "bot", "avatarUrl": null },
                            "label": { "name": "bug", "color": "d73a4a" }
                        },
                        { "__typename": "SomeFutureEvent", "id": "X" },
                        {
                            "__typename": "PullRequestCommit",
                            "url": "https://github.com/owner/repo/pull/7/commits/abc",
                            "commit": {
                                "oid": "abcdef",
                                "abbreviatedOid": "abc",
                                "messageHeadline": "Fix the thing",
                                "committedDate": "2026-12-01T09:00:00Z",
                                "author": { "name": "Octo Cat", "user": { "login": "octocat" } }
                            }
                        }
                    ]
                }})
            } else if query.contains("reviewThreads") {
                json!({ "reviewThreads": {
                    "pageInfo": { "hasNextPage": false, "endCursor": null },
                    "nodes": [{
                        "id": "PRRT_1",
                        "isResolved": false,
                        "isOutdated": false,
                        "path": "src/main.rs",
                        "line": 12,
                        "originalLine": 10,
                        "startLine": 10,
                        "originalStartLine": 8,
                        "diffSide": "RIGHT",
                        "startDiffSide": "RIGHT",
                        "subjectType": "LINE",
                        "viewerCanResolve": true,
                        "viewerCanUnresolve": false,
                        "viewerCanReply": true,
                        "resolvedBy": null,
                        "comments": { "nodes": [{
                            "id": "PRRC_1",
                            "databaseId": 99,
                            "body": "Why?",
                            "createdAt": "2026-12-01T10:00:00Z",
                            "lastEditedAt": null,
                            "url": "https://github.com/owner/repo/pull/7#discussion_r99",
                            "state": "PENDING",
                            "author": { "login": "me", "avatarUrl": null },
                            "viewerCanUpdate": true,
                            "viewerCanDelete": true,
                            "viewerCanReact": true,
                            "diffHunk": "@@ -1,3 +1,4 @@",
                            "pullRequestReview": { "id": "PRR_pending" },
                            "reactionGroups": []
                        }]}
                    }]
                }})
            } else {
                serde_json::from_str::<Value>(
                    r#"{
                    "id": "PR_7",
                    "number": 7,
                    "title": "Add feature",
                    "body": "Description",
                    "url": "https://github.com/owner/repo/pull/7",
                    "state": "OPEN",
                    "isDraft": true,
                    "createdAt": "2026-11-30T10:00:00Z",
                    "updatedAt": "2026-12-01T10:00:00Z",
                    "closedAt": null,
                    "mergedAt": null,
                    "author": { "login": "octocat", "avatarUrl": null },
                    "headRefName": "feature",
                    "baseRefName": "main",
                    "headRefOid": "head",
                    "baseRefOid": "base",
                    "headRef": { "id": "REF_1" },
                    "headRepository": {
                        "id": "R_1",
                        "name": "repo",
                        "url": "https://github.com/octocat/repo",
                        "sshUrl": "git@github.com:octocat/repo.git",
                        "owner": { "login": "octocat" }
                    },
                    "isCrossRepository": true,
                    "maintainerCanModify": true,
                    "additions": 1,
                    "deletions": 1,
                    "changedFiles": 1,
                    "mergeable": "MERGEABLE",
                    "mergeStateStatus": "SOMETHING_NEW",
                    "reviewDecision": null,
                    "viewerCanUpdate": true,
                    "viewerDidAuthor": false,
                    "viewerCanEnableAutoMerge": false,
                    "viewerCanDisableAutoMerge": false,
                    "autoMergeRequest": null,
                    "mergedBy": null,
                    "milestone": { "title": "v1" },
                    "labels": { "nodes": [] },
                    "assignees": { "nodes": [{ "login": "assignee" }] },
                    "reviewRequests": { "nodes": [
                        { "requestedReviewer": { "__typename": "User", "id": "U_1", "login": "reviewer", "avatarUrl": null } },
                        { "requestedReviewer": { "__typename": "Team", "id": "T_1", "name": "Core" } }
                    ]},
                    "latestReviews": { "nodes": [{ "state": "APPROVED", "author": { "login": "approver" } }] },
                    "pendingReviews": { "nodes": [{ "id": "PRR_pending", "body": "", "comments": { "totalCount": 1 } }] },
                    "commits": { "totalCount": 3, "nodes": [{ "commit": { "statusCheckRollup": {
                        "state": "PENDING",
                        "contexts": { "nodes": [
                            {
                                "__typename": "CheckRun",
                                "name": "test",
                                "status": "IN_PROGRESS",
                                "conclusion": null,
                                "detailsUrl": "https://ci.example/1",
                                "title": null,
                                "checkSuite": { "app": { "name": "GitHub Actions", "logoUrl": null }, "workflowRun": { "workflow": { "name": "CI" } } }
                            },
                            {
                                "__typename": "StatusContext",
                                "context": "cla",
                                "state": "SUCCESS",
                                "description": "Signed",
                                "targetUrl": null,
                                "avatarUrl": null
                            }
                        ]}
                    }}}]}
                }"#,
                )
                .unwrap()
            };
            (
                200,
                json!({ "data": { "repository": { "pullRequest": pull_request } } }),
            )
        }));

        let details = futures::executor::block_on(
            client.pull_request(&RepositoryName::new("owner", "repo"), 7),
        )
        .unwrap();
        assert_eq!(details.title.as_ref(), "Add feature");
        assert!(details.is_draft);
        assert_eq!(details.merge_state_status, MergeStateStatus::Unknown);
        assert_eq!(details.commit_count, 3);
        assert_eq!(details.milestone.as_deref(), Some("v1"));
        assert_eq!(
            details
                .pending_review
                .as_ref()
                .map(|review| review.id.as_ref()),
            Some("PRR_pending")
        );
        assert_eq!(
            details
                .review_requests
                .iter()
                .map(|request| request.reviewer.display_name())
                .collect::<Vec<_>>(),
            vec![SharedString::from("reviewer"), SharedString::from("Core")]
        );
        assert_eq!(details.checks_state, Some(CheckStatus::Pending));
        assert_eq!(details.checks.len(), 2);
        assert_eq!(details.checks[0].name.as_ref(), "CI / test");
        assert_eq!(details.checks[0].status, CheckStatus::Pending);
        assert_eq!(details.checks[1].status, CheckStatus::Success);

        assert_eq!(
            details.timeline.len(),
            3,
            "pending reviews and unknown items are skipped"
        );
        let TimelineItem::Comment(comment) = &details.timeline[0] else {
            panic!("expected a comment");
        };
        assert_eq!(comment.author.login.as_ref(), "ghost");
        assert_eq!(
            comment.reactions,
            vec![Reaction {
                content: ReactionContent::Heart,
                count: 2,
                viewer_has_reacted: true,
            }]
        );
        assert!(matches!(
            &details.timeline[1],
            TimelineItem::Event(TimelineEvent {
                kind: TimelineEventKind::Labeled { .. },
                ..
            })
        ));
        let TimelineItem::Commit(commit) = &details.timeline[2] else {
            panic!("expected a commit");
        };
        assert_eq!(commit.message_headline.as_ref(), "Fix the thing");

        assert_eq!(details.review_threads.len(), 1);
        let thread = &details.review_threads[0];
        assert!(thread.is_pending());
        assert_eq!(thread.display_line(), Some(12));
        assert_eq!(thread.diff_side, DiffSide::Right);
        assert_eq!(thread.comments[0].review_id.as_deref(), Some("PRR_pending"));
    }

    #[test]
    fn test_file_contents_batches_requests() {
        let requests: Vec<(String, String)> = (0..45)
            .map(|index| ("sha".to_string(), format!("file{index}.rs")))
            .collect();
        let client = fake_client(Arc::new(|_, body| {
            let variables = body["variables"].as_object().unwrap();
            let mut repository = serde_json::Map::new();
            for (key, value) in variables {
                let Some(index) = key.strip_prefix("expression") else {
                    continue;
                };
                let expression = value.as_str().unwrap();
                let blob = if expression.ends_with("file3.rs") {
                    Value::Null
                } else if expression.ends_with("file4.rs") {
                    json!({ "isBinary": true, "isTruncated": false, "text": null })
                } else {
                    json!({ "isBinary": false, "isTruncated": false, "text": expression })
                };
                repository.insert(format!("file{index}"), blob);
            }
            assert!(repository.len() <= BLOBS_PER_QUERY);
            (200, json!({ "data": { "repository": repository } }))
        }));
        let blobs = futures::executor::block_on(
            client.file_contents(&RepositoryName::new("owner", "repo"), &requests),
        )
        .unwrap();
        assert_eq!(blobs.len(), 45);
        assert_eq!(
            blobs[0].as_ref().and_then(|blob| blob.text.as_deref()),
            Some("sha:file0.rs")
        );
        assert_eq!(blobs[3], None);
        assert_eq!(
            blobs[4],
            Some(Blob {
                text: None,
                is_binary: true
            })
        );
        assert_eq!(
            blobs[44].as_ref().and_then(|blob| blob.text.as_deref()),
            Some("sha:file44.rs")
        );
    }

    #[test]
    fn test_errors() {
        let client = fake_client(Arc::new(|_, body| {
            if body["query"]
                .as_str()
                .unwrap_or_default()
                .contains("viewer")
            {
                (401, json!({ "message": "Bad credentials" }))
            } else {
                (
                    200,
                    json!({ "data": null, "errors": [{ "message": "Could not resolve to a node" }] }),
                )
            }
        }));
        let error = futures::executor::block_on(client.viewer()).unwrap_err();
        assert!(
            format!("{error:#}").contains("Bad credentials"),
            "unexpected error: {error:#}"
        );
        let error =
            futures::executor::block_on(client.add_comment("missing", "hello")).unwrap_err();
        assert_eq!(format!("{error:#}"), "Could not resolve to a node");
    }

    #[test]
    fn test_review_thread_drafts() {
        let single_line = NewReviewThread {
            path: "a.rs".into(),
            body: "hi".into(),
            line: 4,
            side: DiffSide::Left,
            start_line: Some(4),
            start_side: Some(DiffSide::Left),
        };
        assert_eq!(
            single_line.to_graphql_draft(),
            json!({ "path": "a.rs", "body": "hi", "line": 4, "side": "LEFT" })
        );
        let multi_line = NewReviewThread {
            start_line: Some(2),
            side: DiffSide::Right,
            start_side: None,
            ..single_line
        };
        assert_eq!(
            multi_line.to_graphql_draft(),
            json!({ "path": "a.rs", "body": "hi", "line": 4, "side": "RIGHT", "startLine": 2, "startSide": "RIGHT" })
        );
    }

    fn live_client() -> GithubClient {
        let token = std::env::var("GITHUB_TOKEN").unwrap_or_else(|_| {
            #[allow(clippy::disallowed_methods)]
            let output = std::process::Command::new("gh")
                .args(["auth", "token"])
                .output()
                .expect("set GITHUB_TOKEN or install the GitHub CLI");
            String::from_utf8(output.stdout).unwrap().trim().to_string()
        });
        let http = Arc::new(reqwest_client::ReqwestClient::new());
        GithubClient::new(http, GithubHost::github_com(), token)
    }

    /// Runs every write operation the UI performs against a disposable
    /// repository whose `feature` branch changes `src/lib.rs`, adds
    /// `src/new.rs` and deletes `old.txt` relative to `main`. Run with
    /// `GITHUB_SANDBOX_REPO=owner/name cargo test -p github_pull_requests live_github_write -- --ignored --nocapture`.
    #[test]
    #[ignore]
    #[allow(clippy::disallowed_methods)]
    fn live_github_write_operations() {
        let Ok(sandbox) = std::env::var("GITHUB_SANDBOX_REPO") else {
            panic!("set GITHUB_SANDBOX_REPO to a disposable repository");
        };
        let (owner, name) = sandbox.split_once('/').expect("owner/name");
        let repository = RepositoryName::new(owner.to_string(), name.to_string());
        let client = live_client();
        let step = |message: &str| println!("✓ {message}");

        futures::executor::block_on(async {
            let viewer = client.viewer().await.unwrap();
            let info = client.repository(&repository).await.unwrap();

            let existing = client
                .pull_requests_for_branches(&repository, &["feature".to_string()])
                .await
                .unwrap()
                .remove("feature")
                .unwrap_or_default()
                .into_iter()
                .find(|pull_request| pull_request.state == PullRequestState::Open);
            let number = match existing {
                Some(pull_request) => pull_request.number,
                None => {
                    client
                        .create_pull_request(&NewPullRequest {
                            repository_id: info.id.to_string(),
                            base_ref_name: "main".into(),
                            head_ref_name: "feature".into(),
                            head_repository_id: None,
                            title: "Add configurable step".into(),
                            body: "Created by the Zed live test.".into(),
                            draft: false,
                        })
                        .await
                        .unwrap()
                        .number
                }
            };
            step(&format!("pull request #{number} is open"));
            let details = client.pull_request(&repository, number).await.unwrap();
            let id = details.id.to_string();
            assert!(details.viewer_did_author);

            let files = client
                .pull_request_files(&repository, number)
                .await
                .unwrap();
            let statuses: Vec<_> = files
                .iter()
                .map(|file| (file.path.to_string(), file.status))
                .collect();
            assert!(statuses.contains(&("src/lib.rs".into(), FileChangeStatus::Modified)));
            assert!(statuses.contains(&("src/new.rs".into(), FileChangeStatus::Added)));
            assert!(statuses.contains(&("old.txt".into(), FileChangeStatus::Removed)));
            let merge_base = client
                .merge_base(&repository, &details.base_ref_oid, &details.head_ref_oid)
                .await
                .unwrap();
            let blobs = client
                .file_contents(
                    &repository,
                    &[
                        (merge_base.clone(), "src/lib.rs".into()),
                        (details.head_ref_oid.to_string(), "src/lib.rs".into()),
                        (details.head_ref_oid.to_string(), "old.txt".into()),
                    ],
                )
                .await
                .unwrap();
            assert!(
                blobs[0]
                    .as_ref()
                    .unwrap()
                    .text
                    .as_ref()
                    .unwrap()
                    .contains("self.value += 1;")
            );
            assert!(
                blobs[1]
                    .as_ref()
                    .unwrap()
                    .text
                    .as_ref()
                    .unwrap()
                    .contains("with_step")
            );
            assert_eq!(blobs[2], None);
            step("loaded changed files and their contents");

            // Issue comments, edits and reactions.
            client.add_comment(&id, "Live test comment").await.unwrap();
            let find_comment = |details: &PullRequestDetails, prefix: &str| {
                details.timeline.iter().find_map(|item| match item {
                    TimelineItem::Comment(comment) if comment.body.starts_with(prefix) => {
                        Some(comment.clone())
                    }
                    _ => None,
                })
            };
            let details = client.pull_request(&repository, number).await.unwrap();
            let comment = find_comment(&details, "Live test comment").unwrap();
            client
                .update_issue_comment(&comment.id, "Live test comment (edited)")
                .await
                .unwrap();
            client
                .set_reaction(&comment.id, ReactionContent::Rocket, true)
                .await
                .unwrap();
            let details = client.pull_request(&repository, number).await.unwrap();
            let comment = find_comment(&details, "Live test comment").unwrap();
            assert_eq!(comment.body.as_ref(), "Live test comment (edited)");
            assert!(comment.last_edited_at.is_some());
            assert!(comment.reactions.iter().any(|reaction| {
                reaction.content == ReactionContent::Rocket && reaction.viewer_has_reacted
            }));
            client
                .set_reaction(&comment.id, ReactionContent::Rocket, false)
                .await
                .unwrap();
            client.delete_issue_comment(&comment.id).await.unwrap();
            let details = client.pull_request(&repository, number).await.unwrap();
            assert!(find_comment(&details, "Live test comment").is_none());
            step("added, edited, reacted to and deleted a comment");

            // Single comments, as "Add Single Comment" posts them.
            let thread = |body: &str, line: u32, side: DiffSide, start_line: u32| NewReviewThread {
                path: "src/lib.rs".into(),
                body: body.into(),
                line,
                side,
                start_line: Some(start_line),
                start_side: Some(side),
            };
            for new_thread in [
                thread("Single-line comment", 3, DiffSide::Right, 3),
                thread("Multi-line comment", 13, DiffSide::Right, 11),
                thread("Comment on a deleted line", 11, DiffSide::Left, 11),
            ] {
                client
                    .add_review(&id, None, Some(ReviewEvent::Comment), &[new_thread])
                    .await
                    .unwrap();
            }
            let threads = client.review_threads(&repository, number).await.unwrap();
            let find_thread = |threads: &[ReviewThread], body: &str| {
                threads
                    .iter()
                    .find(|thread| thread.comments[0].body.as_ref() == body)
                    .cloned()
                    .unwrap_or_else(|| panic!("no thread starting with {body:?}"))
            };
            let single = find_thread(&threads, "Single-line comment");
            assert_eq!((single.line, single.diff_side), (Some(3), DiffSide::Right));
            assert!(!single.is_pending());
            let multi = find_thread(&threads, "Multi-line comment");
            assert_eq!((multi.start_line, multi.line), (Some(11), Some(13)));
            let left = find_thread(&threads, "Comment on a deleted line");
            assert_eq!((left.line, left.diff_side), (Some(11), DiffSide::Left));
            step("posted single, multi-line and original-side comments");

            client
                .reply_to_thread(&multi.id, "Immediate reply", None)
                .await
                .unwrap();
            let threads = client.review_threads(&repository, number).await.unwrap();
            let multi = find_thread(&threads, "Multi-line comment");
            assert_eq!(multi.comments.len(), 2);
            assert!(!multi.comments[1].is_pending());
            step("replied immediately");

            // A pending review: new thread, reply and edit, then submit.
            let pending_id = client
                .add_review(
                    &id,
                    None,
                    None,
                    &[thread("Pending comment", 25, DiffSide::Right, 25)],
                )
                .await
                .unwrap();
            client
                .reply_to_thread(&single.id, "Pending reply", Some(&pending_id))
                .await
                .unwrap();
            client
                .add_review_thread(
                    &pending_id,
                    &thread("Second pending comment", 16, DiffSide::Right, 16),
                )
                .await
                .unwrap();
            let details = client.pull_request(&repository, number).await.unwrap();
            let pending = details.pending_review.clone().expect("a review is pending");
            assert_eq!(pending.id, pending_id);
            assert_eq!(pending.comment_count, 3);
            let threads = details.review_threads.clone();
            let single = find_thread(&threads, "Single-line comment");
            let pending_reply = single.comments.last().unwrap().clone();
            assert!(pending_reply.is_pending());
            client
                .update_review_comment(&pending_reply.id, "Pending reply (edited)")
                .await
                .unwrap();
            let second = find_thread(&threads, "Second pending comment");
            client
                .delete_review_comment(&second.comments[0].id)
                .await
                .unwrap();
            client
                .submit_review(&pending_id, ReviewEvent::Comment, "Review summary")
                .await
                .unwrap();
            let details = client.pull_request(&repository, number).await.unwrap();
            assert!(details.pending_review.is_none());
            let single = find_thread(&details.review_threads, "Single-line comment");
            let reply = single.comments.last().unwrap();
            assert_eq!(reply.body.as_ref(), "Pending reply (edited)");
            assert!(!reply.is_pending());
            assert!(
                details
                    .review_threads
                    .iter()
                    .all(|thread| { thread.comments[0].body.as_ref() != "Second pending comment" })
            );
            assert!(details.timeline.iter().any(|item| matches!(
                item,
                TimelineItem::Review(review) if review.body.as_ref() == "Review summary"
            )));
            step("started, edited and submitted a pending review");

            let discarded = client
                .add_review(
                    &id,
                    None,
                    None,
                    &[thread("Discarded comment", 3, DiffSide::Right, 3)],
                )
                .await
                .unwrap();
            client.delete_review(&discarded).await.unwrap();
            let details = client.pull_request(&repository, number).await.unwrap();
            assert!(details.pending_review.is_none());
            step("discarded a pending review");

            client.set_thread_resolved(&single.id, true).await.unwrap();
            let threads = client.review_threads(&repository, number).await.unwrap();
            assert!(find_thread(&threads, "Single-line comment").is_resolved);
            client.set_thread_resolved(&single.id, false).await.unwrap();
            let threads = client.review_threads(&repository, number).await.unwrap();
            assert!(!find_thread(&threads, "Single-line comment").is_resolved);
            step("resolved and unresolved a thread");

            client
                .set_file_viewed(&id, "src/new.rs", true)
                .await
                .unwrap();
            let viewed = |files: &[ChangedFile]| {
                files
                    .iter()
                    .find(|file| file.path.as_ref() == "src/new.rs")
                    .map(|file| file.viewed_state)
            };
            let files = client
                .pull_request_files(&repository, number)
                .await
                .unwrap();
            assert_eq!(viewed(&files), Some(ViewedState::Viewed));
            client
                .set_file_viewed(&id, "src/new.rs", false)
                .await
                .unwrap();
            let files = client
                .pull_request_files(&repository, number)
                .await
                .unwrap();
            assert_eq!(viewed(&files), Some(ViewedState::Unviewed));
            step("marked a file as viewed and not viewed");

            client
                .update_pull_request(
                    &id,
                    Some("Add configurable step (live)"),
                    Some("Updated body"),
                )
                .await
                .unwrap();
            let labels = client.labels(&repository).await.unwrap();
            let label = labels
                .first()
                .expect("new repositories have default labels")
                .clone();
            let label_id = label.id.clone().unwrap().to_string();
            client
                .set_labels(&id, std::slice::from_ref(&label_id), true)
                .await
                .unwrap();
            let viewer_id = client.user_id(&viewer.login).await.unwrap().to_string();
            client
                .set_assignees(&id, std::slice::from_ref(&viewer_id), true)
                .await
                .unwrap();
            let details = client.pull_request(&repository, number).await.unwrap();
            assert_eq!(details.title.as_ref(), "Add configurable step (live)");
            assert_eq!(details.body.as_ref(), "Updated body");
            assert!(
                details
                    .labels
                    .iter()
                    .any(|applied| applied.name == label.name)
            );
            assert!(
                details
                    .assignees
                    .iter()
                    .any(|assignee| assignee.login == viewer.login)
            );
            client.set_labels(&id, &[label_id], false).await.unwrap();
            client
                .set_assignees(&id, &[viewer_id], false)
                .await
                .unwrap();
            let details = client.pull_request(&repository, number).await.unwrap();
            assert!(details.labels.is_empty());
            assert!(details.assignees.is_empty());
            step("edited the title, description, labels and assignees");

            client.set_draft(&id, true).await.unwrap();
            assert!(
                client
                    .pull_request(&repository, number)
                    .await
                    .unwrap()
                    .is_draft
            );
            client.set_draft(&id, false).await.unwrap();
            assert!(
                !client
                    .pull_request(&repository, number)
                    .await
                    .unwrap()
                    .is_draft
            );
            client.set_state(&id, false).await.unwrap();
            assert_eq!(
                client
                    .pull_request(&repository, number)
                    .await
                    .unwrap()
                    .state,
                PullRequestState::Closed
            );
            client.set_state(&id, true).await.unwrap();
            assert_eq!(
                client
                    .pull_request(&repository, number)
                    .await
                    .unwrap()
                    .state,
                PullRequestState::Open
            );
            step("converted to draft and back, closed and reopened");

            let error = client
                .add_review(&id, Some("LGTM"), Some(ReviewEvent::Approve), &[])
                .await
                .unwrap_err();
            println!("  approving your own pull request fails with: {error:#}");

            // Check out the pull request into a fresh clone.
            let temp = tempfile::tempdir().unwrap();
            let clone = temp.path().join("clone");
            let ssh_url = format!("git@github.com:{owner}/{name}.git");
            let status = std::process::Command::new("git")
                .args(["clone", "-q", &ssh_url, clone.to_str().unwrap()])
                .status()
                .unwrap();
            assert!(status.success());
            let details = client.pull_request(&repository, number).await.unwrap();
            let branch = crate::checkout::checkout(crate::checkout::CheckoutRequest {
                work_directory: clone.clone(),
                number,
                base_remote: Some("origin".into()),
                head_ref_name: details.head_ref_name.to_string(),
                head_repository: details.head_repository.clone(),
                host: GithubHost::github_com(),
            })
            .await
            .unwrap();
            assert_eq!(branch, "feature");
            let head = std::process::Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&clone)
                .output()
                .unwrap();
            assert_eq!(
                String::from_utf8_lossy(&head.stdout).trim(),
                details.head_ref_oid.as_ref()
            );
            step("checked out the pull request branch");

            let mut merged = false;
            for _ in 0..10 {
                match client
                    .merge(
                        &id,
                        MergeMethod::Squash,
                        &details.head_ref_oid,
                        Some(&format!("{} (#{number})", details.title)),
                        None,
                    )
                    .await
                {
                    Ok(()) => {
                        merged = true;
                        break;
                    }
                    Err(error) => {
                        println!("  merge not ready yet: {error:#}");
                        std::thread::sleep(std::time::Duration::from_secs(3));
                    }
                }
            }
            assert!(merged);
            client
                .delete_ref(details.head_ref_id.as_deref().unwrap())
                .await
                .unwrap();
            let details = client.pull_request(&repository, number).await.unwrap();
            assert_eq!(details.state, PullRequestState::Merged);
            assert!(details.head_ref_id.is_none());
            step("squash-merged the pull request and deleted its branch");
        });
    }

    /// Exercises the read-only API against github.com. Run with
    /// `cargo test -p github_pull_requests live_github -- --ignored`.
    #[test]
    #[ignore]
    #[allow(clippy::disallowed_methods)]
    fn live_github_read_only_smoke_test() {
        let token = std::env::var("GITHUB_TOKEN").unwrap_or_else(|_| {
            let output = std::process::Command::new("gh")
                .args(["auth", "token"])
                .output()
                .expect("set GITHUB_TOKEN or install the GitHub CLI");
            String::from_utf8(output.stdout).unwrap().trim().to_string()
        });
        let http = Arc::new(reqwest_client::ReqwestClient::new());
        let client = GithubClient::new(http, GithubHost::github_com(), token);
        let repository = RepositoryName::new("zed-industries", "zed");
        futures::executor::block_on(async {
            let viewer = client.viewer().await.unwrap();
            assert!(!viewer.login.is_empty());

            let info = client.repository(&repository).await.unwrap();
            assert_eq!(info.default_branch.as_deref(), Some("main"));

            let page = client
                .search_pull_requests("repo:zed-industries/zed is:pr is:merged", 5, None)
                .await
                .unwrap();
            assert_eq!(page.pull_requests.len(), 5);

            let open = client
                .search_pull_requests(
                    "repo:zed-industries/zed is:pr is:open sort:comments-desc",
                    3,
                    None,
                )
                .await
                .unwrap();
            for summary in page.pull_requests.iter().chain(&open.pull_requests) {
                let details = client
                    .pull_request(&repository, summary.number)
                    .await
                    .unwrap_or_else(|error| panic!("#{}: {error:#}", summary.number));
                assert_eq!(details.number, summary.number);
                let files = client
                    .pull_request_files(&repository, summary.number)
                    .await
                    .unwrap();
                assert!(!files.is_empty());
                let merge_base = client
                    .merge_base(&repository, &details.base_ref_oid, &details.head_ref_oid)
                    .await
                    .unwrap();
                let requests: Vec<_> = files
                    .iter()
                    .take(3)
                    .flat_map(|file| {
                        [
                            (merge_base.clone(), file.path.to_string()),
                            (details.head_ref_oid.to_string(), file.path.to_string()),
                        ]
                    })
                    .collect();
                let blobs = client.file_contents(&repository, &requests).await.unwrap();
                assert_eq!(blobs.len(), requests.len());
                println!(
                    "#{} {:?}: {} timeline items, {} threads, {} checks, {} files",
                    details.number,
                    details.state,
                    details.timeline.len(),
                    details.review_threads.len(),
                    details.checks.len(),
                    files.len()
                );
            }

            let branches = client
                .pull_requests_for_branches(
                    &repository,
                    &[page.pull_requests[0].head_ref_name.to_string()],
                )
                .await
                .unwrap();
            assert!(!branches.is_empty());
        });
    }
}
