//! An in-memory GitHub API used by tests and visual tests.

use std::sync::Arc;

use anyhow::Result;
use collections::{HashMap, HashSet};
use futures::AsyncReadExt as _;
use http_client::{AsyncBody, FakeHttpClient, HttpClientWithUrl, Method, Request, Response};
use parking_lot::Mutex;
use serde_json::{Value, json};

#[derive(Clone, Debug)]
pub struct FakeRepository {
    pub owner: String,
    pub name: String,
    pub id: String,
    pub default_branch: String,
    pub viewer_permission: String,
    pub parent: Option<(String, String)>,
    pub labels: Vec<(String, String)>,
}

impl FakeRepository {
    pub fn new(owner: &str, name: &str) -> Self {
        Self {
            owner: owner.into(),
            name: name.into(),
            id: format!("R_{owner}_{name}"),
            default_branch: "main".into(),
            viewer_permission: "WRITE".into(),
            parent: None,
            labels: vec![
                ("bug".into(), "d73a4a".into()),
                ("enhancement".into(), "a2eeef".into()),
                ("documentation".into(), "0075ca".into()),
            ],
        }
    }
}

#[derive(Clone, Debug)]
pub struct FakeFile {
    pub path: String,
    pub previous_path: Option<String>,
    pub base: Option<String>,
    pub head: Option<String>,
}

#[derive(Clone, Debug)]
pub struct FakeReaction {
    pub content: String,
    pub users: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct FakeComment {
    pub id: String,
    pub author: String,
    pub body: String,
    pub created_at: String,
    pub edited: bool,
    pub reactions: Vec<FakeReaction>,
}

#[derive(Clone, Debug)]
pub struct FakeReview {
    pub id: String,
    pub author: String,
    pub state: String,
    pub body: String,
    pub created_at: String,
}

#[derive(Clone, Debug)]
pub struct FakeReviewComment {
    pub id: String,
    pub author: String,
    pub body: String,
    pub review_id: String,
    pub created_at: String,
    pub reactions: Vec<FakeReaction>,
}

#[derive(Clone, Debug)]
pub struct FakeThread {
    pub id: String,
    pub path: String,
    pub line: Option<u32>,
    pub start_line: Option<u32>,
    pub side: String,
    pub is_resolved: bool,
    pub is_outdated: bool,
    pub comments: Vec<FakeReviewComment>,
}

#[derive(Clone, Debug)]
pub struct FakeCheck {
    pub name: String,
    pub status: String,
    pub conclusion: Option<String>,
}

#[derive(Clone, Debug)]
pub struct FakePullRequest {
    pub owner: String,
    pub repository: String,
    pub number: u64,
    pub id: String,
    pub title: String,
    pub body: String,
    pub state: String,
    pub is_draft: bool,
    pub author: String,
    pub head_ref_name: String,
    pub base_ref_name: String,
    pub head_owner: String,
    pub head_oid: String,
    pub base_oid: String,
    pub merge_base: String,
    pub created_at: String,
    pub labels: Vec<(String, String)>,
    pub assignees: Vec<String>,
    pub review_requests: Vec<String>,
    pub checks: Vec<FakeCheck>,
    pub files: Vec<FakeFile>,
    pub comments: Vec<FakeComment>,
    pub reviews: Vec<FakeReview>,
    pub threads: Vec<FakeThread>,
    pub commits: Vec<(String, String)>,
    pub mergeable: String,
    pub merge_state_status: String,
    pub viewed_files: HashSet<String>,
}

impl FakePullRequest {
    pub fn new(owner: &str, repository: &str, number: u64, title: &str, author: &str) -> Self {
        Self {
            owner: owner.into(),
            repository: repository.into(),
            number,
            id: format!("PR_{number}"),
            title: title.into(),
            body: String::new(),
            state: "OPEN".into(),
            is_draft: false,
            author: author.into(),
            head_ref_name: format!("feature-{number}"),
            base_ref_name: "main".into(),
            head_owner: author.into(),
            head_oid: format!("head{number}"),
            base_oid: format!("base{number}"),
            merge_base: format!("mergebase{number}"),
            created_at: "2026-11-28T10:00:00Z".into(),
            labels: Vec::new(),
            assignees: Vec::new(),
            review_requests: Vec::new(),
            checks: Vec::new(),
            files: Vec::new(),
            comments: Vec::new(),
            reviews: Vec::new(),
            threads: Vec::new(),
            commits: vec![(format!("commit{number}"), title.to_string())],
            mergeable: "MERGEABLE".into(),
            merge_state_status: "CLEAN".into(),
            viewed_files: HashSet::default(),
        }
    }

    fn pending_review(&self, viewer: &str) -> Option<&FakeReview> {
        self.reviews
            .iter()
            .find(|review| review.state == "PENDING" && review.author == viewer)
    }
}

#[derive(Default)]
pub struct FakeGithubState {
    pub viewer: String,
    pub repositories: Vec<FakeRepository>,
    pub pull_requests: Vec<FakePullRequest>,
    pub mutations: Vec<(String, Value)>,
    next_id: u64,
    clock_minutes: u64,
}

impl FakeGithubState {
    fn next_id(&mut self, prefix: &str) -> String {
        self.next_id = self.next_id.max(1000) + 1;
        format!("{prefix}_{}", self.next_id)
    }

    fn now(&mut self) -> String {
        self.clock_minutes += 1;
        let hours = 12 + self.clock_minutes / 60;
        let minutes = self.clock_minutes % 60;
        format!("2026-11-30T{hours:02}:{minutes:02}:00Z")
    }

    fn pull_request_by_id(&mut self, id: &str) -> Option<&mut FakePullRequest> {
        self.pull_requests
            .iter_mut()
            .find(|pull_request| pull_request.id == id)
    }

    fn pull_request(&self, owner: &str, name: &str, number: u64) -> Option<&FakePullRequest> {
        self.pull_requests.iter().find(|pull_request| {
            pull_request.owner == owner
                && pull_request.repository == name
                && pull_request.number == number
        })
    }
}

#[derive(Clone)]
pub struct FakeGithub {
    state: Arc<Mutex<FakeGithubState>>,
}

impl FakeGithub {
    pub fn new(viewer: &str) -> Self {
        Self {
            state: Arc::new(Mutex::new(FakeGithubState {
                viewer: viewer.into(),
                ..Default::default()
            })),
        }
    }

    pub fn state(&self) -> parking_lot::MutexGuard<'_, FakeGithubState> {
        self.state.lock()
    }

    pub fn add_repository(&self, repository: FakeRepository) {
        self.state.lock().repositories.push(repository);
    }

    pub fn add_pull_request(&self, pull_request: FakePullRequest) {
        self.state.lock().pull_requests.push(pull_request);
    }

    pub fn update_pull_request(&self, number: u64, update: impl FnOnce(&mut FakePullRequest)) {
        let mut state = self.state.lock();
        if let Some(pull_request) = state
            .pull_requests
            .iter_mut()
            .find(|pull_request| pull_request.number == number)
        {
            update(pull_request);
        }
    }

