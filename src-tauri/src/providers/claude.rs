//! Claude, through Anthropic's own SDK. It is billed to a Claude Console account: either an API key
//! saved here, or the browser sign-in made by Anthropic's `ant auth login`.
//!
//! Anthropic doesn't let other apps use a Claude.ai (Pro or Max) sign-in, so this one doesn't.
//! https://code.claude.com/docs/en/legal-and-compliance

use super::{Depth, Fail, FailKind, Model, OnText, Prompt};
use crate::store::Store;
use anthropic::credentials::profiles::ConfigDir;
use anthropic::error::ErrorCode;
use anthropic::types::beta::messages::{
    BetaEffortLevel, BetaFallbacksParam, BetaMessageParam, BetaOutputConfig, BetaStopReason, MessageCreateParams,
};
use anthropic::types::models::ModelListParams;
use anthropic::{ApiErrorKind, CallError, Client, StreamError};
use serde::Serialize;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const DEFAULT_MODEL: &str = "claude-opus-5-6";

/// Models that may decline a request for safety and can hand it to another model in the same call.
const WITH_FALLBACK: &[&str] = &[
    "claude-fable-5-2", "claude-fable-5-1", "claude-opus-5-6", "claude-opus-5-5", "claude-opus-5",
    "claude-sonnet-5-6", "claude-sonnet-5-5",
];

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Access {
    None,
    /// An API key saved in this app.
    Key,
    /// A key in this computer's environment.
    Environment,
    /// The browser sign-in made by `ant auth login`.
    Login,
}

#[derive(Clone)]
pub struct Claude {
    store: Store,
    /// Models that take no effort setting, learned from the model list.
    no_effort: Arc<Mutex<HashSet<String>>>,
    #[cfg(test)]
    client: Option<Client>,
}

impl Claude {
    pub fn new(store: Store) -> Self {
        Self {
            store,
            no_effort: Default::default(),
            #[cfg(test)]
            client: None,
        }
    }

    pub fn access(&self) -> Access {
        if self.store.claude_key().is_some() {
            return Access::Key;
        }
        let set = |name| std::env::var(name).is_ok_and(|v| !v.trim().is_empty());
        if set("ANTHROPIC_API_KEY") || set("ANTHROPIC_AUTH_TOKEN") {
            return Access::Environment;
        }
        let login = ConfigDir::from_env().ok().and_then(|dir| {
            let name = dir.active_profile().ok()?;
            dir.load(&name).ok()?;
            dir.path().join("credentials").join(format!("{name}.json")).exists().then_some(())
        });
        if login.is_some() { Access::Login } else { Access::None }
    }

    fn client(&self) -> Result<Client, Fail> {
        #[cfg(test)]
        if let Some(client) = &self.client {
            return Ok(client.clone());
        }
        match self.access() {
            Access::None => Err(Fail::new(FailKind::SignIn, "Connect Claude to use it.")),
            Access::Key => with_key(&self.store.claude_key().unwrap_or_default()),
            _ => Client::from_env().map_err(|e| Fail::new(FailKind::SignIn, e.to_string())),
        }
    }

    pub async fn models(&self) -> Result<Vec<Model>, Fail> {
        let client = self.client()?;
        let mut pages = client.models().list(ModelListParams::new()).auto_pager();
        let mut models = vec![];
        let mut no_effort = HashSet::new();
        while let Some(m) = pages.try_next().await.map_err(explain)? {
            if m.capabilities.as_ref().is_some_and(|c| !c.effort.supported) {
                no_effort.insert(m.id.clone());
            }
            models.push(Model { id: m.id, name: m.display_name, note: None });
        }
        *self.no_effort.lock().unwrap() = no_effort;
        Ok(models)
    }

    /// Checks a key with a request that costs nothing, and keeps it only if it works.
    pub async fn save_key(&self, key: &str) -> Result<(), Fail> {
        let client = with_key(key)?;
        client.models().list(ModelListParams::new()).await.map_err(|e| match explain(e) {
            fail if fail.kind == FailKind::SignIn => Fail::new(FailKind::SignIn, "Claude didn't accept that key. Check that you copied all of it."),
            fail => fail,
        })?;
        Ok(self.store.save_claude_key(key)?)
    }

