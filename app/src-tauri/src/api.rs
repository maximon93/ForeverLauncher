//! bnetserver REST API (port 8081): login, 30-day launcher token, login tickets, server status.
//!
//! The portal host name is resolved to the configured server address here, and only the embedded CA is trusted,
//! so this works before the hosts file and the system certificate store are set up.

use crate::config::{Server, CA_PEM};
use crate::i18n::{t, tf};
use base64::Engine;
use serde::Deserialize;
use serde_json::json;
use std::net::SocketAddr;
use std::time::Duration;

pub type Result<T> = std::result::Result<T, String>;

pub struct Api {
    client: reqwest::Client,
    base: String,
}

#[derive(Deserialize)]
pub struct Remembered {
    pub token: String,
    pub expires: u64,
}

#[derive(Deserialize)]
pub struct GameAccount {
    pub name: String,
    /// GM level of the game account (0 player .. 3 administrator). Older servers do not send it: a player.
    #[serde(default)]
    pub security: u8,
}

/// A realm of the central login that this account may enter (a test realm only for its administrators).
#[derive(Clone, Debug, PartialEq, serde::Serialize, Deserialize)]
pub struct Realm {
    pub id: u32,
    pub name: String,
    /// One of its realms is up (the login says so since ForeverCore 0.1.43; older ones do not: online). The picker
    /// leaves out a realm group that is down, such as a PTR that is not running.
    #[serde(default = "online_by_default")]
    pub online: bool,
    /// The login that lists it: "" the launcher's own, `TEST_LOGIN` the LTR's (`Server::test_login`). Never sent by a
    /// login: the launcher sets it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub login: String,
}

fn online_by_default() -> bool {
    true
}

/// `Realm::login` of the LTR's realms.
pub const TEST_LOGIN: &str = "ltr";

/// Security level from which a game account is a server administrator.
pub const ADMIN_SECURITY: u8 = 3;

#[derive(Deserialize)]
pub struct LauncherLogin {
    pub login_ticket: String,
    pub email: String,
    #[serde(default)]
    pub game_accounts: Vec<GameAccount>,
    /// Older servers do not send them: the game then picks the realm itself.
    #[serde(default)]
    pub realms: Vec<Realm>,
}

impl LauncherLogin {
    /// The ticket the game logs in with: with a realm chosen among several, "<ticket>-<realm id>", and the bnetserver
    /// opens the game on that realm. Only for a server that listed the realm: an older one refuses such a ticket.
    pub fn ticket_for(&self, realm: u32) -> String {
        if self.realms.len() > 1 && self.realms.iter().any(|r| r.id == realm) {
            format!("{}-{realm}", self.login_ticket)
        } else {
            self.login_ticket.clone()
        }
    }

    /// True when one of the game accounts is a server administrator: the launcher then shows its admin tools.
    pub fn is_admin(&self) -> bool {
        self.game_accounts.iter().any(|a| a.security >= ADMIN_SECURITY)
    }

    pub fn account_names(&self) -> Vec<String> {
        self.game_accounts.iter().map(|a| a.name.clone()).collect()
    }
}

/// The game account Play uses: the chosen one while the login still has it, else the first, else WoW1 (an older
/// server that lists none).
pub fn choose_account(accounts: &[String], chosen: &str) -> String {
    accounts
        .iter()
        .find(|a| !chosen.is_empty() && a.as_str() == chosen)
        .or_else(|| accounts.first())
        .cloned()
        .unwrap_or_else(|| "WoW1".into())
}

pub async fn resolve(address: &str, port: u16) -> Result<SocketAddr> {
    tokio::net::lookup_host((address, port))
        .await
        .map_err(|e| format!("{} : {e}", tf("address_not_found", &[&address])))?
        .find(|a| a.is_ipv4())
        .ok_or_else(|| tf("address_not_found", &[&address]))
}

fn basic(ticket: &str) -> String {
    format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{ticket}:")))
}

