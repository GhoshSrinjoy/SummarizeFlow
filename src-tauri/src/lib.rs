mod ask;
mod code;
mod export;
mod providers;
mod scan;
mod store;
mod summarize;
mod window;

use providers::{claude, local, Fail, FailKind, Model, Providers, Source, Turn};
use scan::{Project, Skipped};
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use store::Store;
use summarize::Progress;
use tauri::ipc::Channel;
use tauri::menu::{ContextMenu, Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, State, WebviewWindow};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_opener::OpenerExt;
use tokio_util::sync::CancellationToken;
use window::Place;

struct App {
    store: Store,
    providers: Providers,
    folder: Mutex<Option<Folder>>,
    /// Stops whatever is running for the user: a summary, an answer or a sign-in.
    running: Mutex<CancellationToken>,
    place: Place,
}

#[derive(Clone)]
struct Folder {
    project: Arc<Project>,
    summaries: Arc<HashMap<usize, String>>,
    /// What each part of a long file says.
    notes: Arc<HashMap<usize, String>>,
    overview: String,
}

impl App {
    /// Starts a new piece of work, stopping the one before it.
    fn begin(&self) -> CancellationToken {
        let token = CancellationToken::new();
        std::mem::replace(&mut *self.running.lock().unwrap(), token.clone()).cancel();
        token
    }

    fn folder(&self) -> Option<Folder> {
        self.folder.lock().unwrap().clone()
    }
}

type Reply<T> = Result<T, Fail>;

// ---- Folder ----------------------------------------------------------------------------------

#[derive(Serialize)]
struct FolderView {
    name: String,
    path: String,
    files: usize,
    links: usize,
    skipped: Skipped,
    /// Files the chosen model has already read, and those it hasn't. Unknown when no model can be
    /// reached.
    read: Option<usize>,
    remaining: Option<usize>,
}

async fn view(app: &App, project: &Project) -> FolderView {
    let engine = app.providers.engine().await.ok();
    let counts = engine.map(|e| summarize::progress(project, &app.store.cache(&project.root), &e.id()));
    FolderView {
        name: project.name.clone(),
        path: scan::display_path(&project.root),
        files: project.files.len(),
        links: project.links,
        skipped: project.skipped.clone(),
        read: counts.map(|c| c.0),
        remaining: counts.map(|c| c.1),
    }
}

#[tauri::command]
async fn pick_folder(handle: AppHandle, window: WebviewWindow, app: State<'_, App>) -> Reply<Option<FolderView>> {
    let mut dialog = handle.dialog().file().set_title("Choose a folder").set_parent(&window);
    if let Some(last) = app.store.settings().last_folder.as_deref().and_then(Path::parent) {
        dialog = dialog.set_directory(last);
    }
    let (send, receive) = tokio::sync::oneshot::channel();
    dialog.pick_folder(move |picked| {
        let _ = send.send(picked);
    });
    match receive.await.ok().flatten().and_then(|p| p.into_path().ok()) {
        Some(path) => open(&app, path).await.map(Some),
        None => Ok(None),
    }
}

#[tauri::command]
async fn open_folder(app: State<'_, App>, path: PathBuf) -> Reply<FolderView> {
    open(&app, path).await
}

async fn open(app: &App, path: PathBuf) -> Reply<FolderView> {
    let project = tauri::async_runtime::spawn_blocking(move || scan::scan(&path))
        .await
        .map_err(|e| Fail::other(format!("Couldn't read the folder: {e}")))??;
    if project.files.is_empty() {
        return Err(Fail::other(format!("There are no text files to read in {}.", project.name)));
    }
    // Only now: a folder that can't be opened shouldn't stop work on the current one.
    app.begin();
    let project = Arc::new(project);
    let seen = view(app, &project).await;
    app.store.update_settings(|s| s.last_folder = Some(PathBuf::from(&seen.path)));
    *app.folder.lock().unwrap() = Some(Folder { project, summaries: Default::default(), notes: Default::default(), overview: String::new() });
    Ok(seen)
}

#[tauri::command]
fn close_folder(app: State<App>) {
    app.begin();
    *app.folder.lock().unwrap() = None;
}

