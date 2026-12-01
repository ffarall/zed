use std::sync::Arc;

use anyhow::{Context as _, Result};
use collections::HashMap;
use credentials_provider::CredentialsProvider;
use gpui::{
    App, AppContext as _, AsyncApp, Context, Entity, EventEmitter, Global, SharedString, Task,
};
use http_client::HttpClient;
use util::ResultExt as _;

use crate::api::{GithubClient, GithubHost, Viewer};

const KEYCHAIN_USERNAME: &str = "token";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenSource {
    Keychain,
    Environment(&'static str),
    GithubCli,
}

impl TokenSource {
    pub fn description(&self) -> SharedString {
        match self {
            TokenSource::Keychain => "a personal access token saved in the system keychain".into(),
            TokenSource::Environment(variable) => {
                format!("the {variable} environment variable").into()
            }
            TokenSource::GithubCli => "the GitHub CLI (gh auth token)".into(),
        }
    }
}

#[derive(Clone)]
pub enum AuthState {
    Loading,
    SignedOut { error: Option<SharedString> },
    SignedIn(Session),
}

#[derive(Clone)]
pub struct Session {
    pub client: GithubClient,
    pub viewer: Viewer,
    pub source: TokenSource,
}

#[derive(Clone, Debug)]
pub enum AuthEvent {
    Changed(GithubHost),
}

/// Tracks GitHub sessions for every host, shared by all windows.
pub struct GithubAuth {
    http: Arc<dyn HttpClient>,
    credentials: Arc<dyn CredentialsProvider>,
    states: HashMap<GithubHost, AuthState>,
    tasks: HashMap<GithubHost, Task<()>>,
}

struct GlobalGithubAuth(Entity<GithubAuth>);

impl Global for GlobalGithubAuth {}

impl EventEmitter<AuthEvent> for GithubAuth {}

impl GithubAuth {
    pub fn init(
        http: Arc<dyn HttpClient>,
        credentials: Arc<dyn CredentialsProvider>,
        cx: &mut App,
    ) -> Entity<Self> {
        let auth = cx.new(|_| Self {
            http,
            credentials,
            states: HashMap::default(),
            tasks: HashMap::default(),
        });
        cx.set_global(GlobalGithubAuth(auth.clone()));
        auth
    }

    pub fn global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<GlobalGithubAuth>()
            .map(|global| global.0.clone())
    }

    pub fn state(&self, host: &GithubHost) -> Option<&AuthState> {
        self.states.get(host)
    }

    pub fn session(&self, host: &GithubHost) -> Option<&Session> {
        match self.states.get(host) {
            Some(AuthState::SignedIn(session)) => Some(session),
            _ => None,
        }
    }

    /// Resolves credentials for the host unless they were already resolved.
    pub fn ensure_session(&mut self, host: &GithubHost, cx: &mut Context<Self>) {
        if self.states.contains_key(host) {
            return;
        }
        self.authenticate(host.clone(), cx);
    }

    pub fn authenticate(&mut self, host: GithubHost, cx: &mut Context<Self>) {
        self.states.insert(host.clone(), AuthState::Loading);
        cx.emit(AuthEvent::Changed(host.clone()));
        cx.notify();

        let http = self.http.clone();
        let credentials = self.credentials.clone();
        let task = cx.spawn({
            let host = host.clone();
            async move |this, cx| {
                let state = match resolve_token(&host, credentials.as_ref(), cx).await {
                    Some((token, source)) => {
                        let client = GithubClient::new(http, host.clone(), token);
                        match client.viewer().await {
                            Ok(viewer) => AuthState::SignedIn(Session {
                                client,
                                viewer,
                                source,
                            }),
                            Err(error) => AuthState::SignedOut {
                                error: Some(
                                    format!(
                                        "Could not sign in with {}: {error:#}",
                                        source.description()
                                    )
                                    .into(),
                                ),
                            },
                        }
                    }
                    None => AuthState::SignedOut { error: None },
                };
                this.update(cx, |this, cx| {
                    this.states.insert(host.clone(), state);
                    this.tasks.remove(&host);
                    cx.emit(AuthEvent::Changed(host));
                    cx.notify();
                })
                .log_err();
            }
        });
        self.tasks.insert(host, task);
    }

    /// Validates the token and, if it works, stores it in the keychain.
    pub fn sign_in_with_token(
        &mut self,
        host: GithubHost,
        token: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let http = self.http.clone();
        let credentials = self.credentials.clone();
        cx.spawn(async move |this, cx| {
            let token = token.trim().to_string();
            anyhow::ensure!(!token.is_empty(), "Enter a token to sign in");
            let client = GithubClient::new(http, host.clone(), token.clone());
            let viewer = client
                .viewer()
                .await
                .context("GitHub did not accept the token")?;
            credentials
                .write_credentials(
                    &credentials_url(&host),
                    KEYCHAIN_USERNAME,
                    token.as_bytes(),
                    cx,
                )
                .await
                .context("failed to save the token to the keychain")?;
            this.update(cx, |this, cx| {
                this.states.insert(
                    host.clone(),
                    AuthState::SignedIn(Session {
                        client,
                        viewer,
                        source: TokenSource::Keychain,
                    }),
                );
                cx.emit(AuthEvent::Changed(host));
                cx.notify();
            })
        })
    }

    pub fn sign_out(&mut self, host: GithubHost, cx: &mut Context<Self>) -> Task<Result<()>> {
        let credentials = self.credentials.clone();
        cx.spawn(async move |this, cx| {
            credentials
                .delete_credentials(&credentials_url(&host), cx)
                .await
                .log_err();
            this.update(cx, |this, cx| {
                this.authenticate(host, cx);
            })
        })
    }
}

