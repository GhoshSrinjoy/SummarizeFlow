//! Reads a folder into memory: which files matter, what they say, and how they depend on each other.

use ignore::WalkBuilder;
use regex::Regex;
use serde::Serialize;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

/// Anything larger is data, not something a person would want read line by line.
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;

const SKIP_DIRS: &[&str] = &[
    ".git", ".hg", ".svn", "node_modules", "__pycache__", ".venv", "venv", ".tox", ".mypy_cache",
    ".pytest_cache", ".ruff_cache", ".next", ".nuxt", ".gradle", ".idea", ".terraform", ".cache",
];

const BINARY_EXT: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "avif", "bmp", "ico", "icns", "tif", "tiff", "psd", "svg",
    "mp3", "wav", "flac", "ogg", "m4a", "mp4", "mov", "mkv", "avi", "webm", "woff", "woff2", "ttf",
    "otf", "eot", "zip", "gz", "tgz", "bz2", "xz", "7z", "rar", "jar", "war", "exe", "dll", "so",
    "dylib", "a", "o", "obj", "lib", "pdb", "class", "pyc", "pyd", "wasm", "pdf", "doc", "docx",
    "xls", "xlsx", "ppt", "pptx", "sqlite", "db", "onnx", "pt", "pth", "safetensors", "gguf", "npy",
    "npz", "pkl", "parquet", "bin", "dat", "iso", "dmg", "msi",
];

const GENERATED: &[&str] = &[
    "package-lock.json", "npm-shrinkwrap.json", "yarn.lock", "pnpm-lock.yaml", "bun.lock", "bun.lockb",
    "cargo.lock", "poetry.lock", "pipfile.lock", "uv.lock", "composer.lock", "gemfile.lock", "go.sum",
    "flake.lock", "packages.lock.json",
];

#[derive(Clone, Debug)]
pub struct FileNode {
    /// Path relative to the project root, always with forward slashes.
    pub rel: String,
    pub text: String,
    pub hash: String,
    /// Files in this project that this one imports.
    pub imports: Vec<usize>,
    /// How many files in this project import this one.
    pub used_by: usize,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Skipped {
    pub binary: usize,
    pub generated: usize,
    pub too_large: usize,
    pub unreadable: usize,
    /// Files that look like credentials. Never read into a prompt; named so the user can see it.
    pub secret: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct Project {
    pub root: PathBuf,
    pub name: String,
    pub files: Vec<FileNode>,
    /// Indexes into `files`, dependencies before the files that use them.
    pub order: Vec<usize>,
    pub links: usize,
    pub skipped: Skipped,
}

enum Read {
    Text(String),
    Binary,
    Generated,
    Secret,
    Unreadable,
}

pub fn scan(root: &Path) -> Result<Project, String> {
    let root = root
        .canonicalize()
        .map_err(|_| format!("Can't open {}", root.display()))?;
    if !root.is_dir() {
        return Err(format!("{} is a file. Choose a folder.", display_path(&root)));
    }

    // A folder that is itself ignored by a parent repository would come back empty, so in that
    // case look again without the parent's rules.
    let mut paths = walk(&root, true);
    if paths.is_empty() {
        paths = walk(&root, false);
    }
    paths.sort_by(|a, b| a.1.cmp(&b.1));

    let mut skipped = Skipped::default();
    let mut to_read = Vec::with_capacity(paths.len());
    for (path, rel, size) in paths {
        match by_name(&rel) {
            Some(Read::Secret) => skipped.secret.push(rel),
            Some(Read::Generated) => skipped.generated += 1,
            Some(_) => skipped.binary += 1,
            None if size > MAX_FILE_BYTES => skipped.too_large += 1,
            None => to_read.push((path, rel)),
        }
    }

    let mut files = Vec::with_capacity(to_read.len());
    for (rel, read) in read_all(to_read) {
        match read {
            Read::Text(text) => files.push(FileNode {
                hash: blake3::hash(text.as_bytes()).to_hex().to_string(),
                rel,
                text,
                imports: vec![],
                used_by: 0,
            }),
            Read::Binary => skipped.binary += 1,
            Read::Generated => skipped.generated += 1,
            Read::Secret => skipped.secret.push(rel),
            Read::Unreadable => skipped.unreadable += 1,
        }
    }

    let links = link(&mut files);
    let order = dependency_order(&files);
    let name = root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| display_path(&root));
    Ok(Project { root, name, files, order, links, skipped })
}

/// Windows' canonical paths start with `\\?\`, which nobody wants to read.
pub fn display_path(path: &Path) -> String {
    let s = path.to_string_lossy();
    if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{unc}");
    }
    s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
}

