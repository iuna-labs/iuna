use std::{
    error::Error,
    fs,
    io::{self, ErrorKind},
    path::Path,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

use tauri::{AppHandle, Manager, State, WindowEvent};
use tauri_plugin_shell::{
    ShellExt,
    process::{CommandChild, CommandEvent},
};
use tauri_plugin_updater::{Update, UpdaterExt};

#[cfg(any(target_os = "macos", target_os = "windows"))]
use tauri::{
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
};

struct IunaSidecar(Mutex<Option<CommandChild>>);
struct IunaSleepInhibitor(Mutex<Option<SleepInhibitor>>);
struct PendingDesktopUpdate(Mutex<Option<Update>>);
struct DesktopCredentials {
    operator_token: String,
}
/// The launch of the current sidecar. Events of a replaced sidecar carry an older generation.
struct NodeLaunchState(Mutex<(u64, NodeLaunch)>);

const KNOWN_NODES: &str = include_str!("../../KNOWN_NODES.txt");

/// A desktop node cannot find the network on its own, so it starts with the published bootstrap
/// nodes. They do not decide which blocks are valid, and the user can remove them for good.
fn bootstrap_peer_args(known_nodes: &str) -> Vec<&str> {
    known_nodes
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .flat_map(|peer| ["--bootstrap-peer", peer])
        .collect()
}

/// The networks the node can run on, as its `--network` flag names them.
const NETWORKS: [&str; 2] = ["mainnet", "testnet"];

/// Where the desktop app remembers the network its node runs on, in the app data directory.
const NETWORK_FILE: &str = "network";

/// The saved network, or mainnet when nothing valid is saved.
fn saved_network(app_data: &Path) -> &'static str {
    let saved = fs::read_to_string(app_data.join(NETWORK_FILE)).unwrap_or_default();
    NETWORKS
        .into_iter()
        .find(|network| *network == saved.trim())
        .unwrap_or("mainnet")
}

/// Mainnet starts from the published bootstrap nodes. Testnet keeps its own chain and settings
/// below the default data directory and finds its own bootstrap nodes, and the management port
/// stays the one this app opens.
fn node_args<'a>(network: &'a str, known_nodes: &'a str) -> Vec<&'a str> {
    if network == "mainnet" {
        bootstrap_peer_args(known_nodes)
    } else {
        vec!["--network", network]
    }
}

/// The node prints this on stdout only after binding the management port. Seeing it from our own
/// child proves that child owns the port, so the launcher never trusts whatever else listens there.
const NODE_READY_LINE: &str = "operator API: http://127.0.0.1:8080/api/status";

#[derive(Clone, Debug, Eq, PartialEq)]
enum NodeLaunch {
    Starting { error: Option<String> },
    Ready,
    Failed(String),
}

impl NodeLaunch {
    fn observe(&mut self, event: &CommandEvent) {
        match event {
            CommandEvent::Stdout(line) if matches!(self, Self::Starting { .. }) => {
                if String::from_utf8_lossy(line).trim_end() == NODE_READY_LINE {
                    *self = Self::Ready;
                }
            }
            CommandEvent::Stderr(line) => {
                let Self::Starting { error } = self else {
                    return;
                };
                let line = String::from_utf8_lossy(line);
                let line = line.trim_end();
                if let Some(message) = line.strip_prefix("Error: ") {
                    *error = Some(message.to_owned());
                } else if let Some(error) = error {
                    // anyhow prints the causes below the error, one per line and numbered when
                    // there are several; joined as `{:#}` would, the launcher shows the real cause.
                    let cause = line.trim_start();
                    let cause = cause
                        .split_once(": ")
                        .filter(|(index, _)| index.parse::<u32>().is_ok())
                        .map_or(cause, |(_, cause)| cause);
                    if !cause.is_empty() && cause != "Caused by:" {
                        error.push_str(": ");
                        error.push_str(cause);
                    }
                }
            }
            CommandEvent::Error(message) => *self = Self::Failed(message.clone()),
            CommandEvent::Terminated(_) => {
                let reason = match self {
                    Self::Starting { error: Some(error) } => error.clone(),
                    Self::Failed(reason) => reason.clone(),
                    _ => "the node process stopped".to_owned(),
                };
                *self = Self::Failed(reason);
            }
            _ => {}
        }
    }
}

