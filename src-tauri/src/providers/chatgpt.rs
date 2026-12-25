//! ChatGPT, through OpenAI's "Sign in with ChatGPT" for open-source apps: the browser opens, the
//! user approves, and requests then count against their own ChatGPT plan.
//!
//! https://developers.openai.com/siwc/token-sharing-open-source

use super::{network, sse_data, Depth, Fail, FailKind, Lines, Model, OnText, Prompt};
use crate::store::Store;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use futures_util::StreamExt;
use jsonwebtoken::{decode, decode_header, jwk::JwkSet, Algorithm, DecodingKey, Validation};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

const NEW_CLIENT: &str = "dynamic_agent_client";
const PLAN_SCOPE: &str = "chatgpt.tokens.use.direct";
const SCOPES: &str = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
const RESOURCE: &str = "https://api.openai.com/v1";
const SIGN_IN_TIME: Duration = Duration::from_secs(300);

/// One registration with OpenAI. After signing out the tokens are empty but the rest stays, so
/// that signing in again reuses the same registration.
#[derive(Clone, Serialize, Deserialize)]
pub struct Account {
    pub email: Option<String>,
    issuer: String,
    subject: String,
    client_id: String,
    id_token: String,
    access_token: String,
    refresh_token: String,
    expires_at: u64,
    scopes: Vec<String>,
}

impl Account {
    pub fn signed_in(&self) -> bool {
        !self.refresh_token.is_empty() || (!self.access_token.is_empty() && now() < self.expires_at)
    }
}

#[derive(Deserialize)]
struct Tokens {
    access_token: String,
    refresh_token: Option<String>,
    id_token: Option<String>,
    expires_in: Option<u64>,
    scope: Option<String>,
}

#[derive(Deserialize)]
struct Identity {
    sub: String,
    nonce: Option<String>,
    email: Option<String>,
}

#[derive(Clone)]
pub struct Chatgpt {
    http: reqwest::Client,
    store: Store,
    auth: String,
    api: String,
    /// One refresh at a time: each one replaces the refresh token, so two would race.
    refreshing: Arc<tokio::sync::Mutex<()>>,
    /// Models that accept low reasoning effort, learned from the model list.
    quick: Arc<Mutex<HashSet<String>>>,
}

impl Chatgpt {
    pub fn new(http: reqwest::Client, store: Store) -> Self {
        Self::at(http, store, "https://auth.openai.com", "https://api.openai.com/v1")
    }

    fn at(http: reqwest::Client, store: Store, auth: &str, api: &str) -> Self {
        Self {
            http,
            store,
            auth: auth.into(),
            api: api.into(),
            refreshing: Default::default(),
            quick: Default::default(),
        }
    }

    pub fn account(&self) -> Option<Account> {
        self.store.account()
    }

    // ---- Sign-in ----------------------------------------------------------------------------

    /// Opens the browser and waits for the user to approve. `fresh` registers another account
    /// instead of returning to the saved one.
    pub async fn sign_in(&self, fresh: bool, open: impl FnOnce(&str) -> Result<(), String>) -> Result<Account, Fail> {
        let listener = TcpListener::bind("127.0.0.1:0").await.map_err(|e| Fail::other(format!("Can't listen for the browser: {e}")))?;
        let port = listener.local_addr().map_err(|e| Fail::other(e.to_string()))?.port();
        let saved = self.account().filter(|_| !fresh);
        let attempt = Attempt::new(port, saved);
        open(&attempt.url(&self.auth, &self.store.host_id())).map_err(|e| Fail::other(format!("Couldn't open your browser: {e}")))?;

        let (mut browser, query) = tokio::time::timeout(SIGN_IN_TIME, callback(&listener))
            .await
            .map_err(|_| Fail::new(FailKind::SignIn, "Sign-in timed out. Try again when you're ready."))?;
        let result = self.finish(&attempt, &query).await;
        let page = match &result {
            Ok(_) => ("You're signed in", "You can close this tab and go back to SummarizeFlow."),
            Err(_) => ("Sign-in didn't finish", "Go back to SummarizeFlow to see what happened."),
        };
        respond(&mut browser, "200 OK", page).await;
        result
    }

