use anyhow::{Context, Result};
use base64::Engine;
use chrono::{DateTime, TimeZone, Utc};
use serde::Deserialize;

#[derive(Debug)]
pub struct Claims {
    pub exp: DateTime<Utc>,
    pub customer_id: Option<u64>,
}

impl Claims {
    /// Reads `exp` and `customer_id` out of the access token. The signature is not
    /// verified: we have no key, and the server is the one that decides whether the
    /// token is good. This is only used to skip requests we know will 401.
    pub fn parse(token: &str) -> Result<Self> {
        let payload = token
            .split('.')
            .nth(1)
            .context("this is not a Recharge access token (expected a JWT)")?;
        let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(payload)
            .context("the token payload is not valid base64url")?;
        let raw: RawClaims = serde_json::from_slice(&raw).context("unexpected token payload")?;
        Ok(Claims {
            exp: Utc
                .timestamp_opt(raw.exp, 0)
                .single()
                .context("unexpected `exp` in token")?,
            customer_id: raw.customer_id,
        })
    }
}

#[derive(Deserialize)]
struct RawClaims {
    exp: i64,
    #[serde(default)]
    customer_id: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    // {"ver":"1.0.0","exp":1793429398,"customer_id":159737565}
    const TOKEN: &str = "eyJhbGciOiJSUzI1NiIsImtpZCI6InJDIn0.\
eyJ2ZXIiOiIxLjAuMCIsImV4cCI6MTc5MzQyOTM5OCwiY3VzdG9tZXJfaWQiOjE1OTczNzU2NX0.\
c2ln";

    #[test]
    fn reads_exp_and_customer_id() {
        let claims = Claims::parse(TOKEN).unwrap();
        assert_eq!(claims.exp.timestamp(), 1_793_429_398);
        assert_eq!(claims.customer_id, Some(159_737_565));
    }

    #[test]
    fn rejects_things_that_are_not_tokens() {
        assert!(Claims::parse("not-a-token").is_err());
        assert!(Claims::parse("a.b.c").is_err());
        assert!(Claims::parse("").is_err());
    }
}