static SIDECAR: OnceLock<IunaSidecar> = OnceLock::new();
static SLEEP_INHIBITOR: OnceLock<IunaSleepInhibitor> = OnceLock::new();

fn main() {
    let updater = tauri_plugin_updater::Builder::new()
        .pubkey(include_str!("../../config/update-signing.key.pub").trim());
    tauri::Builder::default()
        .plugin(tauri_plugin_shell::init())
        .plugin(updater.build())
        .manage(PendingDesktopUpdate(Mutex::new(None)))
        .manage(NodeLaunchState(Mutex::new((
            0,
            NodeLaunch::Starting { error: None },
        ))))
        .invoke_handler(tauri::generate_handler![
            check_desktop_update,
            install_desktop_update,
            desktop_operator_token,
            switch_desktop_network
        ])
        .setup(|app| {
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            setup_desktop_tray(app)?;

            let app_data = app.path().app_data_dir().map_err(setup_error)?;
            fs::create_dir_all(&app_data).map_err(setup_error)?;
            // Earlier versions kept one token for good. Every launch now gets its own, so a
            // token seen by whatever held the port after a node stopped dies with that launch.
            // No node accepts the old file's token any more, so failing to delete it is harmless.
            if let Err(error) = remove_if_present(&app_data.join("operator.token")) {
                eprintln!("iuna desktop could not remove its old operator token file: {error}");
            }
            let operator_token = random_secret()?;
            app.manage(DesktopCredentials { operator_token });
            start_node(app.handle()).map_err(io::Error::other)?;

            Ok(())
        })
        .on_window_event(|_window, event| {
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                if let Err(error) = _window.hide() {
                    eprintln!("iuna desktop could not hide its window: {error}");
                }
            }

            // Without a tray, closing the window quits, and quitting stops the node off the
            // event loop.
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                _window.app_handle().exit(0);
            }
        })
        .build(tauri::generate_context!())
        .expect("error while building iuna desktop")
        .run(|app, event| {
            #[cfg(target_os = "macos")]
            if matches!(
                &event,
                tauri::RunEvent::Reopen {
                    has_visible_windows: false,
                    ..
                }
            ) {
                show_main_window(app);
            }

            // Stopping the node can take seconds. It runs on its own thread, so the app does not
            // hang meanwhile, and the app exits once it is done. A restart cannot be held up;
            // the update installer stops the node before it restarts.
            if let tauri::RunEvent::ExitRequested { api, code, .. } = &event
                && *code != Some(tauri::RESTART_EXIT_CODE)
                && (STOPPING_NODE.load(Ordering::SeqCst)
                    || NODE_RESTARTING.load(Ordering::SeqCst)
                    || sidecar_running())
            {
                api.prevent_exit();
                if !STOPPING_NODE.swap(true, Ordering::SeqCst) {
                    for window in app.webview_windows().values() {
                        let _ = window.hide();
                    }
                    let app = app.clone();
                    std::thread::spawn(move || {
                        // A restart in progress finishes first; it starts no node once it sees
                        // STOPPING_NODE, and any node it did start is stopped here.
                        while NODE_RESTARTING.load(Ordering::SeqCst) {
                            std::thread::sleep(std::time::Duration::from_millis(100));
                        }
                        stop_sidecar();
                        STOPPING_NODE.store(false, Ordering::SeqCst);
                        app.exit(0);
                    });
                }
                return;
            }

            if matches!(
                event,
                tauri::RunEvent::Exit | tauri::RunEvent::ExitRequested { .. }
            ) {
                stop_sidecar();
            }
        });
}

