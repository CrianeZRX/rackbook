pub mod collector;
pub mod importer;
pub mod model;
pub mod secrets;
pub mod ssh;
pub mod store;
mod update;
mod vpn_proxy;
mod vpn_session;
mod vpn_udp;

use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::json;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, LogicalSize, Manager, PhysicalPosition, PhysicalSize, State, WebviewWindow, WindowEvent};
use uuid::Uuid;

use model::*;
use store::{shq, SecretInput, Store};

type S<'a> = State<'a, Arc<Store>>;

fn uid(s: &str) -> Result<Uuid, String> {
    Uuid::parse_str(s).map_err(|e| e.to_string())
}

// ---------------- background mode, tray, floating panel ----------------

struct FloatWindowState {
    requested: Mutex<LogicalSize<f64>>,
    track_moves: AtomicBool,
    /// the panel's window is being put together on another thread
    building: AtomicBool,
}

fn float_axis(origin: i32, extent: u32, logical: f64, scale: f64, saved: Option<i32>, align_end: bool) -> (i32, u32) {
    let extent = i64::from(extent.max(1));
    let inset = ((12.0 * scale).round() as i64).min((extent - 1) / 2);
    let available = extent - 2 * inset;
    let size = ((logical * scale).ceil() as i64).clamp(1, available);
    let start = i64::from(origin) + inset;
    let end = start + available - size;
    let position = saved.map(i64::from).unwrap_or(if align_end { end } else { start });
    (position.clamp(start, end) as i32, size as u32)
}

fn place_float(app: &AppHandle, w: &WebviewWindow) {
    let state = app.state::<FloatWindowState>();
    let requested = *state.requested.lock().unwrap();
    let store = app.state::<Arc<Store>>();
    let (saved_x, saved_y) = {
        let prefs = store.prefs.read().unwrap();
        (prefs.float_x, prefs.float_y)
    };
    let saved = saved_x.zip(saved_y);
    let saved_monitor = saved.and_then(|(x, y)| {
        w.available_monitors().ok()?.into_iter().find(|m| {
            let dx = i64::from(x) - i64::from(m.position().x);
            let dy = i64::from(y) - i64::from(m.position().y);
            (0..i64::from(m.size().width)).contains(&dx) && (0..i64::from(m.size().height)).contains(&dy)
        })
    });
    let saved = saved.filter(|_| saved_monitor.is_some());
    let monitor = saved_monitor
        .or_else(|| app.get_webview_window("main").and_then(|main| main.current_monitor().ok().flatten()))
        .or_else(|| w.primary_monitor().ok().flatten());
    let Some(monitor) = monitor else {
        state.track_moves.store(false, Ordering::Relaxed);
        let _ = w.set_size(requested);
        return;
    };
    let work = monitor.work_area();
    let scale = monitor.scale_factor();
    let (x, width) = float_axis(work.position.x, work.size.width, requested.width, scale, saved.map(|p| p.0), true);
    let (y, height) = float_axis(work.position.y, work.size.height, requested.height, scale, saved.map(|p| p.1), false);
    let position = PhysicalPosition::new(x, y);
    let size = PhysicalSize::new(width, height);
    let moved = w.outer_position().ok() != Some(position);
    let resized = w.inner_size().ok() != Some(size);
    if moved || resized {
        // A layout adjustment shouldn't be mistaken for a drag and become a saved position.
        state.track_moves.store(false, Ordering::Relaxed);
        if moved { let _ = w.set_position(position); }
        if resized { let _ = w.set_size(size); }
    }
}

#[cfg(test)]
mod float_position_tests {
    use super::float_axis;

    #[test]
    fn right_edge_stays_anchored_as_a_retina_panel_grows() {
        assert_eq!(float_axis(0, 3840, 296.0, 2.0, None, true), (3224, 592));
        assert_eq!(float_axis(0, 3840, 366.0, 2.0, None, true), (3084, 732));
    }

    #[test]
    fn saved_position_is_kept_or_clamped_to_the_monitor() {
        assert_eq!(float_axis(-1920, 1920, 300.0, 1.0, Some(-1100), true), (-1100, 300));
        assert_eq!(float_axis(-1920, 1920, 300.0, 1.0, Some(-100), true), (-312, 300));
    }