fn walk(root: &Path, parents: bool) -> Vec<(PathBuf, String, u64)> {
    WalkBuilder::new(root)
        .hidden(false)
        .parents(parents)
        .require_git(false)
        .filter_entry(|e| {
            let dir = e.file_type().is_some_and(|t| t.is_dir());
            !(dir && e.depth() > 0 && SKIP_DIRS.contains(&e.file_name().to_string_lossy().as_ref()))
        })
        .build()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
        .filter_map(|e| {
            let rel = e.path().strip_prefix(root).ok()?;
            let rel = rel.to_string_lossy().replace('\\', "/");
            let size = e.metadata().map(|m| m.len()).unwrap_or(0);
            Some((e.into_path(), rel, size))
        })
        .collect()
}

fn by_name(rel: &str) -> Option<Read> {
    let name = rel.rsplit('/').next().unwrap_or(rel).to_lowercase();
    let ext = name.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    let sample = ["example", "sample", "template", "dist"].contains(&ext);
    let env = name == ".env" || (name.starts_with(".env.") && !sample);
    if env
        || ["pem", "key", "p12", "pfx", "jks", "keystore", "kdbx"].contains(&ext)
        || ["id_rsa", "id_dsa", "id_ecdsa", "id_ed25519", ".netrc", "_netrc", ".pgpass", ".htpasswd",
            "credentials.json", "auth.json", "secrets.json", "secrets.yaml", "secrets.yml",
            "secrets.toml"]
            .contains(&name.as_str())
    {
        return Some(Read::Secret);
    }
    if GENERATED.contains(&name.as_str())
        || [".min.js", ".min.css", ".map"].iter().any(|s| name.ends_with(s))
    {
        return Some(Read::Generated);
    }
    BINARY_EXT.contains(&ext).then_some(Read::Binary)
}

