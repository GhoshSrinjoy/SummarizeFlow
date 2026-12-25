//! One way to ask any model for text, whichever of the three sources it comes from.

pub mod chatgpt;
pub mod claude;
pub mod local;

use crate::store::Store;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Local,
    Chatgpt,
    Claude,
}

#[derive(Clone, Debug, Serialize)]
pub struct Model {
    pub id: String,
    pub name: String,
    /// Set when choosing this model means something the user should know, such as text leaving
    /// the computer.
    pub note: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Prompt {
    pub system: String,
    pub turns: Vec<Turn>,
    pub depth: Depth,
    /// About how many tokens the answer needs at the very most. Small models don't always stop by
    /// themselves.
    pub most: Option<usize>,
    /// Set after an answer that was no use, so that the next one is different.
    pub again: bool,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Turn {
    pub user: bool,
    pub text: String,
}

impl Prompt {
    pub fn quick(system: &str, text: String) -> Self {
        Self { depth: Depth::Quick, ..Self::thorough(system.into(), vec![Turn { user: true, text }]) }
    }
    pub fn thorough(system: String, turns: Vec<Turn>) -> Self {
        Self { system, turns, depth: Depth::Thorough, most: None, again: false }
    }
}

/// How much a model should think before it writes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Depth {
    Quick,
    Thorough,
}

/// What a source can take, so the work is cut to fit it.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub at_once: usize,
    /// Small files are sent together up to this many characters.
    pub batch: usize,
    /// A file longer than this is read in parts.
    pub piece: usize,
    /// The most text to put in one request.
    pub context: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum FailKind {
    /// No local model server is answering.
    Offline,
    SignIn,
    /// The ChatGPT plan's limit was reached.
    Limit,
    Cancelled,
    Other,
}

/// What was wrong with a request that is worth making in another way.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Flaw {
    /// More text than the model can take at once.
    TooLong,
    /// The answer didn't come to an end.
    RanOn,
}

#[derive(Clone, Debug, Serialize)]
pub struct Fail {
    pub kind: FailKind,
    pub message: String,
    /// Set when the same request may work after this long.
    #[serde(skip)]
    pub retry: Option<Duration>,
    #[serde(skip)]
    pub flaw: Option<Flaw>,
}

impl Fail {
    pub fn new(kind: FailKind, message: impl Into<String>) -> Self {
        Self { kind, message: message.into(), retry: None, flaw: None }
    }
    pub fn other(message: impl Into<String>) -> Self {
        Self::new(FailKind::Other, message)
    }
    pub fn cancelled() -> Self {
        Self::new(FailKind::Cancelled, "Stopped.")
    }
    pub fn after(mut self, wait: Duration) -> Self {
        self.retry = Some(wait);
        self
    }
    pub fn flawed(mut self, flaw: Flaw) -> Self {
        self.flaw = Some(flaw);
        self
    }
}

impl From<String> for Fail {
    fn from(message: String) -> Self {
        Self::other(message)
    }
}

pub type OnText<'a> = &'a (dyn Fn(&str) + Send + Sync);

/// A chosen source and model, ready to use.
#[derive(Clone)]
pub enum Engine {
    Local(local::Local),
    Chatgpt(chatgpt::Chatgpt, String),
    Claude(claude::Claude, String),
}

impl Engine {
    /// Names the source and model together. Cached summaries are kept under this.
    pub fn id(&self) -> String {
        match self {
            Self::Local(local) => local.entry.id.clone(),
            Self::Chatgpt(_, model) => format!("chatgpt/{model}"),
            Self::Claude(_, model) => format!("claude/{model}"),
        }
    }

    pub fn limits(&self) -> Limits {
        match self {
            Self::Local(local) => local.limits(),
            _ => Limits { at_once: 6, batch: 40_000, piece: 200_000, context: 300_000 },
        }
    }

    /// Gets the model ready to answer. One on this computer may have to be loaded first, and only then is
    /// it known how much text it can take at once.
    pub async fn ready(mut self, stop: &CancellationToken) -> Result<Self, Fail> {
        if let Self::Local(local) = &mut self {
            tokio::select! {
                biased;
                _ = stop.cancelled() => return Err(Fail::cancelled()),
                done = local.ready() => done?,
            }
        }
        Ok(self)
    }

    /// Sends the prompt, passing text to `on_text` as it arrives, and returns all of it.
    /// Waits and tries again on a passing failure, unless some text was already shown.
    pub async fn ask(&self, prompt: &Prompt, stop: &CancellationToken, on_text: OnText<'_>) -> Result<String, Fail> {
        let started = std::sync::atomic::AtomicBool::new(false);
        let forward = |text: &str| {
            started.store(true, std::sync::atomic::Ordering::Relaxed);
            on_text(text)
        };
        let mut tries = 0;
        loop {
            let call = async {
                match self {
                    Self::Local(local) => local.ask(prompt, &forward).await,
                    Self::Chatgpt(chatgpt, model) => chatgpt.ask(model, prompt, &forward).await,
                    Self::Claude(claude, model) => claude.ask(model, prompt, &forward).await,
                }
            };
            let result = tokio::select! {
                biased;
                _ = stop.cancelled() => return Err(Fail::cancelled()),
                r = call => r,
            };
            match result {
                Ok(text) if text.trim().is_empty() => return Err(Fail::other("The model returned nothing.")),
                Ok(text) => return Ok(text),
                Err(fail) => {
                    let Some(wait) = fail.retry else { return Err(fail) };
                    if tries == 3 || started.load(std::sync::atomic::Ordering::Relaxed) {
                        return Err(fail);
                    }
                    tokio::select! {
                        _ = stop.cancelled() => return Err(Fail::cancelled()),
                        _ = tokio::time::sleep(wait.min(Duration::from_secs(60)) * 2u32.pow(tries)) => {}
                    }
                    tries += 1;
                }
            }
        }
    }
}