    #[test]
    fn tall_panel_fits_below_the_menu_bar() {
        assert_eq!(float_axis(64, 900, 1000.0, 2.0, Some(24), false), (88, 852));
    }
}

/// The floating panel is a web page of its own, with its own process and memory, so its window exists only
/// while the panel is on screen.
fn sync_float(app: &AppHandle) {
    let store = app.state::<Arc<Store>>();
    let wanted = *store.backgrounded.read().unwrap()
        && store.prefs.read().unwrap().float_enabled
        && !store.servers.read().unwrap().is_empty();
    store.set_float_shown(wanted);
    match (app.get_webview_window("float"), wanted) {
        (Some(w), true) => {
            place_float(app, &w);
            let _ = w.show();
        }
        (Some(w), false) => {
            app.state::<FloatWindowState>().track_moves.store(false, Ordering::Relaxed);
            let _ = w.destroy();
        }
        (None, true) => build_float(app),
        (None, false) => {}
    }
}

fn build_float(app: &AppHandle) {
    if app.state::<FloatWindowState>().building.swap(true, Ordering::SeqCst) {
        return;
    }
    let app = app.clone();
    // On Windows a window made from inside a command or an event handler deadlocks, so it gets its own thread.
    std::thread::spawn(move || {
        let built = app.config().app.windows.iter().find(|w| w.label == "float")
            .and_then(|config| tauri::WebviewWindowBuilder::from_config(&app, config).ok())
            .is_some_and(|builder| builder.build().is_ok());
        app.state::<FloatWindowState>().building.store(false, Ordering::SeqCst);
        if built {
            // place and show it, or take it down again if it stopped being wanted meanwhile
            sync_float(&app);
        }
    });
}

fn enter_background(app: &AppHandle) {
    let store = app.state::<Arc<Store>>();
    store.set_backgrounded(true);
    let _ = app.emit("background", true);
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.hide();
    }
    if let Some(t) = app.tray_by_id("main") {
        let _ = t.set_visible(true);
    }
    sync_float(app);
    let float = store.prefs.read().unwrap().float_enabled;
    store.say(format!("已转入后台：舰队继续监控，任务栏右下角有舰船图标{}", if float { "，悬浮窗已弹出。" } else { "。" }), "ok");
}

fn enter_foreground(app: &AppHandle, server: Option<String>) {
    let store = app.state::<Arc<Store>>();
    store.set_backgrounded(false);
    let _ = app.emit("background", false);
    if let Some(t) = app.tray_by_id("main") {
        let _ = t.set_visible(false);
    }
    sync_float(app);
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
        if let Some(s) = server {
            let _ = w.emit("navigate", json!({ "server": s }));
        }
    }
}

fn quit(app: &AppHandle) {
    let store = app.state::<Arc<Store>>().inner().clone();
    let handle = app.clone();
    tauri::async_runtime::spawn(async move {
        store.close_all().await;
        handle.exit(0);
    });
}

// ---------------- commands ----------------

#[tauri::command]
fn get_state(store: S) -> serde_json::Value {
    json!({
        "servers": *store.servers.read().unwrap(),
        "live": *store.live.read().unwrap(),
        "prefs": *store.prefs.read().unwrap(),
        "backgrounded": *store.backgrounded.read().unwrap(),
    })
}

/// The main window reports what it is showing, so that ships nobody is looking at are read less often.
#[tauri::command]
fn set_view(window: WebviewWindow, store: S, visible: bool, pane: String, detail: bool) {
    if window.label() == "main" {
        store.set_view(visible, &pane, detail);
    }
}

/// Servers already configured elsewhere: ~/.ssh/config (or a file the user picked) and PuTTY sessions.
#[tauri::command]
fn scan_configs(path: Option<String>) -> Vec<importer::Found> {
    let mut v = importer::scan_ssh_config(path.as_ref().map(std::path::PathBuf::from));
    if path.is_none() {
        v.extend(importer::scan_putty());
    }
    v
}

#[tauri::command]
async fn save_server(store: S<'_>, cfg: ServerConfig, secrets: Vec<SecretInput>) -> Result<(), String> {
    store.inner().save_server(cfg, secrets).await;
    Ok(())
}

