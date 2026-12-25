//! Models on this computer, through Ollama or LM Studio.

use super::{network, sse_data, Depth, Fail, FailKind, Limits, Lines, Model, OnText, Prompt};
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::time::Duration;

/// Ollama's own default is far smaller and it drops what doesn't fit without saying so. This stays
/// the same for every request because changing it makes Ollama load the model again.
const OLLAMA_CONTEXT: usize = 16_384;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Ollama,
    LmStudio,
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub id: String,
    kind: Kind,
    /// The name the server knows it by.
    model: String,
    bytes: u64,
    /// Ollama can also pass requests on to its cloud. Those models are not on this computer.
    pub cloud: bool,
    thinks: bool,
    /// A mixture of experts uses only part of itself for each word, so it writes several times
    /// faster than an ordinary model of the same size.
    mixture: bool,
    loaded: bool,
    context: usize,
}

impl Entry {
    pub fn describe(&self) -> Model {
        let name = self.model.strip_suffix(":latest").unwrap_or(&self.model).to_string();
        let note = if self.cloud {
            Some("Runs in Ollama's cloud".into())
        } else if self.bytes > 0 {
            Some(format!("{:.1} GB", self.bytes as f64 / 1e9))
        } else {
            None
        };
        Model { id: self.id.clone(), name, note }
    }
}

#[derive(Clone)]
pub struct Servers {
    http: reqwest::Client,
    ollama: String,
    lmstudio: String,
    /// How much memory this computer has, in bytes.
    memory: u64,
}

impl Servers {
    pub fn new(http: reqwest::Client) -> Self {
        let mut system = sysinfo::System::new();
        system.refresh_memory();
        Self {
            http,
            ollama: ollama_address(std::env::var("OLLAMA_HOST").ok()),
            lmstudio: "http://127.0.0.1:1234".into(),
            memory: system.total_memory(),
        }
    }

    pub async fn models(&self) -> Result<Vec<Entry>, Fail> {
        let (ollama, loaded, lmstudio) = tokio::join!(
            self.get(format!("{}/api/tags", self.ollama)),
            self.get(format!("{}/api/ps", self.ollama)),
            self.get(format!("{}/api/v0/models", self.lmstudio)),
        );
        if ollama.is_none() && lmstudio.is_none() {
            return Err(Fail::new(FailKind::Offline, "No local model server is running."));
        }
        let running: Vec<String> = list(&loaded, "models").iter().filter_map(|m| text(m, "name")).collect();
        let mut entries: Vec<Entry> = list(&ollama, "models").iter().filter_map(|m| ollama_entry(m, &running)).collect();
        entries.extend(list(&lmstudio, "data").iter().filter_map(lmstudio_entry));
        entries.sort_by_key(|e| e.cloud);
        Ok(entries)
    }

    pub fn preferred<'a>(&self, entries: &'a [Entry]) -> Option<&'a Entry> {
        preferred(entries, self.memory)
    }

    pub fn with(&self, entry: Entry) -> Local {
        Local { servers: self.clone(), entry }
    }

    async fn get(&self, url: String) -> Option<Value> {
        if !answers(&url).await {
            return None;
        }
        let response = self.http.get(url).timeout(Duration::from_secs(3)).send().await.ok()?;
        response.error_for_status().ok()?.json().await.ok()
    }
}

/// Windows spends two seconds retrying before it reports that nothing is listening on this
/// computer. A server that is here answers at once, so don't wait for that.
async fn answers(url: &str) -> bool {
    let Ok(url) = url::Url::parse(url) else { return false };
    let (Some(host), Some(port)) = (url.host_str(), url.port_or_known_default()) else { return false };
    let here = ["127.0.0.1", "localhost", "[::1]"].contains(&host);
    let wait = Duration::from_millis(if here { 250 } else { 3_000 });
    let connect = tokio::net::TcpStream::connect((host.trim_matches(['[', ']']), port));
    matches!(tokio::time::timeout(wait, connect).await, Ok(Ok(_)))
}

fn list<'a>(value: &'a Option<Value>, key: &str) -> &'a [Value] {
    value.as_ref().and_then(|v| v[key].as_array()).map_or(&[], Vec::as_slice)
}