    async fn finish(&self, attempt: &Attempt, query: &HashMap<String, String>) -> Result<Account, Fail> {
        let refused = |message: &str| Fail::new(FailKind::SignIn, message);
        if query.get("state") != Some(&attempt.state) {
            return Err(refused("The browser's answer didn't match this sign-in. Try again."));
        }
        if query.get("iss").is_some_and(|iss| *iss != self.auth) {
            return Err(refused("The sign-in answer came from an unexpected place. Try again."));
        }
        match query.get("error").map(String::as_str) {
            Some("access_denied") => return Err(refused("You declined the sign-in. Nothing was connected.")),
            Some(error) => return Err(refused(&format!("ChatGPT sign-in failed ({error})."))),
            None => {}
        }
        let client_id = match (&attempt.saved, query.get("client_id")) {
            (Some(saved), Some(given)) if saved.client_id != *given => {
                return Err(refused("A different account answered. Use “another account” to add it."));
            }
            (Some(saved), _) => saved.client_id.clone(),
            (None, Some(given)) if given != NEW_CLIENT => given.clone(),
            _ => return Err(refused("ChatGPT didn't finish registering this app. Try again.")),
        };
        let code = query.get("code").ok_or_else(|| refused("ChatGPT sent no sign-in code. Try again."))?;

        let tokens = self
            .token(&[
                ("grant_type", "authorization_code"),
                ("client_id", &client_id),
                ("code", code),
                ("code_verifier", &attempt.verifier),
                ("redirect_uri", &attempt.redirect),
                ("resource", RESOURCE),
            ])
            .await?;
        let id_token = tokens.id_token.clone().ok_or_else(|| refused("ChatGPT sent no identity. Try again."))?;
        let identity = self.verify(&id_token, &client_id).await?;
        if identity.nonce.as_ref() != Some(&attempt.nonce) {
            return Err(refused("The sign-in answer was not for this attempt. Try again."));
        }
        if attempt.saved.as_ref().is_some_and(|s| s.subject != identity.sub) {
            return Err(refused("A different account answered. Use “another account” to add it."));
        }

        let mut account = Account {
            email: identity.email,
            issuer: self.auth.clone(),
            subject: identity.sub,
            client_id,
            id_token,
            access_token: String::new(),
            refresh_token: String::new(),
            expires_at: 0,
            scopes: vec![],
        };
        let allowed = tokens.scope.as_deref().unwrap_or("").split(' ').any(|s| s == PLAN_SCOPE);
        if !allowed {
            // Keep the registration, so agreeing later doesn't create a second one.
            self.store.save_account(&account)?;
            return Err(refused("You signed in but didn't allow use of your ChatGPT plan, so there's nothing to run on."));
        }
        account.take(tokens);
        self.store.save_account(&account)?;
        Ok(account)
    }

    async fn verify(&self, id_token: &str, client_id: &str) -> Result<Identity, Fail> {
        let bad = |_| Fail::new(FailKind::SignIn, "ChatGPT's identity token didn't check out. Try again.");
        let keys: JwkSet = self
            .http
            .get(format!("{}/.well-known/jwks.json", self.auth))
            .send()
            .await
            .map_err(network)?
            .json()
            .await
            .map_err(network)?;
        let kid = decode_header(id_token).map_err(bad)?.kid.unwrap_or_default();
        let key = keys.find(&kid).ok_or_else(|| Fail::new(FailKind::SignIn, "ChatGPT's identity token has an unknown signature."))?;
        let mut rules = Validation::new(Algorithm::RS256);
        rules.set_audience(&[client_id]);
        rules.set_issuer(&[&self.auth]);
        rules.set_required_spec_claims(&["exp", "aud", "iss", "sub"]);
        Ok(decode::<Identity>(id_token, &DecodingKey::from_jwk(key).map_err(bad)?, &rules).map_err(bad)?.claims)
    }

