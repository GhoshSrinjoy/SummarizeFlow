//! Settings, sign-ins and cached summaries on disk, in the app's own data folder.

use crate::providers::chatgpt::Account;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Which of `Source` is in use.
    pub source: Option<crate::providers::Source>,
    /// The model last chosen for each source.
    pub models: HashMap<crate::providers::Source, String>,
    /// Where the bubble was left, in physical pixels.
    pub bubble: Option<(i32, i32)>,
    pub last_folder: Option<PathBuf>,
    /// The first ChatGPT sign-in shows a notice about plan usage, once.
    pub plan_notice_seen: bool,
}

/// Summaries by model, then by the hash of the file's text.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Cache {
    pub files: HashMap<String, HashMap<String, String>>,
    /// By model: the fingerprint of the project it describes, and the overview.
    pub overviews: HashMap<String, (String, String)>,
}

#[derive(Clone)]
pub struct Store {
    dir: PathBuf,
}

const KEYCHAIN: &str = "SummarizeFlow";

impl Store {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    pub fn settings(&self) -> Settings {
        self.read("settings.json").unwrap_or_default()
    }

    pub fn update_settings(&self, change: impl FnOnce(&mut Settings)) {
        let mut settings = self.settings();
        change(&mut settings);
        let _ = self.write("settings.json", &settings);
    }

    pub fn account(&self) -> Option<Account> {
        self.read("chatgpt.json")
    }

    pub fn save_account(&self, account: &Account) -> Result<(), String> {
        self.write("chatgpt.json", account)
            .map_err(|e| format!("Couldn't save the ChatGPT sign-in: {e}"))
    }

    /// An opaque name for this computer, made once. OpenAI asks for it at sign-in.
    pub fn host_id(&self) -> String {
        if let Some(id) = self.read::<String>("host.json") {
            return id;
        }
        let mut b: [u8; 16] = rand::random();
        b[6] = (b[6] & 0x0f) | 0x40;
        b[8] = (b[8] & 0x3f) | 0x80;
        let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
        let id = format!(
            "urn:uuid:{}-{}-{}-{}-{}",
            &hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..]
        );
        let _ = self.write("host.json", &id);
        id
    }

    // The Claude key goes in the system keychain. Some Linux desktops have none, and there it goes
    // in a file only this user can read. (ChatGPT's tokens always use a file: together they are
    // larger than Windows Credential Manager accepts.)

    pub fn claude_key(&self) -> Option<String> {
        keyring::Entry::new(KEYCHAIN, "claude-api-key")
            .and_then(|e| e.get_password())
            .ok()
            .or_else(|| self.read("claude.json"))
    }

    pub fn save_claude_key(&self, key: &str) -> Result<(), String> {
        let saved = keyring::Entry::new(KEYCHAIN, "claude-api-key").and_then(|e| e.set_password(key));
        if saved.is_err() {
            return self.write("claude.json", &key).map_err(|e| format!("Couldn't save the key: {e}"));
        }
        Ok(())
    }

    pub fn delete_claude_key(&self) {
        let _ = keyring::Entry::new(KEYCHAIN, "claude-api-key").and_then(|e| e.delete_credential());
        let _ = std::fs::remove_file(self.dir.join("claude.json"));
    }

    pub fn cache(&self, root: &Path) -> Cache {
        self.read(&cache_name(root)).unwrap_or_default()
    }

    pub fn save_cache(&self, root: &Path, cache: &Cache) {
        let _ = self.write(&cache_name(root), cache);
    }

    fn read<T: DeserializeOwned>(&self, name: &str) -> Option<T> {
        serde_json::from_slice(&std::fs::read(self.dir.join(name)).ok()?).ok()
    }

    /// Writes beside the target and renames, so a crash never leaves half a file.
    fn write<T: Serialize>(&self, name: &str, value: &T) -> std::io::Result<()> {
        let path = self.dir.join(name);
        std::fs::create_dir_all(path.parent().unwrap_or(&self.dir))?;
        let temp = path.with_extension(format!("{:08x}.tmp", rand::random::<u32>()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let result = options
            .open(&temp)
            .and_then(|mut f| f.write_all(&serde_json::to_vec(value)?).and_then(|_| f.sync_all()))
            .and_then(|_| std::fs::rename(&temp, &path));
        if result.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        result
    }
}

fn cache_name(root: &Path) -> String {
    let id = blake3::hash(root.to_string_lossy().as_bytes()).to_hex();
    format!("summaries/{}.json", &id[..24])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_id_is_a_stable_v4_uuid() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().into());
        let id = store.host_id();
        assert_eq!(id, store.host_id());
        assert!(regex::Regex::new(r"^urn:uuid:[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$")
            .unwrap()
            .is_match(&id));
    }

    #[test]
    fn settings_survive_and_leave_no_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().into());
        store.update_settings(|s| s.bubble = Some((5, 6)));
        store.update_settings(|s| s.plan_notice_seen = true);
        assert_eq!(store.settings().bubble, Some((5, 6)));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