/// Starts the node on the saved network.
fn start_node(app: &AppHandle) -> Result<(), String> {
    let app_data = app
        .path()
        .app_data_dir()
        .map_err(|error| error.to_string())?;
    start_node_on(app, saved_network(&app_data), false)
}

/// Starts the node on `network`. With `save`, that network becomes the saved choice once the node
/// reports that it owns the port, so a node that never gets there leaves the choice unchanged.
fn start_node_on(app: &AppHandle, network: &'static str, save: bool) -> Result<(), String> {
    let operator_token = app.state::<DesktopCredentials>().operator_token.clone();
    let app_data = app
        .path()
        .app_data_dir()
        .map_err(|error| error.to_string())?;
    let generation = {
        let launch = app.state::<NodeLaunchState>();
        let mut launch = launch.0.lock().expect("node launch mutex poisoned");
        launch.0 += 1;
        launch.1 = NodeLaunch::Starting { error: None };
        launch.0
    };
    let spawned = app
        .shell()
        .sidecar("iuna-sidecar")
        .map_err(|error| error.to_string())
        .and_then(|command| {
            command
                .current_dir(&app_data)
                .env("IUNA_OPERATOR_TOKEN", operator_token)
                .args(node_args(network, KNOWN_NODES))
                .spawn()
                .map_err(|error| error.to_string())
        });
    let (mut events, child) = match spawned {
        Ok(spawned) => spawned,
        Err(error) => {
            // The launcher may already be waiting for this launch; without this it would wait
            // forever for a node that never started.
            fail_launch(app, generation, &error);
            return Err(error);
        }
    };

    keep_system_awake_while_node_runs();

    let handle = app.clone();
    let mut save = save.then(|| app_data.join(NETWORK_FILE));
    tauri::async_runtime::spawn(async move {
        while let Some(event) = events.recv().await {
            let launch = handle.state::<NodeLaunchState>();
            let mut launch = launch.0.lock().expect("node launch mutex poisoned");
            if launch.0 == generation {
                launch.1.observe(&event);
                if launch.1 == NodeLaunch::Ready
                    && let Some(path) = save.take()
                    && let Err(error) = fs::write(path, network)
                {
                    eprintln!("iuna desktop could not save its network choice: {error}");
                }
            }
        }
    });

    let sidecar = SIDECAR.get_or_init(|| IunaSidecar(Mutex::new(None)));
    *sidecar.0.lock().expect("sidecar mutex poisoned") = Some(child);
    Ok(())
}

/// Marks `generation` as failed, so a launcher waiting for it shows the error instead of waiting.
fn fail_launch(app: &AppHandle, generation: u64, error: &str) {
    let launch = app.state::<NodeLaunchState>();
    let mut launch = launch.0.lock().expect("node launch mutex poisoned");
    if launch.0 == generation {
        launch.1 = NodeLaunch::Failed(error.to_owned());
    }
}

