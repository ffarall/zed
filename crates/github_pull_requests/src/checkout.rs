use std::path::PathBuf;

use anyhow::{Context as _, Result, bail};
use collections::HashMap;

use crate::{
    api::{GithubHost, HeadRepository},
    store::parse_github_remote_url,
};

pub struct CheckoutRequest {
    pub work_directory: PathBuf,
    pub number: u64,
    /// The local remote that points at the pull request's base repository.
    pub base_remote: Option<String>,
    pub head_ref_name: String,
    pub head_repository: Option<HeadRepository>,
    pub host: GithubHost,
}

struct Git {
    work_directory: PathBuf,
}

impl Git {
    async fn run(&self, args: &[&str]) -> Result<String> {
        let output = util::command::new_command("git")
            .current_dir(&self.work_directory)
            .env("GIT_TERMINAL_PROMPT", "0")
            .args(args)
            .output()
            .await
            .with_context(|| format!("failed to run git {}", args.join(" ")))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!("git {} failed: {}", args.join(" "), stderr.trim());
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    async fn ref_exists(&self, reference: &str) -> bool {
        self.run(&["show-ref", "--verify", "--quiet", reference])
            .await
            .is_ok()
    }

    async fn remotes(&self) -> Result<HashMap<String, String>> {
        let output = self.run(&["remote", "-v"]).await?;
        let mut remotes = HashMap::default();
        for line in output.lines() {
            let mut parts = line.split_whitespace();
            if let (Some(name), Some(url)) = (parts.next(), parts.next()) {
                remotes
                    .entry(name.to_string())
                    .or_insert_with(|| url.to_string());
            }
        }
        Ok(remotes)
    }
}

/// Checks out the pull request's head branch, returning the local branch name.
pub async fn checkout(request: CheckoutRequest) -> Result<String> {
    let git = Git {
        work_directory: request.work_directory.clone(),
    };
    let remotes = git.remotes().await?;

    let Some(head_repository) = &request.head_repository else {
        // The head repository was deleted, so the commits are only reachable
        // through the base repository's pull request ref.
        let base_remote = request
            .base_remote
            .as_deref()
            .context("No remote points at the pull request's repository")?;
        let branch = format!("pr/{}", request.number);
        git.run(&[
            "fetch",
            base_remote,
            &format!(
                "+refs/pull/{}/head:refs/remotes/{base_remote}/{branch}",
                request.number
            ),
        ])
        .await?;
        git.run(&[
            "checkout",
            "-B",
            &branch,
            &format!("{base_remote}/{branch}"),
        ])
        .await?;
        return Ok(branch);
    };

    let head_owner = head_repository.name.owner.to_string();
    let https_url = format!("{}.git", head_repository.url);
    let existing_remote = remotes.iter().find_map(|(name, url)| {
        let same_url = url == head_repository.url.as_ref()
            || url == &https_url
            || url == head_repository.ssh_url.as_ref();
        let same_repository = parse_github_remote_url(url).is_some_and(|(host, repository)| {
            host == request.host
                && repository
                    .owner
                    .eq_ignore_ascii_case(&head_repository.name.owner)
                && repository
                    .name
                    .eq_ignore_ascii_case(&head_repository.name.name)
        });
        (same_url || same_repository).then(|| name.clone())
    });
    let remote = match existing_remote {
        Some(remote) => remote,
        None => {
            let uses_ssh = remotes
                .values()
                .any(|url| url.starts_with("git@") || url.starts_with("ssh://"));
            let url = if uses_ssh {
                head_repository.ssh_url.to_string()
            } else {
                https_url.clone()
            };
            let mut name = head_owner.clone();
            let mut suffix = 1;
            while remotes.contains_key(&name) {
                suffix += 1;
                name = format!("{head_owner}-{suffix}");
            }
            git.run(&["remote", "add", &name, &url]).await?;
            name
        }
    };

    let head_ref = &request.head_ref_name;
    let remote_ref = format!("{remote}/{head_ref}");
    git.run(&[
        "fetch",
        &remote,
        &format!("+refs/heads/{head_ref}:refs/remotes/{remote_ref}"),
    ])
    .await?;

    let tracking_branches = git
        .run(&[
            "for-each-ref",
            "--format=%(refname:short)%09%(upstream:short)",
            "refs/heads",
        ])
        .await?;
    let existing_branch = tracking_branches.lines().find_map(|line| {
        let (branch, upstream) = line.split_once('\t')?;
        (upstream == remote_ref).then(|| branch.to_string())
    });

    if let Some(branch) = existing_branch {
        git.run(&["checkout", &branch]).await?;
        // Bring the branch up to date when that doesn't lose local commits.
        if let Err(error) = git.run(&["merge", "--ff-only", &remote_ref]).await {
            log::warn!("could not fast-forward {branch} to {remote_ref}: {error:#}");
        }
        return Ok(branch);
    }

    let mut branch = head_ref.clone();
    if git.ref_exists(&format!("refs/heads/{branch}")).await {
        branch = format!("pr/{head_owner}/{head_ref}");
        let mut suffix = 1;
        while git.ref_exists(&format!("refs/heads/{branch}")).await {
            suffix += 1;
            branch = format!("pr/{head_owner}/{head_ref}-{suffix}");
        }
    }
    git.run(&["checkout", "-b", &branch, "--track", &remote_ref])
        .await?;
    Ok(branch)
}