    async fn token(&self, form: &[(&str, &str)]) -> Result<Tokens, Fail> {
        let response = self
            .http
            .post(format!("{}/api/accounts/oauth/token", self.auth))
            .form(form)
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .map_err(network)?;
        let status = response.status();
        if status.is_success() {
            return response.json().await.map_err(network);
        }
        let body: Value = response.json().await.unwrap_or_default();
        let code = body["error"].as_str().or(body["error"]["code"].as_str()).unwrap_or("");
        const ENDED: &[&str] = &[
            "invalid_grant", "invalid_refresh_token", "token_expired", "refresh_token_expired",
            "refresh_token_invalidated", "refresh_token_reused",
        ];
        Err(if ENDED.contains(&code) {
            Fail::new(FailKind::SignIn, "Your ChatGPT sign-in has ended. Sign in again.")
        } else if status.is_server_error() {
            Fail::other("ChatGPT sign-in is unavailable right now. Try again shortly.").after(Duration::from_secs(2))
        } else {
            Fail::other(format!("ChatGPT refused the sign-in ({status} {code})."))
        })
    }

    /// A token that will still work in five minutes.
    async fn access(&self) -> Result<String, Fail> {
        let _one = self.refreshing.lock().await;
        let signed_out = || Fail::new(FailKind::SignIn, "Sign in with ChatGPT to use it.");
        let mut account = self.account().ok_or_else(signed_out)?;
        if !account.access_token.is_empty() && now() + 300 < account.expires_at {
            return Ok(account.access_token);
        }
        if account.refresh_token.is_empty() {
            return Err(signed_out());
        }
        let form = [
            ("grant_type", "refresh_token"),
            ("client_id", account.client_id.as_str()),
            ("refresh_token", account.refresh_token.as_str()),
            ("resource", RESOURCE),
        ];
        match self.token(&form).await {
            Ok(tokens) => {
                account.take(tokens);
                self.store.save_account(&account)?;
                Ok(account.access_token)
            }
            Err(fail) => {
                if fail.kind == FailKind::SignIn {
                    account.clear();
                    self.store.save_account(&account)?;
                }
                Err(fail)
            }
        }
    }

    /// Forgets the tokens here and cancels them at OpenAI. Returns whether OpenAI confirmed it.
    pub async fn sign_out(&self) -> Result<bool, Fail> {
        let _one = self.refreshing.lock().await;
        let Some(mut account) = self.account() else { return Ok(true) };
        let mut confirmed = account.refresh_token.is_empty();
        for wait in [0, 1, 2] {
            if confirmed {
                break;
            }
            tokio::time::sleep(Duration::from_secs(wait)).await;
            let form = [
                ("token", account.refresh_token.as_str()),
                ("token_type_hint", "refresh_token"),
                ("client_id", account.client_id.as_str()),
            ];
            let sent = self
                .http
                .post(format!("{}/api/accounts/oauth/revoke", self.auth))
                .form(&form)
                .timeout(Duration::from_secs(10))
                .send()
                .await;
            confirmed = sent.is_ok_and(|r| r.status().is_success());
        }
        account.clear();
        self.store.save_account(&account)?;
        Ok(confirmed)
    }

    // ---- Requests ---------------------------------------------------------------------------

    pub async fn models(&self) -> Result<Vec<Model>, Fail> {
        let token = self.access().await?;
        let response = self
            .http
            .get(format!("{}/models", self.api))
            .bearer_auth(token)
            .timeout(Duration::from_secs(20))
            .send()
            .await
            .map_err(network)?;
        if !response.status().is_success() {
            return Err(refusal(response).await);
        }
        let body: Value = response.json().await.map_err(network)?;
        let mut models = vec![];
        let mut quick = HashSet::new();
        for m in body["models"].as_array().into_iter().flatten().filter(|m| m["visibility"] == "list") {
            let Some(id) = m["slug"].as_str() else { continue };
            let levels = m["supported_reasoning_levels"].as_array();
            if levels.is_some_and(|l| l.iter().any(|l| l == "low" || l["effort"] == "low")) {
                quick.insert(id.to_string());
            }
            models.push(Model { id: id.into(), name: m["display_name"].as_str().unwrap_or(id).into(), note: None });
        }
        *self.quick.lock().unwrap() = quick;
        Ok(models)
    }