    pub fn mutation_names(&self) -> Vec<String> {
        self.state
            .lock()
            .mutations
            .iter()
            .map(|(name, _)| name.clone())
            .collect()
    }

    pub fn http_client(&self) -> Arc<HttpClientWithUrl> {
        let this = self.clone();
        FakeHttpClient::create(move |request: Request<AsyncBody>| {
            let this = this.clone();
            async move {
                let method = request.method().clone();
                let uri = request.uri().to_string();
                let mut body = String::new();
                request.into_body().read_to_string(&mut body).await?;
                let body: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                let (status, response) = this.handle(&method, &uri, &body);
                Ok(Response::builder()
                    .status(status)
                    .body(AsyncBody::from(response.to_string()))?)
            }
        })
    }

    pub fn handle(&self, method: &Method, uri: &str, body: &Value) -> (u16, Value) {
        let result = if uri.ends_with("/graphql") {
            self.handle_graphql(body)
        } else {
            self.handle_rest(method, uri, body)
        };
        match result {
            Ok(response) => response,
            Err(error) => (
                200,
                json!({ "data": null, "errors": [{ "message": format!("{error:#}") }] }),
            ),
        }
    }

    fn handle_rest(&self, method: &Method, uri: &str, body: &Value) -> Result<(u16, Value)> {
        let path = uri
            .split("/repos/")
            .nth(1)
            .unwrap_or_default()
            .split('?')
            .next()
            .unwrap_or_default();
        let segments: Vec<&str> = path.split('/').collect();
        let mut state = self.state.lock();
        match segments.as_slice() {
            [owner, name, "pulls", number, "files"] => {
                let number: u64 = number.parse()?;
                let page = uri
                    .split("page=")
                    .last()
                    .and_then(|page| page.parse::<usize>().ok())
                    .unwrap_or(1);
                let Some(pull_request) = state.pull_request(owner, name, number) else {
                    return Ok((404, json!({ "message": "Not Found" })));
                };
                if page > 1 {
                    return Ok((200, json!([])));
                }
                let files: Vec<Value> = pull_request
                    .files
                    .iter()
                    .map(|file| {
                        let status = match (&file.base, &file.head) {
                            (None, Some(_)) => "added",
                            (Some(_), None) => "removed",
                            _ if file.previous_path.is_some() => "renamed",
                            _ => "modified",
                        };
                        let (additions, deletions) = line_changes(file);
                        json!({
                            "filename": file.path,
                            "status": status,
                            "previous_filename": file.previous_path,
                            "additions": additions,
                            "deletions": deletions,
                        })
                    })
                    .collect();
                Ok((200, Value::Array(files)))
            }
            [owner, name, "compare", range] => {
                let head = range.split("...").nth(1).unwrap_or_default();
                let merge_base = state
                    .pull_requests
                    .iter()
                    .find(|pull_request| {
                        &pull_request.owner == owner
                            && &pull_request.repository == name
                            && pull_request.head_oid == head
                    })
                    .map(|pull_request| pull_request.merge_base.clone())
                    .unwrap_or_default();
                Ok((200, json!({ "merge_base_commit": { "sha": merge_base } })))
            }
            [owner, name, "pulls", number, "requested_reviewers"] if method == Method::DELETE => {
                let number: u64 = number.parse()?;
                let reviewers: Vec<String> = body["reviewers"]
                    .as_array()
                    .map(|reviewers| {
                        reviewers
                            .iter()
                            .filter_map(|reviewer| reviewer.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                state
                    .mutations
                    .push(("removeReviewRequest".into(), body.clone()));
                if let Some(pull_request) = state.pull_requests.iter_mut().find(|pull_request| {
                    &pull_request.owner == owner
                        && &pull_request.repository == name
                        && pull_request.number == number
                }) {
                    pull_request
                        .review_requests
                        .retain(|login| !reviewers.contains(login));
                }
                Ok((200, json!({})))
            }
            _ => Ok((404, json!({ "message": "Not Found" }))),
        }
    }

    fn handle_graphql(&self, body: &Value) -> Result<(u16, Value)> {
        let query = body["query"].as_str().unwrap_or_default();
        let variables = &body["variables"];
        let mut state = self.state.lock();
        let viewer = state.viewer.clone();

        if query.trim_start().starts_with("mutation") {
            let data = apply_mutation(&mut state, query, variables)?;
            return Ok((200, json!({ "data": data })));
        }

        if query.contains("query { viewer {") {
            return Ok((
                200,
                json!({ "data": { "viewer": { "login": viewer, "name": "Test User", "avatarUrl": null } } }),
            ));
        }

        if query.contains("search(query:") {
            let search_query = variables["searchQuery"].as_str().unwrap_or_default();
            let nodes: Vec<Value> = state
                .pull_requests
                .iter()
                .filter(|pull_request| matches_search(pull_request, search_query))
                .map(|pull_request| summary_json(pull_request))
                .collect();
            return Ok((
                200,
                json!({ "data": { "search": {
                    "issueCount": nodes.len(),
                    "pageInfo": { "hasNextPage": false, "endCursor": null },
                    "nodes": nodes,
                }}}),
            ));
        }

        let owner = variables["owner"].as_str().unwrap_or_default().to_string();
        let name = variables["name"].as_str().unwrap_or_default().to_string();

        if query.contains("pullRequests(headRefName:") {
            let mut repository = serde_json::Map::new();
            if let Some(variables) = variables.as_object() {
                for (key, value) in variables {
                    let Some(index) = key.strip_prefix("branch") else {
                        continue;
                    };
                    let branch = value.as_str().unwrap_or_default();
                    let nodes: Vec<Value> = state
                        .pull_requests
                        .iter()
                        .filter(|pull_request| {
                            pull_request.owner == owner
                                && pull_request.repository == name
                                && pull_request.head_ref_name == branch
                        })
                        .map(summary_json)
                        .collect();
                    repository.insert(format!("branch{index}"), json!({ "nodes": nodes }));
                }
            }
            return Ok((200, json!({ "data": { "repository": repository } })));
        }

        if query.contains("object(expression:") {
            let mut repository = serde_json::Map::new();
            if let Some(variables) = variables.as_object() {
                for (key, value) in variables {
                    let Some(index) = key.strip_prefix("expression") else {
                        continue;
                    };
                    let expression = value.as_str().unwrap_or_default();
                    let (revision, path) = expression.split_once(':').unwrap_or_default();
                    let text = state.pull_requests.iter().find_map(|pull_request| {
                        pull_request.files.iter().find_map(|file| {
                            if revision == pull_request.head_oid && file.path == path {
                                file.head.clone()
                            } else if revision == pull_request.merge_base
                                && file.previous_path.as_deref().unwrap_or(&file.path) == path
                            {
                                file.base.clone()
                            } else {
                                None
                            }
                        })
                    });
                    repository.insert(
                        format!("file{index}"),
                        match text {
                            Some(text) => {
                                json!({ "isBinary": false, "isTruncated": false, "text": text })
                            }
                            None => Value::Null,
                        },
                    );
                }
            }
            return Ok((200, json!({ "data": { "repository": repository } })));
        }

        if query.contains("labels(first: 100") {
            let labels: Vec<Value> = state
                .repositories
                .iter()
                .find(|repository| repository.owner == owner && repository.name == name)
                .map(|repository| {
                    repository
                        .labels
                        .iter()
                        .map(|(label, color)| {
                            json!({ "id": format!("LA_{label}"), "name": label, "color": color })
                        })
                        .collect()
                })
                .unwrap_or_default();
            return Ok((
                200,
                json!({ "data": { "repository": { "labels": { "nodes": labels } } } }),
            ));
        }

        if query.contains("user(login:") {
            let login = variables["login"].as_str().unwrap_or_default();
            return Ok((
                200,
                json!({ "data": { "user": { "id": format!("U_{login}") } } }),
            ));
        }

        if query.contains("isFork") {
            let repository = state
                .repositories
                .iter()
                .find(|repository| repository.owner == owner && repository.name == name)
                .cloned();
            let data = repository.map(|repository| {
                json!({
                    "id": repository.id,
                    "name": repository.name,
                    "url": format!("https://github.com/{}/{}", repository.owner, repository.name),
                    "isFork": repository.parent.is_some(),
                    "viewerPermission": repository.viewer_permission,
                    "owner": { "login": repository.owner },
                    "defaultBranchRef": { "name": repository.default_branch },
                    "parent": repository.parent.map(|(owner, name)| json!({ "name": name, "owner": { "login": owner } })),
                    "mergeCommitAllowed": true,
                    "squashMergeAllowed": true,
                    "rebaseMergeAllowed": true,
                    "deleteBranchOnMerge": false,
                    "viewerDefaultMergeMethod": "SQUASH",
                })
            });
            return Ok((200, json!({ "data": { "repository": data } })));
        }

        let number = variables["number"].as_u64().unwrap_or_default();
        let Some(pull_request) = state.pull_request(&owner, &name, number) else {
            return Ok((
                200,
                json!({ "data": { "repository": { "pullRequest": null } } }),
            ));
        };

        let pull_request_data = if query.contains("timelineItems(") {
            json!({ "timelineItems": {
                "pageInfo": { "hasNextPage": false, "endCursor": null },
                "nodes": timeline_json(pull_request, &viewer),
            }})
        } else if query.contains("reviewThreads(") {
            json!({ "reviewThreads": {
                "pageInfo": { "hasNextPage": false, "endCursor": null },
                "nodes": threads_json(pull_request, &viewer),
            }})
        } else if query.contains("viewerViewedState") {
            let nodes: Vec<Value> = pull_request
                .files
                .iter()
                .map(|file| {
                    json!({
                        "path": file.path,
                        "viewerViewedState": if pull_request.viewed_files.contains(&file.path) { "VIEWED" } else { "UNVIEWED" },
                    })
                })
                .collect();
            json!({ "files": { "pageInfo": { "hasNextPage": false, "endCursor": null }, "nodes": nodes } })
        } else {
            details_json(pull_request, &viewer, &state.repositories)
        };
        Ok((
            200,
            json!({ "data": { "repository": { "pullRequest": pull_request_data } } }),
        ))
    }
}

fn line_changes(file: &FakeFile) -> (usize, usize) {
    let base: Vec<&str> = file.base.as_deref().unwrap_or_default().lines().collect();
    let head: Vec<&str> = file.head.as_deref().unwrap_or_default().lines().collect();
    let additions = head.iter().filter(|line| !base.contains(line)).count();
    let deletions = base.iter().filter(|line| !head.contains(line)).count();
    (additions, deletions)
}

fn matches_search(pull_request: &FakePullRequest, query: &str) -> bool {
    for term in query.split_whitespace() {
        let matched = if let Some(repository) = term.strip_prefix("repo:") {
            repository == format!("{}/{}", pull_request.owner, pull_request.repository)
        } else if term == "is:pr" || term.starts_with("sort:") {
            true
        } else if term == "is:open" {
            pull_request.state == "OPEN"
        } else if term == "is:closed" {
            pull_request.state != "OPEN"
        } else if term == "is:merged" {
            pull_request.state == "MERGED"
        } else if let Some(author) = term.strip_prefix("author:") {
            pull_request.author == author
        } else if let Some(assignee) = term.strip_prefix("assignee:") {
            pull_request.assignees.iter().any(|login| login == assignee)
        } else if let Some(reviewer) = term.strip_prefix("review-requested:") {
            pull_request
                .review_requests
                .iter()
                .any(|login| login == reviewer)
        } else {
            let term = term.trim_matches('"').to_lowercase();
            pull_request.title.to_lowercase().contains(&term)
                || pull_request.body.to_lowercase().contains(&term)
        };
        if !matched {
            return false;
        }
    }
    true
}

fn actor_json(login: &str) -> Value {
    json!({ "login": login, "avatarUrl": null })
}

fn reactions_json(reactions: &[FakeReaction], viewer: &str) -> Value {
    Value::Array(
        reactions
            .iter()
            .map(|reaction| {
                json!({
                    "content": reaction.content,
                    "viewerHasReacted": reaction.users.iter().any(|user| user == viewer),
                    "reactors": { "totalCount": reaction.users.len() },
                })
            })
            .collect(),
    )
}

fn checks_state(pull_request: &FakePullRequest) -> Option<&'static str> {
    if pull_request.checks.is_empty() {
        return None;
    }
    let failed = pull_request.checks.iter().any(|check| {
        check.status == "COMPLETED"
            && !matches!(
                check.conclusion.as_deref(),
                Some("SUCCESS") | Some("SKIPPED") | Some("NEUTRAL")
            )
    });
    let pending = pull_request
        .checks
        .iter()
        .any(|check| check.status != "COMPLETED");
    Some(if failed {
        "FAILURE"
    } else if pending {
        "PENDING"
    } else {
        "SUCCESS"
    })
}

fn summary_json(pull_request: &FakePullRequest) -> Value {
    json!({
        "id": pull_request.id,
        "number": pull_request.number,
        "title": pull_request.title,
        "url": format!("https://github.com/{}/{}/pull/{}", pull_request.owner, pull_request.repository, pull_request.number),
        "state": pull_request.state,
        "isDraft": pull_request.is_draft,
        "createdAt": pull_request.created_at,
        "updatedAt": "2026-11-30T12:00:00Z",
        "author": actor_json(&pull_request.author),
        "headRefName": pull_request.head_ref_name,
        "baseRefName": pull_request.base_ref_name,
        "headRefOid": pull_request.head_oid,
        "headRepository": { "name": pull_request.repository, "owner": { "login": pull_request.head_owner } },
        "isCrossRepository": pull_request.head_owner != pull_request.owner,
        "additions": pull_request.files.iter().map(|file| line_changes(file).0).sum::<usize>(),
        "deletions": pull_request.files.iter().map(|file| line_changes(file).1).sum::<usize>(),
        "changedFiles": pull_request.files.len(),
        "reviewDecision": review_decision(pull_request),
        "comments": { "totalCount": pull_request.comments.len() },
        "commits": { "nodes": [{ "commit": { "statusCheckRollup": checks_state(pull_request).map(|state| json!({ "state": state })) } }] },
        "labels": { "nodes": pull_request.labels.iter().map(|(name, color)| json!({ "name": name, "color": color })).collect::<Vec<_>>() },
        "repository": { "name": pull_request.repository, "owner": { "login": pull_request.owner } },
    })
}

fn review_decision(pull_request: &FakePullRequest) -> Option<&'static str> {
    let mut latest: HashMap<&str, &str> = HashMap::default();
    for review in &pull_request.reviews {
        if matches!(review.state.as_str(), "APPROVED" | "CHANGES_REQUESTED") {
            latest.insert(review.author.as_str(), review.state.as_str());
        }
    }
    if latest.values().any(|state| *state == "CHANGES_REQUESTED") {
        Some("CHANGES_REQUESTED")
    } else if latest.values().any(|state| *state == "APPROVED") {
        Some("APPROVED")
    } else {
        Some("REVIEW_REQUIRED")
    }
}

fn details_json(
    pull_request: &FakePullRequest,
    viewer: &str,
    repositories: &[FakeRepository],
) -> Value {
    let viewer_can_update = pull_request.author == viewer
        || repositories.iter().any(|repository| {
            repository.owner == pull_request.owner
                && repository.name == pull_request.repository
                && matches!(
                    repository.viewer_permission.as_str(),
                    "ADMIN" | "WRITE" | "MAINTAIN"
                )
        });
    let mut latest_reviews: Vec<Value> = Vec::new();
    for review in pull_request.reviews.iter().rev() {
        if review.state == "PENDING" {
            continue;
        }
        if latest_reviews
            .iter()
            .any(|existing| existing["author"]["login"] == json!(review.author))
        {
            continue;
        }
        latest_reviews.push(json!({ "state": review.state, "author": actor_json(&review.author) }));
    }
    let pending_reviews: Vec<Value> = pull_request
        .pending_review(viewer)
        .map(|review| {
            let comment_count = pull_request
                .threads
                .iter()
                .flat_map(|thread| &thread.comments)
                .filter(|comment| comment.review_id == review.id)
                .count();
            vec![json!({ "id": review.id, "body": review.body, "comments": { "totalCount": comment_count } })]
        })
        .unwrap_or_default();
    let contexts: Vec<Value> = pull_request
        .checks
        .iter()
        .map(|check| {
            json!({
                "__typename": "CheckRun",
                "name": check.name,
                "status": check.status,
                "conclusion": check.conclusion,
                "detailsUrl": format!("https://github.com/{}/{}/actions", pull_request.owner, pull_request.repository),
                "title": null,
                "checkSuite": { "app": { "name": "GitHub Actions", "logoUrl": null }, "workflowRun": { "workflow": { "name": "CI" } } },
            })
        })
        .collect();
    let rollup = checks_state(pull_request)
        .map(|state| json!({ "state": state, "contexts": { "nodes": contexts } }));
    let summary = summary_json(pull_request);
    let labels: Vec<Value> = pull_request
        .labels
        .iter()
        .map(|(name, color)| json!({ "id": format!("LA_{name}"), "name": name, "color": color }))
        .collect();
    let assignees: Vec<Value> = pull_request
        .assignees
        .iter()
        .map(|login| actor_json(login))
        .collect();
    let review_requests: Vec<Value> = pull_request
        .review_requests
        .iter()
        .map(|login| {
            let reviewer = json!({ "__typename": "User", "id": format!("U_{login}"), "login": login, "avatarUrl": null });
            json!({ "requestedReviewer": reviewer })
        })
        .collect();
    let head_repository = json!({
        "id": format!("R_{}_{}", pull_request.head_owner, pull_request.repository),
        "name": pull_request.repository,
        "url": format!("https://github.com/{}/{}", pull_request.head_owner, pull_request.repository),
        "sshUrl": format!("git@github.com:{}/{}.git", pull_request.head_owner, pull_request.repository),
        "owner": { "login": pull_request.head_owner },
    });
    let merged_at = if pull_request.state == "MERGED" {
        json!("2026-11-30T13:00:00Z")
    } else {
        Value::Null
    };
    let merged_by = if pull_request.state == "MERGED" {
        actor_json(viewer)
    } else {
        Value::Null
    };
    let commits = json!({ "totalCount": pull_request.commits.len(), "nodes": [{ "commit": { "statusCheckRollup": rollup } }] });
    let mut details = json!({
        "id": pull_request.id,
        "number": pull_request.number,
        "title": pull_request.title,
        "body": pull_request.body,
        "url": summary["url"],
        "state": pull_request.state,
        "isDraft": pull_request.is_draft,
        "createdAt": pull_request.created_at,
        "updatedAt": "2026-11-30T12:00:00Z",
        "closedAt": null,
        "mergedAt": merged_at,
        "author": actor_json(&pull_request.author),
        "headRefName": pull_request.head_ref_name,
        "baseRefName": pull_request.base_ref_name,
        "headRefOid": pull_request.head_oid,
        "baseRefOid": pull_request.base_oid,
        "headRef": { "id": format!("REF_{}", pull_request.head_ref_name) },
        "headRepository": head_repository,
        "isCrossRepository": pull_request.head_owner != pull_request.owner,
        "maintainerCanModify": true,
    });
    let extra = json!({
        "additions": summary["additions"],
        "deletions": summary["deletions"],
        "changedFiles": pull_request.files.len(),
        "mergeable": pull_request.mergeable,
        "mergeStateStatus": pull_request.merge_state_status,
        "reviewDecision": review_decision(pull_request),
        "viewerCanUpdate": viewer_can_update,
        "viewerDidAuthor": pull_request.author == viewer,
        "viewerCanEnableAutoMerge": false,
        "viewerCanDisableAutoMerge": false,
        "autoMergeRequest": null,
        "mergedBy": merged_by,
        "milestone": null,
        "labels": { "nodes": labels },
        "assignees": { "nodes": assignees },
        "reviewRequests": { "nodes": review_requests },
        "latestReviews": { "nodes": latest_reviews },
        "pendingReviews": { "nodes": pending_reviews },
        "commits": commits,
    });
    if let (Some(details), Value::Object(extra)) = (details.as_object_mut(), extra) {
        details.extend(extra);
    }
    details
}

fn timeline_json(pull_request: &FakePullRequest, viewer: &str) -> Vec<Value> {
    let mut items: Vec<(String, Value)> = Vec::new();
    for (index, (oid, headline)) in pull_request.commits.iter().enumerate() {
        items.push((
            format!("{}-{index:03}", pull_request.created_at),
            json!({
                "__typename": "PullRequestCommit",
                "url": format!("https://github.com/{}/{}/pull/{}/commits/{oid}", pull_request.owner, pull_request.repository, pull_request.number),
                "commit": {
                    "oid": oid,
                    "abbreviatedOid": oid.chars().take(7).collect::<String>(),
                    "messageHeadline": headline,
                    "committedDate": pull_request.created_at,
                    "author": { "name": pull_request.author, "user": actor_json(&pull_request.author) },
                },
            }),
        ));
    }
    for comment in &pull_request.comments {
        items.push((
            comment.created_at.clone(),
            json!({
                "__typename": "IssueComment",
                "id": comment.id,
                "body": comment.body,
                "createdAt": comment.created_at,
                "lastEditedAt": if comment.edited { json!(comment.created_at) } else { Value::Null },
                "url": format!("https://github.com/{}/{}/pull/{}#issuecomment-{}", pull_request.owner, pull_request.repository, pull_request.number, comment.id),
                "author": actor_json(&comment.author),
                "viewerCanUpdate": comment.author == viewer,
                "viewerCanDelete": comment.author == viewer,
                "viewerCanReact": true,
                "reactionGroups": reactions_json(&comment.reactions, viewer),
            }),
        ));
    }
    for review in &pull_request.reviews {
        if review.state == "PENDING" && review.author != viewer {
            continue;
        }
        let comment_count = pull_request
            .threads
            .iter()
            .flat_map(|thread| &thread.comments)
            .filter(|comment| comment.review_id == review.id)
            .count();
        items.push((
            review.created_at.clone(),
            json!({
                "__typename": "PullRequestReview",
                "id": review.id,
                "body": review.body,
                "state": review.state,
                "createdAt": review.created_at,
                "url": format!("https://github.com/{}/{}/pull/{}#pullrequestreview-{}", pull_request.owner, pull_request.repository, pull_request.number, review.id),
                "author": actor_json(&review.author),
                "viewerCanUpdate": review.author == viewer,
                "comments": { "totalCount": comment_count },
            }),
        ));
    }
    if pull_request.state == "MERGED" {
        items.push((
            "9999".into(),
            json!({
                "__typename": "MergedEvent",
                "id": "ME_1",
                "createdAt": "2026-11-30T13:00:00Z",
                "actor": actor_json(viewer),
                "mergeRefName": pull_request.base_ref_name,
                "commit": { "abbreviatedOid": "abc1234" },
            }),
        ));
    }
    items.sort_by(|a, b| a.0.cmp(&b.0));
    items.into_iter().map(|(_, item)| item).collect()
}

fn threads_json(pull_request: &FakePullRequest, viewer: &str) -> Vec<Value> {
    pull_request
        .threads
        .iter()
        .filter_map(|thread| {
            let comments: Vec<Value> = thread
                .comments
                .iter()
                .filter_map(|comment| {
                    let review = pull_request
                        .reviews
                        .iter()
                        .find(|review| review.id == comment.review_id)?;
                    let pending = review.state == "PENDING";
                    if pending && review.author != viewer {
                        return None;
                    }
                    Some(json!({
                        "id": comment.id,
                        "databaseId": 1,
                        "body": comment.body,
                        "createdAt": comment.created_at,
                        "lastEditedAt": null,
                        "url": format!("https://github.com/{}/{}/pull/{}#discussion_{}", pull_request.owner, pull_request.repository, pull_request.number, comment.id),
                        "state": if pending { "PENDING" } else { "SUBMITTED" },
                        "author": actor_json(&comment.author),
                        "viewerCanUpdate": comment.author == viewer,
                        "viewerCanDelete": comment.author == viewer,
                        "viewerCanReact": !pending,
                        "diffHunk": "@@ -1,3 +1,3 @@",
                        "pullRequestReview": { "id": comment.review_id },
                        "reactionGroups": reactions_json(&comment.reactions, viewer),
                    }))
                })
                .collect();
            if comments.is_empty() {
                return None;
            }
            Some(json!({
                "id": thread.id,
                "isResolved": thread.is_resolved,
                "isOutdated": thread.is_outdated,
                "path": thread.path,
                "line": if thread.is_outdated { Value::Null } else { json!(thread.line) },
                "originalLine": thread.line,
                "startLine": thread.start_line,
                "originalStartLine": thread.start_line,
                "diffSide": thread.side,
                "startDiffSide": thread.start_line.map(|_| thread.side.clone()),
                "subjectType": "LINE",
                "viewerCanResolve": !thread.is_resolved,
                "viewerCanUnresolve": thread.is_resolved,
                "viewerCanReply": true,
                "resolvedBy": if thread.is_resolved { actor_json(viewer) } else { Value::Null },
                "comments": { "nodes": comments },
            }))
        })
        .collect()
}

fn object(key: &str, value: Value) -> Value {
    let mut map = serde_json::Map::new();
    map.insert(key.to_string(), value);
    Value::Object(map)
}

fn mutation_name(query: &str) -> Option<&'static str> {
    const NAMES: &[&str] = &[
        "addComment",
        "updateIssueComment",
        "deleteIssueComment",
        "updatePullRequestReviewComment",
        "deletePullRequestReviewComment",
        "updatePullRequestReview(",
        "addPullRequestReviewThreadReply",
        "addPullRequestReviewThread",
        "addPullRequestReview(",
        "resolveReviewThread",
        "unresolveReviewThread",
        "submitPullRequestReview",
        "deletePullRequestReview",
        "mergePullRequest",
        "enablePullRequestAutoMerge",
        "disablePullRequestAutoMerge",
        "closePullRequest",
        "reopenPullRequest",
        "markPullRequestReadyForReview",
        "convertPullRequestToDraft",
        "updatePullRequest(",
        "requestReviews",
        "addLabelsToLabelable",
        "removeLabelsFromLabelable",
        "addAssigneesToAssignable",
        "removeAssigneesFromAssignable",
        "addReaction",
        "removeReaction",
        "unmarkFileAsViewed",
        "markFileAsViewed",
        "deleteRef",
        "createPullRequest",
    ];
    let body = query.split_once('{').map(|(_, body)| body)?;
    NAMES
        .iter()
        .find(|name| body.contains(**name))
        .map(|name| name.trim_end_matches('('))
}