    pub async fn ask(&self, model: &str, prompt: &Prompt, on_text: OnText<'_>) -> Result<String, Fail> {
        let client = self.client()?;
        let turns: Vec<BetaMessageParam> = prompt
            .turns
            .iter()
            .map(|t| if t.user { BetaMessageParam::user(t.text.as_str()) } else { BetaMessageParam::assistant(t.text.as_str()) })
            .collect();
        let mut params = MessageCreateParams::new(model, turns, 32_000).system(prompt.system.as_str());
        if !self.no_effort.lock().unwrap().contains(model) {
            let effort = match prompt.depth {
                Depth::Quick => BetaEffortLevel::Low,
                Depth::Thorough => BetaEffortLevel::Medium,
            };
            params = params.output_config(BetaOutputConfig::new().effort(effort));
        }
        if WITH_FALLBACK.contains(&model) {
            params = params.add_beta("server-side-fallback-2026-07-01").fallbacks(BetaFallbacksParam::Default);
        }

        let mut stream = client.beta().messages().create_stream(params).accumulate().await.map_err(explain)?;
        while let Some(event) = stream.try_next().await.map_err(explain_stream)? {
            if let Some(text) = event.text_delta() {
                on_text(text);
            }
        }
        let message = stream.final_message().await.map_err(explain_stream)?;
        match message.stop_reason {
            Some(BetaStopReason::Refusal) => Err(Fail::other("Claude declined to answer this one.")),
            Some(BetaStopReason::MaxTokens) => Err(Fail::other("Claude's answer was too long to finish. Ask for less at once.")),
            _ => Ok(message.text().to_string()),
        }
    }
}

fn with_key(key: &str) -> Result<Client, Fail> {
    Client::new(key).map_err(|e| Fail::new(FailKind::SignIn, format!("That key can't be used: {e}")))
}

// The SDK has already waited and retried by the time these are returned, so none are marked for
// another try.

fn explain(error: CallError) -> Fail {
    match &error {
        CallError::Api(e) => reason(e.kind(), e.error_code(), e.message()),
        CallError::Timeout(_) => Fail::other("The connection to Claude timed out."),
        CallError::Connection(_) => Fail::other("Can't reach Claude. Check your internet connection."),
        _ => Fail::other(format!("Claude couldn't answer: {error}")),
    }
}

fn explain_stream(error: StreamError) -> Fail {
    match &error {
        StreamError::Event(e) => reason(e.kind(), None, e.message()),
        StreamError::Timeout(_) | StreamError::Connection(_) => {
            Fail::other("The connection to Claude dropped.").after(Duration::from_secs(2))
        }
        _ => Fail::other(format!("Claude couldn't answer: {error}")),
    }
}

fn reason(kind: ApiErrorKind, _code: Option<&ErrorCode>, said: Option<&str>) -> Fail {
    let said = said.unwrap_or("no reason given");
    match kind {
        ApiErrorKind::Authentication => Fail::new(FailKind::SignIn, "Claude didn't accept the sign-in. Connect it again."),
        ApiErrorKind::RateLimit | ApiErrorKind::Overloaded => Fail::other(format!("Claude is busy: {said}")),
        _ => Fail::other(format!("Claude couldn't answer: {said}")),
    }
}

// ---- Browser sign-in through `ant` ------------------------------------------------------------

/// Anthropic's `ant`, if installed. The Java build tool Apache Ant has the same name.
pub async fn find_ant() -> Option<std::path::PathBuf> {
    let home = std::env::var(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).unwrap_or_default();
    let places = [
        format!("{home}/.local/bin/ant"),
        format!("{home}/go/bin/{}", if cfg!(windows) { "ant.exe" } else { "ant" }),
        "/opt/homebrew/bin/ant".into(),
        "/usr/local/bin/ant".into(),
    ];
    let program = crate::find_program("ant", &places)?;
    let mut command = tokio::process::Command::from(crate::quiet_command(&program));
    let output = command.arg("--version").kill_on_drop(true).output();
    let output = tokio::time::timeout(Duration::from_secs(5), output).await.ok()?.ok()?;
    let said = String::from_utf8_lossy(&output.stdout).to_lowercase();
    (output.status.success() && !said.contains("apache")).then_some(program)
}

