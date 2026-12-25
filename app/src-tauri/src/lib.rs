mod addon_releases;
mod addons;
mod admin;
mod api;
mod bots;
mod config;
// macOS: only the entropy is used (see macos.rs); the rest is kept for its tests
#[cfg_attr(target_os = "macos", allow(dead_code))]
mod dpapi;
mod game;
mod games;
mod i18n;
mod installs;
#[cfg(target_os = "macos")]
mod macos;
// macOS: no external memory patch (see macos.rs); kept for its tests
#[cfg_attr(target_os = "macos", allow(dead_code))]
mod patcher;
mod system;
mod update;

use config::{Server, Session, Settings};
use i18n::{t, tf};
use serde::Serialize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
#[cfg(not(target_os = "macos"))]
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager, State};

#[cfg(windows)]
pub use system::admin_setup;

struct AppState {
    settings: Mutex<Settings>,
    playing: AtomicBool,
    /// A realm's install is being made or updated; `stop_install` ends it.
    installing: AtomicBool,
    stop_install: AtomicBool,
    /// The logged-in account is a server administrator: the Bots and Server tabs are shown.
    admin: AtomicBool,
    /// The LTR's login (`Server::test_login`) as last asked: "off" (not an administrator, or not running), "login"
    /// (running, not logged in), "up" (its realms are in the picker).
    test_login: Mutex<&'static str>,
}

/// Every realm the picker offers: the launcher's own login's, then the LTR's while it is up (administrators only).
fn all_realms(test_up: bool) -> Vec<api::Realm> {
    let mut realms = Session::load().map(|s| s.realms).unwrap_or_default();
    if test_up {
        realms.extend(Session::load_test().into_iter().flat_map(|s| s.realms).map(|r| api::Realm { login: api::TEST_LOGIN.into(), ..r }));
    }
    realms
}

fn test_up(state: &AppState) -> bool {
    *state.test_login.lock().unwrap() == "up"
}

/// The chosen realm is the LTR's: Play logs in there, with its own session.
fn plays_test(settings: &Settings, test_up: bool) -> bool {
    test_up && settings.realm_login == api::TEST_LOGIN && Server::test_login().is_some()
}

/// The realm Play opens, and the login's first one: the one chosen, if the account may enter it, else the first. None before
/// the login has said, and for a game other than WoW Forever, which has no realms to choose.
/// The LTR's realms play from the first realm's game folder: their characters are the test server's, the game is the same.
fn chosen_realm(settings: &Settings, test_up: bool) -> Option<(u32, u32)> {
    let realms = Session::load()?.realms;
    let first = realms.first()?.id;
    let chosen = if plays_test(settings, test_up) { first } else { realms.iter().find(|r| r.id == settings.realm_id).map_or(first, |r| r.id) };
    (settings.game == games::DEFAULT_ID).then_some((chosen, first))
}

/// The settings with the game folder of the chosen realm (installs.rs): for what concerns the game as it is played.
/// With an LTR realm chosen, its login server is the one the game goes to.
fn play_settings(state: &AppState) -> Settings {
    let mut settings = state.settings.lock().unwrap().clone();
    let test = test_up(state);
    if plays_test(&settings, test) {
        settings.server = Server::test_login().expect("plays_test");
    }
    match chosen_realm(&settings, test) {
        Some((realm, _)) => installs::settings_for(&settings, realm),
        None => settings,
    }
}

/// Records that the session is (no longer) an administrator's, in session.json too.
fn set_admin(state: &AppState, admin: bool) {
    state.admin.store(admin, Ordering::SeqCst);
    if let Some(mut s) = Session::load() {
        if s.admin != admin {
            s.admin = admin;
            let _ = s.save();
        }
    }
}

/// Remembers what the bnetserver said about this login: whether it is an administrator's, and its game accounts and realms
/// (kept in session.json for the next start).
fn remember_login(state: &AppState, login: &api::LauncherLogin) {
    let admin = login.is_admin();
    state.admin.store(admin, Ordering::SeqCst);
    if let Some(mut s) = Session::load() {
        let accounts = login.account_names();
        if s.admin != admin || s.game_accounts != accounts || s.realms != login.realms {
            s.admin = admin;
            s.realms = login.realms.clone();
            s.game_accounts = accounts;
            let _ = s.save();
        }
    }
}