fn read_all(paths: Vec<(PathBuf, String)>) -> Vec<(String, Read)> {
    let workers = std::thread::available_parallelism().map_or(4, |n| n.get()).min(16);
    let size = paths.len().div_ceil(workers).max(1);
    std::thread::scope(|s| {
        let handles: Vec<_> = paths
            .chunks(size)
            .map(|chunk| {
                s.spawn(move || {
                    chunk
                        .iter()
                        .map(|(path, rel)| (rel.clone(), read_text(path, rel)))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        handles.into_iter().flat_map(|h| h.join().unwrap_or_default()).collect()
    })
}

fn read_text(path: &Path, rel: &str) -> Read {
    let Ok(bytes) = std::fs::read(path) else { return Read::Unreadable };
    let Some(text) = decode(&bytes) else { return Read::Binary };
    // Windows ends a line with two characters. For a model, the extra one is a token in every line.
    let text = text.replace("\r\n", "\n");
    if text.contains("-----BEGIN") && text.contains("PRIVATE KEY-----") && text.len() < 16_384 {
        return Read::Secret;
    }
    let lines = text.lines().count().max(1);
    if text.len() > 20_000 && text.len() / lines > 1_000 {
        return Read::Generated;
    }
    if rel.ends_with(".ipynb") {
        return Read::Text(notebook_source(&text).unwrap_or(text));
    }
    Read::Text(text)
}

/// UTF-8, or UTF-16 with a byte-order mark (what older Windows tools write). `None` is binary.
fn decode(bytes: &[u8]) -> Option<String> {
    let utf16 = |rest: &[u8], unit: fn([u8; 2]) -> u16| {
        let units: Vec<u16> = rest.chunks_exact(2).map(|c| unit([c[0], c[1]])).collect();
        String::from_utf16_lossy(&units)
    };
    match bytes {
        [0xFF, 0xFE, rest @ ..] => return Some(utf16(rest, u16::from_le_bytes)),
        [0xFE, 0xFF, rest @ ..] => return Some(utf16(rest, u16::from_be_bytes)),
        _ => {}
    }
    if bytes.iter().take(8_192).any(|b| *b == 0) {
        return None;
    }
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    Some(String::from_utf8_lossy(bytes).into_owned())
}

/// A notebook is mostly saved output; the cells are what the author wrote.
fn notebook_source(json: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    let cells = value.get("cells")?.as_array()?;
    let mut out = String::new();
    for cell in cells {
        let source = match cell.get("source")? {
            serde_json::Value::Array(lines) => lines.iter().filter_map(|l| l.as_str()).collect::<String>(),
            other => other.as_str()?.to_string(),
        };
        let kind = cell.get("cell_type").and_then(|t| t.as_str()).unwrap_or("cell");
        out.push_str(&format!("[{kind}]\n{source}\n\n"));
    }
    Some(out)
}

// ---- Imports ---------------------------------------------------------------------------------

macro_rules! re {
    ($name:ident, $pattern:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($pattern).unwrap());
    };
}
re!(JS, r#"(?:\bfrom\s*|\bimport\s*\(?\s*|\brequire\s*\(\s*)['"](\.{1,2}/[^'"]+)['"]"#);
re!(PY_FROM, r"(?m)^\s*from\s+(\.*[\w.]*)\s+import\s+(?:\(([^)]*)\)|([\w \t,*]+))");
re!(PY_IMPORT, r"(?m)^\s*import\s+([\w., ]+)");
re!(RS_MOD, r"(?m)^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*;");
re!(RS_USE, r"\bcrate::(\w+(?:::\w+)*)");
re!(C_INCLUDE, r#"(?m)^\s*#\s*include\s*"([^"]+)""#);
re!(JVM, r"(?m)^\s*import\s+(?:static\s+)?([\w.]+)");
re!(GO, r#"(?m)^\s*(?:import\s+)?(?:\w+\s+)?"([\w.\-/]+/[\w.\-]+)"\s*$"#);
re!(WEB, r#"(?:src|href)\s*=\s*["']([^"'#?:]+)["']"#);

/// Fills in `imports` and `used_by`, returning how many links were found.
fn link(files: &mut [FileNode]) -> usize {
    let index: HashMap<String, usize> =
        files.iter().enumerate().map(|(i, f)| (f.rel.clone(), i)).collect();
    let mut by_base: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, f) in files.iter().enumerate() {
        by_base.entry(base(&f.rel)).or_default().push(i);
    }

    let found: Vec<Vec<usize>> = files
        .iter()
        .enumerate()
        .map(|(i, f)| {
            let mut out = imports_of(f, &index, &by_base, files);
            out.remove(&i);
            out.into_iter().collect()
        })
        .collect();

    let mut links = 0;
    for (i, targets) in found.into_iter().enumerate() {
        links += targets.len();
        for &t in &targets {
            files[t].used_by += 1;
        }
        files[i].imports = targets;
    }
    links
}

fn imports_of(
    file: &FileNode,
    index: &HashMap<String, usize>,
    by_base: &HashMap<&str, Vec<usize>>,
    files: &[FileNode],
) -> BTreeSet<usize> {
    let mut out = BTreeSet::new();
    let dir = parent(&file.rel);
    let ext = file.rel.rsplit('.').next().unwrap_or("").to_lowercase();
    let text = &file.text;
    let first = |out: &mut BTreeSet<usize>, tries: &[String]| -> bool {
        let hit = tries.iter().find_map(|t| index.get(t.as_str()));
        out.extend(hit);
        hit.is_some()
    };

    match ext.as_str() {
        "js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs" | "mts" | "cts" | "vue" | "svelte" | "astro" => {
            for c in JS.captures_iter(text) {
                let Some(target) = join(dir, &c[1]) else { continue };
                let stem = target.strip_suffix(".js").or(target.strip_suffix(".jsx")).unwrap_or(&target);
                let mut tries = vec![target.clone()];
                for e in ["ts", "tsx", "js", "jsx", "mjs", "cjs", "vue", "svelte", "json"] {
                    tries.push(format!("{stem}.{e}"));
                }
                for e in ["ts", "tsx", "js", "jsx"] {
                    tries.push(format!("{target}/index.{e}"));
                }
                first(&mut out, &tries);
            }
        }
        "py" | "pyi" | "ipynb" => {
            let mut resolve = |module: &str| -> bool {
                let dots = module.chars().take_while(|c| *c == '.').count();
                let path = module[dots..].replace('.', "/");
                // Relative imports start from this package; absolute ones from any folder above.
                let mut bases = vec![];
                let mut at = Some(dir);
                if dots > 0 {
                    for _ in 1..dots {
                        at = at.and_then(|d| (!d.is_empty()).then(|| parent(d)));
                    }
                    bases.extend(at);
                } else {
                    while let Some(d) = at {
                        bases.push(d);
                        at = (!d.is_empty()).then(|| parent(d));
                    }
                }
                let tries: Vec<String> = bases
                    .iter()
                    .filter_map(|b| join(b, &path))
                    .flat_map(|p| {
                        let init = if p.is_empty() { "__init__.py".into() } else { format!("{p}/__init__.py") };
                        [format!("{p}.py"), init]
                    })
                    .collect();
                first(&mut out, &tries)
            };
            for c in PY_FROM.captures_iter(text) {
                let module = c[1].to_string();
                let sep = if module.ends_with('.') { "" } else { "." };
                let mut any = false;
                let names = c.get(2).or(c.get(3)).map_or("", |m| m.as_str());
                for name in names.split([',', '\n']).map(str::trim).filter(|n| !n.is_empty() && *n != "*") {
                    let name = name.split_whitespace().next().unwrap_or(name);
                    any |= resolve(&format!("{module}{sep}{name}"));
                }
                if !any {
                    resolve(&module);
                }
            }
            for c in PY_IMPORT.captures_iter(text) {
                for module in c[1].split(',') {
                    if let Some(m) = module.split_whitespace().next() {
                        resolve(m);
                    }
                }
            }
        }
        "rs" => {
            let name = base(&file.rel);
            let own = match name {
                "mod.rs" | "lib.rs" | "main.rs" => dir.to_string(),
                _ => file.rel.trim_end_matches(".rs").to_string(),
            };
            for c in RS_MOD.captures_iter(text) {
                let at = join(&own, &c[1]).unwrap_or_default();
                first(&mut out, &[format!("{at}.rs"), format!("{at}/mod.rs")]);
            }
            let src = match file.rel.rfind("src/") {
                Some(i) => &file.rel[..i + 3],
                None => "",
            };
            for c in RS_USE.captures_iter(text) {
                let parts: Vec<&str> = c[1].split("::").collect();
                let tries: Vec<String> = (1..=parts.len())
                    .rev()
                    .filter_map(|n| join(src, &parts[..n].join("/")))
                    .flat_map(|p| [format!("{p}.rs"), format!("{p}/mod.rs")])
                    .collect();
                first(&mut out, &tries);
            }
        }
        "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" | "m" | "mm" | "ino" | "cu" | "cuh" => {
            for c in C_INCLUDE.captures_iter(text) {
                let direct = join(dir, &c[1]).is_some_and(|p| first(&mut out, &[p]));
                if !direct {
                    out.extend(by_suffix(&c[1], by_base, files));
                }
            }
        }
        "java" | "kt" | "kts" | "scala" => {
            for c in JVM.captures_iter(text) {
                let path = c[1].replace('.', "/");
                for e in ["java", "kt", "scala"] {
                    out.extend(by_suffix(&format!("{path}.{e}"), by_base, files));
                }
            }
        }
        "go" => {
            for c in GO.captures_iter(text) {
                // "example.com/me/app/internal/db" is the folder internal/db in this project.
                let parts: Vec<&str> = c[1].split('/').collect();
                let hit = (1..parts.len()).map(|n| parts[n..].join("/")).find_map(|d| {
                    let hits: Vec<usize> = files
                        .iter()
                        .enumerate()
                        .filter(|(_, f)| {
                            parent(&f.rel) == d && f.rel.ends_with(".go") && !f.rel.ends_with("_test.go")
                        })
                        .map(|(i, _)| i)
                        .collect();
                    (!hits.is_empty()).then_some(hits)
                });
                out.extend(hit.into_iter().flatten());
            }
        }
        "html" | "htm" => {
            for c in WEB.captures_iter(text) {
                if let Some(p) = join(if c[1].starts_with('/') { "" } else { dir }, c[1].trim_start_matches('/')) {
                    first(&mut out, &[p]);
                }
            }
        }
        _ => {}
    }
    out
}

/// The one file whose path ends in `suffix`; an ambiguous match is no match.
fn by_suffix(suffix: &str, by_base: &HashMap<&str, Vec<usize>>, files: &[FileNode]) -> Option<usize> {
    let tail = format!("/{}", suffix.trim_start_matches("../").trim_start_matches("./"));
    let mut hits = by_base
        .get(base(suffix))?
        .iter()
        .filter(|&&i| format!("/{}", files[i].rel).ends_with(&tail));
    let hit = hits.next()?;
    hits.next().is_none().then_some(*hit)
}

fn base(rel: &str) -> &str {
    rel.rsplit('/').next().unwrap_or(rel)
}

fn parent(rel: &str) -> &str {
    rel.rsplit_once('/').map_or("", |(d, _)| d)
}

/// Joins and normalises `.` and `..`; `None` if it climbs out of the project.
fn join(dir: &str, path: &str) -> Option<String> {
    let mut parts: Vec<&str> = dir.split('/').filter(|p| !p.is_empty()).collect();
    for p in path.split('/') {
        match p {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            p => parts.push(p),
        }
    }
    Some(parts.join("/"))
}

/// Depth-first, so each file comes after what it imports. Cycles are simply cut where they close.
fn dependency_order(files: &[FileNode]) -> Vec<usize> {
    let mut order = Vec::with_capacity(files.len());
    let mut seen = vec![false; files.len()];
    for start in 0..files.len() {
        if seen[start] {
            continue;
        }
        seen[start] = true;
        let mut stack = vec![(start, 0)];
        while let Some((node, next)) = stack.pop() {
            match files[node].imports.get(next) {
                Some(&dep) => {
                    stack.push((node, next + 1));
                    if !seen[dep] {
                        seen[dep] = true;
                        stack.push((dep, 0));
                    }
                }
                None => order.push(node),
            }
        }
    }
    order
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn project(files: &[(&str, &[u8])]) -> (tempfile::TempDir, Project) {
        let dir = tempfile::tempdir().unwrap();
        for (rel, content) in files {
            let path = dir.path().join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        let project = scan(dir.path()).unwrap();
        (dir, project)
    }

    fn names(p: &Project) -> Vec<&str> {
        p.files.iter().map(|f| f.rel.as_str()).collect()
    }

    fn imports<'a>(p: &'a Project, rel: &str) -> Vec<&'a str> {
        let f = p.files.iter().find(|f| f.rel == rel).unwrap();
        f.imports.iter().map(|&i| p.files[i].rel.as_str()).collect()
    }

    #[test]
    fn skips_what_nobody_wants_read() {
        let (_d, p) = project(&[
            (".gitignore", b"ignored/\n"),
            ("ignored/a.py", b"x"),
            ("node_modules/x/index.js", b"x"),
            ("package-lock.json", b"{}"),
            ("logo.png", b"\x89PNG"),
            ("blob.xyz", b"ab\0cd"),
            (".env", b"KEY=1"),
            (".env.example", b"KEY="),
            ("server.txt", b"-----BEGIN RSA PRIVATE KEY-----\nabc"),
            ("main.py", b"print(1)"),
        ]);
        assert_eq!(names(&p), [".env.example", ".gitignore", "main.py"]);
        assert_eq!(p.skipped.secret, [".env", "server.txt"]);
        assert_eq!((p.skipped.binary, p.skipped.generated), (2, 1));
    }

    #[test]
    fn a_folder_ignored_by_its_parent_can_still_be_opened() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".gitignore"), "out/\n").unwrap();
        fs::create_dir(dir.path().join("out")).unwrap();
        fs::write(dir.path().join("out/a.txt"), "hi").unwrap();
        assert_eq!(names(&scan(&dir.path().join("out")).unwrap()), ["a.txt"]);
    }

    #[test]
    fn python_imports_resolve() {
        let (_d, p) = project(&[
            ("main.py", b"import streamlit as st\nfrom supervisor import SupervisorAgent\n"),
            ("supervisor.py", b"import os\nfrom agents.reader import Reader\nfrom agents import (\n    writer,\n)\n"),
            ("agents/__init__.py", b""),
            ("agents/reader.py", b"from .writer import W\nfrom . import util\n"),
            ("agents/writer.py", b""),
            ("agents/util.py", b""),
        ]);
        assert_eq!(imports(&p, "main.py"), ["supervisor.py"]);
        assert_eq!(imports(&p, "supervisor.py"), ["agents/reader.py", "agents/writer.py"]);
        assert_eq!(imports(&p, "agents/reader.py"), ["agents/util.py", "agents/writer.py"]);
    }

    #[test]
    fn other_languages_resolve() {
        let (_d, p) = project(&[
            ("web/app.ts", b"import { a } from './lib/a.js'\nconst b = await import('../shared')\n"),
            ("web/lib/a.ts", b""),
            ("shared/index.ts", b""),
            ("core/src/lib.rs", b"mod scan;\nuse crate::net::http::get;\n"),
            ("core/src/scan.rs", b""),
            ("core/src/net/http.rs", b""),
            ("c/main.c", b"#include \"util.h\"\n#include <stdio.h>\n"),
            ("c/include/util.h", b""),
            ("go/main.go", b"import (\n\t\"fmt\"\n\t\"example.com/app/go/db\"\n)\n"),
            ("go/db/db.go", b""),
            ("java/A.java", b"import com.x.B;\n"),
            ("java/com/x/B.java", b""),
        ]);
        assert_eq!(imports(&p, "web/app.ts"), ["shared/index.ts", "web/lib/a.ts"]);
        assert_eq!(imports(&p, "core/src/lib.rs"), ["core/src/net/http.rs", "core/src/scan.rs"]);
        assert_eq!(imports(&p, "c/main.c"), ["c/include/util.h"]);
        assert_eq!(imports(&p, "go/main.go"), ["go/db/db.go"]);
        assert_eq!(imports(&p, "java/A.java"), ["java/com/x/B.java"]);
    }

    #[test]
    fn dependencies_come_first_even_with_a_cycle() {
        let (_d, p) = project(&[
            ("a.py", b"import b\n"),
            ("b.py", b"import c\n"),
            ("c.py", b"import a\nimport d\n"),
            ("d.py", b""),
        ]);
        let order: Vec<&str> = p.order.iter().map(|&i| p.files[i].rel.as_str()).collect();
        assert_eq!(order, ["d.py", "c.py", "b.py", "a.py"]);
    }

    #[test]
    fn reads_utf16_and_notebooks() {
        let utf16: Vec<u8> = [0xFF, 0xFE].into_iter().chain("numpy".encode_utf16().flat_map(u16::to_le_bytes)).collect();
        let nb = br#"{"cells":[{"cell_type":"code","source":["x = 1\n","y = 2"],"outputs":["BIG"]}]}"#;
        let (_d, p) = project(&[("n.ipynb", nb), ("requirements.txt", &utf16), ("windows.txt", b"one\r\ntwo\r\n")]);
        assert_eq!(p.files[0].text, "[code]\nx = 1\ny = 2\n\n");
        assert_eq!(p.files[1].text, "numpy");
        assert_eq!(p.files[2].text, "one\ntwo\n");
    }
}
