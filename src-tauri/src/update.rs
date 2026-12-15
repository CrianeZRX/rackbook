//! Keeping Rackbook itself up to date. A newer release is looked for without being asked; one click then
//! fetches it, checks its signature against the key built into the app, puts it in place of the installed
//! copy and starts the new one.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_updater::{Update, UpdaterExt};

use crate::collector::now;
use crate::store::Store;

const FIRST_LOOK: Duration = Duration::from_secs(20);
const LOOK_EVERY: Duration = Duration::from_secs(6 * 3600);

/// Where things stand, as the windows show it.
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    /// the version that is running
    pub current: String,
    /// unsupported | idle | checking | latest | available | downloading | installing | failed
    pub phase: String,
    /// the newer version on offer
    pub version: String,
    /// how much of the download has arrived, 0 to 1
    pub progress: f64,
    pub error: String,
    /// when the list of releases was last read
    pub checked: f64,
}

pub struct Updates {
    status: Mutex<Status>,
    found: Mutex<Option<Update>>,
    busy: AtomicBool,
}

/// Holds the "one thing at a time" flag and gives it back however the work ends.
struct Turn<'a>(&'a AtomicBool);

impl<'a> Turn<'a> {
    fn take(flag: &'a AtomicBool) -> Option<Self> {
        (!flag.swap(true, Ordering::SeqCst)).then_some(Turn(flag))
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// Replacing the installed copy only makes sense for a copy that was installed. Run straight out of a build
/// folder, the "installation" the updater would swap out is the folder the program happens to sit in.
fn installed() -> bool {
    if cfg!(target_os = "macos") {
        tauri::utils::platform::current_exe().is_ok_and(|exe| exe.to_string_lossy().contains(".app/Contents/MacOS/"))
    } else {
        tauri::utils::platform::bundle_type().is_some()
    }
}

/// Whether this build was told where its releases are and given the key that proves they are genuine.
pub fn configured(app: &tauri::App) -> bool {
    app.config().plugins.0.get("updater").is_some_and(|updater| {
        let filled = |key: &str| updater.get(key).is_some_and(|value| {
            value.as_str().is_some_and(|text| !text.trim().is_empty()) || value.as_array().is_some_and(|list| !list.is_empty())
        });
        filled("pubkey") && filled("endpoints")
    })
}

impl Updates {
    pub fn new(current: String, configured: bool) -> Self {
        let phase = if configured && installed() { "idle" } else { "unsupported" };
        Updates {
            status: Mutex::new(Status { current, phase: phase.into(), ..Default::default() }),
            found: Mutex::new(None),
            busy: AtomicBool::new(false),
        }
    }

    pub fn status(&self) -> Status {
        self.status.lock().unwrap().clone()
    }
}

fn set(app: &AppHandle, change: impl FnOnce(&mut Status)) -> Status {
    let updates = app.state::<Updates>();
    let status = {
        let mut status = updates.status.lock().unwrap();
        change(&mut status);
        status.clone()
    };
    let _ = app.emit("update", &status);
    status
}

/// Read the list of releases. `asked` is a person pressing the button: only then is "nothing new" or a
/// failure worth a word; a look the app took by itself stays quiet unless it finds something.
pub async fn check(app: &AppHandle, asked: bool) -> Status {
    let updates = app.state::<Updates>();
    let before = updates.status();
    if before.phase == "unsupported" {
        return before;
    }
    let Some(_turn) = Turn::take(&updates.busy) else { return before };
    let store = app.state::<Arc<Store>>();
    set(app, |status| {
        status.phase = "checking".into();
        status.error.clear();
    });
    let found = match app.updater() {
        Ok(updater) => updater.check().await,
        Err(error) => Err(error),
    };
    match found {
        Ok(Some(update)) => {
            let version = update.version.clone();
            *updates.found.lock().unwrap() = Some(update);
            if asked || before.version != version {
                store.say(format!("发现新版本 v{version}：点侧栏的「更新到 v{version}」就能覆盖安装。"), "ok");
            }
            set(app, |status| {
                status.phase = "available".into();
                status.version = version;
                status.checked = now();
            })
        }
        Ok(None) => {
            *updates.found.lock().unwrap() = None;
            if asked {
                store.say(format!("已经是最新版本（v{}）。", before.current), "ok");
            }
            set(app, |status| {
                status.phase = "latest".into();
                status.version.clear();
                status.checked = now();
            })
        }
        Err(error) => {
            if asked {
                store.say(format!("没查到更新：{error}"), "warn");
            }
            // an update found earlier is still there to install; being offline does not take it away
            let known = updates.found.lock().unwrap().is_some();
            set(app, |status| {
                status.phase = if known { "available" } else if asked { "failed" } else { "idle" }.into();
                status.error = if asked { error.to_string() } else { String::new() };
            })
        }
    }
}

/// Fetch the release that was found, check it, put it in place of this copy and start it.
pub async fn install(app: &AppHandle) -> Result<(), String> {
    let updates = app.state::<Updates>();
    if updates.status().phase == "unsupported" {
        return Err("这一份 Rackbook 不是安装版，不能覆盖更新".into());
    }
    if updates.found.lock().unwrap().is_none() {
        check(app, false).await;
    }
    let Some(update) = updates.found.lock().unwrap().clone() else {
        return Err("没有可安装的新版本".into());
    };
    let Some(_turn) = Turn::take(&updates.busy) else {
        return Err("正在检查或安装更新，请稍候".into());
    };
    let store = app.state::<Arc<Store>>().inner().clone();
    let version = update.version.clone();
    set(app, |status| {
        status.phase = "downloading".into();
        status.progress = 0.0;
        status.error.clear();
    });
    store.say(format!("正在下载 v{version}…"), "info");

    let result: Result<(), String> = async {
        let (mut received, mut told) = (0u64, Instant::now());
        let bytes = update
            .download(
                |chunk, total| {
                    received += chunk as u64;
                    // often enough to see it move, not once for every packet
                    if told.elapsed() >= Duration::from_millis(250) {
                        told = Instant::now();
                        let progress = total.filter(|total| *total > 0).map_or(0.0, |total| (received as f64 / total as f64).min(1.0));
                        set(app, |status| status.progress = progress);
                    }
                },
                || {},
            )
            .await
            .map_err(|error| format!("下载或校验失败：{error}"))?;
        set(app, |status| {
            status.phase = "installing".into();
            status.progress = 1.0;
        });
        store.say(format!("v{version} 已下载并通过签名校验，正在覆盖安装…"), "info");
        // On Windows the installer takes over and this process ends inside `install`, so the ships are let
        // go first. Elsewhere the new copy is swapped in under the running one: if that fails, nothing has
        // been disturbed.
        if cfg!(windows) {
            store.close_all().await;
        }
        tauri::async_runtime::spawn_blocking(move || update.install(bytes))
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| format!("安装失败：{error}"))
    }
    .await;

    match result {
        Ok(()) => {
            store.say(format!("v{version} 已装好，正在重新启动…"), "ok");
            store.close_all().await;
            app.restart();
        }
        Err(error) => {
            store.say(format!("更新没有完成，当前版本原样保留：{error}"), "warn");
            set(app, |status| {
                status.phase = "failed".into();
                status.error = error.clone();
            });
            Err(error)
        }
    }
}

/// Look for a newer release shortly after starting and a few times a day after that, for as long as the
/// person has left automatic checks on.
pub fn watch(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(FIRST_LOOK).await;
        loop {
            let wanted = app.state::<Arc<Store>>().prefs.read().unwrap().auto_update;
            if wanted {
                check(&app, false).await;
            }
            tokio::time::sleep(LOOK_EVERY).await;
        }
    });
}
