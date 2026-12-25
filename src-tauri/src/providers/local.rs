//! Models on this computer, through Ollama or LM Studio.

use super::{network, sse_data, Depth, Fail, FailKind, Flaw, Limits, Lines, Model, OnText, Prompt};
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::time::Duration;

/// How many tokens of context to ask Ollama for when it isn't known how much memory there is.
const USUAL: usize = 16_384;
/// With less, too little of a file is seen at once to say anything about it.
const SMALLEST: usize = 8_192;
/// More would only make small models lose track.
const LARGEST: usize = 32_768;
/// Graphics memory to leave free, in bytes. If there is less, Ollama moves part of the model out of it,
/// which makes it several times slower.
const RESERVE: u64 = 2 << 30;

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
    /// The most tokens it can take, or what it was loaded with in LM Studio.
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
        let context = if entry.kind == Kind::Ollama { entry.context.min(USUAL) } else { entry.context };
        Local { servers: self.clone(), entry, context }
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
        context: m["details"]["context_length"].as_u64().map_or(usize::MAX, |c| c as usize),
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

/// How much graphics memory is free, in bytes, if there is a way to tell.
async fn graphics_memory() -> Option<u64> {
    let places = [r"C:\Windows\System32\nvidia-smi.exe".to_string(), "/usr/bin/nvidia-smi".into()];
    if let Some(program) = crate::find_program("nvidia-smi", &places) {
        let mut command = tokio::process::Command::from(crate::quiet_command(&program));
        let answer = command.args(["--query-gpu=memory.free", "--format=csv,noheader,nounits"]).kill_on_drop(true).output();
        if let Ok(Ok(answer)) = tokio::time::timeout(Duration::from_secs(3), answer).await {
            let free: u64 = String::from_utf8_lossy(&answer.stdout).lines().filter_map(|l| l.trim().parse::<u64>().ok()).sum();
            if free > 0 {
                return Some(free << 20);
            }
        }
    }
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        // Graphics and everything else share one memory there, and graphics may have two thirds of it.
        let mut system = sysinfo::System::new();
        system.refresh_memory();
        return Some(system.available_memory().min(system.total_memory() / 3 * 2));
    }
    // AMD cards on Linux.
    let read = |card: usize, what: &str| -> Option<u64> {
        std::fs::read_to_string(format!("/sys/class/drm/card{card}/device/mem_info_vram_{what}")).ok()?.trim().parse().ok()
    };
    (0..4).filter_map(|card| read(card, "total")?.checked_sub(read(card, "used")?)).max()
}

/// How much memory each token of context takes, from what Ollama knows about the model.
fn per_token(info: &Value) -> Option<u64> {
    let kind = info["general.architecture"].as_str()?;
    let get = |key: &str| &info[format!("{kind}.{key}")];
    let number = |key: &str| get(key).as_u64();
    let layers = number("block_count")?;
    let heads = number("attention.head_count")?.max(1);
    let shared = number("attention.head_count_kv").unwrap_or(heads);
    let width = number("embedding_length").unwrap_or(0) / heads;
    let size = number("attention.key_length").unwrap_or(width) + number("attention.value_length").unwrap_or(width);
    // Many layers of newer models only look back a little way, whatever the context. If it isn't said
    // which do, at least half of them can be counted on.
    let full = match get("attention.sliding_window_pattern").as_array() {
        Some(short) => short.iter().filter(|s| **s == false).count() as u64,
        None if number("attention.sliding_window").is_some_and(|w| w > 0) => layers.div_ceil(2),
        None => layers,
    };
    Some(full * shared * size * 2).filter(|&n| n > 0)
}

/// The largest context that leaves the whole model in graphics memory.
fn fitting(free: u64, model: u64, per_token: u64) -> usize {
    let tokens = free.saturating_sub(model + RESERVE) / per_token;
    (tokens as usize / 4_096 * 4_096).clamp(SMALLEST, LARGEST)
}

/// Whether a text ends in the same passage over and over.
fn going_in_circles(text: &str) -> bool {
    const LONG_ENOUGH: usize = 200;
    let text = text.as_bytes();
    (1..=600).any(|step| {
        let span = LONG_ENOUGH.max(step * 3);
        let Some(end) = text.len().checked_sub(span).map(|from| &text[from..]) else { return false };
        end[step..] == end[..span - step]
    })
}

