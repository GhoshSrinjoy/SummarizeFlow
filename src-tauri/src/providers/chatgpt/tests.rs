//! Runs the whole sign-in against a stand-in for OpenAI on this computer.

use super::super::Turn;
use super::*;
use aws_lc_rs::rsa::{KeyPair, KeySize};
use aws_lc_rs::signature::{KeyPair as _, RSA_PKCS1_SHA256};
use std::sync::{LazyLock, Mutex as StdMutex};

static KEY: LazyLock<KeyPair> = LazyLock::new(|| KeyPair::generate(KeySize::Rsa2048).unwrap());

fn jwks() -> String {
    let public = KEY.public_key();
    let (n, e) = (public.modulus().big_endian_without_leading_zero(), public.exponent().big_endian_without_leading_zero());
    json!({"keys": [{"kty": "RSA", "alg": "RS256", "use": "sig", "kid": "test",
        "n": URL_SAFE_NO_PAD.encode(n), "e": URL_SAFE_NO_PAD.encode(e)}]}).to_string()
}

struct Fake {
    address: String,
    seen: Arc<StdMutex<Vec<(String, String)>>>,
    /// Answers by path; the last one for a path repeats.
    answers: Arc<StdMutex<HashMap<String, Vec<(u16, String)>>>>,
}

impl Fake {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let seen: Arc<StdMutex<Vec<(String, String)>>> = Default::default();
        let answers: Arc<StdMutex<HashMap<String, Vec<(u16, String)>>>> = Default::default();
        answers.lock().unwrap().insert("/.well-known/jwks.json".into(), vec![(200, jwks())]);
        let (log, table) = (seen.clone(), answers.clone());
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let (log, table) = (log.clone(), table.clone());
                tokio::spawn(async move {
                    let mut reader = BufReader::new(&mut stream);
                    let (mut first, mut length) = (String::new(), 0);
                    reader.read_line(&mut first).await.unwrap();
                    loop {
                        let mut line = String::new();
                        reader.read_line(&mut line).await.unwrap();
                        if line.trim().is_empty() {
                            break;
                        }
                        if let Some(n) = line.to_lowercase().strip_prefix("content-length:") {
                            length = n.trim().parse().unwrap();
                        }
                    }
                    let mut body = vec![0; length];
                    tokio::io::AsyncReadExt::read_exact(&mut reader, &mut body).await.unwrap();
                    let path = first.split(' ').nth(1).unwrap().to_string();
                    log.lock().unwrap().push((path.clone(), String::from_utf8(body).unwrap()));
                    let (status, text) = {
                        let mut table = table.lock().unwrap();
                        let list = table.get_mut(&path).unwrap_or_else(|| panic!("no answer for {path}"));
                        if list.len() > 1 { list.remove(0) } else { list[0].clone() }
                    };
                    let reply = format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}", text.len());
                    stream.write_all(reply.as_bytes()).await.unwrap();
                });
            }
        });
        Self { address, seen, answers }
    }

    fn answer(&self, path: &str, status: u16, body: String) {
        self.answers.lock().unwrap().entry(path.into()).or_default().push((status, body));
    }

    fn requests(&self, path: &str) -> Vec<String> {
        self.seen.lock().unwrap().iter().filter(|(p, _)| p == path).map(|(_, b)| b.clone()).collect()
    }

    fn client(&self, dir: &tempfile::TempDir) -> Chatgpt {
        Chatgpt::at(reqwest::Client::new(), Store::new(dir.path().into()), &self.address, &format!("{}/v1", self.address))
    }

    fn id_token(&self, client_id: &str, nonce: &str) -> String {
        let header = json!({"alg": "RS256", "typ": "JWT", "kid": "test"});
        let claims = json!({"iss": self.address, "aud": client_id, "sub": "user-1", "email": "me@example.com",
            "nonce": nonce, "exp": now() + 600, "iat": now()});
        let body = format!("{}.{}", URL_SAFE_NO_PAD.encode(header.to_string()), URL_SAFE_NO_PAD.encode(claims.to_string()));
        let mut signature = vec![0; KEY.public_modulus_len()];
        KEY.sign(&RSA_PKCS1_SHA256, &aws_lc_rs::rand::SystemRandom::new(), body.as_bytes(), &mut signature).unwrap();
        format!("{body}.{}", URL_SAFE_NO_PAD.encode(signature))
    }

    fn tokens(&self, id_token: &str, scope: &str, expires_in: u64) -> String {
        json!({"access_token": "access-1", "refresh_token": "refresh-1", "id_token": id_token,
            "expires_in": expires_in, "scope": scope, "token_type": "Bearer"}).to_string()
    }
}

fn params(url: &str) -> HashMap<String, String> {
    url::Url::parse(url).unwrap().query_pairs().into_owned().collect()
}