#[tauri::command]
async fn delete_server(store: S<'_>, id: String) -> Result<(), String> {
    store.delete_server(uid(&id)?).await;
    Ok(())
}

#[tauri::command]
fn move_server(store: S, id: String, delta: i32) -> Result<(), String> {
    store.move_server(uid(&id)?, delta);
    Ok(())
}

#[tauri::command]
async fn connect(store: S<'_>, id: String) -> Result<(), String> {
    store.inner().connect(uid(&id)?, false);
    Ok(())
}

#[tauri::command]
async fn disconnect(store: S<'_>, id: String) -> Result<(), String> {
    store.disconnect(uid(&id)?, false).await;
    Ok(())
}

#[tauri::command]
async fn connect_all(store: S<'_>) -> Result<(), String> {
    store.inner().connect_all();
    Ok(())
}

#[tauri::command]
async fn disconnect_all(store: S<'_>) -> Result<(), String> {
    store.disconnect_all().await;
    Ok(())
}

#[tauri::command]
async fn refresh(store: S<'_>, id: String) -> Result<(), String> {
    store.poll(uid(&id)?).await;
    Ok(())
}

#[tauri::command]
async fn switch_account(store: S<'_>, id: String, account: String) -> Result<(), String> {
    store.inner().switch_account(uid(&id)?, uid(&account)?).await;
    Ok(())
}

#[tauri::command]
async fn reprobe(store: S<'_>, id: String) -> Result<(), String> {
    let id = uid(&id)?;
    store.probe(id).await;
    Ok(())
}

#[tauri::command]
async fn set_sudo_password(store: S<'_>, id: String, account: String, value: Option<String>) -> Result<(), String> {
    store.set_sudo_password(uid(&id)?, uid(&account)?, value.filter(|v| !v.is_empty())).await;
    Ok(())
}

#[tauri::command]
async fn test_connection(store: S<'_>, cfg: ServerConfig, secrets: Vec<SecretInput>) -> Result<String, String> {
    store.test_connection(cfg, secrets).await
}

#[tauri::command]
fn forget_host_key(store: S, host: String, port: u16) {
    store.known.forget(&format!("{host}:{port}"));
    store.say(format!("已忘记 {host}:{port} 的主机指纹，下次连接时重新记录。"), "ok");
}

#[tauri::command]
async fn run(store: S<'_>, id: String, cmd: String, stdin: Option<String>, timeout: Option<u64>) -> Result<RunOut, String> {
    Ok(store.run(uid(&id)?, &cmd, stdin.as_deref().map(|s| s.as_bytes()), timeout.unwrap_or(60)).await)
}

#[tauri::command]
async fn get_user_proxy(store: S<'_>, id: String, account: String) -> Result<vpn_proxy::ProxyStatus, String> {
    let conn = store.proxy_connection(uid(&id)?, uid(&account)?).await?;
    vpn_proxy::read_status(&conn).await
}

#[tauri::command]
async fn set_user_proxy(store: S<'_>, id: String, account: String, local_port: u16, tools: u8,
    sites: Option<u8>, domains: Option<Vec<vpn_proxy::CustomSite>>,
) -> Result<vpn_proxy::ProxyStatus, String> {
    if tools > vpn_proxy::ALL_TOOLS || sites.is_some_and(|sites| sites > vpn_proxy::ALL_SITES) {
        return Err("无效的代理应用或网站选项".into());
    }
    store.set_tool_proxy(uid(&id)?, uid(&account)?, local_port, tools, sites, domains).await
}

#[tauri::command]
async fn cancel_user_proxy(store: S<'_>, id: String, account: String) -> Result<vpn_proxy::ProxyStatus, String> {
    store.cancel_user_proxy(uid(&id)?, uid(&account)?).await
}

#[tauri::command]
async fn set_vpn_auto_join(store: S<'_>, id: String, account: String, local_port: u16, enabled: bool) -> Result<vpn_proxy::ProxyStatus, String> {
    if enabled && local_port == 0 {
        return Err("请填写有效的本机 HTTP / Mixed 代理端口".into());
    }
    store.set_automatic_vpn(uid(&id)?, uid(&account)?, enabled.then_some(local_port)).await
}