/// Restarts the node on another network. The window first returns to the launcher page, so the
/// management screen reopens only once the new node owns the port, exactly as at app start. The
/// choice is saved only once the new node owns the port, so a failed switch never changes the
/// next launch, and a node that cannot even be spawned gives way to the previous network's node.
#[tauri::command]
async fn switch_desktop_network(app: AppHandle, network: String) -> Result<(), String> {
    let network = NETWORKS
        .into_iter()
        .find(|known| *known == network)
        .ok_or_else(|| format!("unknown network {network}"))?;
    let app_data = app
        .path()
        .app_data_dir()
        .map_err(|error| error.to_string())?;
    let previous_network = saved_network(&app_data);
    let _restart = NodeRestart::begin()?;
    // A new generation before the window leaves, so the launcher reads "starting" instead of the
    // old node's readiness or its exit while it waits.
    let (previous, generation) = {
        let launch = app.state::<NodeLaunchState>();
        let mut launch = launch.0.lock().expect("node launch mutex poisoned");
        let previous = launch.clone();
        launch.0 += 1;
        launch.1 = NodeLaunch::Starting { error: None };
        (previous, launch.0)
    };
    if let Some(window) = app.get_webview_window("main")
        && let Err(error) = window.navigate(launcher_url())
    {
        // Nothing has stopped yet: the old node and its screen carry on as they were.
        *app.state::<NodeLaunchState>()
            .0
            .lock()
            .expect("node launch mutex poisoned") = previous;
        return Err(error.to_string());
    }
    // Off the async runtime's workers: the node may take seconds to stop.
    if let Err(error) = tauri::async_runtime::spawn_blocking(stop_sidecar).await {
        let error = error.to_string();
        fail_launch(&app, generation, &error);
        return Err(error);
    }
    // A quit that arrived meanwhile waits for this switch; it should not get a new node to stop.
    if STOPPING_NODE.load(Ordering::SeqCst) {
        return Ok(());
    }
    if let Err(error) = start_node_on(&app, network, true) {
        eprintln!("iuna desktop could not start its node on {network}: {error}");
        start_node_on(&app, previous_network, false)?;
    }
    Ok(())
}

/// Set while the node is stopped to be started again, by a network switch or an update. Only one
/// restart runs at a time, and a quit waits for it, so no restart leaves a second node behind.
static NODE_RESTARTING: AtomicBool = AtomicBool::new(false);

struct NodeRestart;

impl NodeRestart {
    fn begin() -> Result<Self, String> {
        NODE_RESTARTING
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .map(|_| Self)
            .map_err(|_| "the node is already restarting".to_owned())
    }
}

impl Drop for NodeRestart {
    fn drop(&mut self) {
        NODE_RESTARTING.store(false, Ordering::SeqCst);
    }
}

/// The bundled launcher page, `desktop/index.html`, at the origin Tauri serves app pages from.
fn launcher_url() -> tauri::Url {
    let origin = if cfg!(target_os = "windows") {
        "http://tauri.localhost"
    } else {
        "tauri://localhost"
    };
    format!("{origin}/index.html")
        .parse()
        .expect("valid launcher URL")
}

/// `None` while the node starts. The token is released only once our own child owns the port.
#[tauri::command]
fn desktop_operator_token(
    credentials: State<'_, DesktopCredentials>,
    launch: State<'_, NodeLaunchState>,
) -> Result<Option<String>, String> {
    match &launch.0.lock().expect("node launch mutex poisoned").1 {
        NodeLaunch::Starting { .. } => Ok(None),
        NodeLaunch::Ready => Ok(Some(credentials.operator_token.clone())),
        NodeLaunch::Failed(reason) => Err(reason.clone()),
    }
}

fn random_secret() -> io::Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes)
        .map_err(|error| io::Error::other(format!("secure randomness unavailable: {error}")))?;
    Ok(hex(&bytes))
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(DIGITS[(byte >> 4) as usize] as char);
        output.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    output
}

#[tauri::command]
async fn check_desktop_update(
    app: AppHandle,
    pending: State<'_, PendingDesktopUpdate>,
) -> Result<Option<String>, String> {
    let update = app
        .updater()
        .map_err(|error| error.to_string())?
        .check()
        .await
        .map_err(|error| error.to_string())?;
    let version = update.as_ref().map(|update| update.version.clone());
    *pending.0.lock().map_err(|_| "updater mutex poisoned")? = update;
    Ok(version)
}

