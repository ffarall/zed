pub mod api;
pub mod auth;
mod checkout;
pub mod pull_request;
pub mod store;

use std::sync::Arc;

use credentials_provider::CredentialsProvider;
use gpui::App;
use http_client::HttpClient;

use crate::auth::GithubAuth;

pub fn init(cx: &mut App) {
    let http = cx.http_client();
    let credentials = zed_credentials_provider::global(cx);
    init_with(http, credentials, cx);
}

pub fn init_with(
    http: Arc<dyn HttpClient>,
    credentials: Arc<dyn CredentialsProvider>,
    cx: &mut App,
) {
    GithubAuth::init(http, credentials, cx);
}