/// Everything needed to reach each source.
#[derive(Clone)]
pub struct Providers {
    pub local: local::Servers,
    pub chatgpt: chatgpt::Chatgpt,
    pub claude: claude::Claude,
    store: Store,
    /// The model each source falls back to, so that asking doesn't fetch the list every time.
    fallback: Arc<Mutex<HashMap<Source, String>>>,
}

impl Providers {
    pub fn new(store: Store) -> Self {
        // No overall timeout: a long answer is fine as long as text keeps coming.
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(300))
            .user_agent(concat!("SummarizeFlow/", env!("CARGO_PKG_VERSION")))
            .build()
            .expect("TLS is available");
        Self {
            local: local::Servers::new(http.clone()),
            chatgpt: chatgpt::Chatgpt::new(http, store.clone()),
            claude: claude::Claude::new(store.clone()),
            store,
            fallback: Default::default(),
        }
    }

    pub async fn models(&self, source: Source) -> Result<Vec<Model>, Fail> {
        match source {
            Source::Local => Ok(self.local.models().await?.iter().map(local::Entry::describe).collect()),
            Source::Chatgpt => self.chatgpt.models().await,
            Source::Claude => self.claude.models().await,
        }
    }

    /// A different account may have different models.
    pub fn account_changed(&self, source: Source) {
        self.fallback.lock().unwrap().remove(&source);
        self.store.update_settings(|s| {
            s.models.remove(&source);
        });
    }

    /// The chosen source with its chosen model, or a sensible model if none was chosen or the
    /// chosen one is gone.
    pub async fn engine(&self) -> Result<Engine, Fail> {
        let settings = self.store.settings();
        let source = settings.source.unwrap_or(Source::Local);
        let wanted = settings.models.get(&source);
        if source == Source::Local {
            let entries = self.local.models().await?;
            let entry = entries
                .iter()
                .find(|e| Some(&e.id) == wanted)
                .or_else(|| self.local.preferred(&entries))
                .ok_or_else(|| Fail::new(FailKind::Offline, "No local model is installed yet."))?;
            return Ok(Engine::Local(self.local.with(entry.clone())));
        }
        let model = match wanted {
            Some(model) => model.clone(),
            None => {
                let known = self.fallback.lock().unwrap().get(&source).cloned();
                match known {
                    Some(model) => model,
                    None => {
                        let models = self.models(source).await?;
                        let model = preferred(source, &models)
                            .ok_or_else(|| Fail::other("This account has no models available."))?;
                        self.fallback.lock().unwrap().insert(source, model.id.clone());
                        model.id.clone()
                    }
                }
            }
        };
        Ok(match source {
            Source::Claude => Engine::Claude(self.claude.clone(), model),
            _ => Engine::Chatgpt(self.chatgpt.clone(), model),
        })
    }
}

/// The model to use until the user picks one.
pub fn preferred(source: Source, models: &[Model]) -> Option<&Model> {
    match source {
        Source::Claude => models.iter().find(|m| m.id == claude::DEFAULT_MODEL).or(models.first()),
        _ => models.first(),
    }
}

/// Splits a byte stream into lines, holding back a line until all of it has arrived.
#[derive(Default)]
pub struct Lines(Vec<u8>);

impl Lines {
    pub fn push(&mut self, bytes: &[u8]) -> Vec<String> {
        self.0.extend_from_slice(bytes);
        let Some(end) = self.0.iter().rposition(|b| *b == b'\n') else { return vec![] };
        let rest = self.0.split_off(end + 1);
        let done = std::mem::replace(&mut self.0, rest);
        String::from_utf8_lossy(&done).lines().map(str::to_string).collect()
    }
}

/// The JSON in a server-sent `data:` line, if this is one.
pub fn sse_data(line: &str) -> Option<serde_json::Value> {
    serde_json::from_str(line.strip_prefix("data:")?.trim()).ok()
}

pub fn network(error: reqwest::Error) -> Fail {
    let what = if error.is_timeout() { "The connection timed out." } else { "Can't connect. Check your internet connection." };
    Fail::other(what).after(Duration::from_secs(2))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_survive_any_split_even_inside_a_character() {
        let all = "data: é1\ndata: 2\r\n\ntail".as_bytes();
        for cut in 0..all.len() {
            let mut lines = Lines::default();
            let mut got = lines.push(&all[..cut]);
            got.extend(lines.push(&all[cut..]));
            assert_eq!(got, ["data: é1", "data: 2", ""]);
        }
    }
}