    pub async fn ask(&self, model: &str, prompt: &Prompt, on_text: OnText<'_>) -> Result<String, Fail> {
        let token = self.access().await?;
        let input: Vec<Value> = prompt
            .turns
            .iter()
            .map(|t| json!({"role": if t.user { "user" } else { "assistant" }, "content": t.text}))
            .collect();
        let mut body = json!({
            "model": model, "instructions": prompt.system, "input": input, "store": false, "stream": true,
        });
        if prompt.depth == Depth::Quick && self.quick.lock().unwrap().contains(model) {
            body["reasoning"] = json!({"effort": "low"});
        }
        let response = self
            .http
            .post(format!("{}/responses", self.api))
            .bearer_auth(token)
            .json(&body)
            .send()
            .await
            .map_err(network)?;
        if !response.status().is_success() {
            return Err(refusal(response).await);
        }

        let mut answer = String::new();
        let mut lines = Lines::default();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            for line in lines.push(&chunk.map_err(network)?) {
                let Some(event) = sse_data(&line) else { continue };
                match event["type"].as_str().unwrap_or("") {
                    "response.output_text.delta" => {
                        let delta = event["delta"].as_str().unwrap_or("");
                        answer.push_str(delta);
                        on_text(delta);
                    }
                    "response.completed" => return Ok(answer),
                    "response.failed" => {
                        let error = &event["response"]["error"];
                        return Err(explain(None, error["code"].as_str().unwrap_or(""), error["message"].as_str()));
                    }
                    "response.incomplete" => return Err(Fail::other("ChatGPT stopped before it finished. Try again.")),
                    "error" => {
                        return Err(explain(None, event["code"].as_str().unwrap_or(""), event["message"].as_str()));
                    }
                    _ => {}
                }
            }
        }
        Err(Fail::other("The connection to ChatGPT dropped.").after(Duration::from_secs(2)))
    }
}

impl Account {
    fn take(&mut self, tokens: Tokens) {
        self.access_token = tokens.access_token;
        self.expires_at = now() + tokens.expires_in.unwrap_or(3600);
        if let Some(token) = tokens.refresh_token {
            self.refresh_token = token;
        }
        if let Some(token) = tokens.id_token {
            self.id_token = token;
        }
        if let Some(scope) = tokens.scope {
            self.scopes = scope.split(' ').map(String::from).collect();
        }
    }

    fn clear(&mut self) {
        self.access_token.clear();
        self.refresh_token.clear();
        self.id_token.clear();
        self.expires_at = 0;
    }
}

async fn refusal(response: reqwest::Response) -> Fail {
    let status = response.status().as_u16();
    let body: Value = response.json().await.unwrap_or_default();
    let error = &body["error"];
    explain(Some(status), error["code"].as_str().unwrap_or(""), error["message"].as_str().or(body["detail"].as_str()))
}