/// Runs `ant auth login`, which opens the browser at Anthropic and stores the result itself.
pub async fn browser_sign_in() -> Result<(), Fail> {
    let program = find_ant().await.ok_or_else(|| Fail::other("Browser sign-in needs Anthropic's ant tool."))?;
    let mut command = tokio::process::Command::from(crate::quiet_command(&program));
    let run = command.args(["auth", "login"]).kill_on_drop(true).output();
    let output = tokio::time::timeout(Duration::from_secs(330), run)
        .await
        .map_err(|_| Fail::new(FailKind::SignIn, "Sign-in timed out. Try again when you're ready."))?
        .map_err(|e| Fail::other(format!("Couldn't run ant: {e}")))?;
    if output.status.success() {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&output.stderr);
    let last = said.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("no reason given");
    Err(Fail::new(FailKind::SignIn, format!("Claude sign-in didn't finish: {last}")))
}

#[cfg(test)]
mod tests {
    use super::super::{Prompt, Turn};
    use super::*;
    use anthropic::transport::mock::MockHttpClient;
    use serde_json::json;

    fn claude(api: &MockHttpClient) -> Claude {
        let mut claude = Claude::new(Store::new(std::env::temp_dir().join("summarizeflow-unused")));
        claude.client = Some(api.client());
        claude
    }

    fn events(stop: &str) -> Vec<(&'static str, serde_json::Value)> {
        let start = json!({"type": "message_start", "message": {"id": "m", "type": "message", "role": "assistant",
            "model": DEFAULT_MODEL, "content": [], "stop_reason": null, "stop_sequence": null,
            "usage": {"input_tokens": 1, "output_tokens": 1}}});
        let delta = |t: &str| json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": t}});
        vec![
            ("message_start", start),
            ("content_block_start", json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}})),
            ("content_block_delta", delta("Hel")),
            ("content_block_delta", delta("lo")),
            ("content_block_stop", json!({"type": "content_block_stop", "index": 0})),
            ("message_delta", json!({"type": "message_delta", "delta": {"stop_reason": stop, "stop_sequence": null}, "usage": {"output_tokens": 2}})),
            ("message_stop", json!({"type": "message_stop"})),
        ]
    }

    #[tokio::test]
    async fn streams_and_sends_what_the_model_accepts() {
        let api = MockHttpClient::new();
        api.push_events(events("end_turn"));
        let seen = Mutex::new(String::new());
        let prompt = Prompt {
            system: "Be brief.".into(),
            turns: vec![
                Turn { user: true, text: "hi".into() },
                Turn { user: false, text: "yes?".into() },
                Turn { user: true, text: "say hello".into() },
            ],
            ..Prompt::quick("", String::new())
        };
        let answer = claude(&api).ask(DEFAULT_MODEL, &prompt, &|t| seen.lock().unwrap().push_str(t)).await.unwrap();
        assert_eq!((answer.as_str(), seen.lock().unwrap().as_str()), ("Hello", "Hello"));

        let request = api.last_request();
        let body = request.json();
        assert_eq!(body["output_config"]["effort"], "low");
        assert_eq!(body["fallbacks"], "default");
        assert_eq!(body["messages"][1]["role"], "assistant");
        assert!(body.get("temperature").is_none() && body.get("thinking").is_none());
        assert!(request.header("anthropic-beta").unwrap().contains("server-side-fallback-2026-07-01"));
    }

    #[tokio::test]
    async fn a_refusal_is_not_an_answer() {
        let api = MockHttpClient::new();
        api.push_events(events("refusal"));
        let fail = claude(&api).ask(DEFAULT_MODEL, &Prompt::quick("s", "x".into()), &|_| {}).await.unwrap_err();
        assert_eq!(fail.message, "Claude declined to answer this one.");
    }

    #[tokio::test]
    async fn a_bad_key_asks_to_connect_again() {
        let api = MockHttpClient::new();
        api.push_json(401u16, json!({"type": "error", "error": {"type": "authentication_error", "message": "no"}}).to_string());
        assert_eq!(claude(&api).models().await.unwrap_err().kind, FailKind::SignIn);
    }
}