/// Asks the website for the account's BattleTag and keeps it in session.json (the account picker and the header show
/// it). Best effort: when the website cannot say, the last known tag stays.
async fn refresh_battle_tag(website: &str, token: &str) {
    if let Some(tag) = api::battle_tag(website, token).await {
        if let Some(mut s) = Session::load().filter(|s| s.token == token && s.battle_tag != tag) {
            s.battle_tag = tag;
            let _ = s.save();
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot {
    settings: Settings,
    email: Option<String>,
    /// The account's BattleTag ("Name#1234"), if the website gave one: the name players chose at sign-up.
    battle_tag: Option<String>,
    platform: &'static str,
    version: String,
    /// This build can update itself (it carries the server's update signing key).
    can_update: bool,
    /// The GitHub repository this build is from (GitHub Actions sets it), for feedback and bug reports.
    repo: &'static str,
    locales: &'static [&'static str],
    runners: Vec<(String, String)>,
    game_found: bool,
    game_version: Option<String>,
    /// The games the server offers (enabled ones; WoW Forever alone until the website lists more). The UI offers a
    /// choice only when there are several.
    games: Vec<games::Game>,
    /// The login's game accounts, for the account picker beside Play.
    game_accounts: Vec<String>,
    /// The realms the account may enter: with several, each is a choice in the game picker. The LTR's last, while up.
    realms: Vec<api::Realm>,
    /// The LTR's login: "off", "login" (running, not logged in: the picker offers to log in), "up".
    test_login: &'static str,
    playing: bool,
    /// Whether the chosen realm can be played, must be installed first, or updated (installs.rs).
    install: installs::Status,
    /// The chosen realm has a game folder of its own.
    own_install: bool,
    installing: bool,
    admin: bool,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct GameEvent {
    kind: &'static str,
    message: String,
}

fn emit(app: &AppHandle, kind: &'static str, message: impl Into<String>) {
    let _ = app.emit("game", GameEvent { kind, message: message.into() });
    follow_game(app, kind);
}

/// "Hide the launcher while playing": hide the window once the game runs, bring it back when the game closes
/// or fails, so the player is never left without a visible launcher.
fn follow_game(app: &AppHandle, kind: &str) {
    let Some(window) = app.get_webview_window("main") else { return };
    match kind {
        "running" if app.state::<AppState>().settings.lock().unwrap().hide_while_playing => {
            let _ = window.hide();
        }
        // logged out meanwhile: the login window has its place
        "closed" | "error" if app.get_webview_window("login").is_none() => {
            if !window.is_visible().unwrap_or(true) {
                let _ = window.show();
                let _ = window.set_focus();
            }
        }
        _ => {}
    }
}

fn runners() -> Vec<(String, String)> {
    #[cfg(target_os = "linux")]
    {
        let mut r = system::list_protons();
        r.push((t("wine_system").into(), "wine".into()));
        r
    }
    #[cfg(not(target_os = "linux"))]
    Vec::new()
}

#[tauri::command]
fn get_state(app: AppHandle, state: State<AppState>) -> Snapshot {
    let settings = state.settings.lock().unwrap().clone();
    let test = test_up(&state);
    let realm = chosen_realm(&settings, test);
    Snapshot {
        install: realm.map_or(installs::Status::Ready, |(realm, first)| installs::status(&settings, realm, first)),
        own_install: realm.is_some_and(|(realm, _)| installs::settings_for(&settings, realm).game_dir != settings.game_dir),
        installing: state.installing.load(Ordering::SeqCst),
        game_found: settings.game_found(),
        game_version: config::installed_version(std::path::Path::new(&settings.game_dir), &settings.client()),
        games: games::known(),
        email: Session::load().map(|s| s.email),
        battle_tag: Session::load().map(|s| s.battle_tag).filter(|t| !t.is_empty()),
        game_accounts: Session::load().map(|s| s.game_accounts).unwrap_or_default(),
        realms: all_realms(test),
        test_login: *state.test_login.lock().unwrap(),
        admin: state.admin.load(Ordering::SeqCst),
        platform: if cfg!(windows) { "windows" } else if cfg!(target_os = "macos") { "macos" } else { "linux" },
        // the version launcher.yml stamps on a release (tauri --config), which Cargo.toml does not carry
        version: app.package_info().version.to_string(),
        can_update: update::pubkey().is_some(),
        repo: option_env!("GITHUB_REPOSITORY").filter(|r| !r.is_empty()).unwrap_or("ForeverCoreProject/ForeverLauncher"),
        locales: config::LOCALES,
        runners: runners(),
        playing: state.playing.load(Ordering::SeqCst),
        settings,
    }
}

#[tauri::command]
fn save_settings(state: State<AppState>, settings: Settings) -> Result<(), String> {
    let mut settings = settings;
    if settings.game.is_empty() {
        settings.game = games::DEFAULT_ID.into();
    }
    settings.game_dir = config::resolve_game_dir(&settings.game_dir, &settings.client());
    settings.follow_portal();
    settings.installs = state.settings.lock().unwrap().installs.clone(); // made meanwhile, not the window's to change
    settings.save().map_err(|e| e.to_string())?;
    *state.settings.lock().unwrap() = settings;
    Ok(())
}

/// Exit in the launcher's menu: as closing its window does (the Exit event below cleans up); a running game goes on.
#[tauri::command]
fn quit(app: AppHandle) {
    app.exit(0);
}

/// The account picker beside Play: the game account the next Play logs in with.
#[tauri::command]
fn set_game_account(state: State<AppState>, account: String) -> Result<(), String> {
    let mut settings = state.settings.lock().unwrap();
    settings.game_account = account;
    settings.save().map_err(|e| e.to_string())
}

/// The game picker, with several realms: the realm the next Play opens the game on.
#[tauri::command]
fn set_realm(state: State<AppState>, id: u32, login: Option<String>) -> Result<(), String> {
    let mut settings = state.settings.lock().unwrap();
    settings.realm_id = id;
    settings.realm_login = login.filter(|l| l == api::TEST_LOGIN).unwrap_or_default();
    settings.save().map_err(|e| e.to_string())
}

/// Language of the messages sent by the Rust side (the UI resolves "system language" itself).
#[tauri::command]
fn set_language(language: String) {
    i18n::set(&language);
}

/// Language installed with the client in that folder (to preselect it).
#[tauri::command]
fn detect_locale(state: State<AppState>, game_dir: String) -> Option<String> {
    let client = state.settings.lock().unwrap().client();
    config::installed_locale(std::path::Path::new(&config::resolve_game_dir(&game_dir, &client)), &client)
}

#[derive(Clone, Serialize)]
struct InstallProgress {
    done: u64,
    total: u64,
}

/// The realm `id` of this login, for its name.
fn login_realm(id: u32) -> Result<api::Realm, String> {
    Session::load().and_then(|s| s.realms.into_iter().find(|r| r.id == id)).ok_or_else(|| t("login_first").into())
}

/// The install window's facts: where the realm's own folder goes and what it takes.
#[tauri::command]
async fn install_info(state: State<'_, AppState>, realm: u32) -> Result<installs::Info, String> {
    let settings = state.settings.lock().unwrap().clone();
    let name = login_realm(realm)?.name;
    tokio::task::spawn_blocking(move || installs::info(&settings, realm, &name)).await.map_err(|e| e.to_string())?
}

/// Installs the realm, or updates its install. `separate`: with a game folder of its own, else it plays from the first
/// realm's; `players`: a new folder starts with the addons and settings of that one.
#[tauri::command]
async fn install_realm(app: AppHandle, state: State<'_, AppState>, realm: u32, separate: bool, players: bool) -> Result<(), String> {
    let name = login_realm(realm)?.name;
    if state.playing.load(Ordering::SeqCst) {
        return Err(t("install_playing").into());
    }
    if state.installing.swap(true, Ordering::SeqCst) {
        return Err(t("install_busy").into());
    }
    state.stop_install.store(false, Ordering::SeqCst);
    let settings = state.settings.lock().unwrap().clone();
    let result = if separate {
        let base = std::path::PathBuf::from(&settings.game_dir);
        tokio::task::spawn_blocking(move || {
            let mut shown = std::time::Instant::now() - std::time::Duration::from_secs(1);
            let dir = installs::install(&settings, realm, &name, players, &app.state::<AppState>().stop_install, |done, total| {
                if done == total || shown.elapsed().as_millis() > 100 {
                    shown = std::time::Instant::now();
                    let _ = app.emit("install", InstallProgress { done, total });
                }
            })?;
            if players && !addons::Manifest::exists(&dir) {
                let _ = addons::Manifest::load(&base).save(&dir);
            }
            Ok(dir.to_string_lossy().into_owned())
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()))
    } else {
        Ok(String::new())
    };
    state.installing.store(false, Ordering::SeqCst);
    let dir = result?;
    let mut settings = state.settings.lock().unwrap();
    settings.installs.insert(realm, dir);
    settings.save().map_err(|e| e.to_string())
}

#[tauri::command]
fn install_stop(state: State<AppState>) {
    state.stop_install.store(true, Ordering::SeqCst);
}

/// Looks for the game again, for the player who has just installed it with Battle.net.
#[tauri::command]
fn find_game(state: State<AppState>) -> bool {
    let mut settings = state.settings.lock().unwrap();
    if !settings.game_found() {
        settings.find_game();
        if settings.game_found() {
            let _ = settings.save();
        }
    }
    settings.game_found()
}

/// Opens the Battle.net app, if it is installed: the game comes from there, with the player's own Blizzard account.
#[tauri::command]
fn open_battle_net(app: AppHandle) -> Result<(), String> {
    use tauri_plugin_opener::OpenerExt;
    app.opener().open_url("battlenet://", None::<&str>).map_err(|_| t("no_battle_net").into())
}

/// The website's games (only the enabled ones; WoW Forever alone without a website or on an error). When the chosen
/// game's definition came with this list, its folder is looked for again.
#[tauri::command]
async fn games(state: State<'_, AppState>) -> Result<Vec<games::Game>, String> {
    let (website, before) = {
        let s = state.settings.lock().unwrap();
        (s.server.website.clone(), s.game_def())
    };
    let list = games::fetch(&website).await;
    let mut settings = state.settings.lock().unwrap();
    if settings.game_def() != before {
        settings.follow_portal();
        settings.find_game();
    }
    Ok(list)
}

/// The game picker beside Play (shown only when the server offers several games): the game Play starts.
#[tauri::command]
fn set_game(state: State<AppState>, id: String) -> Result<(), String> {
    if !games::known().iter().any(|g| g.id == id) {
        return Err(tf("unknown_game", &[&id]));
    }
    let mut settings = state.settings.lock().unwrap();
    settings.select_game(&id);
    settings.save().map_err(|e| e.to_string())
}

/// Opens the login window in place of the launcher's (at start without a login, after logging out, when the session has
/// ended). Closing it without logging in quits the launcher. Async: a window made in a synchronous command deadlocks on
/// Windows.
#[tauri::command]
async fn show_login(app: AppHandle) -> Result<(), String> {
    open_login(app, false).await
}

/// The login window for the LTR's login (`Server::test_login`), over the launcher's window, which stays.
#[tauri::command]
async fn show_test_login(app: AppHandle) -> Result<(), String> {
    open_login(app, true).await
}

async fn open_login(app: AppHandle, test: bool) -> Result<(), String> {
    if let Some(window) = app.get_webview_window("login") {
        let _ = window.set_focus();
        return Ok(());
    }
    let title = app.config().product_name.clone().unwrap_or_else(|| "Forever Launcher".into());
    let page = if test { "login.html?test=1" } else { "login.html" };
    let window = tauri::WebviewWindowBuilder::new(&app, "login", tauri::WebviewUrl::App(page.into()))
        .title(title)
        .inner_size(412.0, 685.0)
        .resizable(false)
        .maximizable(false)
        .theme(Some(tauri::Theme::Dark))
        .center();
    // the page goes up to the top, under the window's buttons
    #[cfg(target_os = "macos")]
    let window = window.title_bar_style(tauri::TitleBarStyle::Overlay).hidden_title(true);
    let window = match window.build() {
        Ok(w) => w,
        // asked twice at once (the start and the main page's first refresh): the other call made it
        Err(_) if app.get_webview_window("login").is_some() => return Ok(()),
        Err(e) => return Err(e.to_string()),
    };
    if test {
        return Ok(());
    }
    if let Some(main) = app.get_webview_window("main") {
        let _ = main.hide();
    }
    let handle = app.clone();
    window.on_window_event(move |event| {
        if let tauri::WindowEvent::Destroyed = event {
            // closed by the player; after a login the launcher's window is there
            if !handle.get_webview_window("main").is_some_and(|m| m.is_visible().unwrap_or(false)) {
                handle.exit(0);
            }
        }
    });
    Ok(())
}

/// Shows the launcher's window and, after a login, closes the login window.
fn show_main(app: &AppHandle) {
    if let Some(main) = app.get_webview_window("main") {
        let _ = main.show();
        let _ = main.set_focus();
        let _ = main.emit("logged-in", ());
    }
    if let Some(login) = app.get_webview_window("login") {
        let _ = login.close();
    }
}

/// The login window's form. `keep`: stay logged in after the launcher quits.
#[tauri::command]
async fn login(app: AppHandle, state: State<'_, AppState>, email: String, password: String, keep: bool, test: Option<bool>) -> Result<String, String> {
    if test == Some(true) {
        return test_login(&app, &state, email, password, keep).await;
    }
    let server = state.settings.lock().unwrap().server.clone();
    let api = api::Api::new(&server).await?;
    let ticket = api.login(email.trim(), &password).await?;
    let token = api.remember(&ticket).await?;
    let check = api.launcher_login(&token.token).await?;
    let admin = check.is_admin();
    let session = Session {
        email: check.email.clone(),
        token: token.token,
        expires: token.expires,
        admin,
        game_accounts: check.account_names(),
        realms: check.realms.clone(),
        battle_tag: String::new(),
        until_quit: !keep,
    };
    session.save().map_err(|e| tf("session_save", &[&e]))?;
    state.admin.store(admin, Ordering::SeqCst);
    refresh_battle_tag(&server.website, &session.token).await;
    {
        let mut settings = state.settings.lock().unwrap();
        settings.last_email = check.email.to_lowercase();
        let _ = settings.save();
    }
    show_main(&app);
    Ok(check.email.to_lowercase())
}

/// Logs in to the LTR's login: its own account (the test server's), kept in its own session file. The launcher's own
/// login is left as it is.
async fn test_login(app: &AppHandle, state: &AppState, email: String, password: String, keep: bool) -> Result<String, String> {
    let server = Server::test_login().ok_or_else(|| t("login_first"))?;
    let api = api::Api::new(&server).await?;
    let ticket = api.login(email.trim(), &password).await?;
    let token = api.remember(&ticket).await?;
    let check = api.launcher_login(&token.token).await?;
    let session = Session {
        email: check.email.clone(),
        token: token.token,
        expires: token.expires,
        admin: check.is_admin(),
        game_accounts: check.account_names(),
        realms: check.realms.clone(),
        battle_tag: String::new(),
        until_quit: !keep,
    };
    session.save_test().map_err(|e| tf("session_save", &[&e]))?;
    *state.test_login.lock().unwrap() = "up";
    {
        // choosing "LTR" in the picker is what opened this login: its realm becomes the chosen one, or the picker would
        // fall back to the live realm chosen before
        let mut settings = state.settings.lock().unwrap();
        if choose_test_realm(&mut settings, &check.realms) {
            let _ = settings.save();
        }
    }
    if let Some(login) = app.get_webview_window("login") {
        let _ = login.close();
    }
    if let Some(main) = app.get_webview_window("main") {
        let _ = main.emit("logged-in", ());
    }
    Ok(check.email.to_lowercase())
}

/// After a login to the LTR: its first realm that is up (else its first) becomes the one Play opens. False when it
/// lists none, and the choice stays as it was.
fn choose_test_realm(settings: &mut Settings, realms: &[api::Realm]) -> bool {
    let Some(realm) = realms.iter().find(|r| r.online).or(realms.first()) else {
        return false;
    };
    settings.realm_id = realm.id;
    settings.realm_login = api::TEST_LOGIN.into();
    true
}

/// Asks the LTR's login (`Server::test_login`) whether it is running and still knows this launcher, for administrators
/// only: "off", "login" or "up" (`AppState::test_login`). Its realms are kept in its session file.
#[tauri::command]
async fn test_login_refresh(state: State<'_, AppState>) -> Result<&'static str, String> {
    let answer = match Server::test_login() {
        Some(server) if state.admin.load(Ordering::SeqCst) && api::port_open(&server.address, server.rest_port).await => {
            match Session::load_test() {
                None => "login",
                Some(mut session) => match api::Api::new(&server).await {
                    Err(_) => "off",
                    Ok(api) => match api.launcher_login(&session.token).await {
                        Ok(login) => {
                            if session.realms != login.realms || session.game_accounts != login.account_names() {
                                session.realms = login.realms.clone();
                                session.game_accounts = login.account_names();
                                let _ = session.save_test();
                            }
                            "up"
                        }
                        Err(e) if e == "expired" => {
                            Session::clear_test();
                            "login"
                        }
                        Err(_) => "off",
                    },
                },
            }
        }
        _ => "off",
    };
    *state.test_login.lock().unwrap() = answer;
    Ok(answer)
}

#[tauri::command]
async fn logout(state: State<'_, AppState>) -> Result<(), String> {
    if let Some(s) = Session::load() {
        let server = state.settings.lock().unwrap().server.clone();
        if let Ok(api) = api::Api::new(&server).await {
            api.forget(&s.token).await;
        }
    }
    if let (Some(s), Some(server)) = (Session::load_test(), Server::test_login()) {
        if let Ok(api) = api::Api::new(&server).await {
            api.forget(&s.token).await;
        }
    }
    Session::clear();
    Session::clear_test();
    state.admin.store(false, Ordering::SeqCst);
    *state.test_login.lock().unwrap() = "off";
    Ok(())
}

/// At start with a remembered session: asks the bnetserver again whether this account is an administrator (its
/// level may have changed). Unreachable server: the last known answer is kept.
#[tauri::command]
async fn admin_refresh(state: State<'_, AppState>) -> Result<bool, String> {
    let Some(session) = Session::load() else {
        state.admin.store(false, Ordering::SeqCst);
        return Ok(false);
    };
    let server = state.settings.lock().unwrap().server.clone();
    let api = api::Api::new(&server).await?;
    match api.launcher_login(&session.token).await {
        Ok(login) => {
            remember_login(&state, &login);
            refresh_battle_tag(&server.website, &session.token).await;
            Ok(login.is_admin())
        }
        Err(e) if e == "expired" => {
            Session::clear();
            state.admin.store(false, Ordering::SeqCst);
            Err(t("session_expired").into())
        }
        Err(e) => Err(e),
    }
}

#[derive(Serialize)]
struct Status {
    online: bool,
    login: bool,
}

#[tauri::command]
async fn server_status(state: State<'_, AppState>) -> Result<Status, String> {
    let s = state.settings.lock().unwrap().server.clone();
    let (world, bnet) = tokio::join!(api::port_open(&s.address, s.world_port), api::port_open(&s.address, s.bnet_port));
    Ok(Status { online: world, login: bnet })
}

/// The website's news in `lang`, the language the UI resolved (the setting, or the system's when it is empty).
#[tauri::command]
async fn news(state: State<'_, AppState>, lang: Option<String>) -> Result<Vec<api::NewsItem>, String> {
    let website = state.settings.lock().unwrap().server.website.clone();
    if website.is_empty() {
        return Ok(Vec::new());
    }
    api::news(&website, lang.as_deref().unwrap_or("")).await
}

#[tauri::command]
async fn patch_notes(state: State<'_, AppState>) -> Result<Vec<api::PatchNote>, String> {
    let website = state.settings.lock().unwrap().server.website.clone();
    if website.is_empty() {
        return Ok(Vec::new());
    }
    api::patch_notes(&website).await
}

/// What the Addons tab draws: the AddOns folder's addons, and whether the game folder is set.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AddonsState {
    game_found: bool,
    installed: Vec<addons::Installed>,
    managed: std::collections::BTreeMap<String, String>,
}

#[tauri::command]
async fn addons_installed(state: State<'_, AppState>) -> Result<AddonsState, String> {
    let settings = play_settings(&state);
    let dir = addons::addons_dir(std::path::Path::new(&settings.game_dir));
    let installed = tokio::task::spawn_blocking(move || addons::scan_installed(&dir)).await.map_err(|e| e.to_string())?;
    Ok(AddonsState { game_found: settings.game_found(), installed, managed: addons::Manifest::load(std::path::Path::new(&settings.game_dir)).installed })
}

#[tauri::command]
async fn addons_catalog(state: State<'_, AppState>) -> Result<Vec<addons::CatalogEntry>, String> {
    let settings = play_settings(&state);
    let catalog = addons::fetch_catalog(&settings.server.website).await?;
    if !settings.game_found() {
        return Ok(catalog);
    }
    // Installed addons ask their own GitHub repository for its latest release: a new one shows at once.
    let dir = addons::addons_dir(std::path::Path::new(&settings.game_dir));
    let folders: Vec<String> = tokio::task::spawn_blocking(move || addons::scan_installed(&dir).into_iter().map(|a| a.folder).collect())
        .await
        .unwrap_or_default();
    Ok(addon_releases::refresh_installed(catalog, &folders).await)
}

/// The catalog entry `id`, read fresh so the checksum is the server's current one.
async fn catalog_entry(state: &State<'_, AppState>, id: &str) -> Result<(addons::CatalogEntry, std::path::PathBuf), String> {
    let settings = play_settings(&state);
    if !settings.game_found() {
        return Err(t("addons_no_game").into());
    }
    let entry = if addons::curseforge_id(id).is_some() {
        addons::curseforge_mod(&settings.server.website, id).await?
    } else {
        addons::fetch_catalog(&settings.server.website)
            .await?
            .into_iter()
            .find(|e| e.id == id)
            .ok_or_else(|| tf("addons_unknown", &[&id]))?
    };
    // The release the Addons tab showed (from the repository itself) is the one installed.
    let entry = addon_releases::refresh(entry).await;
    Ok((entry, addons::addons_dir(std::path::Path::new(&settings.game_dir))))
}

fn website(state: &State<'_, AppState>) -> String {
    state.settings.lock().unwrap().server.website.clone()
}

#[tauri::command]
async fn shop_balance(state: State<'_, AppState>) -> Result<Option<u32>, String> {
    let Some(session) = Session::load() else {
        return Ok(None);
    };
    let (site, selected) = {
        let settings = state.settings.lock().unwrap();
        (settings.server.website.clone(), settings.game_account.clone())
    };
    let game_account = if session.game_accounts.is_empty() {
        String::new()
    } else {
        api::choose_account(&session.game_accounts, &selected)
    };
    let Some(balance) = api::shop_balance(&site, &session.token, &game_account).await else {
        return Ok(None);
    };
    let same_session = Session::load().is_some_and(|current| current.token == session.token);
    let settings = state.settings.lock().unwrap();
    Ok((same_session && settings.game_account == selected && settings.server.website == site)
        .then_some(balance))
}

#[tauri::command]
async fn addons_cf_status(state: State<'_, AppState>) -> Result<bool, String> {
    Ok(addons::curseforge_enabled(&website(&state)).await)
}

#[tauri::command]
async fn addons_cf_search(state: State<'_, AppState>, query: String, sort: String) -> Result<Vec<addons::CatalogEntry>, String> {
    addons::curseforge_search(&website(&state), &query, &sort).await
}

#[tauri::command]
async fn addons_cf_featured(state: State<'_, AppState>) -> Result<Vec<addons::CatalogEntry>, String> {
    addons::curseforge_featured(&website(&state)).await
}

#[tauri::command]
async fn addons_cf_mod(state: State<'_, AppState>, id: String) -> Result<addons::CatalogEntry, String> {
    addons::curseforge_mod(&website(&state), &id).await
}

#[tauri::command]
async fn addon_install(state: State<'_, AppState>, id: String) -> Result<String, String> {
    let (entry, dir) = catalog_entry(&state, &id).await?;
    let game_dir = std::path::PathBuf::from(play_settings(&state).game_dir);
    let zip = addons::download(&entry).await?;
    let e = entry.clone();
    tokio::task::spawn_blocking(move || addons::install_zip(&zip, &e, &dir)).await.map_err(|e| e.to_string())??;
    let mut manifest = addons::Manifest::load(&game_dir);
    manifest.installed.insert(entry.id.clone(), entry.version.clone());
    let _ = manifest.save(&game_dir);
    Ok(entry.version)
}

#[tauri::command]
async fn addon_remove(state: State<'_, AppState>, id: String) -> Result<(), String> {
    let (entry, dir) = catalog_entry(&state, &id).await?;
    let game_dir = std::path::PathBuf::from(play_settings(&state).game_dir);
    let e = entry.clone();
    tokio::task::spawn_blocking(move || addons::remove(&e, &dir)).await.map_err(|e| e.to_string())??;
    let mut manifest = addons::Manifest::load(&game_dir);
    manifest.installed.remove(&entry.id);
    let _ = manifest.save(&game_dir);
    Ok(())
}

#[tauri::command]
async fn checks(state: State<'_, AppState>) -> Result<system::Checks, String> {
    let settings = state.settings.lock().unwrap().clone();
    tokio::task::spawn_blocking(move || system::check(&settings)).await.map_err(|e| e.to_string())
}

#[tauri::command]
async fn repair(state: State<'_, AppState>) -> Result<system::Checks, String> {
    let settings = state.settings.lock().unwrap().clone();
    tokio::task::spawn_blocking(move || {
        system::repair(&settings)?;
        Ok(system::check(&settings))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn play(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    if state.playing.swap(true, Ordering::SeqCst) {
        return Err(t("already_running").into());
    }
    let ready = state.settings.lock().unwrap().clone();
    let ready = chosen_realm(&ready, test_up(&state)).is_none_or(|(realm, first)| installs::status(&ready, realm, first) == installs::Status::Ready);
    if !ready || state.installing.load(Ordering::SeqCst) {
        state.playing.store(false, Ordering::SeqCst);
        return Err(t("not_installed").into());
    }
    let result = start(&app, play_settings(&state)).await;
    if result.is_err() {
        state.playing.store(false, Ordering::SeqCst);
    }
    result
}

async fn start(app: &AppHandle, settings: Settings) -> Result<(), String> {
    if !settings.game_found() {
        return Err(t("game_not_found").into());
    }
    // an LTR realm: play_settings put the LTR's login server in settings.server; its session is its own
    let test = settings.realm_login == api::TEST_LOGIN && Server::test_login().is_some_and(|s| s.address == settings.server.address);
    let session = if test { Session::load_test() } else { Session::load() }.ok_or(t("login_first"))?;
    emit(app, "step", t("step_connecting"));
    let api = api::Api::new(&settings.server).await?;
    let login = match api.launcher_login(&session.token).await {
        Err(e) if e == "expired" && test => {
            Session::clear_test();
            *app.state::<AppState>().test_login.lock().unwrap() = "login";
            return Err(t("session_expired").into());
        }
        Err(e) if e == "expired" => {
            Session::clear();
            app.state::<AppState>().admin.store(false, Ordering::SeqCst);
            return Err(t("session_expired").into());
        }
        other => other?,
    };
    if !test {
        remember_login(&app.state::<AppState>(), &login);
    }

    emit(app, "step", t("step_preparing"));
    let s = settings.clone();
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        game::write_wtf(&s)?;
        #[cfg(target_os = "linux")]
        system::install_ca_in_prefix(&s)?;
        let account = api::choose_account(&login.account_names(), &s.game_account);
        let portal = format!("{}:{}", s.server.portal, s.server.bnet_port);
        let ticket = login.ticket_for(s.realm_id);
        #[cfg(not(target_os = "macos"))]
        game::write_launch_options(&s, &portal, &ticket, &account)?;
        #[cfg(target_os = "macos")]
        macos::write_launch_options(&portal, &ticket, &account)?;
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())??;
    launch(app, settings).await
}

/// macOS: re-signed copy of the game with keypatch.dylib, followed through the library's log.
#[cfg(target_os = "macos")]
async fn launch(app: &AppHandle, settings: Settings) -> Result<(), String> {
    let (a, s) = (app.clone(), settings.clone());
    let copy = tokio::task::spawn_blocking(move || macos::prepare_copy(&s, |m| emit(&a, "step", m)))
        .await
        .map_err(|e| e.to_string())??;
    emit(app, "step", t("step_launching"));
    let (child, log) = macos::spawn(&settings, &copy)?;
    let app = app.clone();
    std::thread::spawn(move || {
        emit(&app, "running", t("running"));
        match macos::watch(child, &log, |kind, m| emit(&app, kind, m)) {
            Ok(()) => emit(&app, "closed", t("closed")),
            Err(e) => emit(&app, "error", e),
        }
        app.state::<AppState>().playing.store(false, Ordering::SeqCst);
    });
    Ok(())
}

/// Windows, Linux: the game is started, then the patcher writes the key into its memory.
#[cfg(not(target_os = "macos"))]
async fn launch(app: &AppHandle, settings: Settings) -> Result<(), String> {
    emit(app, "step", t("step_launching"));
    let news = patcher::news_url(&settings.server.address);
    let patcher = patcher::Patcher::new(&settings.server.public_key, settings.server.region_group, news.as_deref())?;
    let mut child = game::spawn(&settings)?;
    let app = app.clone();
    std::thread::spawn(move || {
        // reap the started process (on Linux it is umu-run / gamescope, which may exit early)
        let child_pid = child.id();
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        let first = wait_for_client(child_pid);
        match first {
            Some(mem) => {
                emit(&app, "running", t("running"));
                patcher.watch(
                    Box::new(mem),
                    |cur| {
                        let other = patcher::find_client()?;
                        let better = !cur.alive() || other.rss() > (current_rss(cur) * 2).max(50 * 1024);
                        (other_pid(&other) != cur.pid() && better).then(|| Box::new(other) as Box<dyn patcher::Memory>)
                    },
                    |ev| match ev {
                        patcher::Event::Log(m) => emit(&app, "log", m),
                        patcher::Event::Ready => emit(&app, "ready", t("ready")),
                        patcher::Event::Closed => {}
                    },
                );
                emit(&app, "closed", t("closed"));
            }
            None => emit(&app, "error", t("not_started")),
        }
        app.state::<AppState>().playing.store(false, Ordering::SeqCst);
    });
    Ok(())
}


#[cfg(not(target_os = "macos"))]
fn other_pid(m: &patcher::ProcessMemory) -> u32 {
    use patcher::Memory;
    m.pid()
}

#[cfg(not(target_os = "macos"))]
fn current_rss(m: &dyn patcher::Memory) -> u64 {
    patcher::ProcessMemory::open(m.pid()).map(|p| p.rss()).unwrap_or(0)
}

#[cfg(not(target_os = "macos"))]
fn wait_for_client(child_pid: u32) -> Option<patcher::ProcessMemory> {
    #[cfg(windows)]
    if let Some(m) = patcher::ProcessMemory::open(child_pid) {
        return Some(m);
    }
    let _ = child_pid;
    for _ in 0..180 {
        if let Some(m) = patcher::find_client() {
            return Some(m);
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    None
}

/// A newer launcher on the server's website, if there is one (None also when this build cannot update itself).
#[tauri::command]
async fn update_check(app: AppHandle, state: State<'_, AppState>) -> Result<Option<update::Available>, String> {
    let website = state.settings.lock().unwrap().server.website.clone();
    update::check(&app, &website).await
}

/// Downloads the update found by update_check in the background, without installing it. Some(ready) once it waits
/// for update_install.
#[tauri::command]
async fn update_download(app: AppHandle) -> Result<Option<update::Available>, String> {
    update::download(&app).await
}

/// "Restart and update": installs the downloaded update and restarts the launcher. Refused while the game runs: the
/// launcher watches the game and puts it back on screen when it closes.
#[tauri::command]
async fn update_install(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    if state.playing.load(Ordering::SeqCst) {
        return Err(t("update_playing").to_string());
    }
    update::install(app).map_err(|e| tf("update_failed", &[&e]))
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    Session::clear_unkept();
    let mut builder = tauri::Builder::default().plugin(tauri_plugin_dialog::init()).plugin(tauri_plugin_opener::init());
    // Only a build that carries the server's update signing key can update itself (update.rs).
    if let Some(key) = update::pubkey() {
        builder = builder.plugin(tauri_plugin_updater::Builder::new().pubkey(key).build());
    }
    builder
        .manage(update::Pending::default())
        .manage(AppState {
            // the games known from last time first: the settings find the chosen game's folder with them
            settings: Mutex::new({
                games::load_cache();
                Settings::load()
            }),
            playing: AtomicBool::new(false),
            installing: AtomicBool::new(false),
            stop_install: AtomicBool::new(false),
            admin: AtomicBool::new(Session::load().is_some_and(|s| s.admin)),
            test_login: Mutex::new("off"),
        })
        .invoke_handler(tauri::generate_handler![
            get_state, save_settings, set_language, detect_locale, games, set_game, set_realm, install_info, install_realm, install_stop, find_game, open_battle_net, show_login, show_test_login, test_login_refresh, login, logout, quit, server_status, news, patch_notes, set_game_account, checks, repair, play,
            addons_installed, addons_catalog, addon_install, addon_remove, shop_balance,
            addons_cf_status, addons_cf_search, addons_cf_featured, addons_cf_mod,
            bots::bots_hardware, bots::bots_catalog, bots::bots_status, bots::bots_enable, bots::bots_disable,
            bots::bots_remove, bots::bots_resume, admin_refresh, admin::admin_me, admin::admin_status,
            admin::admin_server, admin::admin_create_account, admin::admin_console, admin::admin_settings_get,
            admin::admin_settings_put, admin::admin_bots_model_get, admin::admin_bots_model_pull,
            admin::admin_bots_model_delete, admin::admin_bots_model_power, admin::admin_bots_model_select,
            bots::bots_set_mode, update_check, update_download, update_install
        ])
        .setup(|app| {
            // the launcher's window is made hidden (tauri.conf.json): it shows at once with a login; without one its page
            // asks for the login window (app.js refresh)
            if let Some(session) = Session::load() {
                let state = app.state::<AppState>();
                let mut settings = state.settings.lock().unwrap();
                if settings.last_email.is_empty() {
                    settings.last_email = session.email.to_lowercase();
                    let _ = settings.save();
                }
                if let Some(main) = app.get_webview_window("main") {
                    let _ = main.show();
                }
            }
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building Forever Launcher")
        .run(|_app, event| {
            // Quitting the launcher (Cmd+Q, closing the window) stops the bots' Ollama it started: it was detached so it
            // could outlive a launcher restart, which left a model server running in the background after every quit.
            if let tauri::RunEvent::Exit = event {
                bots::stop_on_exit();
                Session::clear_unkept();
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn realm(id: u32, online: bool) -> api::Realm {
        api::Realm { id, name: format!("R{id}"), online, login: String::new() }
    }

    #[test]
    fn logging_in_to_the_ltr_chooses_its_realm() {
        // the live realm was chosen; "LTR" in the picker opened the LTR's login
        let mut s = Settings { realm_id: 1, ..Settings::default() };
        assert!(choose_test_realm(&mut s, &[realm(70, false), realm(75, true)]));
        assert_eq!((s.realm_id, s.realm_login.as_str()), (75, api::TEST_LOGIN));

        // none up: its first
        let mut s = Settings { realm_id: 1, ..Settings::default() };
        assert!(choose_test_realm(&mut s, &[realm(70, false), realm(75, false)]));
        assert_eq!(s.realm_id, 70);

        // it lists none: the choice stays
        let mut s = Settings { realm_id: 1, ..Settings::default() };
        assert!(!choose_test_realm(&mut s, &[]));
        assert_eq!((s.realm_id, s.realm_login.as_str()), (1, ""));
    }
}