fn explain(status: Option<u16>, code: &str, said: Option<&str>) -> Fail {
    match (code, status) {
        ("subscription_sharing_usage_limit_exceeded", _) => {
            Fail::new(FailKind::Limit, "Usage limit reached. Your ChatGPT plan, or this app's share of it, has run out for now.")
        }
        ("subscription_sharing_user_not_eligible", _) => {
            Fail::other("This ChatGPT account or workspace can't be used in other apps. Choose another model source.")
        }
        ("subscription_sharing_invalid_user", _) | (_, Some(401)) => {
            Fail::new(FailKind::SignIn, "ChatGPT didn't accept the sign-in. Sign in again.")
        }
        ("subscription_sharing_usage_unavailable" | "subscription_sharing_user_unavailable", _) | (_, Some(429 | 500..)) => {
            Fail::other("ChatGPT is busy. Try again in a moment.").after(Duration::from_secs(3))
        }
        _ => {
            let status = status.map(|s| s.to_string()).unwrap_or_default();
            let reason = said.filter(|s| !s.is_empty()).unwrap_or(code);
            Fail::other(format!("ChatGPT couldn't answer. {reason} {status}").trim().to_string())
        }
    }
}

// ---- One sign-in attempt ---------------------------------------------------------------------

struct Attempt {
    saved: Option<Account>,
    state: String,
    nonce: String,
    verifier: String,
    redirect: String,
}

impl Attempt {
    fn new(port: u16, saved: Option<Account>) -> Self {
        let secret = || URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
        Self {
            saved,
            state: secret(),
            nonce: secret(),
            verifier: secret(),
            redirect: format!("http://127.0.0.1:{port}/auth/callback"),
        }
    }

    fn url(&self, auth: &str, host_id: &str) -> String {
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(&self.verifier));
        let mut url = url::Url::parse(&format!("{auth}/api/accounts/authorize")).expect("a valid address");
        let mut q = url.query_pairs_mut();
        match &self.saved {
            Some(account) => {
                q.append_pair("client_id", &account.client_id);
                if !account.id_token.is_empty() {
                    q.append_pair("id_token_hint", &account.id_token);
                }
                if let Some(email) = &account.email {
                    q.append_pair("login_hint", email);
                }
            }
            None => {
                q.append_pair("client_id", NEW_CLIENT).append_pair("agent_name_hint", "SummarizeFlow");
            }
        }
        q.append_pair("ext_agent_host_id", host_id)
            .append_pair("response_type", "code")
            .append_pair("redirect_uri", &self.redirect)
            .append_pair("scope", SCOPES)
            .append_pair("resource", RESOURCE)
            .append_pair("state", &self.state)
            .append_pair("nonce", &self.nonce)
            .append_pair("code_challenge_method", "S256")
            .append_pair("code_challenge", &challenge);
        drop(q);
        url.into()
    }
}

/// Waits for the browser to come back. Anything else that knocks (a favicon request, another
/// program) is turned away and the wait goes on.
async fn callback(listener: &TcpListener) -> (TcpStream, HashMap<String, String>) {
    loop {
        let Ok((mut stream, _)) = listener.accept().await else { continue };
        let mut line = String::new();
        let read = tokio::time::timeout(Duration::from_secs(5), BufReader::new(&mut stream).read_line(&mut line)).await;
        let target = line.split(' ').nth(1).filter(|_| read.is_ok() && line.starts_with("GET "));
        let url = target.and_then(|t| url::Url::parse(&format!("http://127.0.0.1{t}")).ok());
        match url {
            Some(url) if url.path() == "/auth/callback" => return (stream, url.query_pairs().into_owned().collect()),
            _ => respond(&mut stream, "404 Not Found", ("Nothing here", "")).await,
        }
    }
}

async fn respond(stream: &mut TcpStream, status: &str, (title, text): (&str, &str)) {
    let body = format!(
        "<!doctype html><meta charset=utf-8><title>{title}</title><meta name=color-scheme content='light dark'>\
         <style>body{{font:15px/1.5 -apple-system,system-ui,'Segoe UI',sans-serif;display:grid;place-content:center;\
         height:90vh;margin:0;text-align:center}}h1{{font-size:22px;font-weight:600;margin:0 0 6px}}p{{margin:0;opacity:.65}}\
         </style><h1>{title}</h1><p>{text}</p>"
    );
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\n\
         Referrer-Policy: no-referrer\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all((head + &body).as_bytes()).await;
    let _ = stream.shutdown().await;
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests;