/// The same folder seen by a newly chosen model, which may have read less of it.
#[tauri::command]
async fn folder_view(app: State<'_, App>) -> Reply<Option<FolderView>> {
    match app.folder() {
        Some(folder) => Ok(Some(view(&app, &folder.project).await)),
        None => Ok(None),
    }
}

// ---- Summaries and questions -----------------------------------------------------------------

#[derive(Serialize)]
struct Summary {
    overview: String,
    /// Each file's path and summary, in folder order.
    files: Vec<(String, String)>,
    reused: usize,
    failed: Vec<String>,
    seconds: f64,
}

#[tauri::command]
async fn summarize_folder(app: State<'_, App>, progress: Channel<Progress>) -> Reply<Summary> {
    let folder = app.folder().ok_or_else(|| Fail::other("Choose a folder first."))?;
    let stop = app.begin();
    let engine = app.providers.engine().await?.ready(&stop).await?;
    let report = |p: Progress| {
        let _ = progress.send(p);
    };
    let done = summarize::summarize(&folder.project, &engine, &engine.id(), &app.store, &stop, &report).await?;
    let summary = Summary {
        overview: done.overview.clone(),
        files: folder
            .project
            .files
            .iter()
            .enumerate()
            .filter_map(|(i, f)| Some((f.rel.clone(), done.summaries.get(&i)?.clone())))
            .collect(),
        reused: done.reused,
        failed: done.failed,
        seconds: done.seconds,
    };
    // The user may have opened another folder in the meantime.
    if let Some(open) = app.folder.lock().unwrap().as_mut().filter(|f| Arc::ptr_eq(&f.project, &folder.project)) {
        open.summaries = Arc::new(done.summaries);
        open.notes = Arc::new(done.notes);
        open.overview = done.overview;
    }
    Ok(summary)
}

#[derive(Serialize)]
struct AnswerView {
    text: String,
    sources: Vec<String>,
}

#[tauri::command]
async fn ask_question(app: State<'_, App>, turns: Vec<Turn>, text: Channel<String>) -> Reply<AnswerView> {
    let stop = app.begin();
    let engine = app.providers.engine().await?.ready(&stop).await?;
    let folder = app.folder();
    let about = folder.as_ref().map(|f| ask::Known { project: &f.project, summaries: &f.summaries, notes: &f.notes, overview: &f.overview });
    let on_text = |t: &str| {
        let _ = text.send(t.to_string());
    };
    let answer = ask::ask(about, turns, &engine, &stop, &on_text).await?;
    Ok(AnswerView { text: answer.text, sources: answer.sources })
}

#[tauri::command]
fn stop(app: State<App>) {
    app.running.lock().unwrap().cancel();
}

#[tauri::command]
async fn save_summary(handle: AppHandle, window: WebviewWindow, app: State<'_, App>) -> Reply<Option<String>> {
    let folder = app.folder().filter(|f| !f.summaries.is_empty()).ok_or_else(|| Fail::other("Summarise a folder first."))?;
    let (send, receive) = tokio::sync::oneshot::channel();
    handle
        .dialog()
        .file()
        .set_title("Save summary")
        .set_parent(&window)
        .set_file_name(format!("{}-summary.json", folder.project.name))
        .add_filter("JSON", &["json"])
        .add_filter("Markdown", &["md"])
        .save_file(move |picked| {
            let _ = send.send(picked);
        });
    let Some(path) = receive.await.ok().flatten().and_then(|p| p.into_path().ok()) else { return Ok(None) };
    let markdown = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("md"));
    let write = if markdown { export::to_markdown } else { export::to_json };
    std::fs::write(&path, write(&folder.project, &folder.summaries, &folder.overview))
        .map_err(|e| Fail::other(format!("Couldn't save the file: {e}")))?;
    Ok(path.file_name().map(|n| n.to_string_lossy().into_owned()))
}

/// Shows a file in the system's file manager. Opening it could run it, so this doesn't.
#[tauri::command]
fn reveal(handle: AppHandle, app: State<App>, file: String) {
    let known = app.folder().filter(|f| f.project.files.iter().any(|x| x.rel == file));
    if let Some(folder) = known {
        let path = PathBuf::from(scan::display_path(&folder.project.root)).join(&file);
        let _ = handle.opener().reveal_item_in_dir(path);
    }
}

