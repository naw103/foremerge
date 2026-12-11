//! Secret-storage and wire primitives for the Foremerge Cloud connector.
//!
//! This module deliberately keeps bearer and refresh material out of the
//! repository configuration and SQLite. Production callers use the operating
//! system credential store; tests can provide an in-memory implementation of
//! the same narrow interface.

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Duration as ChronoDuration, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};

pub const KEYRING_SERVICE: &str = "com.foremerge.cloud";
pub const KEYRING_REF_PREFIX: &str = "keyring:";
pub const ACCESS_REFRESH_SKEW_SECONDS: i64 = 60;
const MAX_ACCESS_TOKEN_LIFETIME_SECONDS: u64 = 300;
const MAX_REFRESH_TOKEN_LIFETIME_SECONDS: u64 = 366 * 24 * 60 * 60;
const MAX_ISSUED_AT_FUTURE_SKEW_SECONDS: i64 = 300;

/// A secret-store seam. Values passed through this interface are secret and
/// implementations must never include them in errors, logs, or debug output.
pub trait CloudSecretStore: Send + Sync {
    fn get(&self, locator: &str) -> Result<Option<String>>;
    fn put(&self, locator: &str, secret: &str) -> Result<()>;
    fn delete(&self, locator: &str) -> Result<bool>;
}

/// Production OS credential-store implementation.
#[derive(Debug, Clone, Copy, Default)]
pub struct OsKeyringSecretStore;

impl OsKeyringSecretStore {
    fn entry(locator: &str) -> Result<keyring::Entry> {
        keyring::Entry::new(KEYRING_SERVICE, locator).map_err(|_| {
            anyhow::anyhow!(
                "CLOUD_KEYRING_UNAVAILABLE: the operating-system credential store could not be opened"
            )
        })
    }
}