#[derive(Clone)]
pub struct Local {
    servers: Servers,
    pub entry: Entry,
    /// How many tokens it can take at once. This stays the same for every request, because changing it
    /// makes Ollama load the model again.
    context: usize,
}

impl Local {
    pub fn limits(&self) -> Limits {
        // About three characters to a token for code, keeping a quarter free for the answer.
        let context = self.context.min(LARGEST) * 3 * 3 / 4;
        Limits { at_once: 2, batch: (context / 3).min(14_000), piece: context.min(48_000), context }
    }

    /// Loads the model, with as much context as there is graphics memory for.
    pub async fn ready(&mut self) -> Result<(), Fail> {
        let Entry { model, kind, cloud, bytes, context: own, .. } = self.entry.clone();
        if kind != Kind::Ollama || cloud {
            return Ok(());
        }
        let address = |what: &str| format!("{}/api/{what}", self.servers.ollama);
        let (running, installed) = tokio::join!(self.servers.get(address("ps")), self.servers.get(address("tags")));
        let running = list(&running, "models");
        let loaded = running.iter().find(|m| m["name"] == model).and_then(|m| m["context_length"].as_u64());
        if let Some(size) = loaded.filter(|&size| size as usize >= USUAL.min(own)) {
            self.context = size as usize;
            return Ok(());
        }
        let here = ["127.0.0.1", "localhost", "[::1]"].iter().any(|h| self.servers.ollama.contains(h));
        // Ollama unloads its other models if it needs their room.
        let others: u64 = list(&installed, "models").iter().filter(|m| running.iter().any(|r| r["name"] == m["name"])).filter_map(|m| m["size"].as_u64()).sum();
        let free = if here { graphics_memory().await.map(|free| free + others) } else { None };
        let about = self.post("show", &json!({"model": model})).await.unwrap_or_default();
        self.context = match (free, per_token(&about["model_info"])) {
            (Some(free), Some(each)) => fitting(free, bytes, each),
            _ => USUAL,
        }
        .min(own);
        // Loading can fail for no lasting reason, and it does if the memory was needed elsewhere after all.
        let mut tries = 0;
        while let Err(fail) = self.post("generate", &json!({"model": model, "keep_alive": "5m", "options": {"num_ctx": self.context}})).await {
            tries += 1;
            if fail.retry.is_none() || tries == 5 {
                return Err(fail);
            }
            if tries % 2 == 0 {
                self.context = (self.context / 2).max(SMALLEST.min(own));
            }
        }
        Ok(())
    }

    async fn post(&self, what: &str, body: &Value) -> Result<Value, Fail> {
        let response = self.servers.http.post(format!("{}/api/{what}", self.servers.ollama)).json(body).send().await.map_err(stopped)?;
        let status = response.status();
        // Without a prompt, the answer to `generate` is one short line.
        let answer: Value = response.json().await.unwrap_or_default();
        match status.is_success() {
            true if answer["error"].is_null() => Ok(answer),
            true => Err(explain(500, &answer)),
            false => Err(explain(status.as_u16(), &answer)),
        }
    }