fn apply_mutation(state: &mut FakeGithubState, query: &str, variables: &Value) -> Result<Value> {
    let name = mutation_name(query).ok_or_else(|| anyhow::anyhow!("unknown mutation"))?;
    state.mutations.push((name.to_string(), variables.clone()));
    let viewer = state.viewer.clone();
    let input = if variables.get("input").is_some() {
        variables["input"].clone()
    } else {
        variables.clone()
    };
    let string = |key: &str| input[key].as_str().unwrap_or_default().to_string();

    match name {
        "addComment" => {
            let id = state.next_id("IC");
            let now = state.now();
            let subject = string("subjectId");
            let body = string("body");
            let pull_request = state.pull_request_by_id(&subject).ok_or_else(|| {
                anyhow::anyhow!("Could not resolve to a node with the global id of '{subject}'")
            })?;
            pull_request.comments.push(FakeComment {
                id,
                author: viewer,
                body,
                created_at: now,
                edited: false,
                reactions: Vec::new(),
            });
            Ok(json!({ "addComment": { "clientMutationId": null } }))
        }
        "updateIssueComment" | "deleteIssueComment" => {
            let id = string("id");
            let body = string("body");
            for pull_request in &mut state.pull_requests {
                if name == "deleteIssueComment" {
                    pull_request.comments.retain(|comment| comment.id != id);
                } else if let Some(comment) = pull_request
                    .comments
                    .iter_mut()
                    .find(|comment| comment.id == id)
                {
                    comment.body = body.clone();
                    comment.edited = true;
                }
            }
            Ok(object(name, json!({ "clientMutationId": null })))
        }
        "updatePullRequestReviewComment" | "deletePullRequestReviewComment" => {
            let id = string("id");
            let body = string("body");
            for pull_request in &mut state.pull_requests {
                for thread in &mut pull_request.threads {
                    if name == "deletePullRequestReviewComment" {
                        thread.comments.retain(|comment| comment.id != id);
                    } else if let Some(comment) =
                        thread.comments.iter_mut().find(|comment| comment.id == id)
                    {
                        comment.body = body.clone();
                    }
                }
                pull_request
                    .threads
                    .retain(|thread| !thread.comments.is_empty());
            }
            Ok(object(name, json!({ "clientMutationId": null })))
        }
        "updatePullRequestReview" => {
            let id = variables["id"].as_str().unwrap_or_default().to_string();
            let body = variables["body"].as_str().unwrap_or_default().to_string();
            for pull_request in &mut state.pull_requests {
                if let Some(review) = pull_request
                    .reviews
                    .iter_mut()
                    .find(|review| review.id == id)
                {
                    review.body = body.clone();
                }
            }
            Ok(object(name, json!({ "clientMutationId": null })))
        }
        "addPullRequestReview" => {
            let review_id = state.next_id("PRR");
            let now = state.now();
            let event = input["event"].as_str().map(str::to_string);
            let body = string("body");
            let threads = input["threads"].as_array().cloned().unwrap_or_default();
            let mut new_threads = Vec::new();
            for thread in threads {
                let thread_id = state.next_id("PRRT");
                let comment_id = state.next_id("PRRC");
                new_threads.push(FakeThread {
                    id: thread_id,
                    path: thread["path"].as_str().unwrap_or_default().to_string(),
                    line: thread["line"].as_u64().map(|line| line as u32),
                    start_line: thread["startLine"].as_u64().map(|line| line as u32),
                    side: thread["side"].as_str().unwrap_or("RIGHT").to_string(),
                    is_resolved: false,
                    is_outdated: false,
                    comments: vec![FakeReviewComment {
                        id: comment_id,
                        author: viewer.clone(),
                        body: thread["body"].as_str().unwrap_or_default().to_string(),
                        review_id: review_id.clone(),
                        created_at: now.clone(),
                        reactions: Vec::new(),
                    }],
                });
            }
            let subject = string("pullRequestId");
            let pull_request = state.pull_request_by_id(&subject).ok_or_else(|| {
                anyhow::anyhow!("Could not resolve to a node with the global id of '{subject}'")
            })?;
            if event.is_none() && pull_request.pending_review(&viewer).is_some() {
                anyhow::bail!("User can only have one pending review per pull request");
            }
            let state_name = match event.as_deref() {
                None => "PENDING",
                Some("APPROVE") => "APPROVED",
                Some("REQUEST_CHANGES") => "CHANGES_REQUESTED",
                Some(_) => "COMMENTED",
            };
            pull_request.reviews.push(FakeReview {
                id: review_id.clone(),
                author: viewer,
                state: state_name.to_string(),
                body,
                created_at: now,
            });
            pull_request.threads.extend(new_threads);
            Ok(json!({ "addPullRequestReview": { "pullRequestReview": { "id": review_id } } }))
        }
        "addPullRequestReviewThread" => {
            let thread_id = state.next_id("PRRT");
            let comment_id = state.next_id("PRRC");
            let now = state.now();
            let review_id = string("pullRequestReviewId");
            let pull_request = state
                .pull_requests
                .iter_mut()
                .find(|pull_request| {
                    pull_request
                        .reviews
                        .iter()
                        .any(|review| review.id == review_id)
                })
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "Could not resolve to a node with the global id of '{review_id}'"
                    )
                })?;
            pull_request.threads.push(FakeThread {
                id: thread_id.clone(),
                path: input["path"].as_str().unwrap_or_default().to_string(),
                line: input["line"].as_u64().map(|line| line as u32),
                start_line: input["startLine"].as_u64().map(|line| line as u32),
                side: input["side"].as_str().unwrap_or("RIGHT").to_string(),
                is_resolved: false,
                is_outdated: false,
                comments: vec![FakeReviewComment {
                    id: comment_id,
                    author: viewer,
                    body: input["body"].as_str().unwrap_or_default().to_string(),
                    review_id,
                    created_at: now,
                    reactions: Vec::new(),
                }],
            });
            Ok(json!({ "addPullRequestReviewThread": { "thread": { "id": thread_id } } }))
        }
        "addPullRequestReviewThreadReply" => {
            let comment_id = state.next_id("PRRC");
            let now = state.now();
            let thread_id = string("pullRequestReviewThreadId");
            let body = string("body");
            let pending_review_id = input["pullRequestReviewId"].as_str().map(str::to_string);
            let review_id = match pending_review_id {
                Some(review_id) => review_id,
                None => {
                    let review_id = state.next_id("PRR");
                    let pull_request = state
                        .pull_requests
                        .iter_mut()
                        .find(|pull_request| {
                            pull_request
                                .threads
                                .iter()
                                .any(|thread| thread.id == thread_id)
                        })
                        .ok_or_else(|| anyhow::anyhow!("thread not found"))?;
                    pull_request.reviews.push(FakeReview {
                        id: review_id.clone(),
                        author: viewer.clone(),
                        state: "COMMENTED".into(),
                        body: String::new(),
                        created_at: now.clone(),
                    });
                    review_id
                }
            };
            let thread = state
                .pull_requests
                .iter_mut()
                .flat_map(|pull_request| pull_request.threads.iter_mut())
                .find(|thread| thread.id == thread_id)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "Could not resolve to a node with the global id of '{thread_id}'"
                    )
                })?;
            thread.comments.push(FakeReviewComment {
                id: comment_id.clone(),
                author: viewer,
                body,
                review_id,
                created_at: now,
                reactions: Vec::new(),
            });
            Ok(json!({ "addPullRequestReviewThreadReply": { "comment": { "id": comment_id } } }))
        }
        "resolveReviewThread" | "unresolveReviewThread" => {
            let thread_id = variables["threadId"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            for pull_request in &mut state.pull_requests {
                if let Some(thread) = pull_request
                    .threads
                    .iter_mut()
                    .find(|thread| thread.id == thread_id)
                {
                    thread.is_resolved = name == "resolveReviewThread";
                }
            }
            Ok(object(name, json!({ "thread": { "id": thread_id } })))
        }
        "submitPullRequestReview" => {
            let review_id = string("pullRequestReviewId");
            let event = string("event");
            let body = string("body");
            for pull_request in &mut state.pull_requests {
                if let Some(review) = pull_request
                    .reviews
                    .iter_mut()
                    .find(|review| review.id == review_id)
                {
                    review.state = match event.as_str() {
                        "APPROVE" => "APPROVED",
                        "REQUEST_CHANGES" => "CHANGES_REQUESTED",
                        _ => "COMMENTED",
                    }
                    .to_string();
                    review.body = body.clone();
                }
            }
            Ok(json!({ "submitPullRequestReview": { "pullRequestReview": { "id": review_id } } }))
        }
        "deletePullRequestReview" => {
            let review_id = variables["id"].as_str().unwrap_or_default().to_string();
            for pull_request in &mut state.pull_requests {
                pull_request.reviews.retain(|review| review.id != review_id);
                for thread in &mut pull_request.threads {
                    thread
                        .comments
                        .retain(|comment| comment.review_id != review_id);
                }
                pull_request
                    .threads
                    .retain(|thread| !thread.comments.is_empty());
            }
            Ok(object(name, json!({ "clientMutationId": null })))
        }
        "mergePullRequest" => {
            let id = string("pullRequestId");
            if let Some(pull_request) = state.pull_request_by_id(&id) {
                if pull_request.mergeable == "CONFLICTING" {
                    anyhow::bail!("Pull Request is not mergeable");
                }
                pull_request.state = "MERGED".into();
            }
            Ok(json!({ "mergePullRequest": { "pullRequest": { "id": id } } }))
        }
        "closePullRequest"
        | "reopenPullRequest"
        | "markPullRequestReadyForReview"
        | "convertPullRequestToDraft" => {
            let id = variables["id"].as_str().unwrap_or_default().to_string();
            if let Some(pull_request) = state.pull_request_by_id(&id) {
                match name {
                    "closePullRequest" => pull_request.state = "CLOSED".into(),
                    "reopenPullRequest" => pull_request.state = "OPEN".into(),
                    "markPullRequestReadyForReview" => pull_request.is_draft = false,
                    _ => pull_request.is_draft = true,
                }
            }
            Ok(object(name, json!({ "clientMutationId": null })))
        }
        "updatePullRequest" => {
            let id = string("pullRequestId");
            let title = input["title"].as_str().map(str::to_string);
            let body = input["body"].as_str().map(str::to_string);
            if let Some(pull_request) = state.pull_request_by_id(&id) {
                if let Some(title) = title {
                    pull_request.title = title;
                }
                if let Some(body) = body {
                    pull_request.body = body;
                }
            }
            Ok(object(name, json!({ "clientMutationId": null })))
        }
        "requestReviews" => {
            let id = string("pullRequestId");
            let logins: Vec<String> = input["userIds"]
                .as_array()
                .map(|ids| {
                    ids.iter()
                        .filter_map(|id| id.as_str()?.strip_prefix("U_").map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            if let Some(pull_request) = state.pull_request_by_id(&id) {
                for login in logins {
                    if !pull_request.review_requests.contains(&login) {
                        pull_request.review_requests.push(login);
                    }
                }
            }
            Ok(object(name, json!({ "clientMutationId": null })))
        }
        "addAssigneesToAssignable" | "removeAssigneesFromAssignable" => {
            let id = variables["id"].as_str().unwrap_or_default().to_string();
            let logins: Vec<String> = variables["assigneeIds"]
                .as_array()
                .map(|ids| {
                    ids.iter()
                        .filter_map(|id| id.as_str()?.strip_prefix("U_").map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            if let Some(pull_request) = state.pull_request_by_id(&id) {
                if name == "addAssigneesToAssignable" {
                    pull_request.assignees.extend(logins);
                } else {
                    pull_request
                        .assignees
                        .retain(|login| !logins.contains(login));
                }
            }
            Ok(object(name, json!({ "clientMutationId": null })))
        }
        "addLabelsToLabelable" | "removeLabelsFromLabelable" => {
            let id = variables["id"].as_str().unwrap_or_default().to_string();
            let labels: Vec<String> = variables["labelIds"]
                .as_array()
                .map(|ids| {
                    ids.iter()
                        .filter_map(|id| id.as_str()?.strip_prefix("LA_").map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let colors: HashMap<String, String> = state
                .repositories
                .iter()
                .flat_map(|repository| repository.labels.clone())
                .collect();
            if let Some(pull_request) = state.pull_request_by_id(&id) {
                if name == "addLabelsToLabelable" {
                    for label in labels {
                        let color = colors
                            .get(&label)
                            .cloned()
                            .unwrap_or_else(|| "ededed".into());
                        pull_request.labels.push((label, color));
                    }
                } else {
                    pull_request
                        .labels
                        .retain(|(label, _)| !labels.contains(label));
                }
            }
            Ok(object(name, json!({ "clientMutationId": null })))
        }
        "addReaction" | "removeReaction" => {
            let id = variables["id"].as_str().unwrap_or_default().to_string();
            let content = variables["content"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let add = name == "addReaction";
            let update = |reactions: &mut Vec<FakeReaction>| match reactions
                .iter_mut()
                .find(|reaction| reaction.content == content)
            {
                Some(reaction) => {
                    reaction.users.retain(|user| user != &viewer);
                    if add {
                        reaction.users.push(viewer.clone());
                    }
                }
                None if add => reactions.push(FakeReaction {
                    content: content.clone(),
                    users: vec![viewer.clone()],
                }),
                None => {}
            };
            for pull_request in &mut state.pull_requests {
                if let Some(comment) = pull_request
                    .comments
                    .iter_mut()
                    .find(|comment| comment.id == id)
                {
                    update(&mut comment.reactions);
                }
                for thread in &mut pull_request.threads {
                    if let Some(comment) =
                        thread.comments.iter_mut().find(|comment| comment.id == id)
                    {
                        update(&mut comment.reactions);
                    }
                }
            }
            Ok(object(name, json!({ "clientMutationId": null })))
        }
        "markFileAsViewed" | "unmarkFileAsViewed" => {
            let id = variables["id"].as_str().unwrap_or_default().to_string();
            let path = variables["path"].as_str().unwrap_or_default().to_string();
            if let Some(pull_request) = state.pull_request_by_id(&id) {
                if !pull_request.files.iter().any(|file| file.path == path) {
                    anyhow::bail!("Could not resolve file {path}");
                }
                if name == "markFileAsViewed" {
                    pull_request.viewed_files.insert(path);
                } else {
                    pull_request.viewed_files.remove(&path);
                }
            }
            Ok(object(name, json!({ "clientMutationId": null })))
        }
        "createPullRequest" => {
            let repository_id = string("repositoryId");
            let repository = state
                .repositories
                .iter()
                .find(|repository| repository.id == repository_id)
                .cloned()
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "Could not resolve to a node with the global id of '{repository_id}'"
                    )
                })?;
            let number = state
                .pull_requests
                .iter()
                .map(|pull_request| pull_request.number)
                .max()
                .unwrap_or(0)
                + 1;
            let mut pull_request = FakePullRequest::new(
                &repository.owner,
                &repository.name,
                number,
                &string("title"),
                &viewer,
            );
            pull_request.body = string("body");
            pull_request.is_draft = input["draft"].as_bool().unwrap_or(false);
            pull_request.head_ref_name = string("headRefName");
            pull_request.base_ref_name = string("baseRefName");
            state.pull_requests.push(pull_request);
            Ok(json!({ "createPullRequest": { "pullRequest": {
                "number": number,
                "url": format!("https://github.com/{}/{}/pull/{number}", repository.owner, repository.name),
            }}}))
        }
        _ => Ok(object(name, json!({ "clientMutationId": null }))),
    }
}

pub const CLIENT_BASE: &str = "use std::time::Duration;

pub struct Client {
    timeout: Duration,
}

impl Client {
    pub fn new() -> Self {
        Self {
            timeout: Duration::from_secs(30),
        }
    }

    pub fn send(&self, request: &str) -> Result<String, String> {
        self.transport(request)
    }
}
";

pub const CLIENT_HEAD: &str = "use std::time::Duration;

use crate::retry::RetryPolicy;

pub struct Client {
    timeout: Duration,
    retry: RetryPolicy,
}

impl Client {
    pub fn new() -> Self {
        Self {
            timeout: Duration::from_secs(10),
            retry: RetryPolicy::default(),
        }
    }

    pub fn send(&self, request: &str) -> Result<String, String> {
        self.retry.run(|| self.transport(request))
    }
}
";

pub const RETRY_HEAD: &str = "#[derive(Default)]
pub struct RetryPolicy {
    pub attempts: u32,
}

impl RetryPolicy {
    pub fn run<T, E>(&self, mut operation: impl FnMut() -> Result<T, E>) -> Result<T, E> {
        let mut result = operation();
        for _ in 1..self.attempts.max(1) {
            if result.is_ok() {
                break;
            }
            result = operation();
        }
        result
    }
}
";

pub fn review_comment(id: &str, author: &str, body: &str, review_id: &str) -> FakeReviewComment {
    FakeReviewComment {
        id: id.into(),
        author: author.into(),
        body: body.into(),
        review_id: review_id.into(),
        created_at: "2026-11-29T10:00:00Z".into(),
        reactions: Vec::new(),
    }
}

/// A repository with a busy pull request, used by tests and visual tests.
pub fn sample_github() -> FakeGithub {
    let github = FakeGithub::new("reviewer");
    github.add_repository(FakeRepository::new("zed-industries", "zed"));

    let mut pull_request = FakePullRequest::new(
        "zed-industries",
        "zed",
        42,
        "Add retry logic to the HTTP client",
        "octocat",
    );
    pull_request.body = "This adds a **retry policy** to `Client::send`.\n\n- Lowers the timeout\n- Retries failed requests".into();
    pull_request.labels = vec![("enhancement".into(), "a2eeef".into())];
    pull_request.review_requests = vec!["reviewer".into()];
    pull_request.assignees = vec!["octocat".into()];
    pull_request.checks = vec![
        FakeCheck {
            name: "test".into(),
            status: "COMPLETED".into(),
            conclusion: Some("SUCCESS".into()),
        },
        FakeCheck {
            name: "clippy".into(),
            status: "IN_PROGRESS".into(),
            conclusion: None,
        },
    ];
    pull_request.files = vec![
        FakeFile {
            path: "src/client.rs".into(),
            previous_path: None,
            base: Some(CLIENT_BASE.into()),
            head: Some(CLIENT_HEAD.into()),
        },
        FakeFile {
            path: "src/retry.rs".into(),
            previous_path: None,
            base: None,
            head: Some(RETRY_HEAD.into()),
        },
        FakeFile {
            path: "docs/legacy.md".into(),
            previous_path: None,
            base: Some("# Legacy\n\nThis document is obsolete.\n".into()),
            head: None,
        },
    ];
    pull_request.comments = vec![FakeComment {
        id: "IC_1".into(),
        author: "alice".into(),
        body: "Thanks for working on this! :tada:".into(),
        created_at: "2026-11-29T09:00:00Z".into(),
        edited: false,
        reactions: vec![FakeReaction {
            content: "HEART".into(),
            users: vec!["octocat".into()],
        }],
    }];
    pull_request.reviews = vec![
        FakeReview {
            id: "PRR_alice".into(),
            author: "alice".into(),
            state: "COMMENTED".into(),
            body: "A few questions".into(),
            created_at: "2026-11-29T10:00:00Z".into(),
        },
        FakeReview {
            id: "PRR_octocat".into(),
            author: "octocat".into(),
            state: "COMMENTED".into(),
            body: String::new(),
            created_at: "2026-11-29T11:00:00Z".into(),
        },
    ];
    pull_request.threads = vec![
        FakeThread {
            id: "PRRT_timeout".into(),
            path: "src/client.rs".into(),
            line: Some(13),
            start_line: None,
            side: "RIGHT".into(),
            is_resolved: false,
            is_outdated: false,
            comments: vec![
                review_comment(
                    "PRRC_1",
                    "alice",
                    "Why lower the timeout to 10 seconds?",
                    "PRR_alice",
                ),
                review_comment(
                    "PRRC_2",
                    "octocat",
                    "Retries make up for it.",
                    "PRR_octocat",
                ),
            ],
        },
        FakeThread {
            id: "PRRT_resolved".into(),
            path: "src/client.rs".into(),
            line: Some(19),
            start_line: None,
            side: "RIGHT".into(),
            is_resolved: true,
            is_outdated: false,
            comments: vec![review_comment("PRRC_3", "alice", "Nice!", "PRR_alice")],
        },
        FakeThread {
            id: "PRRT_left".into(),
            path: "src/client.rs".into(),
            line: Some(10),
            start_line: None,
            side: "LEFT".into(),
            is_resolved: false,
            is_outdated: false,
            comments: vec![review_comment(
                "PRRC_4",
                "alice",
                "The old timeout was documented somewhere.",
                "PRR_alice",
            )],
        },
    ];
    pull_request.head_ref_name = "retry-logic".into();
    github.add_pull_request(pull_request);

    let mut own = FakePullRequest::new(
        "zed-industries",
        "zed",
        43,
        "Fix typo in README",
        "reviewer",
    );
    own.head_owner = "zed-industries".into();
    own.files = vec![FakeFile {
        path: "README.md".into(),
        previous_path: None,
        base: Some("# Zed\n\nA fast editr.\n".into()),
        head: Some("# Zed\n\nA fast editor.\n".into()),
    }];
    github.add_pull_request(own);
    github
}
