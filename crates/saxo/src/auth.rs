//! Saxo Bank OAuth2 token management with lazy refresh.
//!
//! Manages access tokens for the Saxo Bank OpenAPI. Tokens are refreshed
//! lazily (before each request when near expiry) rather than via a background task.

use std::time::Duration;

use super::error::SaxoError;
use super::types::{SaxoTokenErrorResponse, SaxoTokenResponse};
use crate::credentials::SaxoCredentials;
use secrecy::{ExposeSecret, SecretBox};
use tektii_gateway_core::models::TradingPlatform;
use tokio::sync::Mutex;
use tokio::time::Instant;
use tracing::{debug, warn};

const SAXO_SIM_TOKEN_URL: &str = "https://sim.logonvalidation.net";
const SAXO_LIVE_TOKEN_URL: &str = "https://live.logonvalidation.net";

/// Buffer before expiry to trigger refresh.
pub(crate) const EXPIRY_BUFFER: Duration = Duration::from_secs(60);

/// Internal token state.
struct TokenState {
    access_token: SecretBox<String>,
    refresh_token: Option<SecretBox<String>>,
    /// `None` with no refresh token: the token is used until Saxo refuses it.
    expires_at: Option<Instant>,
}

/// Saxo Bank OAuth2 auth manager.
///
/// Holds token state behind a `Mutex` and refreshes lazily when the token
/// is within 60 seconds of expiry.
pub struct SaxoAuth {
    token_url: String,
    client_id: String,
    client_secret: SecretBox<String>,
    http_client: reqwest::Client,
    state: Mutex<TokenState>,
}

impl SaxoAuth {
    /// Create a new auth manager from pre-seeded credentials.
    ///
    /// The credentials must include an `access_token`. If no access token is provided,
    /// returns `SaxoError::Config`.
    ///
    /// # Errors
    ///
    /// Returns `SaxoError::Config` if no access token is available in credentials.
    pub fn new(
        credentials: &SaxoCredentials,
        platform: TradingPlatform,
    ) -> Result<Self, SaxoError> {
        let access_token_str = credentials.access_token_str().ok_or_else(|| {
            SaxoError::Config("No access_token provided in credentials".to_string())
        })?;
        let access_token = SecretBox::new(Box::new(access_token_str.to_string()));

        let token_url = credentials
            .auth_url
            .clone()
            .unwrap_or_else(|| match platform {
                TradingPlatform::SaxoLive => SAXO_LIVE_TOKEN_URL.to_string(),
                _ => SAXO_SIM_TOKEN_URL.to_string(),
            });

        let refresh_token = credentials
            .refresh_token_str()
            .filter(|s| !s.is_empty())
            .map(|s| SecretBox::new(Box::new(s.to_string())));

        // The real expiry is not known. Assume 20 minutes, Saxo's usual, if the token can
        // be renewed. A developer portal token cannot, and lasts 24 hours.
        let expires_at = refresh_token
            .is_some()
            .then(|| Instant::now() + Duration::from_secs(1200));

        Ok(Self {
            token_url,
            client_id: credentials.client_id.clone(),
            client_secret: SecretBox::new(Box::new(credentials.client_secret_str().to_string())),
            http_client: reqwest::Client::new(),
            state: Mutex::new(TokenState {
                access_token,
                refresh_token,
                expires_at,
            }),
        })
    }

    /// Get an access token, refreshing if near expiry. With no refresh token, this is
    /// always the token given at startup.
    ///
    /// # Errors
    ///
    /// Returns `SaxoError::TokenRefreshFailed` if the refresh request fails.
    pub async fn access_token(&self) -> Result<String, SaxoError> {
        let (token, _) = self.token_lasting(EXPIRY_BUFFER).await?;
        Ok(token)
    }

    /// As [`Self::access_token`], refreshing a token that expires within `lasting`.
    /// Also returns when the token expires, if that is known.
    pub(crate) async fn token_lasting(
        &self,
        lasting: Duration,
    ) -> Result<(String, Option<Instant>), SaxoError> {
        let mut state = self.state.lock().await;

        if state
            .expires_at
            .is_none_or(|expires_at| expires_at > Instant::now() + lasting)
        {
            return Ok((state.access_token.expose_secret().clone(), state.expires_at));
        }

        debug!("Saxo access token near expiry, attempting refresh");

        let refresh_token = state
            .refresh_token
            .as_ref()
            .ok_or(SaxoError::TokenExpired)?
            .expose_secret()
            .clone();

        let new_state = self.exchange_refresh_token(&refresh_token).await?;
        state.access_token = SecretBox::new(Box::new(new_state.access_token.clone()));
        state.refresh_token = new_state
            .refresh_token
            .map(|t| SecretBox::new(Box::new(t)))
            .or_else(|| Some(SecretBox::new(Box::new(refresh_token))));
        state.expires_at = Some(Instant::now() + Duration::from_secs(new_state.expires_in));

        Ok((state.access_token.expose_secret().clone(), state.expires_at))
    }

    /// Force a token refresh (called on 401 responses).
    ///
    /// # Errors
    ///
    /// Returns `SaxoError::TokenExpired` if no refresh token is available.
    /// Returns `SaxoError::TokenRefreshFailed` if the refresh request fails.
    pub async fn force_refresh(&self) -> Result<String, SaxoError> {
        let mut state = self.state.lock().await;

        let refresh_token = state
            .refresh_token
            .as_ref()
            .ok_or(SaxoError::TokenExpired)?
            .expose_secret()
            .clone();

        let new_state = self.exchange_refresh_token(&refresh_token).await?;
        state.access_token = SecretBox::new(Box::new(new_state.access_token.clone()));
        state.refresh_token = new_state
            .refresh_token
            .map(|t| SecretBox::new(Box::new(t)))
            .or_else(|| Some(SecretBox::new(Box::new(refresh_token))));
        state.expires_at = Some(Instant::now() + Duration::from_secs(new_state.expires_in));

        Ok(state.access_token.expose_secret().clone())
    }