impl Api {
    pub async fn new(server: &Server) -> Result<Self> {
        let addr = resolve(&server.address, server.rest_port).await?;
        let ca = reqwest::Certificate::from_pem(CA_PEM.as_bytes()).map_err(|e| e.to_string())?;
        let builder = reqwest::Client::builder();
        #[cfg(not(windows))]
        let builder = builder.use_rustls_tls();
        #[cfg(windows)]
        let builder = builder.use_native_tls();
        let client = builder
            .tls_built_in_root_certs(false)
            .add_root_certificate(ca)
            .resolve(&server.portal, addr)
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self { client, base: format!("https://{}:{}/bnetserver", server.portal, server.rest_port) })
    }

    async fn post(&self, path: &str, body: Option<serde_json::Value>, ticket: Option<&str>) -> Result<(u16, String)> {
        let mut req = self.client.post(format!("{}{path}", self.base));
        if let Some(t) = ticket {
            req = req.header("Authorization", basic(t));
        }
        req = match body {
            Some(b) => req.json(&b),
            None => req.header("Content-Length", "0"),
        };
        let res = req.send().await.map_err(describe)?;
        let status = res.status().as_u16();
        Ok((status, res.text().await.map_err(describe)?))
    }

    /// Returns a login ticket, or an error message for the user.
    pub async fn login(&self, email: &str, password: &str) -> Result<String> {
        let body = json!({"version": "1.0", "inputs": [
            {"input_id": "account_name", "value": email},
            {"input_id": "password", "value": password},
        ]});
        let (_, text) = self.post("/login/", Some(body), None).await?;
        let v: serde_json::Value = serde_json::from_str(&text).map_err(|_| t("unexpected_answer").to_string())?;
        if let Some(t) = v.get("login_ticket").and_then(|t| t.as_str()) {
            return Ok(t.to_string());
        }
        if v.get("authentication_state").and_then(|s| s.as_str()) == Some("AUTHENTICATOR") {
            return Err(t("authenticator").into());
        }
        Err(t("bad_login").into())
    }

    pub async fn remember(&self, ticket: &str) -> Result<Remembered> {
        let (status, text) = self.post("/launcher/remember/", None, Some(ticket)).await?;
        serde_json::from_str(&text).map_err(|_| tf("remember_refused", &[&status]))
    }

    /// Exchanges the launcher token for a fresh login ticket. Err("expired") when the token is no longer valid.
    pub async fn launcher_login(&self, token: &str) -> Result<LauncherLogin> {
        let (status, text) = self.post("/launcher/login/", None, Some(token)).await?;
        match status {
            200 => serde_json::from_str(&text).map_err(|_| t("unexpected_answer").into()),
            401 => Err("expired".into()),
            403 => Err(t("banned").into()),
            _ => Err(tf("server_error", &[&status])),
        }
    }

    pub async fn forget(&self, token: &str) {
        let _ = self.post("/launcher/forget/", None, Some(token)).await;
    }
}

fn describe(e: reqwest::Error) -> String {
    if e.is_connect() || e.is_timeout() {
        t("unreachable").into()
    } else {
        tf("network_error", &[&e])
    }
}

/// A post of the website blog, as served by `<website>/api/news`.
#[derive(serde::Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewsItem {
    pub title: String,
    #[serde(default)]
    pub tag: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub image: String,
    #[serde(default)]
    pub date: String,
}

/// The website's news address in the launcher's language (`?lang=fr|en|es|pt`): the website serves the posts
/// written for it, and its base language otherwise. `lang` is a setting or language tag; empty is the UI's language.
pub fn news_url(website: &str, lang: &str) -> String {
    format!("{}/api/news?lang={}", website.trim_end_matches('/'), crate::i18n::code(lang))
}

/// Latest blog posts of the website (public certificate, unlike the bnetserver API) in `lang` (see [`news_url`]).
/// Relative links are made absolute.
pub async fn news(website: &str, lang: &str) -> Result<Vec<NewsItem>> {
    let base = website.trim_end_matches('/');
    let client = reqwest::Client::builder().timeout(Duration::from_secs(6)).build().map_err(|e| e.to_string())?;
    let res = client.get(news_url(website, lang)).send().await.map_err(describe)?;
    if !res.status().is_success() {
        return Err(tf("no_news", &[&res.status().as_u16()]));
    }
    let mut items: Vec<NewsItem> = res.json().await.map_err(|_| t("unexpected_site").to_string())?;
    for item in &mut items {
        for link in [&mut item.url, &mut item.image] {
            if link.starts_with('/') {
                *link = format!("{base}{link}");
            }
        }
    }
    Ok(items)
}

/// One release's notes, as served by `<website>/api/patchnotes`: `kind` is `server` (the core) or `launcher`, `body`
/// is Markdown, drawn by the UI with DOM nodes.
#[derive(serde::Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PatchNote {
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub date: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub prerelease: bool,
    #[serde(default)]
    pub body: String,
}

