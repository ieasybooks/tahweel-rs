use std::{
    fmt, fs,
    path::Path,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde::{Deserialize, Serialize};
use tokio::{sync::Mutex, time::Instant};

use crate::{DriveAuth, DriveConfig, DriveError, OAuthToken, oauth, request};

/// A parsed service-account JSON key. Clones share the parsed signing key.
#[derive(Clone)]
pub struct ServiceAccountKey {
    client_email: String,
    key: Arc<EncodingKey>,
}

impl fmt::Debug for ServiceAccountKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServiceAccountKey")
            .field("client_email", &self.client_email)
            .field("key", &"[redacted]")
            .finish()
    }
}

impl ServiceAccountKey {
    /// Reads and validates a service-account JSON file. Does not make network requests.
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, DriveError> {
        let bytes = fs::read(path.as_ref()).map_err(|err| {
            DriveError::io(
                format!("could not read key file {}", path.as_ref().display()),
                err,
            )
        })?;
        let json = std::str::from_utf8(&bytes)
            .map_err(|_| DriveError::InvalidKey("expected UTF-8 JSON"))?;
        Self::from_json(json)
    }

    /// Parses and validates service-account JSON text without making network requests.
    /// Requires `type`, `client_email` and `private_key`; other fields are ignored.
    ///
    /// ```no_run
    /// use tahweel_drive::ServiceAccountKey;
    ///
    /// # fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// let json = std::env::var("DRIVE_SERVICE_ACCOUNT")?;
    /// let key = ServiceAccountKey::from_json(&json)?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn from_json(json: &str) -> Result<Self, DriveError> {
        #[derive(Deserialize)]
        struct KeyFile {
            r#type: String,
            client_email: String,
            private_key: String,
        }
        let file: KeyFile = serde_json::from_str(json).map_err(|_| {
            DriveError::InvalidKey("expected type, client_email and private_key fields")
        })?;
        if file.r#type != "service_account" || file.client_email.trim().is_empty() {
            return Err(DriveError::InvalidKey(
                "expected a service account with a client email",
            ));
        }
        let key =
            EncodingKey::from_rsa_pem(file.private_key.as_bytes()).map_err(DriveError::Signing)?;
        Ok(Self {
            client_email: file.client_email,
            key: Arc::new(key),
        })
    }

    /// Account name used in quota diagnostics.
    pub fn client_email(&self) -> &str {
        &self.client_email
    }

    fn assertion(&self, audience: &str) -> Result<String, DriveError> {
        #[derive(Serialize)]
        struct Claims<'a> {
            iss: &'a str,
            scope: &'a str,
            aud: &'a str,
            iat: u64,
            exp: u64,
        }
        let now = unix_time()?;
        jsonwebtoken::encode(
            &Header::new(Algorithm::RS256),
            &Claims {
                iss: &self.client_email,
                scope: "https://www.googleapis.com/auth/drive",
                aud: audience,
                iat: now,
                exp: now + 3600,
            },
            &self.key,
        )
        .map_err(DriveError::Signing)
    }
}

pub(crate) fn unix_time() -> Result<u64, DriveError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .map_err(|_| DriveError::Config("system clock is before the Unix epoch".into()))
}

pub(crate) struct Credential {
    state: Arc<Mutex<TokenState>>,
}

enum Source {
    ServiceAccount(ServiceAccountKey),
    OAuth(OAuthToken),
}

struct TokenState {
    source: Source,
    token: Option<AccessToken>,
    generation: u64,
    rejected: bool,
}

struct AccessToken {
    value: String,
    refresh_at: Instant,
}

pub(crate) struct Token {
    pub(crate) value: String,
    pub(crate) generation: u64,
}

#[derive(Deserialize)]
pub(crate) struct TokenResponse {
    pub(crate) access_token: String,
    pub(crate) expires_in: u64,
    token_type: String,
    pub(crate) refresh_token: Option<String>,
}

impl TokenResponse {
    pub(crate) fn parse(bytes: &[u8], message: &'static str) -> Result<Self, DriveError> {
        let response: Self =
            serde_json::from_slice(bytes).map_err(|_| DriveError::InvalidResponse(message))?;
        if response.access_token.trim().is_empty()
            || !response.token_type.eq_ignore_ascii_case("bearer")
            || response.expires_in == 0
        {
            return Err(DriveError::InvalidResponse(
                "expected a nonempty bearer token and positive expiry",
            ));
        }
        Ok(response)
    }