fn text(value: &Value, key: &str) -> Option<String> {
    value[key].as_str().map(str::to_string)
}

fn ollama_address(host: Option<String>) -> String {
    let host = host.unwrap_or_default();
    let host = host.trim().trim_end_matches('/');
    if host.is_empty() {
        return "http://127.0.0.1:11434".into();
    }
    let url = if host.contains("://") { host.to_string() } else { format!("http://{host}") };
    // 0.0.0.0 is where a server listens, not somewhere a client can connect on every system.
    let url = url.replace("//0.0.0.0", "//127.0.0.1");
    let has_port = url.rsplit_once(':').is_some_and(|(_, p)| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()));
    if has_port || url.starts_with("https://") { url } else { format!("{url}:11434") }
}

fn ollama_entry(m: &Value, running: &[String]) -> Option<Entry> {
    let model = text(m, "name")?;
    let can = |what: &str| m["capabilities"].as_array().is_some_and(|c| c.iter().any(|v| v == what));
    // Older versions of Ollama don't list capabilities; there, only the name gives it away.
    let writes = if m["capabilities"].is_array() { can("completion") } else { !model.contains("embed") };
    writes.then(|| Entry {
        id: format!("ollama/{model}"),
        kind: Kind::Ollama,
        bytes: m["size"].as_u64().unwrap_or(0),
        cloud: m["remote_host"].as_str().is_some_and(|h| !h.is_empty()) || model.ends_with("cloud"),
        thinks: can("thinking"),
        mixture: m["details"]["family"].as_str().is_some_and(|f| f.contains("moe") || f == "gptoss"),
        loaded: running.contains(&model),
        context: m["details"]["context_length"].as_u64().map_or(OLLAMA_CONTEXT, |c| (c as usize).min(OLLAMA_CONTEXT)),
        model,
    })
}

fn lmstudio_entry(m: &Value) -> Option<Entry> {
    let model = text(m, "id")?;
    if m["type"].as_str().is_some_and(|t| t.starts_with("embedding")) {
        return None;
    }
    Some(Entry {
        id: format!("lmstudio/{model}"),
        kind: Kind::LmStudio,
        bytes: 0,
        cloud: false,
        thinks: false,
        mixture: false,
        loaded: m["state"] == "loaded",
        context: m["loaded_context_length"].as_u64().unwrap_or(4_096) as usize,
        model,
    })
}

/// Best guess until the user chooses, for speed first: one that's already loaded, then a mixture of
/// experts, then the largest that fits a typical graphics card, then the smallest. Models made for
/// one narrow job come last. One that would take most of the computer's `memory` is a last resort.
fn preferred(entries: &[Entry], memory: u64) -> Option<&Entry> {
    let here = || entries.iter().filter(|e| !e.cloud);
    let fits = |e: &&Entry, most: u64| e.bytes < most.min(memory / 4 * 3);
    let general = |e: &&Entry| !["ocr", "function", "guard", "med"].iter().any(|n| e.model.contains(n));
    here()
        .filter(general)
        .find(|e| e.loaded)
        .or_else(|| here().filter(general).filter(|e| e.mixture && fits(e, 26_000_000_000)).max_by_key(|e| e.bytes))
        .or_else(|| here().filter(general).filter(|e| fits(e, 10_000_000_000)).max_by_key(|e| e.bytes))
        .or_else(|| here().filter(general).min_by_key(|e| e.bytes))
        .or_else(|| here().max_by_key(|e| e.bytes))
}

#[derive(Clone)]
pub struct Local {
    servers: Servers,
    pub entry: Entry,
}

impl Local {
    pub fn limits(&self) -> Limits {
        // About three characters to a token for code, keeping a quarter free for the answer.
        let context = self.entry.context * 3 * 3 / 4;
        Limits { at_once: 2, batch: context / 3, context }
    }