#[tauri::command]
async fn install_desktop_update(
    app: AppHandle,
    pending: State<'_, PendingDesktopUpdate>,
) -> Result<(), String> {
    // Before the update is taken, so a restart already in progress leaves it ready to install.
    let restart = NodeRestart::begin()?;
    let update = pending
        .0
        .lock()
        .map_err(|_| "updater mutex poisoned")?
        .take()
        .ok_or_else(|| "no verified desktop update is ready".to_string())?;
    let bytes = update
        .download(|_, _| {}, || {})
        .await
        .map_err(|error| error.to_string())?;

    // Off the async runtime's workers: the node may take seconds to stop.
    tauri::async_runtime::spawn_blocking(stop_sidecar)
        .await
        .map_err(|error| error.to_string())?;
    if let Err(error) = update.install(bytes) {
        // The app keeps running on the old version, so it needs its node back.
        *pending.0.lock().map_err(|_| "updater mutex poisoned")? = Some(update);
        // A quit that arrived meanwhile has nothing to stop and should not get a new node.
        if !STOPPING_NODE.load(Ordering::SeqCst) {
            start_node(&app)?;
        }
        return Err(error.to_string());
    }
    drop(restart);

    #[cfg(not(target_os = "windows"))]
    app.restart();
    #[cfg(target_os = "windows")]
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn setup_desktop_tray(app: &tauri::App) -> tauri::Result<()> {
    const OPEN_MENU_ID: &str = "open-iuna";
    const QUIT_MENU_ID: &str = "quit-iuna";

    let open = MenuItem::with_id(app, OPEN_MENU_ID, "Open iuna", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, QUIT_MENU_ID, "Quit iuna", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&open, &quit])?;

    let mut tray = TrayIconBuilder::new()
        .menu(&menu)
        .tooltip("iuna — node running")
        .show_menu_on_left_click(cfg!(target_os = "macos"))
        .on_menu_event(|app, event| match event.id().as_ref() {
            OPEN_MENU_ID => show_main_window(app),
            QUIT_MENU_ID => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if cfg!(target_os = "windows")
                && matches!(
                    event,
                    TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    }
                )
            {
                show_main_window(tray.app_handle());
            }
        });

    tray = tray
        .icon(tauri::include_image!("./icons/tray-icon.png"))
        .icon_as_template(cfg!(target_os = "macos"));

    tray.build(app)?;
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn show_main_window(app: &tauri::AppHandle) {
    let Some(window) = app.get_webview_window("main") else {
        eprintln!("iuna desktop could not find its main window");
        return;
    };

    if let Err(error) = window
        .show()
        .and_then(|_| window.unminimize())
        .and_then(|_| window.set_focus())
    {
        eprintln!("iuna desktop could not show its window: {error}");
    }
}

/// Set while a quit waits for the node to stop.
static STOPPING_NODE: AtomicBool = AtomicBool::new(false);

fn sidecar_running() -> bool {
    SIDECAR
        .get()
        .is_some_and(|sidecar| sidecar.0.lock().expect("sidecar mutex poisoned").is_some())
}

fn stop_sidecar() {
    if let Some(sidecar) = SIDECAR.get()
        && let Some(child) = sidecar.0.lock().expect("sidecar mutex poisoned").take()
    {
        stop_child(child);
    }
    release_system_awake_inhibitor();
}