/// Plays the browser: looks at where it was sent, then goes back with `answer`.
async fn sign_in(fake: &Fake, chatgpt: &Chatgpt, scope: &str, answer: impl Fn(&HashMap<String, String>) -> String + Send + 'static) -> (Result<Account, Fail>, HashMap<String, String>) {
    let asked = Arc::new(StdMutex::new(HashMap::new()));
    let copy = asked.clone();
    let result = chatgpt
        .sign_in(false, |url| {
            let q = params(url);
            let client = if q["client_id"] == NEW_CLIENT { "oaiapp_1".to_string() } else { q["client_id"].clone() };
            fake.answer(TOKEN, 200, fake.tokens(&fake.id_token(&client, &q["nonce"]), scope, 3600));
            let back = format!("{}?{}", q["redirect_uri"], answer(&q));
            *copy.lock().unwrap() = q;
            tokio::spawn(async move {
                // A real browser also asks for an icon; that must not end the wait.
                let origin = back.split("/auth/").next().unwrap().to_string();
                let _ = reqwest::get(format!("{origin}/favicon.ico")).await;
                let _ = reqwest::get(back).await;
            });
            Ok(())
        })
        .await;
    let asked = asked.lock().unwrap().clone();
    (result, asked)
}

const TOKEN: &str = "/api/accounts/oauth/token";
const ALL: &str = "openid email resource.invoke chatgpt.tokens.use.direct";

fn good(q: &HashMap<String, String>) -> String {
    format!("code=c-1&state={}&client_id=oaiapp_1", q["state"])
}

#[tokio::test]
async fn signing_in_registers_once_and_then_returns_to_the_same_client() {
    let (fake, dir) = (Fake::start().await, tempfile::tempdir().unwrap());
    let chatgpt = fake.client(&dir);
    let (account, first) = sign_in(&fake, &chatgpt, ALL, good).await;
    let account = account.unwrap();
    assert_eq!((account.email.as_deref(), account.client_id.as_str()), (Some("me@example.com"), "oaiapp_1"));
    assert!(account.signed_in());

    assert_eq!(first["client_id"], NEW_CLIENT);
    assert_eq!(first["agent_name_hint"], "SummarizeFlow");
    assert!(first["scope"].contains(PLAN_SCOPE) && first["redirect_uri"].starts_with("http://127.0.0.1:"));
    let sent: HashMap<String, String> = url::form_urlencoded::parse(fake.requests(TOKEN)[0].as_bytes()).into_owned().collect();
    assert_eq!(URL_SAFE_NO_PAD.encode(Sha256::digest(&sent["code_verifier"])), first["code_challenge"]);
    assert_eq!((sent["client_id"].as_str(), &sent["redirect_uri"]), ("oaiapp_1", &first["redirect_uri"]));

    fake.answers.lock().unwrap().remove(TOKEN);
    let (again, second) = sign_in(&fake, &chatgpt, ALL, |q| format!("code=c&state={}", q["state"])).await;
    again.unwrap();
    assert_eq!(second["client_id"], "oaiapp_1");
    assert!(second.contains_key("id_token_hint") && !second.contains_key("agent_name_hint"));
    assert_eq!(first["ext_agent_host_id"], second["ext_agent_host_id"]);
}

#[tokio::test]
async fn bad_answers_connect_nothing() {
    type Answer = fn(&HashMap<String, String>) -> String;
    let cases: [(&str, Answer, &str); 5] = [
        (ALL, |_| "code=c&state=forged&client_id=oaiapp_1".into(), "didn't match"),
        (ALL, |q| format!("error=access_denied&state={}", q["state"]), "declined"),
        (ALL, |q| format!("code=c&state={}", q["state"]), "didn't finish registering"),
        (ALL, |q| format!("code=c&state={}&client_id=oaiapp_other", q["state"]), "didn't check out"),
        ("openid email", good, "didn't allow"),
    ];
    for (scope, answer, message) in cases {
        let (fake, dir) = (Fake::start().await, tempfile::tempdir().unwrap());
        let chatgpt = fake.client(&dir);
        let fail = sign_in(&fake, &chatgpt, scope, answer).await.0.err().unwrap();
        assert!(fail.message.contains(message), "{}", fail.message);
        assert!(!chatgpt.account().is_some_and(|a| a.signed_in()));
    }
}

fn saved(chatgpt: &Chatgpt, expires_at: u64) {
    let account = Account {
        email: None, issuer: String::new(), subject: "user-1".into(), client_id: "oaiapp_1".into(), id_token: "i".into(),
        access_token: "access-0".into(), refresh_token: "refresh-0".into(), expires_at, scopes: vec![],
    };
    chatgpt.store.save_account(&account).unwrap();
}