    pub async fn ask(&self, prompt: &Prompt, on_text: OnText<'_>) -> Result<String, Fail> {
        let e = &self.entry;
        // `limits` keeps a quarter free. Without a limit, a small model that loses its way never stops.
        let most = prompt.most.unwrap_or(usize::MAX).min(self.context / 4);
        let temperature = if prompt.again { 0.4 } else { 0.0 };
        let mut messages = vec![json!({"role": "system", "content": prompt.system})];
        messages.extend(prompt.turns.iter().map(|t| {
            json!({"role": if t.user { "user" } else { "assistant" }, "content": t.text})
        }));

        let (url, body) = match e.kind {
            Kind::Ollama => {
                let mut body = json!({
                    "model": e.model, "messages": messages, "stream": true, "keep_alive": "5m",
                    "options": {"temperature": temperature, "num_ctx": self.context, "num_predict": most},
                    // Older versions leave out what doesn't fit, without saying so.
                    "truncate": false,
                });
                // Reasoning first would make every summary several times slower.
                if e.thinks {
                    body["think"] = if e.model.starts_with("gpt-oss") { json!("low") } else { json!(false) };
                }
                (format!("{}/api/chat", self.servers.ollama), body)
            }
            Kind::LmStudio => (
                format!("{}/v1/chat/completions", self.servers.lmstudio),
                json!({"model": e.model, "messages": messages, "stream": true, "temperature": temperature, "max_tokens": most}),
            ),
        };

        let response = self.servers.http.post(url).json(&body).send().await.map_err(stopped)?;
        let status = response.status();
        if !status.is_success() {
            let body: Value = response.json().await.unwrap_or_default();
            return Err(explain(status.as_u16(), &body));
        }

        let mut answer = String::new();
        let mut ran_on = false;
        let mut lines = Lines::default();
        let mut stream = response.bytes_stream();
        'answer: while let Some(chunk) = stream.next().await {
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
                ran_on |= event["done_reason"] == "length" || event["choices"][0]["finish_reason"] == "length";
                if !event["error"].is_null() {
                    return Err(explain(500, &event));
                }
                if !delta.is_empty() {
                    answer.push_str(&delta);
                    on_text(&delta);
                    if going_in_circles(&answer) {
                        // Closing the connection makes the server stop as well.
                        ran_on = true;
                        break 'answer;
                    }
                }
            }
        }
        // Someone reading along can use what there is.
        if ran_on && prompt.depth == Depth::Quick {
            return Err(Fail::other("The model kept writing without finishing. A larger one may do better.").flawed(Flaw::RanOn));
        }
        Ok(answer)
    }
}

fn stopped(error: reqwest::Error) -> Fail {
    if error.is_connect() { Fail::new(FailKind::Offline, "The local model server stopped.") } else { network(error) }
}

