//! The few Google Drive API calls that rclone has no command for. rclone keeps the sign-in.

use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::Value;

use crate::rclone;

pub const API: &str = "https://www.googleapis.com/drive/v3";

pub struct Google {
    base: String,
    agent: ureq::Agent,
}

/// HTTP status of a refused request
pub fn status(error: &anyhow::Error) -> Option<u16> {
    match error.downcast_ref::<ureq::Error>() {
        Some(ureq::Error::StatusCode(code)) => Some(*code),
        _ => None,
    }
}

impl Google {
    pub fn new(base: &str) -> Self {
        let config = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(30))).build();
        Self { base: base.into(), agent: config.into() }
    }

    /// The token goes along only to Google (or, in tests, to the stand-in).
    pub fn trusted(&self, link: &str) -> bool {
        let host = link.strip_prefix("https://").and_then(|r| r.split(['/', '?', '#']).next()).unwrap_or_default();
        link.starts_with(&format!("{}/", self.base)) || host.ends_with(".googleusercontent.com") || host.ends_with(".google.com")
    }

    /// `url` must be trusted.
    pub fn get(&self, url: &str, query: &[(&str, &str)], token: &str, limit: u64) -> Result<Vec<u8>, ureq::Error> {
        let mut request = self.agent.get(url).header("Authorization", &format!("Bearer {token}"));
        for (key, value) in query {
            request = request.query(key, value);
        }
        request.call()?.body_mut().with_config().limit(limit).read_to_vec()
    }

    /// Call an API method. Renews `token` if it has expired.
    pub fn call(&self, method: &str, query: &[(&str, &str)], account: &str, token: &mut String) -> Result<Value> {
        let url = format!("{}/{method}", self.base);
        let reply = match self.get(&url, query, token, 20 << 20) {
            Err(ureq::Error::StatusCode(401)) => {
                // Any command makes rclone renew an expired token and save it.
                rclone::about(account)?;
                *token = access_token(account)?;
                self.get(&url, query, token, 20 << 20)
            }
            reply => reply,
        };
        Ok(serde_json::from_slice(&reply?)?)
    }
}

pub fn access_token(account: &str) -> Result<String> {
    let token = rclone::remote_option(account, "token")?.context("this account has no sign-in token")?;
    let token: Value = serde_json::from_str(&token)?;
    Ok(token["access_token"].as_str().context("no access token")?.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_goes_to_google_only() {
        let g = Google::new(API);
        assert!(g.trusted("https://lh3.googleusercontent.com/abc=s220"));
        for bad in ["http://lh3.googleusercontent.com/a", "https://evil.com/.google.com/", "https://evil.com?a.google.com",
                    "https://notgoogleusercontent.com/a", "https://a.google.com.evil.com/"] {
            assert!(!g.trusted(bad), "{bad}");
        }
    }
}