#[tokio::test]
async fn requests_that_need_a_new_token_share_one_refresh() {
    let (fake, dir) = (Fake::start().await, tempfile::tempdir().unwrap());
    let chatgpt = fake.client(&dir);
    saved(&chatgpt, now() + 10);
    fake.answer(TOKEN, 200, fake.tokens("i2", ALL, 3600));
    let (a, b, c) = tokio::join!(chatgpt.access(), chatgpt.access(), chatgpt.access());
    assert_eq!([a.unwrap(), b.unwrap(), c.unwrap()], ["access-1"; 3]);
    assert_eq!(fake.requests(TOKEN).len(), 1);
    assert_eq!(chatgpt.account().unwrap().refresh_token, "refresh-1");
}

#[tokio::test]
async fn an_ended_sign_in_is_cleared_but_an_outage_keeps_it() {
    let (fake, dir) = (Fake::start().await, tempfile::tempdir().unwrap());
    let chatgpt = fake.client(&dir);
    saved(&chatgpt, 0);
    fake.answer(TOKEN, 503, "{}".into());
    fake.answer(TOKEN, 400, json!({"error": "invalid_grant"}).to_string());
    assert!(chatgpt.access().await.unwrap_err().retry.is_some());
    assert!(chatgpt.account().unwrap().signed_in());
    assert_eq!(chatgpt.access().await.unwrap_err().kind, FailKind::SignIn);
    let account = chatgpt.account().unwrap();
    assert!(!account.signed_in() && account.client_id == "oaiapp_1");
}

#[tokio::test]
async fn answers_stream_and_limits_are_explained() {
    let (fake, dir) = (Fake::start().await, tempfile::tempdir().unwrap());
    let chatgpt = fake.client(&dir);
    saved(&chatgpt, now() + 3600);
    fake.answer("/v1/models", 200, json!({"models": [
        {"slug": "gpt-a", "display_name": "GPT A", "visibility": "list", "supported_reasoning_levels": [{"effort": "low"}]},
        {"slug": "gpt-hidden", "display_name": "Hidden", "visibility": "hide"}]}).to_string());
    let models = chatgpt.models().await.unwrap();
    assert_eq!(models.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(), ["GPT A"]);

    let event = |v: Value| format!("event: {}\ndata: {v}\n\n", v["type"].as_str().unwrap());
    let delta = |t: &str| event(json!({"type": "response.output_text.delta", "delta": t}));
    let failed = |code: &str| event(json!({"type": "response.failed", "response": {"error": {"code": code, "message": "m"}}}));
    let path = "/v1/responses";
    fake.answer(path, 200, delta("Hel") + &delta("lo") + &event(json!({"type": "response.completed"})));
    fake.answer(path, 200, delta("Hel") + &failed("subscription_sharing_usage_limit_exceeded"));
    fake.answer(path, 200, delta("Hel"));
    fake.answer(path, 401, json!({"detail": "no"}).to_string());

    let prompt = Prompt {
        system: "Be brief.".into(),
        turns: vec![Turn { user: true, text: "hi".into() }, Turn { user: false, text: "hey".into() }, Turn { user: true, text: "go".into() }],
        ..Prompt::quick("", String::new())
    };
    let seen = StdMutex::new(String::new());
    assert_eq!(chatgpt.ask("gpt-a", &prompt, &|t| seen.lock().unwrap().push_str(t)).await.unwrap(), "Hello");
    assert_eq!(*seen.lock().unwrap(), "Hello");
    let sent: Value = serde_json::from_str(&fake.requests(path)[0]).unwrap();
    assert_eq!(sent, json!({"model": "gpt-a", "instructions": "Be brief.", "store": false, "stream": true,
        "reasoning": {"effort": "low"}, "input": [{"role": "user", "content": "hi"},
        {"role": "assistant", "content": "hey"}, {"role": "user", "content": "go"}]}));

    assert_eq!(chatgpt.ask("gpt-a", &prompt, &|_| {}).await.unwrap_err().kind, FailKind::Limit);
    assert!(chatgpt.ask("gpt-a", &prompt, &|_| {}).await.unwrap_err().message.contains("dropped"));
    assert_eq!(chatgpt.ask("gpt-a", &prompt, &|_| {}).await.unwrap_err().kind, FailKind::SignIn);
}

#[tokio::test]
async fn signing_out_revokes_and_forgets_the_tokens() {
    let (fake, dir) = (Fake::start().await, tempfile::tempdir().unwrap());
    let chatgpt = fake.client(&dir);
    saved(&chatgpt, now() + 3600);
    fake.answer("/api/accounts/oauth/revoke", 200, String::new());
    assert!(chatgpt.sign_out().await.unwrap());
    assert!(fake.requests("/api/accounts/oauth/revoke")[0].contains("token=refresh-0"));
    let file = std::fs::read_to_string(dir.path().join("chatgpt.json")).unwrap();
    assert!(!file.contains("refresh-0") && !file.contains("access-0") && file.contains("oaiapp_1"));
}