// ---- Models and sign-in ----------------------------------------------------------------------

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SourcesView {
    selected: Source,
    local_running: bool,
    ollama_installed: bool,
    chatgpt_email: Option<String>,
    chatgpt_connected: bool,
    chatgpt_known: bool,
    claude: claude::Access,
    ant_installed: bool,
    plan_notice_seen: bool,
    last_folder: Option<PathBuf>,
}

#[tauri::command]
async fn sources(app: State<'_, App>) -> Reply<SourcesView> {
    let settings = app.store.settings();
    let account = app.providers.chatgpt.account();
    let (running, ant) = tokio::join!(app.providers.local.models(), claude::find_ant());
    Ok(SourcesView {
        selected: settings.source.unwrap_or(Source::Local),
        local_running: running.is_ok(),
        ollama_installed: local::ollama_installed(),
        chatgpt_connected: account.as_ref().is_some_and(|a| a.signed_in()),
        chatgpt_known: account.is_some(),
        chatgpt_email: account.and_then(|a| a.email),
        claude: app.providers.claude.access(),
        ant_installed: ant.is_some(),
        plan_notice_seen: settings.plan_notice_seen,
        last_folder: settings.last_folder.filter(|f| f.is_dir()),
    })
}

#[derive(Serialize)]
struct ModelsView {
    models: Vec<Model>,
    selected: Option<String>,
}

#[tauri::command]
async fn models(app: State<'_, App>, source: Source) -> Reply<ModelsView> {
    let chosen = app.store.settings().models.get(&source).cloned();
    let (models, fallback) = if source == Source::Local {
        let entries = app.providers.local.models().await?;
        let fallback = app.providers.local.preferred(&entries).map(|e| e.id.clone());
        (entries.iter().map(local::Entry::describe).collect::<Vec<_>>(), fallback)
    } else {
        let models = app.providers.models(source).await?;
        let fallback = providers::preferred(source, &models).map(|m| m.id.clone());
        (models, fallback)
    };
    let selected = chosen.filter(|c| models.iter().any(|m| m.id == *c)).or(fallback);
    Ok(ModelsView { models, selected })
}

#[tauri::command]
fn choose(app: State<App>, source: Source, model: Option<String>) {
    app.store.update_settings(|s| {
        s.source = Some(source);
        if let Some(model) = model {
            s.models.insert(source, model);
        }
    });
}

#[tauri::command]
async fn start_ollama(app: State<'_, App>) -> Reply<()> {
    local::start_ollama(&app.providers.local).await
}

/// Runs a sign-in that the user can call off.
async fn signing_in<T>(app: &App, work: impl std::future::Future<Output = Reply<T>>) -> Reply<T> {
    let stop = app.begin();
    tokio::select! {
        _ = stop.cancelled() => Err(Fail::cancelled()),
        result = work => result,
    }
}

#[tauri::command]
async fn connect_chatgpt(handle: AppHandle, app: State<'_, App>, another: bool) -> Reply<()> {
    let open = |url: &str| handle.opener().open_url(url, None::<&str>).map_err(|e| e.to_string());
    signing_in(&app, app.providers.chatgpt.sign_in(another, open)).await?;
    if another {
        app.providers.account_changed(Source::Chatgpt);
    }
    app.store.update_settings(|s| s.source = Some(Source::Chatgpt));
    Ok(())
}

#[tauri::command]
async fn disconnect_chatgpt(app: State<'_, App>) -> Reply<bool> {
    app.providers.chatgpt.sign_out().await
}

#[tauri::command]
fn notice_seen(app: State<App>) {
    app.store.update_settings(|s| s.plan_notice_seen = true);
}

#[tauri::command]
async fn connect_claude(app: State<'_, App>, key: Option<String>) -> Reply<()> {
    match key.map(|k| k.trim().to_string()) {
        Some(key) if key.is_empty() => return Err(Fail::new(FailKind::SignIn, "Paste a key first.")),
        Some(key) => app.providers.claude.save_key(&key).await?,
        None => signing_in(&app, claude::browser_sign_in()).await?,
    }
    app.store.update_settings(|s| s.source = Some(Source::Claude));
    Ok(())
}

/// Forgets the key saved here. A sign-in made with `ant` belongs to other tools too, so it stays.
#[tauri::command]
fn disconnect_claude(app: State<App>) {
    app.store.delete_claude_key();
    app.providers.account_changed(Source::Claude);
}