    fn into_access_token(self) -> Result<AccessToken, DriveError> {
        let margin = 60.min(self.expires_in / 10);
        let refresh_at = Instant::now()
            .checked_add(Duration::from_secs(self.expires_in - margin))
            .ok_or(DriveError::InvalidResponse("token expiry is out of range"))?;
        Ok(AccessToken {
            value: self.access_token,
            refresh_at,
        })
    }
}

impl Credential {
    fn new(source: Source, token: Option<AccessToken>) -> Self {
        Self {
            state: Arc::new(Mutex::new(TokenState {
                source,
                token,
                generation: 0,
                rejected: false,
            })),
        }
    }

    pub(crate) fn for_auth(auth: &DriveAuth) -> Result<Vec<Self>, DriveError> {
        match auth {
            DriveAuth::ServiceAccounts(keys) => Ok(keys
                .iter()
                .cloned()
                .map(|key| Self::new(Source::ServiceAccount(key), None))
                .collect()),
            DriveAuth::OAuth(token) => {
                let remaining = token
                    .expires_at
                    .saturating_sub(unix_time()?)
                    .saturating_sub(60);
                let refresh_at = Instant::now()
                    .checked_add(Duration::from_secs(remaining))
                    .ok_or(DriveError::InvalidTokenFile)?;
                Ok(vec![Self::new(
                    Source::OAuth(token.clone()),
                    Some(AccessToken {
                        value: token.access_token.clone(),
                        refresh_at,
                    }),
                )])
            }
        }
    }

    /// Hold the mutex through refresh so concurrent pages reuse its result. The generation
    /// also coalesces 401s when Google happens to return the same access-token text.
    pub(crate) async fn token(
        &self,
        client: &reqwest::Client,
        config: &DriveConfig,
        rejected_generation: Option<u64>,
        remember_rejection: bool,
    ) -> Result<Token, DriveError> {
        let mut state = self.state.clone().lock_owned().await;
        if state.rejected {
            return Err(DriveError::CredentialsRejected);
        }
        if rejected_generation == Some(state.generation)
            || state
                .token
                .as_ref()
                .is_none_or(|token| token.refresh_at <= Instant::now())
        {
            let result = state.refresh(client, config).await;
            if let Err(error) = &result {
                state.rejected = remember_rejection && error.is_run_level();
            }
            state.token = Some(result?);
            state.generation += 1;
        }
        // A failed write must not discard a rotated token or let the next caller skip its save.
        if matches!(&state.source, Source::OAuth(token) if token.pending_save()) {
            // The blocking write owns the mutex guard. Dropping this caller cannot start a
            // second refresh whose token file might otherwise be overwritten by this write.
            state = tokio::task::spawn_blocking(move || {
                if let Source::OAuth(token) = &mut state.source {
                    token.save_current()?;
                }
                Ok::<_, DriveError>(state)
            })
            .await
            .map_err(|_| DriveError::TokenFileTask)??;
        }
        Ok(Token {
            value: state
                .token
                .as_ref()
                .expect("a cached or refreshed token is available")
                .value
                .clone(),
            generation: state.generation,
        })
    }
}

impl TokenState {
    async fn refresh(
        &mut self,
        client: &reqwest::Client,
        config: &DriveConfig,
    ) -> Result<AccessToken, DriveError> {
        let request = match &self.source {
            Source::ServiceAccount(key) => {
                let assertion = key.assertion(&config.token_url)?;
                client.post(&config.token_url).form(&[
                    ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
                    ("assertion", assertion.as_str()),
                ])
            }
            Source::OAuth(token) => client.post(&config.token_url).form(&[
                ("grant_type", "refresh_token"),
                ("client_id", oauth::CLIENT_ID),
                ("client_secret", oauth::CLIENT_SECRET),
                ("refresh_token", token.refresh_token.as_str()),
            ]),
        };
        let bytes = request::token_request(request, request::Retry::new(config)).await?;
        let response = TokenResponse::parse(&bytes, "invalid token response")?;
        if let Source::OAuth(token) = &mut self.source {
            *token = token.refreshed(&response)?;
        }
        response.into_access_token()
    }
}