    pub async fn ask(&self, prompt: &Prompt, on_text: OnText<'_>) -> Result<String, Fail> {
        let e = &self.entry;
        // The quarter that `limits` keeps free. Without a limit, a small model that starts repeating
        // itself never stops.
        let most = e.context / 4;
        let mut messages = vec![json!({"role": "system", "content": prompt.system})];
        messages.extend(prompt.turns.iter().map(|t| {
            json!({"role": if t.user { "user" } else { "assistant" }, "content": t.text})
        }));

        let (url, body) = match e.kind {
            Kind::Ollama => {
                let mut body = json!({
                    "model": e.model, "messages": messages, "stream": true, "keep_alive": "5m",
                    "options": {"temperature": 0, "num_ctx": e.context, "num_predict": most},
                });
                // Reasoning first would make every summary several times slower.
                if e.thinks {
                    body["think"] = if e.model.starts_with("gpt-oss") { json!("low") } else { json!(false) };
                }
                (format!("{}/api/chat", self.servers.ollama), body)
            }
            Kind::LmStudio => (
                format!("{}/v1/chat/completions", self.servers.lmstudio),
                json!({"model": e.model, "messages": messages, "stream": true, "temperature": 0, "max_tokens": most}),
            ),
        };

        let response = self.servers.http.post(url).json(&body).send().await.map_err(|error| {
            if error.is_connect() {
                Fail::new(FailKind::Offline, "The local model server stopped.")
            } else {
                network(error)
            }
        })?;
        let status = response.status();
        if !status.is_success() {
            let body: Value = response.json().await.unwrap_or_default();
            return Err(explain(status.as_u16(), &body));
        }

        let mut answer = String::new();
        let mut cut_off = false;
        let mut lines = Lines::default();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            for line in lines.push(&chunk.map_err(network)?) {
                let (event, delta) = match e.kind {
                    Kind::Ollama => {
                        let Ok(event) = serde_json::from_str::<Value>(&line) else { continue };
                        let delta = event["message"]["content"].as_str().unwrap_or("").to_string();
                        (event, delta)
                    }
                    Kind::LmStudio => {
                        let Some(event) = sse_data(&line) else { continue };
                        let delta = event["choices"][0]["delta"]["content"].as_str().unwrap_or("").to_string();
                        (event, delta)
                    }
                };
                cut_off |= event["done_reason"] == "length" || event["choices"][0]["finish_reason"] == "length";
                if !event["error"].is_null() {
                    return Err(explain(500, &event));
                }
                if !delta.is_empty() {
                    answer.push_str(&delta);
                    on_text(&delta);
                }
            }
        }
        // Someone reading along can use what there is. A summary that ran on is of no use.
        if cut_off && prompt.depth == Depth::Quick {
            return Err(Fail::other("The model kept writing without finishing. A larger one may do better."));
        }
        Ok(answer)
    }
}

fn explain(status: u16, body: &Value) -> Fail {
    let error = &body["error"];
    let said = error.as_str().or(error["message"].as_str()).unwrap_or("no reason given");
    match status {
        401 | 403 => Fail::other(format!("Ollama's cloud needs you to sign in. Run `ollama signin`. ({said})")),
        429 | 503 => Fail::other(format!("The model server is busy: {said}")).after(Duration::from_secs(3)),
        _ => Fail::other(format!("The local model failed: {said}")),
    }
}

/// Starts Ollama if it's installed, and waits until it answers.
pub async fn start_ollama(servers: &Servers) -> Result<(), Fail> {
    let program = crate::find_program("ollama", &ollama_places())
        .ok_or_else(|| Fail::new(FailKind::Offline, "Ollama isn't installed on this computer."))?;
    crate::quiet_command(&program)
        .arg("serve")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| Fail::other(format!("Couldn't start Ollama: {e}")))?;
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(250)).await;
        if servers.get(format!("{}/api/version", servers.ollama)).await.is_some() {
            return Ok(());
        }
    }
    Err(Fail::new(FailKind::Offline, "Ollama started but isn't answering yet. Try again in a moment."))
}

pub fn ollama_installed() -> bool {
    crate::find_program("ollama", &ollama_places()).is_some()
}