#[tauri::command]
async fn term_open(store: S<'_>, id: String, cols: u32, rows: u32, image: Option<String>, vpn_account: Option<String>) -> Result<String, String> {
    let id = uid(&id)?;
    match vpn_account {
        Some(account) => store.inner().term_open_mode(id, cols, rows, image.as_deref(), Some(uid(&account)?)).await,
        None => store.inner().term_open(id, cols, rows, image.as_deref()).await,
    }
}

#[tauri::command]
async fn stop_vpn_session(store: S<'_>, id: String, account: String) -> Result<(), String> {
    store.stop_user_vpn_session(uid(&id)?, uid(&account)?).await
}

#[tauri::command]
async fn term_write(store: S<'_>, tid: String, data: String) -> Result<(), String> {
    store.term_write(&tid, data.as_bytes()).await
}

#[tauri::command]
async fn term_resize(store: S<'_>, tid: String, cols: u32, rows: u32) -> Result<(), String> {
    store.term_resize(&tid, cols, rows).await;
    Ok(())
}

#[tauri::command]
async fn term_close(store: S<'_>, tid: String) -> Result<(), String> {
    store.term_close(&tid).await;
    Ok(())
}

#[tauri::command]
async fn sudo(store: S<'_>, id: String, cmd: String, timeout: Option<u64>) -> Result<RunOut, String> {
    Ok(store.sudo(uid(&id)?, &cmd, None, timeout.unwrap_or(90)).await)
}

#[tauri::command]
async fn change_crew_account(store: S<'_>, id: String, account: String, host: String, port: u16, user: String, remove_uid: Option<u32>) -> Result<RunOut, String> {
    store.change_crew_account(uid(&id)?, uid(&account)?, &host, port, &user, remove_uid).await
}

#[tauri::command]
async fn docker(store: S<'_>, id: String, args: String, timeout: Option<u64>) -> Result<RunOut, String> {
    Ok(store.docker(uid(&id)?, &args, timeout.unwrap_or(60)).await)
}

#[tauri::command]
fn docker_via_sudo(store: S, id: String) -> Result<bool, String> {
    Ok(store.docker_via_sudo(uid(&id)?))
}

#[tauri::command]
async fn write_file(store: S<'_>, id: String, path: String, content: String, elevated: bool) -> Result<RunOut, String> {
    Ok(store.write_file(uid(&id)?, &path, content.as_bytes(), elevated).await)
}

/// Download a file (cat) or a folder (tar.gz) to a local path chosen in the save dialog.
#[tauri::command]
async fn download(store: S<'_>, id: String, remote: String, is_dir: bool, local: String) -> Result<String, String> {
    let id = uid(&id)?;
    let cmd = if is_dir {
        let p = std::path::Path::new(&remote);
        let parent = p.parent().map(|x| x.to_string_lossy().to_string()).unwrap_or("/".into());
        let name = p.file_name().map(|x| x.to_string_lossy().to_string()).unwrap_or_default();
        format!("tar -czf - -C {} {}", shq(if parent.is_empty() { "/" } else { &parent }), shq(&name))
    } else {
        format!("cat -- {}", shq(&remote))
    };
    let o = store.run_bytes(id, &cmd, None, 6 * 3600).await?;
    if o.code != 0 {
        return Err(String::from_utf8_lossy(&o.err).trim().to_string());
    }
    std::fs::write(&local, &o.out).map_err(|e| e.to_string())?;
    Ok(format!("已下载到 {local}（{} 字节）", o.out.len()))
}

/// Upload local files (cat) and folders (tar.gz) into a remote directory.
#[tauri::command]
async fn upload(store: S<'_>, id: String, locals: Vec<String>, remote_dir: String) -> Result<String, String> {
    let id = uid(&id)?;
    let mut done = vec![];
    for l in locals {
        let p = std::path::Path::new(&l);
        let name = p.file_name().map(|x| x.to_string_lossy().to_string()).unwrap_or_default();
        let (cmd, data) = if p.is_dir() {
            let mut buf = Vec::new();
            {
                let gz = flate2::write::GzEncoder::new(&mut buf, flate2::Compression::default());
                let mut t = tar::Builder::new(gz);
                t.append_dir_all(&name, p).map_err(|e| e.to_string())?;
                let gz = t.into_inner().map_err(|e| e.to_string())?;
                gz.finish().map_err(|e| e.to_string())?;
            }
            (format!("tar -xzf - -C {}", shq(&remote_dir)), buf)
        } else {
            let data = std::fs::read(p).map_err(|e| e.to_string())?;
            let dest = format!("{}/{}", remote_dir.trim_end_matches('/'), name);
            (format!("cat > {}", shq(&dest)), data)
        };
        let o = store.run_bytes(id, &cmd, Some(&data), 6 * 3600).await?;
        if o.code != 0 {
            return Err(format!("{name}：{}", String::from_utf8_lossy(&o.err).trim()));
        }
        done.push(name);
    }
    Ok(format!("已上传 {} 到 {}", done.join("、"), remote_dir))
}