fn credentials_url(host: &GithubHost) -> String {
    format!("https://{}/zed-github-pull-requests", host.hostname)
}

async fn resolve_token(
    host: &GithubHost,
    credentials: &dyn CredentialsProvider,
    cx: &AsyncApp,
) -> Option<(String, TokenSource)> {
    if let Some((_, token)) = credentials
        .read_credentials(&credentials_url(host), cx)
        .await
        .log_err()
        .flatten()
        && let Ok(token) = String::from_utf8(token)
        && !token.trim().is_empty()
    {
        return Some((token.trim().to_string(), TokenSource::Keychain));
    }

    let variables: &[&'static str] = if host.is_github_com() {
        &["GITHUB_TOKEN", "GH_TOKEN"]
    } else {
        &["GH_ENTERPRISE_TOKEN", "GITHUB_ENTERPRISE_TOKEN"]
    };
    for variable in variables {
        if let Ok(token) = std::env::var(variable)
            && !token.trim().is_empty()
        {
            return Some((token.trim().to_string(), TokenSource::Environment(variable)));
        }
    }

    github_cli_token(host)
        .await
        .map(|token| (token, TokenSource::GithubCli))
}

async fn github_cli_token(host: &GithubHost) -> Option<String> {
    let mut candidates = vec![std::path::PathBuf::from("gh")];
    if cfg!(target_os = "macos") {
        candidates.push("/opt/homebrew/bin/gh".into());
        candidates.push("/usr/local/bin/gh".into());
    } else if cfg!(target_os = "linux") {
        candidates.push("/usr/bin/gh".into());
        candidates.push("/usr/local/bin/gh".into());
        candidates.push("/home/linuxbrew/.linuxbrew/bin/gh".into());
    }
    for candidate in candidates {
        let Ok(output) = util::command::new_command(&candidate)
            .args(["auth", "token", "--hostname", host.hostname.as_ref()])
            .output()
            .await
        else {
            continue;
        };
        if output.status.success() {
            let token = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !token.is_empty() {
                return Some(token);
            }
        }
        return None;
    }
    None
}
