use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use dialoguer::{Input, theme::ColorfulTheme};

use crate::api::{ADMIN_BASE, SHOP};
use crate::jwt::Claims;

pub const LOGIN_PAGE: &str = "https://yfood.com/tools/recurring/get-subscription-access";
const SEND_CODE: &str = "https://yfood.com/tools/recurring/onetimelinkcachemagictoken_check_email_send_four_digit_code_step2/";
const VERIFY_CODE: &str =
    "https://yfood.com/tools/recurring/onetimelinkcachemagictoken_entercodefrommessage_step3/";

/// A signed-in session. Lives only in memory: nothing here is ever written to disk.
#[derive(Debug, Clone)]
pub struct Session {
    pub token: String,
    pub expires_at: DateTime<Utc>,
    #[allow(dead_code)] // kept for the banner/debugging; the token carries it
    pub customer_id: Option<u64>,
    pub email: String,
}

impl Session {
    pub fn new(token: String, email: String) -> Result<Self> {
        let claims = Claims::parse(&token)?;
        Ok(Self {
            token,
            expires_at: claims.exp,
            customer_id: claims.customer_id,
            email,
        })
    }

    /// True when we can stop before a request we know would 401.
    pub fn is_expired(&self) -> bool {
        Utc::now() >= self.expires_at
    }

    pub fn minutes_left(&self) -> i64 {
        (self.expires_at - Utc::now()).num_minutes().max(0)
    }
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .user_agent(concat!("yfood/", env!("CARGO_PKG_VERSION")))
        .build()
        .new_agent()
}

/// Sign in with the same passwordless flow the yfood storefront uses: yfood emails
/// (and texts) a four-digit code, and we trade it for a Recharge access token.
pub fn sign_in() -> Result<Session> {
    let email = prompt_email()?;
    let identifier = request_code(&email)?;
    let theme = ColorfulTheme::default();
    let code: String = Input::with_theme(&theme)
        .with_prompt("4-digit code")
        .interact_text()
        .context("this needs an interactive terminal")?;
    let token = exchange_code(&email, &identifier, code.trim())?;
    Session::new(token, email)
}

fn prompt_email() -> Result<String> {
    let theme = ColorfulTheme::default();
    let mut input = Input::with_theme(&theme).with_prompt("yfood email");
    if let Ok(default) = std::env::var("YFOOD_EMAIL") {
        input = input.default(default);
    }
    input
        .interact_text()
        .context("this needs an interactive terminal")
}

/// The login form renders a per-visit `identifier` token that both later calls need.
fn request_code(email: &str) -> Result<String> {
    let agent = agent();
    let page = agent
        .get(LOGIN_PAGE)
        .call()
        .context("cannot reach the yfood login page")?
        .into_body()
        .read_to_string()?;
    let identifier = extract_identifier(&page)?;

    let resp: serde_json::Value = agent
        .post(SEND_CODE)
        .send_json(serde_json::json!({
            "identifier": identifier,
            "email": email,
            "passwordless": true,
        }))
        .context("cannot reach the yfood login service")?
        .into_body()
        .read_json()?;
    if resp["status"] != "success" {
        bail!("no yfood account for {email}");
    }
    Ok(identifier)
}

fn exchange_code(email: &str, identifier: &str, code: &str) -> Result<String> {
    let agent = agent();
    let resp: serde_json::Value = agent
        .post(VERIFY_CODE)
        .send_json(serde_json::json!({
            "identifier": identifier,
            "email": email,
            "access_code": code,
        }))
        .context("cannot reach the yfood login service")?
        .into_body()
        .read_json()?;
    if resp["status"] != "success" {
        bail!("that code was not accepted");
    }
    let redirect = resp["redirect_url"]
        .as_str()
        .context("the login service did not return a portal link")?;
    let (customer_hash, portal_token) = parse_redirect(redirect)?;

    // Trade the one-time portal token for an access token.
    let resp: serde_json::Value = agent
        .post(format!("{ADMIN_BASE}/customers/{customer_hash}/access"))
        .send_json(serde_json::json!({ "token": portal_token, "shop": SHOP }))
        .context("cannot reach the Recharge login service")?
        .into_body()
        .read_json()?;
    resp["api_token"]
        .as_str()
        .map(str::to_string)
        .context("the login service did not return a session token")
}

fn extract_identifier(page: &str) -> Result<String> {
    const MARKER: &str = "name=\"identifier\" value=\"";
    let start = page
        .find(MARKER)
        .with_context(|| "the yfood login page has changed (no `identifier` field found)")?
        + MARKER.len();
    let rest = &page[start..];
    let end = rest.find('"').context("the yfood login page has changed")?;
    Ok(rest[..end].to_string())
}

/// Pulls the customer hash and portal token out of a portal link.
///
/// The link has two shapes, and both are real:
/// `/tools/recurring/portal/<hash>?token=<t>` and
/// `/tools/recurring/portal/<hash>/<page>?token=<t>`.
///
/// The hash is the segment *after* `portal`, never the last one: the last one is
/// the page (`schedule`, `subscriptions`, …). Taking it produced
/// `customers/schedule/access`, which Recharge answers with
/// `422 {"errors":"Customer does not exist"}`.
fn parse_redirect(url: &str) -> Result<(String, String)> {
    let (path, query) = url.split_once('?').context("unexpected portal link")?;
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let portal = segments
        .iter()
        .rposition(|s| *s == "portal")
        .context("unexpected portal link (no /portal/ in it)")?;
    let hash = segments
        .get(portal + 1)
        .context("unexpected portal link (no customer hash)")?;
    let token = query
        .split('&')
        .find_map(|kv| kv.strip_prefix("token="))
        .context("unexpected portal link (no token)")?;
    Ok((hash.to_string(), token.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_identifier_in_the_login_page() {
        let page = r#"<form class="rc-login-form">
            <input type="hidden" name="identifier" value="b4332ac148c7">
            <input name="email"></form>"#;
        assert_eq!(extract_identifier(page).unwrap(), "b4332ac148c7");
    }

    #[test]
    fn a_changed_login_page_is_reported_clearly() {
        let err = extract_identifier("<form>nothing here</form>").unwrap_err();
        assert!(err.to_string().contains("login page has changed"));
    }

    const HASH: &str = "d456ed7b14359ba48be310d211df76";

    #[test]
    fn pulls_the_customer_hash_and_token_out_of_a_plain_portal_link() {
        let (hash, token) = parse_redirect(&format!(
            "https://yfood.com/tools/recurring/portal/{HASH}?token=a5256558"
        ))
        .unwrap();
        assert_eq!(hash, HASH);
        assert_eq!(token, "a5256558");
    }

    #[test]
    fn pulls_the_hash_out_of_a_link_that_names_a_page() {
        // The shape `/portal_access` returns. The last segment is the page, so
        // taking it would post to customers/schedule/access and get a 422.
        for page in ["schedule", "subscriptions", "overview", "orders"] {
            let (hash, token) = parse_redirect(&format!(
                "https://yfood.com/tools/recurring/portal/{HASH}/{page}?token=a5256558"
            ))
            .unwrap();
            assert_eq!(hash, HASH, "page {page} must not be mistaken for the hash");
            assert_eq!(token, "a5256558");
        }
    }

    #[test]
    fn rejects_portal_links_it_cannot_read() {
        assert!(
            parse_redirect(&format!("https://yfood.com/tools/recurring/portal/{HASH}")).is_err()
        );
        assert!(parse_redirect("https://yfood.com/tools/recurring/portal/?token=x").is_err());
        assert!(parse_redirect("https://yfood.com/tools/recurring/nothing?token=x").is_err());
    }
}