#[tauri::command]
fn open_terminal(store: S, id: String) -> Result<(), String> {
    let cfg = store.server(uid(&id)?).ok_or("找不到这艘舰船")?;
    let a = cfg.active().cloned().ok_or("没有账户")?;
    let mut args: Vec<String> = vec!["-p".into(), cfg.port.to_string()];
    if a.auth != "password" && !a.key_path.trim().is_empty() {
        args.push("-i".into());
        args.push(a.key_path.clone());
    }
    args.push(format!("{}@{}", a.user, cfg.host));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // Windows Terminal if present, otherwise a classic console. Uses Windows' built-in OpenSSH client.
        let wt = std::process::Command::new("wt.exe").arg("ssh").args(&args).spawn();
        if wt.is_err() {
            std::process::Command::new("cmd")
                .args(["/C", "start", "Rackbook", "ssh"])
                .args(&args)
                .creation_flags(0x08000000)
                .spawn()
                .map_err(|e| e.to_string())?;
        }
    }
    #[cfg(target_os = "macos")]
    {
        let cmd = std::iter::once("ssh".to_string()).chain(args.iter().map(|a| store::shq(a))).collect::<Vec<_>>().join(" ");
        let script = format!("tell application \"Terminal\"\n activate\n do script \"{}\"\nend tell", cmd.replace('\\', "\\\\").replace('"', "\\\""));
        std::process::Command::new("osascript").args(["-e", &script]).spawn().map_err(|e| e.to_string())?;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        // try the common Linux terminals in order
        let tries: [(&str, &[&str]); 6] = [
            ("x-terminal-emulator", &["-e"]),
            ("gnome-terminal", &["--"]),
            ("konsole", &["-e"]),
            ("xfce4-terminal", &["-x"]),
            ("kitty", &[]),
            ("xterm", &["-e"]),
        ];
        let mut ok = false;
        for (bin, pre) in tries {
            if std::process::Command::new(bin).args(pre).arg("ssh").args(&args).spawn().is_ok() {
                ok = true;
                break;
            }
        }
        if !ok {
            return Err("没有找到可用的终端程序（试过 gnome-terminal、konsole、xterm 等）".into());
        }
    }
    store.say(format!("已打开终端：ssh {}@{}（交互式会话，需要时在窗口里输入密码）", a.user, cfg.host), "ok");
    Ok(())
}

#[tauri::command]
fn set_prefs(app: AppHandle, store: S, mut prefs: Prefs) {
    let (relang, look) = {
        let current = store.prefs.read().unwrap();
        prefs.float_x = current.float_x;
        prefs.float_y = current.float_y;
        (current.lang != prefs.lang, prefs.auto_update && !current.auto_update)
    };
    let lang = prefs.lang.clone();
    store.save_prefs(prefs);
    if look {
        // switched back on: no need to wait hours for the next look
        let app = app.clone();
        tauri::async_runtime::spawn(async move { update::check(&app, false).await; });
    }
    if relang {
        if let Some(t) = app.tray_by_id("main") {
            if let Ok(m) = tray_menu(&app, &lang) { let _ = t.set_menu(Some(m)); }
            let _ = t.set_tooltip(Some(tray_text(&lang)[6]));
        }
    }
    sync_float(&app);
}

#[tauri::command]
fn go_background(app: AppHandle) {
    enter_background(&app);
}

#[tauri::command]
fn show_main(app: AppHandle, server: Option<String>) {
    enter_foreground(&app, server);
}