    #[cfg(test)]
    pub(crate) async fn expire_in(&self, left: Duration) {
        self.state.lock().await.expires_at = Some(Instant::now() + left);
    }

    /// Exchange a refresh token for a new access token.
    async fn exchange_refresh_token(
        &self,
        refresh_token: &str,
    ) -> Result<SaxoTokenResponse, SaxoError> {
        let url = format!("{}/connect/token", self.token_url);

        let response = self
            .http_client
            .post(&url)
            .form(&[
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_token),
                ("client_id", &self.client_id),
                ("client_secret", self.client_secret.expose_secret()),
            ])
            .send()
            .await
            .map_err(SaxoError::Http)?;

        if response.status().is_success() {
            let token_response: SaxoTokenResponse =
                response.json().await.map_err(SaxoError::Http)?;
            debug!(
                expires_in = token_response.expires_in,
                has_refresh = token_response.refresh_token.is_some(),
                "Saxo token refreshed"
            );
            Ok(token_response)
        } else {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            let error_msg = serde_json::from_str::<SaxoTokenErrorResponse>(&body).map_or_else(
                |_| format!("HTTP {status}: {body}"),
                |e| format!("{}: {}", e.error, e.error_description.unwrap_or_default()),
            );

            warn!(status = %status, error = %error_msg, "Saxo token refresh failed");
            Err(SaxoError::TokenRefreshFailed { message: error_msg })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use secrecy::SecretBox;
    use wiremock::matchers::{body_string_contains, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn test_credentials(mock_url: &str) -> SaxoCredentials {
        SaxoCredentials {
            client_id: "test-client-id".to_string(),
            client_secret: SecretBox::new(Box::new("test-client-secret".to_string())),
            account_key: "test-account-key".to_string(),
            access_token: Some(SecretBox::new(Box::new("initial-token".to_string()))),
            refresh_token: Some(SecretBox::new(Box::new(
                "initial-refresh-token".to_string(),
            ))),
            rest_url: None,
            auth_url: Some(mock_url.to_string()),
            ws_url: None,
            precheck_orders: None,
        }
    }

    #[tokio::test]
    async fn new_with_preseeded_token() {
        let auth = SaxoAuth::new(
            &test_credentials("http://localhost:9999"),
            TradingPlatform::SaxoSim,
        )
        .unwrap();
        let token = auth.access_token().await.unwrap();
        assert_eq!(token, "initial-token");
    }

    #[tokio::test]
    async fn new_without_access_token_returns_config_error() {
        let mut creds = test_credentials("http://localhost:9999");
        creds.access_token = None;
        let result = SaxoAuth::new(&creds, TradingPlatform::SaxoSim);
        assert!(matches!(result, Err(SaxoError::Config(_))));
    }

    #[tokio::test]
    async fn force_refresh_exchanges_token() {
        let mock_server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/connect/token"))
            .and(body_string_contains("grant_type=refresh_token"))
            .and(body_string_contains("client_id=test-client-id"))
            .and(body_string_contains("client_secret=test-client-secret"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "new-access-token",
                "token_type": "Bearer",
                "expires_in": 1200,
                "refresh_token": "new-refresh-token"
            })))
            .expect(1)
            .mount(&mock_server)
            .await;

        let auth = SaxoAuth::new(
            &test_credentials(&mock_server.uri()),
            TradingPlatform::SaxoSim,
        )
        .unwrap();

        let new_token = auth.force_refresh().await.unwrap();
        assert_eq!(new_token, "new-access-token");

        let token = auth.access_token().await.unwrap();
        assert_eq!(token, "new-access-token");
    }

    #[tokio::test]
    async fn force_refresh_returns_error_on_invalid_grant() {
        let mock_server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/connect/token"))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "error": "invalid_grant",
                "error_description": "The refresh token has expired"
            })))
            .expect(1)
            .mount(&mock_server)
            .await;

        let auth = SaxoAuth::new(
            &test_credentials(&mock_server.uri()),
            TradingPlatform::SaxoSim,
        )
        .unwrap();

        let result = auth.force_refresh().await;
        assert!(matches!(result, Err(SaxoError::TokenRefreshFailed { .. })));
    }

    /// The token may be good for 24 hours, and only Saxo knows when it expires.
    #[tokio::test(start_paused = true)]
    async fn without_a_refresh_token_the_access_token_is_used_until_saxo_refuses_it() {
        let mut creds = test_credentials("http://localhost:9999");
        creds.refresh_token = None;
        let auth = SaxoAuth::new(&creds, TradingPlatform::SaxoSim).unwrap();

        tokio::time::advance(Duration::from_secs(24 * 60 * 60)).await;
        assert_eq!(auth.access_token().await.unwrap(), "initial-token");

        // What a 401 leads to.
        let refused = auth.force_refresh().await;
        assert!(matches!(refused, Err(SaxoError::TokenExpired)));
    }

    /// `SAXO_REFRESH_TOKEN=` with nothing after it.
    #[tokio::test(start_paused = true)]
    async fn an_empty_refresh_token_counts_as_none() {
        let mut creds = test_credentials("http://localhost:9999");
        creds.refresh_token = Some(SecretBox::new(Box::new(String::new())));
        let auth = SaxoAuth::new(&creds, TradingPlatform::SaxoSim).unwrap();

        tokio::time::advance(Duration::from_secs(24 * 60 * 60)).await;
        assert_eq!(auth.access_token().await.unwrap(), "initial-token");
    }
}