/// How long the node gets to save its mempool and close its peers before it is killed.
#[cfg(unix)]
const NODE_STOP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Asks the node to shut down as on Ctrl-C, so it saves what only lives in memory, and kills it
/// only when it has not exited in time. A restart after a failed update then also finds the port
/// and data directory free. Windows has no such signal, so the node is killed there.
fn stop_child(child: CommandChild) {
    #[cfg(unix)]
    {
        let pid = child.pid().to_string();
        let signal = |signal: &str| {
            std::process::Command::new("kill")
                .args([signal, pid.as_str()])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
        };
        if signal("-TERM") {
            let deadline = std::time::Instant::now() + NODE_STOP_TIMEOUT;
            while std::time::Instant::now() < deadline {
                // Fails once the process is gone; the shell plugin reaps it as soon as it exits.
                if !signal("-0") {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
    }
    let _ = child.kill();
}

fn setup_error(error: impl Error + Send + Sync + 'static) -> Box<dyn Error> {
    Box::new(io::Error::other(error))
}

fn keep_system_awake_while_node_runs() {
    match SleepInhibitor::acquire() {
        Ok(inhibitor) => {
            let store = SLEEP_INHIBITOR.get_or_init(|| IunaSleepInhibitor(Mutex::new(None)));
            *store.0.lock().expect("sleep inhibitor mutex poisoned") = Some(inhibitor);
        }
        Err(error) => {
            eprintln!("iuna desktop could not prevent system sleep: {error}");
        }
    }
}

fn release_system_awake_inhibitor() {
    let Some(store) = SLEEP_INHIBITOR.get() else {
        return;
    };
    let _ = store
        .0
        .lock()
        .expect("sleep inhibitor mutex poisoned")
        .take();
}

#[cfg(target_os = "macos")]
struct SleepInhibitor {
    assertion_id: u32,
}

#[cfg(target_os = "macos")]
impl SleepInhibitor {
    fn acquire() -> io::Result<Self> {
        macos_sleep::prevent_idle_system_sleep("iuna node is running")
            .map(|assertion_id| Self { assertion_id })
    }
}

#[cfg(target_os = "macos")]
impl Drop for SleepInhibitor {
    fn drop(&mut self) {
        let _ = macos_sleep::release_assertion(self.assertion_id);
    }
}

#[cfg(target_os = "macos")]
mod macos_sleep {
    use std::{
        ffi::{CString, c_char, c_void},
        io, ptr,
    };

    type CFStringRef = *const c_void;
    type IOReturn = i32;

    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    const K_IOPM_ASSERTION_LEVEL_ON: u32 = 255;
    const K_IO_RETURN_SUCCESS: IOReturn = 0;

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithCString(
            alloc: *const c_void,
            c_str: *const c_char,
            encoding: u32,
        ) -> CFStringRef;
        fn CFRelease(cf: *const c_void);
    }

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOPMAssertionCreateWithName(
            assertion_type: CFStringRef,
            assertion_level: u32,
            assertion_name: CFStringRef,
            assertion_id: *mut u32,
        ) -> IOReturn;
        fn IOPMAssertionRelease(assertion_id: u32) -> IOReturn;
    }

    pub fn prevent_idle_system_sleep(reason: &str) -> io::Result<u32> {
        let assertion_type = cf_string("PreventUserIdleSystemSleep")?;
        let assertion_name = cf_string(reason)?;
        let mut assertion_id = 0_u32;
        let result = unsafe {
            IOPMAssertionCreateWithName(
                assertion_type,
                K_IOPM_ASSERTION_LEVEL_ON,
                assertion_name,
                &mut assertion_id,
            )
        };
        unsafe {
            CFRelease(assertion_type);
            CFRelease(assertion_name);
        }
        if result == K_IO_RETURN_SUCCESS {
            Ok(assertion_id)
        } else {
            Err(io::Error::other(format!(
                "IOPMAssertionCreateWithName failed with status {result}"
            )))
        }
    }

    pub fn release_assertion(assertion_id: u32) -> io::Result<()> {
        let result = unsafe { IOPMAssertionRelease(assertion_id) };
        if result == K_IO_RETURN_SUCCESS {
            Ok(())
        } else {
            Err(io::Error::other(format!(
                "IOPMAssertionRelease failed with status {result}"
            )))
        }
    }

    fn cf_string(value: &str) -> io::Result<CFStringRef> {
        let value = CString::new(value)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        let cf_string = unsafe {
            CFStringCreateWithCString(ptr::null(), value.as_ptr(), K_CF_STRING_ENCODING_UTF8)
        };
        if cf_string.is_null() {
            Err(io::Error::other("CFStringCreateWithCString returned null"))
        } else {
            Ok(cf_string)
        }
    }
}

#[cfg(target_os = "windows")]
struct SleepInhibitor;

#[cfg(target_os = "windows")]
impl SleepInhibitor {
    fn acquire() -> io::Result<Self> {
        windows_sleep::prevent_idle_system_sleep()?;
        Ok(Self)
    }
}

#[cfg(target_os = "windows")]
impl Drop for SleepInhibitor {
    fn drop(&mut self) {
        let _ = windows_sleep::clear_sleep_requirement();
    }
}

#[cfg(target_os = "windows")]
mod windows_sleep {
    use std::io;

    const ES_CONTINUOUS: u32 = 0x8000_0000;
    const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetThreadExecutionState(es_flags: u32) -> u32;
    }

    pub fn prevent_idle_system_sleep() -> io::Result<()> {
        set_execution_state(ES_CONTINUOUS | ES_SYSTEM_REQUIRED)
    }

    pub fn clear_sleep_requirement() -> io::Result<()> {
        set_execution_state(ES_CONTINUOUS)
    }

    fn set_execution_state(flags: u32) -> io::Result<()> {
        let previous = unsafe { SetThreadExecutionState(flags) };
        if previous == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

#[cfg(target_os = "linux")]
struct SleepInhibitor {
    child: Option<std::process::Child>,
}

#[cfg(target_os = "linux")]
impl SleepInhibitor {
    fn acquire() -> io::Result<Self> {
        let parent_pid = std::process::id().to_string();
        let child = std::process::Command::new("systemd-inhibit")
            .args([
                "--what=sleep",
                "--mode=block",
                "--why=iuna node is running",
                "sh",
                "-c",
                "trap 'exit 0' TERM; while kill -0 \"$1\" 2>/dev/null; do sleep 30 & wait $!; done",
                "iuna-sleep-inhibitor",
                &parent_pid,
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()?;
        Ok(Self { child: Some(child) })
    }
}

#[cfg(target_os = "linux")]
impl Drop for SleepInhibitor {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
struct SleepInhibitor;

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
impl SleepInhibitor {
    fn acquire() -> io::Result<Self> {
        Ok(Self)
    }
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    fn stdout(line: &str) -> CommandEvent {
        CommandEvent::Stdout(line.as_bytes().to_vec())
    }

    fn terminated() -> CommandEvent {
        CommandEvent::Terminated(tauri_plugin_shell::process::TerminatedPayload {
            code: Some(1),
            signal: None,
        })
    }

    #[test]
    fn node_is_ready_only_after_our_child_reports_the_bound_port() {
        let mut launch = NodeLaunch::Starting { error: None };
        launch.observe(&stdout("IUNA node · iuna-mainnet"));
        assert_eq!(launch, NodeLaunch::Starting { error: None });
        launch.observe(&stdout(&format!("{NODE_READY_LINE}\n")));
        assert_eq!(launch, NodeLaunch::Ready);
    }

    #[test]
    fn occupied_port_fails_with_the_node_error_and_never_becomes_ready() {
        let mut launch = NodeLaunch::Starting { error: None };
        launch.observe(&CommandEvent::Stderr(
            b"Error: binding operator HTTP listener on 127.0.0.1:8080".to_vec(),
        ));
        launch.observe(&CommandEvent::Stderr(b"Caused by:".to_vec()));
        launch.observe(&terminated());
        assert_eq!(
            launch,
            NodeLaunch::Failed("binding operator HTTP listener on 127.0.0.1:8080".to_owned())
        );
        launch.observe(&stdout(NODE_READY_LINE));
        assert!(matches!(launch, NodeLaunch::Failed(_)));
    }

    #[test]
    fn a_failed_launch_reports_every_cause_of_the_node_error() {
        let mut launch = NodeLaunch::Starting { error: None };
        launch.observe(&CommandEvent::Stderr(b"some earlier warning\n".to_vec()));
        for line in [
            "Error: loading chain\n",
            "\n",
            "Caused by:\n",
            "    0: validating stored block 49712\n",
            "    1: header: bad proof of work\n",
        ] {
            launch.observe(&CommandEvent::Stderr(line.as_bytes().to_vec()));
        }
        launch.observe(&terminated());
        assert_eq!(
            launch,
            NodeLaunch::Failed(
                "loading chain: validating stored block 49712: header: bad proof of work"
                    .to_owned()
            )
        );
    }

    #[test]
    fn a_single_cause_is_reported_without_an_index() {
        let mut launch = NodeLaunch::Starting { error: None };
        for line in [
            "Error: loading chain",
            "",
            "Caused by:",
            "    database is locked",
        ] {
            launch.observe(&CommandEvent::Stderr(line.as_bytes().to_vec()));
        }
        launch.observe(&terminated());
        assert_eq!(
            launch,
            NodeLaunch::Failed("loading chain: database is locked".to_owned())
        );
    }

    #[test]
    fn known_nodes_become_peer_arguments_without_comments() {
        assert_eq!(
            bootstrap_peer_args("# comment\n\n  one.example:1  \ntwo.example:2\n"),
            [
                "--bootstrap-peer",
                "one.example:1",
                "--bootstrap-peer",
                "two.example:2"
            ]
        );
        assert!(bootstrap_peer_args(KNOWN_NODES).contains(&"iuna.jhx.app:9444"));
    }

    #[test]
    fn the_saved_network_picks_the_node_arguments() {
        let directory = std::env::temp_dir().join(format!(
            "iuna-network-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&directory).unwrap();
        assert_eq!(saved_network(&directory), "mainnet");
        fs::write(directory.join(NETWORK_FILE), "testnet\n").unwrap();
        assert_eq!(saved_network(&directory), "testnet");
        fs::write(directory.join(NETWORK_FILE), "--data-dir /tmp").unwrap();
        assert_eq!(saved_network(&directory), "mainnet");
        fs::remove_dir_all(&directory).unwrap();

        assert_eq!(
            node_args("mainnet", KNOWN_NODES),
            bootstrap_peer_args(KNOWN_NODES)
        );
        assert_eq!(node_args("testnet", KNOWN_NODES), ["--network", "testnet"]);
        assert_eq!(launcher_url().path(), "/index.html");
    }

    #[test]
    fn only_one_node_restart_runs_at_a_time() {
        let restart = NodeRestart::begin().unwrap();
        assert!(NODE_RESTARTING.load(Ordering::SeqCst));
        assert!(NodeRestart::begin().is_err());
        drop(restart);
        assert!(!NODE_RESTARTING.load(Ordering::SeqCst));
        drop(NodeRestart::begin().unwrap());
    }

    #[test]
    fn a_stopped_node_is_no_longer_ready() {
        let mut launch = NodeLaunch::Ready;
        launch.observe(&terminated());
        assert!(matches!(launch, NodeLaunch::Failed(_)));
    }

    #[test]
    fn tray_icon_contains_rgba8_pixels_for_its_declared_dimensions() {
        let icon = tauri::include_image!("./icons/tray-icon.png");
        let expected_bytes = icon.width() as usize * icon.height() as usize * 4;

        assert_eq!(icon.rgba().len(), expected_bytes);
        assert!(
            icon.rgba()
                .as_chunks::<4>()
                .0
                .iter()
                .any(|pixel| pixel[3] > 0)
        );
    }

    #[test]
    fn every_launch_gets_a_fresh_random_secret() {
        let first = random_secret().unwrap();
        assert_eq!(first.len(), 64);
        assert!(first.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_ne!(random_secret().unwrap(), first);
    }

    #[test]
    fn a_legacy_token_file_is_removed_and_a_missing_one_is_fine() {
        let directory = std::env::temp_dir().join(format!(
            "iuna-legacy-token-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join("operator.token");
        fs::write(&path, "00").unwrap();

        remove_if_present(&path).unwrap();
        assert!(!path.exists());
        remove_if_present(&path).unwrap();
        fs::remove_dir_all(&directory).unwrap();
    }
}