#[tauri::command]
fn float_resize(app: AppHandle, width: f64, height: f64) {
    if !width.is_finite() || !height.is_finite() || width <= 0.0 || height <= 0.0 {
        return;
    }
    if let Some(w) = app.get_webview_window("float") {
        *app.state::<FloatWindowState>().requested.lock().unwrap() = LogicalSize::new(width, height);
        place_float(&app, &w);
    }
}

#[tauri::command]
fn float_drag(app: AppHandle) {
    if let Some(w) = app.get_webview_window("float") {
        let state = app.state::<FloatWindowState>();
        state.track_moves.store(true, Ordering::Relaxed);
        if w.start_dragging().is_err() {
            state.track_moves.store(false, Ordering::Relaxed);
        }
    }
}

#[tauri::command]
fn reset_float(app: AppHandle, store: S) {
    app.state::<FloatWindowState>().track_moves.store(false, Ordering::Relaxed);
    let mut p = store.prefs.read().unwrap().clone();
    p.float_x = None;
    p.float_y = None;
    store.save_prefs(p);
    sync_float(&app);
}

#[tauri::command]
fn quit_app(app: AppHandle) {
    quit(&app);
}

#[tauri::command]
fn update_status(updates: State<update::Updates>) -> update::Status {
    updates.status()
}

#[tauri::command]
async fn check_update(app: AppHandle) -> Result<update::Status, String> {
    Ok(update::check(&app, true).await)
}

#[tauri::command]
async fn install_update(app: AppHandle) -> Result<(), String> {
    update::install(&app).await
}

// ---------------- app ----------------

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run_app() {
    tauri::Builder::default()
        // must be the first plugin: a second launch (double-clicking the icon again, a second shortcut) only
        // brings the running Rackbook forward and exits, instead of opening a second, empty copy
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| enter_foreground(app, None)))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(FloatWindowState {
            requested: Mutex::new(LogicalSize::new(300.0, 240.0)),
            track_moves: AtomicBool::new(false),
            building: AtomicBool::new(false),
        })
        .setup(|app| {
            let handle = app.handle().clone();
            let emit_handle = handle.clone();
            let emit: store::Emit = Arc::new(move |event: &str, payload: serde_json::Value| {
                if event != "live" {
                    let _ = emit_handle.emit(event, payload);
                    return;
                }
                // Readings are the bulk of the traffic: they go only to a window that is showing them.
                let (main, float) = emit_handle.try_state::<Arc<Store>>().map_or((true, true), |store| store.audience());
                for (shown, window) in [(main, "main"), (float, "float")] {
                    if shown {
                        let _ = emit_handle.emit_to(window, event, &payload);
                    }
                }
            });
            let dir = app.path().app_data_dir().unwrap_or_else(|_| std::env::temp_dir().join("Rackbook"));
            let store = Store::new(dir, emit);
            app.manage(store.clone());
            tauri::async_runtime::spawn(async move { store.start() });
            app.manage(update::Updates::new(app.package_info().version.to_string(), update::configured(app)));
            update::watch(app.handle().clone());

            // tray icon: only visible while running in the background
            let lang = store_lang(app.handle());
            let menu = tray_menu(app.handle(), &lang)?;
            let tray = TrayIconBuilder::with_id("main")
                .icon(app.default_window_icon().cloned().expect("icon"))
                .tooltip(tray_text(&lang)[6])
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, ev| {
                    let store = app.state::<Arc<Store>>().inner().clone();
                    match ev.id().as_ref() {
                        "open" => enter_foreground(app, None),
                        "float" => {
                            let mut p = store.prefs.read().unwrap().clone();
                            p.float_enabled = !p.float_enabled;
                            store.save_prefs(p);
                            sync_float(app);
                        }
                        "up" => {
                            tauri::async_runtime::spawn(async move { store.connect_all() });
                        }
                        "down" => {
                            tauri::async_runtime::spawn(async move { store.disconnect_all().await });
                        }
                        "quit" => quit(app),
                        _ => {}
                    }
                })
                .on_tray_icon_event(|tray, ev| {
                    if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = ev {
                        enter_foreground(tray.app_handle(), None);
                    }
                })
                .build(app)?;
            tray.set_visible(false)?;
            let _ = handle;
            Ok(())
        })
        .on_window_event(|window, event| {
            let app = window.app_handle();
            match (window.label(), event) {
                ("main", WindowEvent::CloseRequested { api, .. }) => {
                    let store = app.state::<Arc<Store>>();
                    if store.prefs.read().unwrap().background_on_close {
                        api.prevent_close();
                        enter_background(app);
                    } else {
                        api.prevent_close();
                        quit(app);
                    }
                }
                // A minimised window's page does not always notice that nobody can see it.
                ("main", WindowEvent::Resized(_) | WindowEvent::Focused(_)) => {
                    app.state::<Arc<Store>>().set_minimized(window.is_minimized().unwrap_or(false));
                }
                ("float", WindowEvent::Moved(pos)) => {
                    if !app.state::<FloatWindowState>().track_moves.load(Ordering::Relaxed) {
                        return;
                    }
                    let store = app.state::<Arc<Store>>();
                    let mut p = store.prefs.read().unwrap().clone();
                    if p.float_x != Some(pos.x) || p.float_y != Some(pos.y) {
                        p.float_x = Some(pos.x);
                        p.float_y = Some(pos.y);
                        *store.prefs.write().unwrap() = p.clone();
                        if let Ok(b) = serde_json::to_vec_pretty(&p) {
                            let _ = std::fs::write(store.data_dir.join("prefs.json"), b);
                        }
                    }
                }
                _ => {}
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_state, set_view, scan_configs, term_open, term_write, term_resize, term_close, save_server, delete_server, move_server, connect, disconnect, connect_all, disconnect_all,
            refresh, switch_account, reprobe, set_sudo_password, test_connection, forget_host_key, run, sudo, docker, change_crew_account,
            docker_via_sudo, write_file, download, upload, open_terminal, set_prefs, go_background, show_main, get_user_proxy, set_user_proxy, cancel_user_proxy, set_vpn_auto_join, stop_vpn_session,
            float_resize, float_drag, reset_float, quit_app, update_status, check_update, install_update
        ])
        .run(tauri::generate_context!())
        .expect("error while running Rackbook");
}