fn explain(status: u16, body: &Value) -> Fail {
    let error = &body["error"];
    let said = error.as_str().or(error["message"].as_str()).unwrap_or("no reason given");
    let too_long = said.contains("context") && ["exceed", "longer than"].iter().any(|w| said.contains(w));
    // The rest is for whoever wrote the server.
    let said = crate::summarize::clip(said.lines().next().unwrap_or(said), 200);
    match status {
        _ if too_long => Fail::other("That's more text than this model can read at once.").flawed(Flaw::TooLong),
        401 | 403 => Fail::other(format!("Ollama's cloud needs you to sign in. Run `ollama signin`. ({said})")),
        429 | 503 => Fail::other(format!("The model server is busy: {said}")).after(Duration::from_secs(3)),
        // The part of Ollama that runs the model can crash while loading it, and be fine the next time.
        500.. if said.contains("terminated") || said.contains("load") => {
            Fail::other(format!("Ollama couldn't load this model: {said}")).after(Duration::from_secs(1))
        }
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

    /// Stands in for Ollama: gives these answers, one after the other, and returns what it was asked.
    async fn server(answers: Vec<(u16, &'static str)>) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut asked = vec![];
            for (status, body) in answers {
                let mut buffer = vec![0; 8_192];
                // `get` first knocks to see whether anyone is there.
                let (mut stream, mut read) = loop {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    match stream.read(&mut buffer).await {
                        Ok(read) if read > 0 => break (stream, read),
                        _ => {}
                    }
                };
                while buffer.starts_with(b"POST") && !buffer[..read].ends_with(b"}") {
                    read += stream.read(&mut buffer[read..]).await.unwrap();
                }
                asked.push(String::from_utf8_lossy(&buffer[..read]).into_owned());
                let reply = format!("HTTP/1.1 {status} X\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}", body.len());
                stream.write_all(reply.as_bytes()).await.unwrap();
            }
            asked
        });
        (address, server)
    }

    fn tiny(ollama: String) -> Local {
        let mut servers = Servers::new(reqwest::Client::new());
        servers.ollama = ollama;
        servers.with(ollama_entry(&json!({"name": "tiny", "size": 1, "capabilities": ["completion"]}), &[]).unwrap())
    }

    #[tokio::test]
    async fn a_summary_that_never_ends_is_cut_off_and_refused() {
        let endless = "{\"message\":{\"content\":\"again again\"}}\n{\"done\":true,\"done_reason\":\"length\"}\n";
        let (address, server) = server(vec![(200, endless), (200, endless)]).await;
        let model = tiny(address);
        let mut prompt = Prompt::quick("Be brief.", "Hello".into());
        assert_eq!(model.ask(&prompt, &|_| {}).await.unwrap_err().flaw, Some(Flaw::RanOn));
        // Someone reading along has already seen this much, so it stays.
        prompt.depth = Depth::Thorough;
        assert_eq!(model.ask(&prompt, &|_| {}).await.unwrap(), "again again");
        assert!(server.await.unwrap().iter().all(|r| r.contains("\"num_predict\":4096")));
    }

    #[tokio::test]
    async fn loading_is_tried_again_after_a_crash() {
        let crash = "{\"error\":\"llama-server process has terminated: exit status 0xc0000409\\nCUDA error\"}";
        // What is running and what is installed are asked for at the same time.
        let (address, server) = server(vec![(200, "{}"), (200, "{}"), (200, "{}"), (500, crash), (500, crash), (200, "{\"done\":true}")]).await;
        let mut model = tiny(address);
        model.ready().await.unwrap();
        let asked = server.await.unwrap();
        assert!(asked[2].starts_with("POST /api/show"));
        // It isn't known how much this model needs. After two crashes it gets half of the usual.
        let sizes = [16_384, 16_384, 8_192];
        assert!(asked[3..].iter().zip(sizes).all(|(r, n)| r.contains(&format!("\"num_ctx\":{n}"))), "{asked:?}");
        assert_eq!(model.context, 8_192);
    }

    #[tokio::test]
    async fn a_model_that_is_loaded_stays_as_it_is() {
        let running = "{\"models\":[{\"name\":\"tiny\",\"context_length\":24576}]}";
        let (address, server) = server(vec![(200, running), (200, running)]).await;
        let mut model = tiny(address);
        model.ready().await.unwrap();
        assert_eq!((model.context, server.await.unwrap().len()), (24_576, 2));
    }

    #[test]
    fn context_is_what_the_memory_has_room_for() {
        // gemma3:4b, which looks far back in some of its layers only.
        let info = json!({"general.architecture": "g", "g.block_count": 34, "g.attention.head_count": 8, "g.attention.head_count_kv": 4,
            "g.attention.key_length": 256, "g.attention.value_length": 256, "g.attention.sliding_window": 1024, "g.embedding_length": 2560});
        let each = per_token(&info).unwrap();
        assert_eq!(each, 17 * 4 * 512 * 2);
        assert_eq!(fitting(24 * GB, 3 * GB, each), LARGEST);
        assert_eq!(fitting(6 * GB, 3 * GB, each), 12_288);
        assert_eq!(fitting(4 * GB, 3 * GB, each), SMALLEST);
        // An older kind of model: every layer looks all the way back, and the sizes follow from the width.
        let info = json!({"general.architecture": "l", "l.block_count": 32, "l.attention.head_count": 32, "l.attention.head_count_kv": 8, "l.embedding_length": 4096});
        assert_eq!(per_token(&info), Some(32 * 8 * 256 * 2));
        assert_eq!(per_token(&json!({"general.architecture": "x"})), None);
    }

    #[test]
    fn notices_a_model_going_in_circles() {
        let passage = "This file also defines a helper that reads the settings and passes them on to the next function. ";
        assert!(going_in_circles(&format!("It starts well. {}", passage.repeat(3))));
        assert!(going_in_circles(&format!("Yes{}", "!".repeat(300))));
        assert!(!going_in_circles(&format!("It starts well. {}", passage.repeat(2))));
        let rows: String = (0..60).map(|n| format!("| {n} | no | no |\n")).collect();
        assert!(!going_in_circles(&rows));
    }

    #[test]
    fn knows_a_text_that_is_too_long_from_other_failures() {
        for said in ["the prompt is longer than the context length", "request (40046 tokens) exceeds the available context size (8192 tokens)"] {
            assert_eq!(explain(400, &json!({"error": said})).flaw, Some(Flaw::TooLong));
        }
        let crash = explain(500, &json!({"error": "llama-server process has terminated: exit status 2"}));
        assert!(crash.flaw.is_none() && crash.retry.is_some());
        assert!(explain(500, &json!({"error": "no such thing"})).retry.is_none());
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