/// Release notes of the server and of the launcher, newest first.
pub async fn patch_notes(website: &str) -> Result<Vec<PatchNote>> {
    let base = website.trim_end_matches('/');
    let client = reqwest::Client::builder().timeout(Duration::from_secs(8)).build().map_err(|e| e.to_string())?;
    let res = client.get(format!("{base}/api/patchnotes")).send().await.map_err(describe)?;
    if !res.status().is_success() {
        return Err(tf("no_patch_notes", &[&res.status().as_u16()]));
    }
    res.json().await.map_err(|_| t("unexpected_site").to_string())
}

/// `GET <website>/api/account/me`: the logged-in account as the website reads it from the auth database.
#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct AccountMe {
    battle_tag: String,
}

/// True for a BattleTag the server gives out: a name of 2-12 ASCII letters and digits starting with a letter, `#`,
/// and its number. Anything else is not shown.
pub fn valid_battle_tag(tag: &str) -> bool {
    let Some((name, number)) = tag.split_once('#') else { return false };
    (2..=12).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_alphabetic())
        && name.chars().all(|c| c.is_ascii_alphanumeric())
        && (1..=6).contains(&number.len())
        && number.chars().all(|c| c.is_ascii_digit())
}

/// The account's BattleTag from the website's answer: Some("") when it has none, None when the answer says nothing
/// (an error, or a website from before `/api/account/me`).
fn parse_battle_tag(status: u16, text: &str) -> Option<String> {
    if status != 200 {
        return None;
    }
    let me: AccountMe = serde_json::from_str(text).ok()?;
    Some(if valid_battle_tag(&me.battle_tag) { me.battle_tag } else { String::new() })
}

/// The BattleTag of the account behind launcher `token`, asked of the website (the bnetserver's launcher login does
/// not carry it). None when the website cannot say.
pub async fn battle_tag(website: &str, token: &str) -> Option<String> {
    let website = website.trim().trim_end_matches('/');
    if website.is_empty() {
        return None;
    }
    let client = reqwest::Client::builder().timeout(Duration::from_secs(6)).build().ok()?;
    let res = client.get(format!("{website}/api/account/me")).bearer_auth(token).send().await.ok()?;
    let status = res.status().as_u16();
    parse_battle_tag(status, &res.text().await.ok()?)
}

#[derive(Deserialize)]
struct ShopWallet {
    balance: u32,
}

/// Reads the signed-in player's shop balance from the account website over HTTPS.
pub async fn shop_balance(website: &str, token: &str, game_account: &str) -> Option<u32> {
    let website = website.trim().trim_end_matches('/');
    let url = reqwest::Url::parse(&format!("{website}/api/account/wallet")).ok()?;
    if url.scheme() != "https" {
        return None;
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(6))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .ok()?;
    let response = client
        .get(url)
        .query(&[("gameAccount", game_account)])
        .bearer_auth(token)
        .send()
        .await
        .ok()?;
    if response.status() != reqwest::StatusCode::OK {
        return None;
    }
    Some(response.json::<ShopWallet>().await.ok()?.balance)
}