fn store_lang(app: &AppHandle) -> String {
    app.try_state::<Arc<Store>>().map(|s| s.prefs.read().unwrap().lang.clone()).unwrap_or_default()
}

/// open, float, up, down, quit, (unused), tooltip
fn tray_text(lang: &str) -> [&'static str; 7] {
    match lang {
        "en" => ["Open main window", "Floating panel: on / off", "Connect all", "Disconnect all", "Quit Rackbook", "", "Rackbook · Starfleet (on watch in background)"],
        "ja" => ["メインウィンドウを開く", "フローティング：オン / オフ", "すべて接続", "すべて切断", "Rackbook を終了", "", "Rackbook · 宇宙艦隊（バックグラウンドで当直中）"],
        "es" => ["Abrir ventana principal", "Panel flotante: sí / no", "Conectar todo", "Desconectar todo", "Salir de Rackbook", "", "Rackbook · Flota estelar (de guardia en segundo plano)"],
        "ko" => ["메인 창 열기", "플로팅 창: 켜기 / 끄기", "모두 연결", "모두 연결 해제", "Rackbook 종료", "", "Rackbook · 우주 함대 (백그라운드 당직 중)"],
        "zh-TW" => ["開啟主視窗", "懸浮窗：開 / 關", "全部接通", "全部斷開", "結束 Rackbook", "", "Rackbook · 星際艦隊（背景值班中）"],
        _ => ["打开主窗口", "悬浮窗：开 / 关", "全部接通", "全部断开", "退出 Rackbook", "", "Rackbook · 星际舰队（后台值班中）"],
    }
}

fn tray_menu(app: &AppHandle, lang: &str) -> tauri::Result<Menu<tauri::Wry>> {
    let t = tray_text(lang);
    let open = MenuItem::with_id(app, "open", t[0], true, None::<&str>)?;
    let float = MenuItem::with_id(app, "float", t[1], true, None::<&str>)?;
    let up = MenuItem::with_id(app, "up", t[2], true, None::<&str>)?;
    let down = MenuItem::with_id(app, "down", t[3], true, None::<&str>)?;
    let sep = PredefinedMenuItem::separator(app)?;
    let exit = MenuItem::with_id(app, "quit", t[4], true, None::<&str>)?;
    Menu::with_items(app, &[&open, &float, &up, &down, &sep, &exit])
}