impl CloudSecretStore for OsKeyringSecretStore {
    fn get(&self, locator: &str) -> Result<Option<String>> {
        match Self::entry(locator)?.get_password() {
            Ok(value) => Ok(Some(value)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(_) => bail!(
                "CLOUD_KEYRING_UNAVAILABLE: the operating-system credential store could not read the connector credential"
            ),
        }
    }

    fn put(&self, locator: &str, secret: &str) -> Result<()> {
        Self::entry(locator)?.set_password(secret).map_err(|_| {
            anyhow::anyhow!(
                "CLOUD_KEYRING_UNAVAILABLE: the operating-system credential store could not persist the connector credential"
            )
        })
    }

    fn delete(&self, locator: &str) -> Result<bool> {
        match Self::entry(locator)?.delete_credential() {
            Ok(()) => Ok(true),
            Err(keyring::Error::NoEntry) => Ok(false),
            Err(_) => bail!(
                "CLOUD_KEYRING_UNAVAILABLE: the operating-system credential store could not remove the connector credential"
            ),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum StoredCredential {
    Active(ActiveCredential),
    RefreshInFlight(RefreshInFlightCredential),
    PendingRevocation(PendingRevocationCredential),
    DeviceAuthorizationPending(DeviceAuthorizationPendingCredential),
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ActiveCredential {
    pub access_token: String,
    pub refresh_token: String,
    pub access_expires_at: String,
    pub refresh_expires_at: String,
    pub scope: String,
    pub base_url: String,
    pub connector_id: String,
    pub tenant_id: String,
    pub project_id: String,
    pub origin_id: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RefreshInFlightCredential {
    pub refresh_token: String,
    pub refresh_expires_at: String,
    pub scope: String,
    pub rotation_id: String,
    pub connector_id: String,
    pub base_url: String,
    pub tenant_id: String,
    pub project_id: String,
    pub origin_id: String,
    pub started_at: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PendingRevocationCredential {
    pub refresh_token: String,
    pub base_url: String,
    pub created_at: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DeviceAuthorizationPendingCredential {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub verification_uri_complete: String,
    pub interval: u64,
    pub expires_at: String,
    pub scope: String,
    pub base_url: String,
}

impl ActiveCredential {
    pub fn validate(&self) -> Result<()> {
        for (label, value) in [
            ("access token", self.access_token.as_str()),
            ("refresh token", self.refresh_token.as_str()),
            ("scope", self.scope.as_str()),
            ("service origin", self.base_url.as_str()),
            ("connector id", self.connector_id.as_str()),
            ("tenant id", self.tenant_id.as_str()),
            ("project id", self.project_id.as_str()),
            ("origin id", self.origin_id.as_str()),
        ] {
            if value.trim().is_empty() {
                bail!("CLOUD_CREDENTIAL_CORRUPT: stored {label} is empty");
            }
        }
        if !valid_refresh_token(&self.refresh_token) {
            bail!("CLOUD_CREDENTIAL_CORRUPT: stored refresh token has an invalid shape");
        }
        validate_scope(&self.scope)?;
        parse_timestamp(&self.access_expires_at, "access token expiry")?;
        parse_timestamp(&self.refresh_expires_at, "refresh token expiry")?;
        Ok(())
    }

    pub fn access_needs_refresh(&self, now: DateTime<Utc>) -> Result<bool> {
        Ok(
            parse_timestamp(&self.access_expires_at, "access token expiry")?
                <= now + ChronoDuration::seconds(ACCESS_REFRESH_SKEW_SECONDS),
        )
    }

    pub fn refresh_expired(&self, now: DateTime<Utc>) -> Result<bool> {
        Ok(parse_timestamp(&self.refresh_expires_at, "refresh token expiry")? <= now)
    }

    pub fn marker(&self, started_at: DateTime<Utc>) -> StoredCredential {
        StoredCredential::RefreshInFlight(RefreshInFlightCredential {
            refresh_token: self.refresh_token.clone(),
            refresh_expires_at: self.refresh_expires_at.clone(),
            scope: self.scope.clone(),
            rotation_id: format!("rot_{}", uuid::Uuid::new_v4().simple()),
            connector_id: self.connector_id.clone(),
            base_url: self.base_url.clone(),
            tenant_id: self.tenant_id.clone(),
            project_id: self.project_id.clone(),
            origin_id: self.origin_id.clone(),
            started_at: started_at.to_rfc3339_opts(SecondsFormat::Micros, true),
        })
    }
}

impl RefreshInFlightCredential {
    pub fn validate(&self) -> Result<()> {
        for (label, value) in [
            ("refresh token", self.refresh_token.as_str()),
            ("scope", self.scope.as_str()),
            ("rotation id", self.rotation_id.as_str()),
            ("service origin", self.base_url.as_str()),
            ("connector id", self.connector_id.as_str()),
            ("tenant id", self.tenant_id.as_str()),
            ("project id", self.project_id.as_str()),
            ("origin id", self.origin_id.as_str()),
        ] {
            if value.trim().is_empty() {
                bail!("CLOUD_CREDENTIAL_CORRUPT: refresh-in-flight {label} is empty");
            }
        }
        if !valid_refresh_token(&self.refresh_token) {
            bail!("CLOUD_CREDENTIAL_CORRUPT: refresh-in-flight token has an invalid shape");
        }
        if !self.rotation_id.starts_with("rot_")
            || !(20..=68).contains(&self.rotation_id.len())
            || !self
                .rotation_id
                .bytes()
                .skip(4)
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        {
            bail!("CLOUD_CREDENTIAL_CORRUPT: refresh-in-flight rotation id has an invalid shape");
        }
        validate_scope(&self.scope)?;
        parse_timestamp(&self.refresh_expires_at, "refresh token expiry")?;
        parse_timestamp(&self.started_at, "refresh start")?;
        Ok(())
    }

    pub fn refresh_expired(&self, now: DateTime<Utc>) -> Result<bool> {
        Ok(parse_timestamp(&self.refresh_expires_at, "refresh token expiry")? <= now)
    }
}

impl PendingRevocationCredential {
    pub fn validate(&self) -> Result<()> {
        if !valid_refresh_token(&self.refresh_token) {
            bail!("CLOUD_CREDENTIAL_CORRUPT: pending-revocation token has an invalid shape");
        }
        if self.base_url.trim().is_empty() {
            bail!("CLOUD_CREDENTIAL_CORRUPT: pending-revocation service origin is empty");
        }
        parse_timestamp(&self.created_at, "pending revocation creation")?;
        Ok(())
    }
}

impl DeviceAuthorizationPendingCredential {
    pub fn validate(&self) -> Result<()> {
        if !self.device_code.starts_with("fmd_")
            || self.device_code.len() != 68
            || !self
                .device_code
                .bytes()
                .skip(4)
                .all(|byte| byte.is_ascii_alphanumeric())
        {
            bail!("CLOUD_CREDENTIAL_CORRUPT: pending device code has an invalid shape");
        }
        if self.user_code.len() != 9
            || self.user_code.bytes().enumerate().any(|(index, byte)| {
                index == 4 && byte != b'-'
                    || index != 4 && !(byte.is_ascii_uppercase() || byte.is_ascii_digit())
            })
        {
            bail!("CLOUD_CREDENTIAL_CORRUPT: pending device user code has an invalid shape");
        }
        if !(1..=15).contains(&self.interval) {
            bail!("CLOUD_CREDENTIAL_CORRUPT: pending device interval is outside the contract");
        }
        if self.base_url.trim().is_empty()
            || self.verification_uri.chars().any(char::is_control)
            || self.verification_uri_complete.chars().any(char::is_control)
        {
            bail!("CLOUD_CREDENTIAL_CORRUPT: pending device origin or prompt is invalid");
        }
        validate_scope(&self.scope)?;
        parse_timestamp(&self.expires_at, "pending device expiry")?;
        Ok(())
    }
}

impl StoredCredential {
    pub fn decode(value: &str) -> Result<Self> {
        serde_json::from_str(value)
            .context("CLOUD_CREDENTIAL_CORRUPT: decode keyring credential document")
    }

    pub fn encode(&self) -> Result<String> {
        serde_json::to_string(self)
            .context("CLOUD_CREDENTIAL_CORRUPT: encode keyring credential document")
    }
}

fn parse_timestamp(value: &str, label: &str) -> Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .map(|value| value.with_timezone(&Utc))
        .with_context(|| format!("CLOUD_CREDENTIAL_CORRUPT: stored {label} is not RFC3339"))
}

fn validate_scope(value: &str) -> Result<()> {
    let scopes = value.split_ascii_whitespace().collect::<Vec<_>>();
    if !(1..=3).contains(&scopes.len())
        || scopes.join(" ") != value
        || scopes
            .iter()
            .any(|scope| !matches!(*scope, "sync:read" | "sync:write" | "analysis:read"))
        || scopes
            .iter()
            .enumerate()
            .any(|(index, scope)| scopes[..index].contains(scope))
    {
        bail!("CLOUD_CREDENTIAL_CORRUPT: stored connector scope is invalid");
    }
    Ok(())
}

fn valid_refresh_token(value: &str) -> bool {
    value.starts_with("fmr_")
        && value.len() == 68
        && value
            .bytes()
            .skip(4)
            .all(|byte| byte.is_ascii_alphanumeric())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeviceAuthorizationPrompt {
    pub user_code: String,
    pub verification_uri: String,
    pub verification_uri_complete: String,
    pub expires_in: u64,
    pub interval: u64,
}

#[derive(Clone, Deserialize)]
pub(crate) struct DeviceAuthorizationResponse {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub verification_uri_complete: String,
    pub expires_in: u64,
    pub interval: u64,
}

impl DeviceAuthorizationResponse {
    pub fn prompt(&self) -> DeviceAuthorizationPrompt {
        DeviceAuthorizationPrompt {
            user_code: self.user_code.clone(),
            verification_uri: self.verification_uri.clone(),
            verification_uri_complete: self.verification_uri_complete.clone(),
            expires_in: self.expires_in,
            interval: self.interval,
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct ConnectorTokenResponse {
    pub access_token: String,
    pub token_type: String,
    pub issued_at: String,
    pub expires_in: u64,
    pub refresh_token: String,
    pub refresh_token_expires_in: u64,
    pub scope: String,
    pub connector_id: String,
    pub tenant_id: String,
    pub project_id: String,
    pub origin_id: String,
}

impl ConnectorTokenResponse {
    pub fn into_active(self, base_url: String) -> Result<ActiveCredential> {
        if self.token_type != "Bearer" {
            bail!("CLOUD_PROTOCOL_ERROR: connector token_type must be Bearer");
        }
        if !(1..=MAX_ACCESS_TOKEN_LIFETIME_SECONDS).contains(&self.expires_in) {
            bail!(
                "CLOUD_PROTOCOL_ERROR: connector access token lifetime is outside the supported bound"
            );
        }
        if !(1..=MAX_REFRESH_TOKEN_LIFETIME_SECONDS).contains(&self.refresh_token_expires_in) {
            bail!(
                "CLOUD_PROTOCOL_ERROR: connector refresh token lifetime is outside the supported bound"
            );
        }
        let access_seconds = i64::try_from(self.expires_in)
            .context("CLOUD_PROTOCOL_ERROR: access token lifetime is too large")?;
        let refresh_seconds = i64::try_from(self.refresh_token_expires_in)
            .context("CLOUD_PROTOCOL_ERROR: refresh token lifetime is too large")?;
        let issued_at = DateTime::parse_from_rfc3339(&self.issued_at)
            .context("CLOUD_PROTOCOL_ERROR: connector issued_at is not RFC3339")?;
        if issued_at.offset().local_minus_utc() != 0
            || issued_at.to_rfc3339_opts(SecondsFormat::Secs, true) != self.issued_at
        {
            bail!(
                "CLOUD_PROTOCOL_ERROR: connector issued_at must be normalized UTC whole-second RFC3339"
            );
        }
        let issued_at = issued_at.with_timezone(&Utc);
        let latest_issued_at = Utc::now()
            .checked_add_signed(ChronoDuration::seconds(MAX_ISSUED_AT_FUTURE_SKEW_SECONDS))
            .context("CLOUD_PROTOCOL_ERROR: current clock cannot represent connector skew")?;
        if issued_at > latest_issued_at {
            bail!("CLOUD_PROTOCOL_ERROR: connector issued_at is too far in the future");
        }
        let access_expires_at = issued_at
            .checked_add_signed(ChronoDuration::seconds(access_seconds))
            .context("CLOUD_PROTOCOL_ERROR: access token expiry is out of range")?;
        let refresh_expires_at = issued_at
            .checked_add_signed(ChronoDuration::seconds(refresh_seconds))
            .context("CLOUD_PROTOCOL_ERROR: refresh token expiry is out of range")?;
        let active = ActiveCredential {
            access_token: self.access_token,
            refresh_token: self.refresh_token,
            access_expires_at: access_expires_at.to_rfc3339_opts(SecondsFormat::Micros, true),
            refresh_expires_at: refresh_expires_at.to_rfc3339_opts(SecondsFormat::Micros, true),
            scope: self.scope,
            base_url,
            connector_id: self.connector_id,
            tenant_id: self.tenant_id,
            project_id: self.project_id,
            origin_id: self.origin_id,
        };
        active.validate()?;
        Ok(active)
    }
}

#[derive(Deserialize)]
pub(crate) struct OAuthErrorResponse {
    pub error: String,
    #[serde(rename = "error_description")]
    pub _error_description: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token() -> ConnectorTokenResponse {
        ConnectorTokenResponse {
            access_token: "access_private".to_string(),
            token_type: "Bearer".to_string(),
            issued_at: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
            expires_in: 300,
            refresh_token: format!("fmr_{}", "A".repeat(64)),
            refresh_token_expires_in: 90 * 24 * 60 * 60,
            scope: "sync:read sync:write analysis:read".to_string(),
            connector_id: "conn_test".to_string(),
            tenant_id: "ten_test".to_string(),
            project_id: "prj_test".to_string(),
            origin_id: "orgn_test".to_string(),
        }
    }

    #[test]
    fn hostile_token_lifetimes_are_rejected_before_expiry_arithmetic() {
        let mut access = token();
        access.expires_in = u64::MAX;
        let access_error = match access.into_active("https://cloud.example".to_string()) {
            Ok(_) => panic!("huge access lifetime must fail"),
            Err(error) => error,
        };
        assert!(format!("{access_error:#}").contains("access token lifetime"));

        let mut refresh = token();
        refresh.refresh_token_expires_in = u64::MAX;
        let refresh_error = match refresh.into_active("https://cloud.example".to_string()) {
            Ok(_) => panic!("huge refresh lifetime must fail"),
            Err(error) => error,
        };
        assert!(format!("{refresh_error:#}").contains("refresh token lifetime"));
    }

    #[test]
    fn issued_at_beyond_the_clock_skew_window_is_rejected() {
        let mut response = token();
        response.issued_at = Utc::now()
            .checked_add_signed(ChronoDuration::minutes(10))
            .unwrap()
            .to_rfc3339_opts(SecondsFormat::Secs, true);
        let error = match response.into_active("https://cloud.example".to_string()) {
            Ok(_) => panic!("future issuance must fail"),
            Err(error) => error,
        };
        assert!(format!("{error:#}").contains("issued_at is too far in the future"));
    }
}