/// True when something accepts TCP connections on address:port.
pub async fn port_open(address: &str, port: u16) -> bool {
    let Ok(addr) = resolve(address, port).await else { return false };
    matches!(tokio::time::timeout(Duration::from_secs(3), tokio::net::TcpStream::connect(addr)).await, Ok(Ok(_)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> LauncherLogin {
        serde_json::from_str(text).unwrap()
    }

    #[test]
    fn the_chosen_realm_goes_behind_the_ticket() {
        let two = parse(r#"{"login_ticket":"TC-AB","email":"A@B.C","realms":[{"id":70,"name":"Forever","online":true},{"id":74,"name":"LTR","online":true}]}"#);
        assert_eq!(two.ticket_for(74), "TC-AB-74");
        assert_eq!(two.ticket_for(70), "TC-AB-70");
        assert_eq!(two.ticket_for(0), "TC-AB", "none chosen");
        assert_eq!(two.ticket_for(99), "TC-AB", "a realm the account no longer has");
        let older = parse(r#"{"login_ticket":"TC-AB","email":"A@B.C"}"#);
        assert_eq!(older.ticket_for(74), "TC-AB", "a server without realm choice refuses a longer ticket");
    }

    #[test]
    fn news_asks_for_the_launchers_language() {
        assert_eq!(news_url("https://play.example.com/", "fr"), "https://play.example.com/api/news?lang=fr");
        assert_eq!(news_url("https://play.example.com", "pt-BR"), "https://play.example.com/api/news?lang=pt");
        assert_eq!(news_url("https://play.example.com", "ES"), "https://play.example.com/api/news?lang=es");
        assert_eq!(news_url("https://play.example.com", "de"), "https://play.example.com/api/news?lang=en", "not a launcher language");
        // No language from the UI: the one it last set for the Rust messages (other tests change it concurrently).
        let url = news_url("https://play.example.com", "");
        assert!(["fr", "en", "es", "pt"].iter().any(|c| url == format!("https://play.example.com/api/news?lang={c}")), "{url}");
    }

    #[test]
    fn the_battle_tag_is_shown_only_as_the_server_makes_them() {
        assert_eq!(parse_battle_tag(200, r#"{"battleTag":"Blair#1234"}"#).as_deref(), Some("Blair#1234"));
        assert_eq!(parse_battle_tag(200, r#"{"battleTag":""}"#).as_deref(), Some(""), "no tag yet");
        assert_eq!(parse_battle_tag(200, r#"{"battleTag":null}"#), None, "not a string: the answer is not understood");
        assert_eq!(parse_battle_tag(200, r#"{"battleTag":"<b>x</b>#1"}"#).as_deref(), Some(""));
        assert_eq!(parse_battle_tag(401, r#"{"error":"unauthorized"}"#), None);
        assert_eq!(parse_battle_tag(404, "not found"), None, "a website from before /api/account/me");
        assert_eq!(parse_battle_tag(200, "<html>"), None);
        for good in ["Ab#1000", "Z9#1", "ABCDEFGHIJKL#9999"] {
            assert!(valid_battle_tag(good), "{good}");
        }
        for bad in ["A#1234", "1ab#1234", "ABCDEFGHIJKLM#1234", "Ab#", "Ab#12a", "Ab", "Ab cd#1234", "Ébc#1234", "Ab#1#2"] {
            assert!(!valid_battle_tag(bad), "{bad}");
        }
    }

    #[test]
    fn play_uses_the_chosen_account_while_it_exists() {
        let names = vec!["1#1".to_string(), "1#2".to_string()];
        assert_eq!(choose_account(&names, "1#2"), "1#2");
        assert_eq!(choose_account(&names, ""), "1#1");
        // an account removed on the server since it was chosen
        assert_eq!(choose_account(&names, "1#9"), "1#1");
        assert_eq!(choose_account(&[], "1#2"), "WoW1");
    }

    #[test]
    fn game_accounts_without_security_are_players() {
        let l = parse(r#"{"login_ticket":"TC-1","email":"A@B.C","game_accounts":[{"name":"1#1"}]}"#);
        assert_eq!(l.game_accounts[0].name, "1#1");
        assert_eq!(l.game_accounts[0].security, 0);
        assert!(!l.is_admin());
        // an older server: no game_accounts at all
        assert!(!parse(r#"{"login_ticket":"TC-1","email":"a@b.c"}"#).is_admin());
    }

    #[test]
    fn admin_is_any_game_account_at_security_three_or_more() {
        let accounts = |levels: &[u8]| {
            let list: Vec<String> =
                levels.iter().enumerate().map(|(i, s)| format!(r#"{{"name":"1#{i}","security":{s}}}"#)).collect();
            parse(&format!(r#"{{"login_ticket":"t","email":"e","game_accounts":[{}]}}"#, list.join(",")))
        };
        assert!(!accounts(&[]).is_admin());
        assert!(!accounts(&[0]).is_admin());
        assert!(!accounts(&[1, 2]).is_admin());
        assert!(accounts(&[3]).is_admin());
        assert!(accounts(&[0, 3]).is_admin());
        assert!(accounts(&[4]).is_admin());
        assert_eq!(accounts(&[2, 3]).game_accounts[1].security, 3);
    }

    #[test]
    fn a_realm_group_is_online_unless_the_login_says_otherwise_and_names_no_login() {
        let realms: Vec<Realm> = serde_json::from_str(r#"[{"id":70,"name":"Forever"},{"id":80,"name":"PTR","online":false}]"#).unwrap();
        assert_eq!((realms[0].online, realms[1].online), (true, false));
        assert!(realms.iter().all(|r| r.login.is_empty()));
        let ltr = Realm { login: TEST_LOGIN.into(), ..realms[0].clone() };
        assert_eq!(serde_json::to_value(&ltr).unwrap()["login"], "ltr");
        assert!(serde_json::to_value(&realms[0]).unwrap().get("login").is_none());
    }

}