fn ollama_places() -> Vec<String> {
    let mut places = vec![
        "/usr/local/bin/ollama".to_string(),
        "/opt/homebrew/bin/ollama".into(),
        "/usr/bin/ollama".into(),
        "/Applications/Ollama.app/Contents/Resources/ollama".into(),
    ];
    if let Ok(dir) = std::env::var("LOCALAPPDATA") {
        places.push(format!(r"{dir}\Programs\Ollama\ollama.exe"));
    }
    places
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB: u64 = 1 << 30;

    #[test]
    fn ollama_host_in_every_form_people_write_it() {
        for (given, expected) in [
            (None, "http://127.0.0.1:11434"),
            (Some("0.0.0.0"), "http://127.0.0.1:11434"),
            (Some("0.0.0.0:9000"), "http://127.0.0.1:9000"),
            (Some("http://box:11434/"), "http://box:11434"),
            (Some("https://models.example"), "https://models.example"),
        ] {
            assert_eq!(ollama_address(given.map(String::from)), expected);
        }
    }

    #[tokio::test]
    async fn a_summary_that_never_ends_is_cut_off_and_refused() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ollama = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut asked = vec![];
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buffer = vec![0; 8_192];
                let mut read = 0;
                while !buffer[..read].ends_with(b"}") {
                    read += stream.read(&mut buffer[read..]).await.unwrap();
                }
                asked.push(String::from_utf8_lossy(&buffer[..read]).into_owned());
                let body = "{\"message\":{\"content\":\"again again\"}}\n{\"done\":true,\"done_reason\":\"length\"}\n";
                let reply = format!("HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}", body.len());
                stream.write_all(reply.as_bytes()).await.unwrap();
            }
            asked
        });
        let mut servers = Servers::new(reqwest::Client::new());
        servers.ollama = ollama;
        let entry = ollama_entry(&json!({"name": "tiny", "size": 1, "capabilities": ["completion"]}), &[]).unwrap();
        let model = servers.with(entry);
        let mut prompt = Prompt::quick("Be brief.", "Hello".into());
        assert_eq!(model.ask(&prompt, &|_| {}).await.unwrap_err().kind, FailKind::Other);
        // Someone reading along has already seen this much, so it stays.
        prompt.depth = Depth::Thorough;
        assert_eq!(model.ask(&prompt, &|_| {}).await.unwrap(), "again again");
        assert!(server.await.unwrap().iter().all(|r| r.contains("\"num_predict\":4096")));
    }

    #[test]
    fn cloud_models_are_labelled_and_never_the_default() {
        let models = [
            json!({"name": "glm:cloud", "size": 300, "remote_host": "https://ollama.com", "capabilities": ["completion"]}),
            json!({"name": "embed", "size": 600_000_000, "capabilities": ["embedding"]}),
            json!({"name": "tiny", "size": 1_000_000_000u64, "capabilities": ["completion"]}),
            json!({"name": "small:latest", "size": 8_000_000_000u64, "capabilities": ["completion"]}),
            json!({"name": "big", "size": 19_000_000_000u64, "capabilities": ["completion", "thinking"]}),
            json!({"name": "huge", "size": 90_000_000_000u64, "capabilities": ["completion"]}),
        ];
        let entries: Vec<Entry> = models.iter().filter_map(|m| ollama_entry(m, &[])).collect();
        assert_eq!(entries.len(), 5);
        assert_eq!(entries[0].describe().note.unwrap(), "Runs in Ollama's cloud");
        assert_eq!(entries[2].describe().name, "small");
        assert_eq!(preferred(&entries, 32 * GB).unwrap().model, "small:latest");
        assert_eq!(preferred(&entries[3..], 32 * GB).unwrap().model, "big");
        let mixture = json!({"name": "moe", "size": 23_000_000_000u64, "capabilities": ["completion"], "details": {"family": "qwen35moe"}});
        let entries: Vec<Entry> = models.iter().chain([&mixture]).filter_map(|m| ollama_entry(m, &[])).collect();
        assert_eq!(preferred(&entries, 32 * GB).unwrap().model, "moe");
        assert_eq!(preferred(&entries, 16 * GB).unwrap().model, "small:latest");
        assert_eq!(preferred(&entries, 8 * GB).unwrap().model, "tiny");
        let loaded: Vec<Entry> = models.iter().chain([&mixture]).filter_map(|m| ollama_entry(m, &["big".into()])).collect();
        assert_eq!(preferred(&loaded, 32 * GB).unwrap().model, "big");
        assert!(preferred(&entries[..1], 32 * GB).is_none());
    }
}