#[tauri::command]
fn open_link(handle: AppHandle, name: &str) {
    let url = match name {
        "usage" => "https://chatgpt.com/settings/usage",
        "claude-keys" => "https://platform.claude.com/keys/api-keys",
        "ant" => "https://platform.claude.com/docs/en/cli-sdks-libraries/cli/quickstart",
        "ollama" => "https://ollama.com/download",
        _ => return,
    };
    let _ = handle.opener().open_url(url, None::<&str>);
}

// ---- Window ----------------------------------------------------------------------------------

#[tauri::command]
fn set_open(app: State<App>, window: WebviewWindow, open: bool) {
    app.place.set(&window, &app.store, open);
}

#[tauri::command]
fn bubble_menu(handle: AppHandle, window: WebviewWindow) -> Result<(), String> {
    menu(&handle).and_then(|m| m.popup(window.as_ref().window())).map_err(|e| e.to_string())
}

#[tauri::command]
fn quit(handle: AppHandle) {
    handle.exit(0);
}

fn menu(handle: &AppHandle) -> tauri::Result<Menu<tauri::Wry>> {
    let open = MenuItem::with_id(handle, "open", "Open SummarizeFlow", true, None::<&str>)?;
    let quit = MenuItem::with_id(handle, "quit", "Quit", true, None::<&str>)?;
    Menu::with_items(handle, &[&open, &quit])
}

fn show(handle: &AppHandle) {
    if let Some(window) = handle.get_webview_window("main") {
        let _ = window.show();
        let _ = window.set_focus();
    }
    let _ = handle.emit("open", ());
}

pub fn run() {
    tauri::Builder::default()
        // Starting it again brings back the one that is already running.
        .plugin(tauri_plugin_single_instance::init(|handle, _, _| show(handle)))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .setup(|app| {
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);

            let store = Store::new(app.path().app_data_dir()?);
            let window = app.get_webview_window("main").expect("the window in tauri.conf.json");
            let place = Place::default();
            place.restore(&window, &store);
            app.manage(App {
                providers: Providers::new(store.clone()),
                store,
                folder: Mutex::default(),
                running: Mutex::default(),
                place,
            });

            let handle = app.handle();
            let mut tray = TrayIconBuilder::new()
                .tooltip("SummarizeFlow")
                .menu(&menu(handle)?)
                .show_menu_on_left_click(false)
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
                        show(tray.app_handle());
                    }
                });
            if let Some(icon) = app.default_window_icon() {
                tray = tray.icon(icon.clone());
            }
            // Some Linux desktops have no tray. The bubble's own menu can still quit the app.
            let _ = tray.build(app);
            Ok(())
        })
        .on_menu_event(|handle, event| match event.id().as_ref() {
            "open" => show(handle),
            "quit" => handle.exit(0),
            _ => {}
        })
        .invoke_handler(tauri::generate_handler![
            pick_folder, open_folder, close_folder, folder_view, summarize_folder, ask_question, stop, save_summary,
            reveal, sources, models, choose, start_ollama, connect_chatgpt, disconnect_chatgpt, notice_seen,
            connect_claude, disconnect_claude, open_link, set_open, bubble_menu, quit
        ])
        .build(tauri::generate_context!())
        .expect("SummarizeFlow couldn't start")
        .run(|handle, event| {
            if let tauri::RunEvent::Exit = event {
                if let (Some(window), Some(app)) = (handle.get_webview_window("main"), handle.try_state::<App>()) {
                    app.place.save(&window, &app.store);
                }
            }
        });
}

// ---- Other programs --------------------------------------------------------------------------

/// Looks on the PATH, then in the usual places: apps started from a desktop often get a short PATH.
fn find_program(name: &str, places: &[String]) -> Option<PathBuf> {
    let file = if cfg!(windows) { format!("{name}.exe") } else { name.to_string() };
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(&file))
        .chain(places.iter().map(PathBuf::from))
        .find(|p| p.is_file())
}

/// A command that never flashes a console window.
fn quiet_command(program: &Path) -> std::process::Command {
    let mut command = std::process::Command::new(program);
    command.stdin(std::process::Stdio::null());
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0800_0000);
    command
}
