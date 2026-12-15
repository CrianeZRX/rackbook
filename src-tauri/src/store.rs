//! The fleet: configs, live state, polling loops, connections and everything that needs a password.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::json;
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::collector::{self, Raw, Want};
use crate::model::*;
use crate::secrets;
use crate::ssh::{Auth, Conn, Endpoint, KnownHosts};
use crate::{vpn_proxy, vpn_session};

pub type Emit = Arc<dyn Fn(&str, serde_json::Value) + Send + Sync>;

/// A secret typed in the editor, to be stored in the credential manager.
#[derive(Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct SecretInput {
    pub account_id: Uuid,
    /// "login" | "keypass" | "sudo"
    pub kind: String,
    /// None / empty = delete
    pub value: Option<String>,
}

pub fn shq(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn valid_crew_name(user: &str) -> bool {
    user.len() <= 32 && user.as_bytes().split_first().is_some_and(|(&first, rest)| {
        (first.is_ascii_lowercase() || first == b'_') &&
            rest.iter().all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
    })
}

const NEVER: f64 = f64::INFINITY;
/// A host's name, system and tools hardly ever change.
const HOST_EVERY: f64 = 600.0;

/// What the windows are showing, as they report it. Sampling follows the audience.
#[derive(Clone, Debug, PartialEq)]
struct View {
    /// the main window's page says it can be seen: not covered, not on another desktop
    visible: bool,
    /// the window itself is minimised, whatever its page believes
    minimized: bool,
    /// it is on the star chart, where every ship is drawn
    fleet: bool,
    /// the ship whose page is open
    ship: Option<Uuid>,
    /// that page is on a tab that shows processes and graphics cards
    detail: bool,
    /// the floating panel is on screen
    float: bool,
}

/// How closely a ship is being watched right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Watch {
    /// its own page is open on the readings
    Detail,
    /// the star chart is showing every ship
    Fleet,
    /// only its row in the sidebar is on screen
    Side,
    /// the main window is away and the floating panel lists it
    Float,
    /// nothing on screen shows it
    Idle,
}

/// Seconds between readings of each part of a snapshot.
struct Pace {
    base: f64,
    disks: f64,
    gpus: f64,
    procs: f64,
}

pub struct Store {
    pub data_dir: PathBuf,
    pub servers: RwLock<Vec<ServerConfig>>,
    pub live: RwLock<HashMap<Uuid, Live>>,
    pub prefs: RwLock<Prefs>,
    pub backgrounded: RwLock<bool>,
    view: RwLock<View>,
    /// rouses the polling loops when the audience changes
    wake: tokio::sync::Notify,
    prev: Mutex<HashMap<Uuid, Raw>>,
    conns: tokio::sync::Mutex<HashMap<Uuid, Arc<Conn>>>,
    dial_locks: Mutex<HashMap<Uuid, Arc<tokio::sync::Mutex<()>>>>,
    sample_locks: Mutex<HashMap<Uuid, Arc<tokio::sync::Mutex<()>>>>,
    vpn_settings: Mutex<HashMap<Uuid, Arc<tokio::sync::Mutex<()>>>>,
    loops: Mutex<HashMap<Uuid, JoinHandle<()>>>,
    pub known: Arc<KnownHosts>,
    emit: Emit,
    /// open embedded terminals: id -> the shell channel's write half
    terms: tokio::sync::Mutex<HashMap<String, Arc<russh::ChannelWriteHalf<russh::client::Msg>>>>,
}

impl Store {
    pub fn new(data_dir: PathBuf, emit: Emit) -> Arc<Store> {
        let _ = std::fs::create_dir_all(&data_dir);
        let servers: Vec<ServerConfig> = std::fs::read(data_dir.join("servers.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let prefs: Prefs = std::fs::read(data_dir.join("prefs.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let mut live = HashMap::new();
        for s in &servers {
            live.insert(s.id, Live { phase: if s.paused { "parked".into() } else { "idle".into() }, ..Default::default() });
        }
        Arc::new(Store {
            known: Arc::new(KnownHosts::load(data_dir.join("known_hosts.json"))),
            data_dir,
            servers: RwLock::new(servers),
            live: RwLock::new(live),
            prefs: RwLock::new(prefs),
            backgrounded: RwLock::new(false),
            // until the window says otherwise, it has just opened on the star chart
            view: RwLock::new(View { visible: true, minimized: false, fleet: true, ship: None, detail: false, float: false }),
            wake: tokio::sync::Notify::new(),
            prev: Mutex::new(HashMap::new()),
            conns: tokio::sync::Mutex::new(HashMap::new()),
            dial_locks: Mutex::new(HashMap::new()),
            sample_locks: Mutex::new(HashMap::new()),
            vpn_settings: Mutex::new(HashMap::new()),
            loops: Mutex::new(HashMap::new()),
            emit,
            terms: Default::default(),
        })
    }

    // ---------- events & persistence ----------

    // ---------- embedded terminal ----------

    /// Opens a server or image shell and streams its output as "term" events.
    pub async fn term_open(self: &Arc<Self>, id: Uuid, cols: u32, rows: u32, image: Option<&str>) -> Result<String, String> {
        self.term_open_mode(id, cols, rows, image, None).await
    }

    pub(crate) async fn term_open_mode(self: &Arc<Self>, id: Uuid, cols: u32, rows: u32, image: Option<&str>, vpn_account: Option<Uuid>) -> Result<String, String> {
        use base64::Engine;
        let tid = Uuid::new_v4().to_string();
        let (c, command, auth) = if let Some(account) = vpn_account {
            if image.is_some() { return Err("代理终端仅用于当前服务器账户".into()); }
            let c = self.proxy_connection(id, account).await?;
            let command = c.ensure_vpn_session().await?;
            (c, Some(command), None)
        } else {
            let (mut command, auth) = match image {
                Some(image) => {
                    let (cmd, auth) = self.image_shell(id, image, &tid).await?;
                    (Some(cmd), auth)
                }
                None => (None, None),
            };
            let conn = self.conn(id).await?;
            if image.is_none() && conn.automatic_vpn_status().port.is_some() {
                command = Some(vpn_session::ordinary_shell());
            }
            (conn, command, auth)
        };
        let (mut rd, wr) = c.shell(cols, rows, command.as_deref(), auth.as_ref().map(|(prompt, ready, password)| (prompt.as_str(), ready.as_str(), password.as_str())))
            .await.map_err(|e| crate::ssh::friendly(&e.to_string()))?;
        self.terms.lock().await.insert(tid.clone(), Arc::new(wr));
        let me = self.clone();
        let t2 = tid.clone();
        tokio::spawn(async move {
            let b64 = base64::engine::general_purpose::STANDARD;
            while let Some(msg) = rd.wait().await {
                match msg {
                    russh::ChannelMsg::Data { ref data } | russh::ChannelMsg::ExtendedData { ref data, .. } => {
                        (me.emit)("term", json!({ "tid": t2, "data": b64.encode(&data[..]) }));
                    }
                    russh::ChannelMsg::ExitStatus { exit_status } => {
                        (me.emit)("term", json!({ "tid": t2, "exit": exit_status }));
                    }
                    russh::ChannelMsg::Eof | russh::ChannelMsg::Close => break,
                    _ => {}
                }
            }
            me.terms.lock().await.remove(&t2);
            (me.emit)("term", json!({ "tid": t2, "closed": true }));
        });
        Ok(tid)
    }

    async fn image_shell(&self, id: Uuid, image: &str, tid: &str) -> Result<(String, Option<(String, String, String)>), String> {
        let digest = image.strip_prefix("sha256:").unwrap_or(image);
        if !(12..=64).contains(&digest.len()) || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("无法识别 Docker 镜像 ID".into());
        }
        let acct = self.server(id).and_then(|s| s.active().cloned()).ok_or("没有登舰账户")?;
        let check = self.docker(id, "version --format '{{.Server.Version}}'", 15).await;
        if !check.ok() { return Err(format!("Docker：{}", if check.err.trim().is_empty() { check.code.to_string() } else { check.err.trim().to_owned() })); }
        if self.server(id).and_then(|s| s.active().map(|a| a.id)) != Some(acct.id) {
            return Err("登舰账户已切换，请重新打开终端".into());
        }
        let name = format!("rackbook-shell-{tid}");
        let cmd = format!(
            "trap 'docker rm -f {name} >/dev/null 2>&1' EXIT; trap 'exit 129' HUP; trap 'exit 143' TERM; \
             docker run --rm --pull=never --name {name} -it --entrypoint /bin/sh {} -i", shq(image)
        );
        if !self.docker_via_sudo(id) || acct.privilege == Privilege::Root { return Ok((cmd, None)); }
        if acct.privilege == Privilege::Nopasswd { return Ok((format!("sudo -n sh -c {}", shq(&cmd)), None)); }
        let password = self.sudo_password(&acct).filter(|_| acct.privilege == Privilege::Password)
            .ok_or("Docker 终端需要可用的 sudo 密码")?;
        let prompt = format!("__rackbook_password_{tid}__");
        let ready = format!("__rackbook_ready_{tid}__");
        // Wait for sudo's own prompt before sending the secret, with echo disabled on the outer PTY.
        let privileged = format!("stty echo; printf %s {}; {cmd}", shq(&ready));
        let script = format!(
            "stty -echo || exit 1; sudo -k -S -p {} sh -c {}; status=$?; stty echo; exit \"$status\"",
            shq(&prompt), shq(&privileged)
        );
        Ok((script, Some((prompt, ready, password))))
    }

    pub async fn term_write(&self, tid: &str, data: &[u8]) -> Result<(), String> {
        let w = self.terms.lock().await.get(tid).cloned().ok_or("终端已关闭")?;
        w.data(data).await.map_err(|e| e.to_string())
    }

    pub async fn term_resize(&self, tid: &str, cols: u32, rows: u32) {
        if let Some(w) = self.terms.lock().await.get(tid).cloned() {
            let _ = w.window_change(cols.max(20), rows.max(5), 0, 0).await;
        }
    }

    pub async fn term_close(&self, tid: &str) {
        if let Some(w) = self.terms.lock().await.remove(tid) {
            let _ = w.eof().await;
            let _ = w.close().await;
        }
    }

    pub fn say(&self, text: impl Into<String>, tone: &str) {
        (self.emit)("status", json!({ "text": text.into(), "tone": tone }));
    }

    fn emit_live(&self, id: Uuid) {
        // With no window showing, nobody reads this; a window fetches the whole state when it comes back.
        if self.audience() == (false, false) {
            return;
        }
        let l = self.live.read().unwrap().get(&id).cloned();
        if let Some(l) = l {
            (self.emit)("live", json!({ "id": id, "live": l }));
        }
    }

    pub fn emit_servers(&self) {
        let s = self.servers.read().unwrap().clone();
        (self.emit)("servers", json!(s));
    }

    pub fn persist(&self) {
        let s = self.servers.read().unwrap().clone();
        if let Ok(b) = serde_json::to_vec_pretty(&s) {
            let _ = std::fs::write(self.data_dir.join("servers.json"), b);
        }
    }

    pub fn save_prefs(&self, p: Prefs) {
        *self.prefs.write().unwrap() = p.clone();
        if let Ok(b) = serde_json::to_vec_pretty(&p) {
            let _ = std::fs::write(self.data_dir.join("prefs.json"), b);
        }
        (self.emit)("prefs", json!(p));
    }

    pub fn server(&self, id: Uuid) -> Option<ServerConfig> {
        self.servers.read().unwrap().iter().find(|s| s.id == id).cloned()
    }

    pub fn privilege(&self, id: Uuid) -> Privilege {
        self.server(id).and_then(|s| s.active().map(|a| a.privilege)).unwrap_or_default()
    }

    fn set_live(&self, id: Uuid, f: impl FnOnce(&mut Live)) {
        {
            let mut m = self.live.write().unwrap();
            let l = m.entry(id).or_default();
            f(l);
        }
        self.emit_live(id);
    }

    // ---------- connections ----------

    fn endpoint(cfg: &ServerConfig) -> Result<Endpoint, String> {
        let a = cfg.active().ok_or("这艘船还没有登舰账户")?;
        let auth = if a.auth == "password" {
            Auth::Password(secrets::get(&a.key("login")).ok_or("这个账户用密码登录，但凭据管理器里还没有密码（在「编辑」里填上）")?)
        } else {
            Auth::Key {
                path: if a.key_path.trim().is_empty() { None } else { Some(a.key_path.clone()) },
                pass: if a.has_key_pass { secrets::get(&a.key("keypass")) } else { None },
            }
        };
        Ok(Endpoint { host: cfg.host.trim().to_string(), port: cfg.port, user: a.user.trim().to_string(), auth })
    }

    async fn conn(&self, id: Uuid) -> Result<Arc<Conn>, String> {
        {
            let m = self.conns.lock().await;
            if let Some(c) = m.get(&id) {
                if c.alive() {
                    return Ok(c.clone());
                }
            }
        }
        let lock = self.dial_locks.lock().unwrap().entry(id).or_default().clone();
        let _g = lock.lock().await;
        {
            let m = self.conns.lock().await;
            if let Some(c) = m.get(&id) {
                if c.alive() {
                    return Ok(c.clone());
                }
            }
        }
        let cfg = self.server(id).ok_or("这艘舰船已退出舰队")?;
        if cfg.paused {
            return Err("已断开（停泊中），先点「接通」".into());
        }
        let ep = Self::endpoint(&cfg)?;
        let c = Arc::new(Conn::connect(&ep, self.known.clone()).await.map_err(|e| e.to_string())?);
        let mut conns = self.conns.lock().await;
        let current = self.server(id).filter(|current| {
            !current.paused && current.active_account == cfg.active_account &&
                current.active().is_some_and(|a| c.matches_target(current.host.trim(), current.port, a.user.trim()))
        }).ok_or("登舰目标已改变，请重新连接")?;
        if let Some(account) = current.active() {
            if let Some(settings) = &account.vpn_site_proxy {
                c.resume_site_proxy(settings.clone());
            }
            if !c.site_proxy().active() {
                c.resume_automatic_vpn(account.vpn_auto_port);
            }
        }
        conns.insert(id, c.clone());
        Ok(c)
    }

    pub async fn drop_conn(&self, id: Uuid) {
        let c = self.conns.lock().await.remove(&id);
        if let Some(c) = c {
            c.close().await;
        }
    }

    pub async fn close_all(&self) {
        let all: Vec<Arc<Conn>> = self.conns.lock().await.drain().map(|(_, c)| c).collect();
        for c in all {
            c.close().await;
        }
    }

    pub async fn run_bytes(&self, id: Uuid, cmd: &str, stdin: Option<&[u8]>, timeout: u64) -> Result<crate::ssh::ExecOut, String> {
        let c = self.conn(id).await?;
        match c.exec(cmd, stdin, Duration::from_secs(timeout)).await {
            Ok(o) => Ok(o),
            Err(e) => {
                if !c.alive() {
                    self.conns.lock().await.remove(&id);
                }
                Err(e.to_string())
            }
        }
    }

    pub(crate) async fn proxy_connection(&self, id: Uuid, account: Uuid) -> Result<Arc<Conn>, String> {
        let config = self.server(id).ok_or("这艘舰船已退出舰队")?;
        let login = config.active().filter(|login| login.id == account).ok_or("当前登舰账户已切换")?;
        if config.paused { return Err("先接通服务器再管理代理".into()); }
        let conn = self.conn(id).await?;
        let matches = self.server(id).is_some_and(|current| {
            !current.paused && current.host == config.host && current.port == config.port &&
                current.active().is_some_and(|a| a.id == account && a.user == login.user)
        });
        if !matches || !conn.matches_target(config.host.trim(), config.port, login.user.trim()) {
            return Err("登舰目标已改变，请重新打开代理设置".into());
        }
        Ok(conn)
    }

    fn remember_vpn_settings(&self, id: Uuid, account: Uuid, conn: &Conn) -> Result<(), String> {
        {
            let mut servers = self.servers.write().unwrap();
            let server = servers.iter_mut().find(|s| s.id == id && !s.paused)
                .ok_or("登舰目标已改变，请重新打开代理设置")?;
            if !server.active().is_some_and(|a| a.id == account &&
                conn.matches_target(server.host.trim(), server.port, a.user.trim())) {
                return Err("登舰目标已改变，请重新打开代理设置".into());
            }
            let login = server.accounts.iter_mut().find(|a| a.id == account).unwrap();
            login.vpn_auto_port = conn.automatic_vpn_status().port;
            let sites = conn.site_proxy();
            login.vpn_site_proxy = (sites.active() || !sites.domains.is_empty()).then_some(sites);
        }
        self.persist();
        self.emit_servers();
        Ok(())
    }

    fn vpn_settings_lock(&self, id: Uuid) -> Arc<tokio::sync::Mutex<()>> {
        self.vpn_settings.lock().unwrap().entry(id).or_default().clone()
    }

    pub(crate) async fn set_automatic_vpn(&self, id: Uuid, account: Uuid, port: Option<u16>) -> Result<vpn_proxy::ProxyStatus, String> {
        let lock = self.vpn_settings_lock(id);
        let _update = lock.lock().await;
        let conn = self.proxy_connection(id, account).await?;
        if port.is_some() && conn.site_proxy().active() {
            return Err("请先关闭已选的网站，再开启全流量代理".into());
        }
        conn.configure_automatic_vpn(port).await?;
        self.remember_vpn_settings(id, account, &conn)?;
        vpn_proxy::read_status(&conn).await
    }

    pub(crate) async fn set_tool_proxy(&self, id: Uuid, account: Uuid, local_port: u16, tools: u8,
        sites: Option<u8>, domains: Option<Vec<vpn_proxy::CustomSite>>,
    ) -> Result<vpn_proxy::ProxyStatus, String> {
        let lock = self.vpn_settings_lock(id);
        let _update = lock.lock().await;
        let conn = self.proxy_connection(id, account).await?;
        let mut settings = conn.site_proxy();
        settings.port = local_port;
        settings.tools = tools;
        if let Some(sites) = sites { settings.sites = sites; }
        if let Some(domains) = domains { settings.domains = domains; }
        settings.normalize()?;
        let auto = conn.automatic_vpn_status().port;
        if settings.active() && auto.is_some() {
            return Err("请先关闭全流量代理，再选择网站".into());
        }
        if local_port == 0 && (settings.active() || tools != 0 || auto.is_some()) {
            return Err("请填写有效的本机 HTTP / Mixed 代理端口".into());
        }
        if auto.is_some_and(|p| p != local_port) {
            conn.configure_automatic_vpn(Some(local_port)).await?;
            self.remember_vpn_settings(id, account, &conn)?;
        }
        let result = conn.update_user_proxy(settings).await?;
        self.remember_vpn_settings(id, account, &conn)?;
        Ok(result)
    }

    pub(crate) async fn cancel_user_proxy(&self, id: Uuid, account: Uuid) -> Result<vpn_proxy::ProxyStatus, String> {
        let lock = self.vpn_settings_lock(id);
        let _update = lock.lock().await;
        let conn = self.proxy_connection(id, account).await?;
        let saved = vpn_proxy::read_status(&conn).await?;
        let port = saved.auto.port.unwrap_or(saved.local_port);
        if saved.auto.port.is_some() {
            conn.configure_automatic_vpn(None).await?;
            self.remember_vpn_settings(id, account, &conn)?;
        }
        let mut settings = conn.site_proxy();
        settings.port = port;
        settings.tools = 0;
        settings.sites = 0;
        for site in &mut settings.domains { site.enabled = false; }
        conn.update_user_proxy(settings).await?;
        self.remember_vpn_settings(id, account, &conn)?;
        if saved.auto.port.is_some() || conn.has_vpn_session() {
            conn.stop_vpn_session().await?;
        }
        vpn_proxy::read_status(&conn).await
    }

    pub(crate) async fn stop_user_vpn_session(&self, id: Uuid, account: Uuid) -> Result<(), String> {
        let lock = self.vpn_settings_lock(id);
        let _update = lock.lock().await;
        let conn = self.proxy_connection(id, account).await?;
        if conn.automatic_vpn_status().port.is_some() {
            conn.configure_automatic_vpn(None).await?;
            self.remember_vpn_settings(id, account, &conn)?;
        }
        conn.stop_vpn_session().await
    }

    pub async fn run(&self, id: Uuid, cmd: &str, stdin: Option<&[u8]>, timeout: u64) -> RunOut {
        match self.run_bytes(id, cmd, stdin, timeout).await {
            Ok(o) => RunOut {
                out: String::from_utf8_lossy(&o.out).into_owned(),
                err: String::from_utf8_lossy(&o.err).into_owned(),
                code: o.code,
            },
            Err(e) => RunOut::fail(e),
        }
    }

    // ---------- roles ----------

    /// Who are we on this server? root / passwordless sudo / sudo with stored password / nothing.
    pub async fn probe(&self, id: Uuid) {
        let Some(cfg) = self.server(id) else { return };
        let Some(acct) = cfg.active().cloned() else { return };
        let cmd = r#"echo "U=$(id -un)"; echo "G=$(id -Gn)"; if [ "$(id -u)" -eq 0 ]; then echo P=root; elif sudo -n true 2>/dev/null; then echo P=nopasswd; else echo P=no; fi"#;
        let r = self.run(id, cmd, None, 15).await;
        if !r.ok() {
            return;
        }
        let mut kv = HashMap::new();
        for line in r.out.lines() {
            if let Some((k, v)) = line.split_once('=') {
                kv.insert(k.to_string(), v.to_string());
            }
        }
        let p = match kv.get("P").map(|s| s.as_str()) {
            Some("root") => Privilege::Root,
            Some("nopasswd") => Privilege::Nopasswd,
            _ => {
                let groups = kv.get("G").cloned().unwrap_or_default();
                if groups.split_whitespace().any(|g| g == "sudo" || g == "wheel" || g == "admin") {
                    let mut p = Privilege::NeedsPassword;
                    if let Some(pw) = self.sudo_password(&acct) {
                        let v = self.run(id, "sudo -S -p '' true", Some(format!("{pw}\n").as_bytes()), 15).await;
                        if v.ok() {
                            p = Privilege::Password;
                        }
                    }
                    p
                } else {
                    Privilege::None
                }
            }
        };
        let changed = acct.privilege != p;
        {
            let mut ss = self.servers.write().unwrap();
            if let Some(s) = ss.iter_mut().find(|s| s.id == id) {
                if let Some(a) = s.accounts.iter_mut().find(|a| a.id == acct.id) {
                    a.privilege = p;
                }
            }
        }
        self.set_live(id, |l| l.probed = Some(acct.id));
        if changed {
            self.persist();
            self.emit_servers();
            self.say(
                format!("「{}」上的 {} 是{}：{}。", cfg.title(), kv.get("U").cloned().unwrap_or(acct.title()), p.role_name(), p.detail()),
                if p.can_sudo() { "ok" } else { "info" },
            );
        }
    }

    fn sudo_password(&self, a: &Account) -> Option<String> {
        if a.has_sudo_password {
            if let Some(p) = secrets::get(&a.key("sudo")) {
                return Some(p);
            }
        }
        if a.auth == "password" && a.has_login_password {
            return secrets::get(&a.key("login"));
        }
        None
    }

    fn sudo_invocation(&self, acct: &Account, cmd: &str, stdin: Option<&[u8]>) -> Result<(String, Option<Vec<u8>>), String> {
        match acct.privilege {
            Privilege::Root => Ok((cmd.to_owned(), stdin.map(<[u8]>::to_vec))),
            Privilege::Nopasswd => Ok((format!("sudo -n sh -c {}", shq(cmd)), stdin.map(<[u8]>::to_vec))),
            Privilege::Password => {
                let pw = self.sudo_password(acct).ok_or("凭据管理器里找不到 sudo 密码")?;
                let mut input = format!("{pw}\n").into_bytes();
                if let Some(s) = stdin {
                    input.extend_from_slice(s);
                }
                Ok((format!("sudo -S -p '' sh -c {}", shq(cmd)), Some(input)))
            }
            Privilege::NeedsPassword => Err(format!("{} 是舰长，但还没存可用的 sudo 密码（在「船员」里补上）", acct.title())),
            Privilege::None => Err(format!("领航员 {} 没有 sudo 权限，这个操作需要舰长", acct.title())),
            Privilege::Unknown => Err(format!("还没查验 {} 的权限", acct.title())),
        }
    }

    /// Run with root power the way the active account is allowed to; navigators are refused.
    pub async fn sudo(&self, id: Uuid, cmd: &str, stdin: Option<&[u8]>, timeout: u64) -> RunOut {
        let Some(acct) = self.server(id).and_then(|s| s.active().cloned()) else { return RunOut::fail("没有登舰账户") };
        match self.sudo_invocation(&acct, cmd, stdin) {
            Ok((cmd, input)) => self.run(id, &cmd, input.as_deref(), timeout).await,
            Err(e) => RunOut::fail(e),
        }
    }

    pub async fn change_crew_account(&self, id: Uuid, account: Uuid, host: &str, port: u16, user: &str, remove_uid: Option<u32>) -> Result<RunOut, String> {
        if !valid_crew_name(user) || user == "root" {
            return Err("不能管理此用户名。请使用不超过 32 字符的 Linux 用户名。".into());
        }
        let cfg = self.server(id).ok_or("这艘舰船已退出舰队")?;
        let acct = cfg.active().ok_or("没有登舰账户")?;
        let matches = |s: &ServerConfig| !s.paused && s.host == host && s.port == port &&
            s.active().is_some_and(|a| a.id == account && a.user == acct.user && a.privilege == acct.privilege);
        if !matches(&cfg) {
            return Err("登舰目标已改变，请重新确认".into());
        }
        if !acct.privilege.can_sudo() {
            return Err("需要有可用 sudo 权限的舰长账户".into());
        }
        let q = shq(user);
        let cmd = if let Some(uid) = remove_uid {
            if !(1000..65534).contains(&uid) || cfg.accounts.iter().any(|a| a.user.trim() == user) {
                return Err("不能删除系统用户、当前用户或已保存的登舰账户".into());
            }
            // Check the local passwd entry again before deleting. Do not remove
            // files, force removal, or act on a name that has since been reused.
            format!(r#"uid=$(getent passwd {q} | cut -d: -f3)
if [ "$uid" != {uid} ] || ! awk -F: '$1 == "{user}" && $3 == {uid} {{ found=1 }} END {{ exit !found }}' /etc/passwd; then
  echo '本地账户已经变化，请重新读取船员名单' >&2; exit 1
fi
sudo_uid=$SUDO_UID
test "$sudo_uid" != "$uid" || {{ echo '不能删除当前登舰用户' >&2; exit 1; }}
exec userdel -- {q}"#)
        } else {
            format!("if getent passwd {q} >/dev/null; then echo '这个用户已存在' >&2; exit 1; fi\nexec useradd -m -- {q}")
        };
        let (cmd, input) = self.sudo_invocation(acct, &cmd, None)?;
        // Pin mutations to a freshly authenticated connection for the confirmed
        // SSH target so a background reconnect/account switch cannot reroute it.
        let ep = Self::endpoint(&cfg)?;
        let conn = Conn::connect(&ep, self.known.clone()).await.map_err(|e| e.to_string())?;
        if !self.server(id).is_some_and(|s| matches(&s) &&
            (remove_uid.is_none() || !s.accounts.iter().any(|a| a.user.trim() == user))) {
            return Err("登舰目标或账户已改变，请重新确认".into());
        }
        let result = conn.exec(&cmd, input.as_deref(), Duration::from_secs(30)).await;
        conn.close().await;
        let out = result.map_err(|e| e.to_string())?;
        Ok(RunOut { out: String::from_utf8_lossy(&out.out).into_owned(), err: String::from_utf8_lossy(&out.err).into_owned(), code: out.code })
    }

    pub async fn docker(&self, id: Uuid, args: &str, timeout: u64) -> RunOut {
        let via_sudo = self.live.read().unwrap().get(&id).map(|l| l.docker_sudo).unwrap_or(false);
        if !via_sudo {
            let r = self.run(id, &format!("docker {args}"), None, timeout).await;
            if r.ok() || !r.err.to_lowercase().contains("permission denied") {
                return r;
            }
            self.live.write().unwrap().entry(id).or_default().docker_sudo = true;
        }
        self.sudo(id, &format!("docker {args}"), None, timeout).await
    }

    pub fn docker_via_sudo(&self, id: Uuid) -> bool {
        self.live.read().unwrap().get(&id).map(|l| l.docker_sudo).unwrap_or(false)
    }

    pub async fn write_file(&self, id: Uuid, path: &str, content: &[u8], elevated: bool) -> RunOut {
        let p = shq(path);
        if elevated {
            self.sudo(id, &format!("cat > {p}"), Some(content), 60).await
        } else {
            self.run(id, &format!("cat > {p}"), Some(content), 60).await
        }
    }

    // ---------- who is watching ----------

    fn look(&self, change: impl FnOnce(&mut View)) {
        let before = self.audience();
        let changed = {
            let mut view = self.view.write().unwrap();
            let was = view.clone();
            change(&mut view);
            *view != was
        };
        if changed {
            self.watched(before);
        }
    }

    /// The audience changed: let the polling loops pick their pace again, and bring a window that was
    /// away up to date on everything that happened without it.
    fn watched(&self, before: (bool, bool)) {
        self.wake.notify_waiters();
        if self.audience().0 && !before.0 {
            let ids: Vec<Uuid> = self.live.read().unwrap().keys().copied().collect();
            for id in ids {
                self.emit_live(id);
            }
        }
    }

    /// The main window says what it is showing: "fleet", "settings" or a ship's id.
    pub fn set_view(&self, visible: bool, pane: &str, detail: bool) {
        let ship = Uuid::parse_str(pane).ok();
        self.look(|view| {
            view.visible = visible;
            view.fleet = pane == "fleet";
            view.ship = ship;
            view.detail = detail && ship.is_some();
        });
    }

    pub fn set_minimized(&self, minimized: bool) {
        self.look(|view| view.minimized = minimized);
    }

    pub fn set_float_shown(&self, shown: bool) {
        self.look(|view| view.float = shown);
    }

    pub fn set_backgrounded(&self, backgrounded: bool) {
        let before = self.audience();
        *self.backgrounded.write().unwrap() = backgrounded;
        if !backgrounded {
            // the window is being put back on screen; it reports for itself from here on
            let mut view = self.view.write().unwrap();
            view.visible = true;
            view.minimized = false;
        }
        self.watched(before);
    }

    /// Whether the main window and the floating panel are in a position to show a new reading.
    pub fn audience(&self) -> (bool, bool) {
        let view = self.view.read().unwrap();
        (view.visible && !view.minimized && !*self.backgrounded.read().unwrap(), view.float)
    }

    fn watch(&self, id: Uuid) -> Watch {
        let (main, float) = self.audience();
        if main {
            let view = self.view.read().unwrap();
            return if view.fleet {
                Watch::Fleet
            } else if view.ship == Some(id) && view.detail {
                Watch::Detail
            } else {
                Watch::Side
            };
        }
        let listed = float && {
            let prefs = self.prefs.read().unwrap();
            prefs.float_servers.is_empty() || prefs.float_servers.contains(&id)
        };
        if listed { Watch::Float } else { Watch::Idle }
    }

    /// The counters are cheap and move every second; the rest is read as often as someone can see it change.
    fn pace(&self, id: Uuid, cfg: &ServerConfig, live: &Live) -> Pace {
        let every = cfg.interval.max(1.0);
        let mut pace = match self.watch(id) {
            Watch::Detail => {
                // A rate needs two readings: take the second one early instead of a whole interval later.
                let waiting = live.snap.as_ref().is_some_and(|s| !s.process_cpu_ready && !s.procs.is_empty());
                Pace { base: 1.0, disks: 30.0, gpus: every, procs: if waiting { 1.0 } else { every } }
            }
            Watch::Fleet => Pace { base: 1.0, disks: 30.0, gpus: every, procs: NEVER },
            Watch::Side => Pace { base: 3.0, disks: 60.0, gpus: every.max(15.0), procs: NEVER },
            Watch::Float => {
                let shown = self.prefs.read().unwrap().float_metrics.iter().any(|m| m == "gpu");
                Pace { base: 3.0, disks: 60.0, gpus: if shown { every.max(10.0) } else { 60.0 }, procs: NEVER }
            }
            Watch::Idle => Pace { base: 30.0, disks: 300.0, gpus: 120.0, procs: NEVER },
        };
        if live.gpuless {
            pace.gpus = pace.gpus.max(HOST_EVERY);
        }
        pace
    }

    /// What to read from a ship now, or when to look again if nothing is due yet.
    fn plan(&self, id: Uuid, cfg: &ServerConfig) -> Result<Want, Instant> {
        let lives = self.live.read().unwrap();
        let Some(live) = lives.get(&id).filter(|l| l.phase == "online" && l.snap.is_some()) else {
            // first contact: everything a newly connected ship shows
            return Ok(Want { host: true, disks: true, gpus: true, procs: self.watch(id) == Watch::Detail });
        };
        let pace = self.pace(id, cfg, live);
        let now = Instant::now();
        let when = |last: Option<Instant>, every: f64| {
            (every != NEVER).then(|| last.map_or(now, |at| at + Duration::from_secs_f64(every)))
        };
        let read = live.sampled;
        let [base, host, disks, gpus, procs] = [
            when(read.base, pace.base), when(read.host, HOST_EVERY), when(read.disks, pace.disks),
            when(read.gpus, pace.gpus), when(read.procs, pace.procs),
        ];
        // parts that fall due within a moment of each other travel together
        let ripe = |at: Option<Instant>| at.is_some_and(|at| at <= now + Duration::from_millis(50));
        let want = Want { host: ripe(host), disks: ripe(disks), gpus: ripe(gpus), procs: ripe(procs) };
        if ripe(base) || want.any() {
            return Ok(want);
        }
        Err([base, host, disks, gpus, procs].into_iter().flatten().min().unwrap_or(now + Duration::from_secs(1)))
    }

    // ---------- polling ----------

    pub fn start(self: &Arc<Self>) {
        let ids: Vec<Uuid> = self.servers.read().unwrap().iter().filter(|s| !s.paused).map(|s| s.id).collect();
        for id in ids {
            self.start_loop(id);
        }
    }

    pub fn start_loop(self: &Arc<Self>, id: Uuid) {
        if let Some(h) = self.loops.lock().unwrap().remove(&id) {
            h.abort();
        }
        let me = self.clone();
        let h = tokio::spawn(async move {
            loop {
                let Some(cfg) = me.server(id) else { return };
                if cfg.paused {
                    return;
                }
                // armed before the plan is made, so a change of audience in between is not missed
                let woken = me.wake.notified();
                tokio::pin!(woken);
                woken.as_mut().enable();
                let want = match me.plan(id, &cfg) {
                    Ok(want) => want,
                    Err(later) => {
                        tokio::select! {
                            _ = tokio::time::sleep_until(later.into()) => {}
                            _ = &mut woken => {}
                        }
                        continue;
                    }
                };
                let read = me.poll_sample(id, want).await;
                let offline = me.live.read().unwrap().get(&id).is_some_and(|l| l.phase == "offline");
                if offline {
                    tokio::time::sleep(Duration::from_secs_f64(cfg.interval.max(15.0))).await;
                } else if !read {
                    // another reading of this ship is under way, or it changed under us: no hurry
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
            }
        });
        self.loops.lock().unwrap().insert(id, h);
    }

    fn stop_loop(&self, id: Uuid) {
        if let Some(h) = self.loops.lock().unwrap().remove(&id) {
            h.abort();
        }
    }

    /// Read everything now, whoever is watching.
    pub async fn poll(&self, id: Uuid) {
        self.poll_sample(id, Want::ALL).await;
    }

    /// Read the counters and whatever else `want` names. False when no reading was recorded.
    async fn poll_sample(&self, id: Uuid, want: Want) -> bool {
        let Some(cfg) = self.server(id) else { return false };
        if cfg.paused {
            return false;
        }
        let lock = self.sample_locks.lock().unwrap().entry(id).or_default().clone();
        let Ok(_sample) = lock.try_lock() else { return false };
        let connecting = {
            let mut m = self.live.write().unwrap();
            let l = m.entry(id).or_default();
            if l.snap.is_none() && l.phase != "offline" && l.phase != "connecting" {
                l.phase = "connecting".into();
                true
            } else {
                false
            }
        };
        if connecting {
            self.emit_live(id);
        }

        let same_target = || self.server(id).is_some_and(|current| {
            !current.paused && current.host == cfg.host && current.port == cfg.port && current.active_account == cfg.active_account
        });
        let probed = self.live.read().unwrap().get(&id).and_then(|l| l.probed);
        let res: Result<bool, String> = async {
            self.conn(id).await?;
            if probed != cfg.active().map(|a| a.id) {
                self.probe(id).await;
            }
            let (cmd, script) = want.command();
            let started = Instant::now();
            let sample_started = collector::now();
            let o = self.run_bytes(id, &cmd, script, if want.any() { 25 } else { 8 }).await?;
            let out = String::from_utf8_lossy(&o.out);
            let prev = self.prev.lock().unwrap().get(&id).cloned();
            // The script ends with a marker; the bare counters are whole only if the command ran to its end.
            let built = if want.any() || o.code >= 0 { collector::build(&out, want, prev.as_ref()) } else { None };
            let (mut snap, mut raw) = built.ok_or_else(|| {
                let e = String::from_utf8_lossy(&o.err).trim().to_string();
                if e.is_empty() { "没读到完整数据（目标是 Linux 吗？）".to_string() } else { e }
            })?;
            if !same_target() {
                return Ok(false);
            }
            let (was_down, cores, cards);
            {
                let mut m = self.live.write().unwrap();
                let l = m.entry(id).or_default();
                was_down = l.phase != "online";
                // A ship that was out of touch starts from a clean sheet. Otherwise this reading keeps
                // whatever it did not ask for from the one before.
                let previous = l.snap.take().filter(|_| !was_down);
                let rebooted = previous.as_ref().is_some_and(|p| snap.uptime < p.uptime);
                if let Some(previous) = previous {
                    if !want.host {
                        snap.hostname = previous.hostname;
                        snap.kernel = previous.kernel;
                        snap.os = previous.os;
                        snap.has_docker = previous.has_docker;
                    }
                    if !want.disks { snap.mounts = previous.mounts; }
                    if !want.gpus { snap.gpus = previous.gpus; }
                    if !want.any() { snap.tcp = previous.tcp; }
                    if !rebooted { snap.details_time = previous.details_time; }
                    if !want.procs && !rebooted {
                        // Processes are only read while someone has the page open. Left alone for long, the
                        // list is dropped rather than shown as current, and its CPU baseline with it.
                        let fresh = l.sampled.procs.is_some_and(|at| started.duration_since(at).as_secs_f64() <= (3.0 * cfg.interval).max(15.0));
                        if fresh {
                            snap.procs = previous.procs;
                            snap.users = previous.users;
                            snap.process_cpu_ready = previous.process_cpu_ready;
                            snap.procs_time = previous.procs_time;
                        } else {
                            raw.forget_processes();
                            l.sampled.procs = None;
                        }
                    }
                }
                if was_down || rebooted {
                    // everything is due again on the next round
                    l.sampled = Sampled::default();
                    l.gpuless = false;
                }
                l.sampled.base = Some(started);
                if want.host { l.sampled.host = Some(started); }
                if want.disks { l.sampled.disks = Some(started); }
                if want.gpus {
                    l.sampled.gpus = Some(started);
                    l.gpuless = snap.gpus.is_empty();
                    snap.details_time = sample_started;
                }
                if want.procs {
                    l.sampled.procs = Some(started);
                    snap.procs_time = sample_started;
                }
                if prev.is_some() {
                    History::push(&mut l.hist.cpu, snap.cpu);
                    History::push(&mut l.hist.mem, if snap.mem_total > 0.0 { snap.mem_used / snap.mem_total * 100.0 } else { 0.0 });
                    History::push(&mut l.hist.rx, snap.rx_rate);
                    History::push(&mut l.hist.tx, snap.tx_rate);
                    History::push(&mut l.hist.io_r, snap.io_read);
                    History::push(&mut l.hist.io_w, snap.io_write);
                    History::push(&mut l.hist.load, snap.load.first().copied().unwrap_or(0.0));
                    if want.gpus {
                        let g = if snap.gpus.is_empty() { 0.0 } else { snap.gpus.iter().map(|g| g.util).sum::<f64>() / snap.gpus.len() as f64 };
                        History::push(&mut l.hist.gpu, g);
                    }
                }
                cores = snap.cores;
                cards = snap.gpus.len();
                l.snap = Some(snap);
                l.phase = "online".into();
                l.error.clear();
                l.last_update = collector::now();
            }
            self.prev.lock().unwrap().insert(id, raw);
            if was_down {
                let role = self.privilege(id).role_name();
                self.say(format!("「{}」接通了：{} 核{}。以{}身份登舰。", cfg.title(), cores,
                    if cards == 0 { String::new() } else { format!("，{cards} 块显卡") }, role), "ok");
            }
            Ok(true)
        }
        .await;

        let still_active = same_target();
        match res {
            Err(e) => {
                if still_active {
                    let was = self.live.read().unwrap().get(&id).map(|l| l.phase == "offline").unwrap_or(false);
                    self.drop_conn(id).await;
                    self.set_live(id, |l| {
                        l.phase = "offline".into();
                        l.error = e.clone();
                    });
                    if !was {
                        self.say(format!("「{}」失联：{e}", cfg.title()), "warn");
                    }
                }
                false
            }
            Ok(read) => {
                if still_active {
                    self.emit_live(id);
                }
                read
            }
        }
    }

    // ---------- fleet operations ----------

    fn apply_secrets(&self, cfg: &mut ServerConfig, secrets_in: &[SecretInput]) {
        for s in secrets_in {
            let Some(a) = cfg.accounts.iter_mut().find(|a| a.id == s.account_id) else { continue };
            let key = a.key(&s.kind);
            let has = match &s.value {
                Some(v) if !v.is_empty() => secrets::set(&key, v).is_ok(),
                _ => {
                    secrets::delete(&key);
                    false
                }
            };
            match s.kind.as_str() {
                "login" => a.has_login_password = has,
                "keypass" => a.has_key_pass = has,
                "sudo" => a.has_sudo_password = has,
                _ => {}
            }
            a.privilege = Privilege::Unknown;
        }
    }

    pub async fn save_server(self: &Arc<Self>, mut cfg: ServerConfig, secrets_in: Vec<SecretInput>) {
        self.apply_secrets(&mut cfg, &secrets_in);
        if cfg.name.trim().is_empty() {
            cfg.name = cfg.host.clone();
        }
        if cfg.active_account.is_none() || !cfg.accounts.iter().any(|a| Some(a.id) == cfg.active_account) {
            cfg.active_account = cfg.accounts.first().map(|a| a.id);
        }
        cfg.paused = false;
        for account in &mut cfg.accounts {
            account.vpn_auto_port = None;
            account.vpn_site_proxy = None;
        }
        let existed;
        {
            let mut ss = self.servers.write().unwrap();
            if let Some(old) = ss.iter_mut().find(|s| s.id == cfg.id) {
                if old.host.trim() == cfg.host.trim() && old.port == cfg.port {
                    for account in &mut cfg.accounts {
                        if let Some(previous) = old.accounts.iter().find(|a| a.id == account.id && a.user.trim() == account.user.trim()) {
                            account.vpn_auto_port = previous.vpn_auto_port;
                            account.vpn_site_proxy = previous.vpn_site_proxy.clone();
                        }
                    }
                }
                // forget secrets of removed accounts
                for a in &old.accounts {
                    if !cfg.accounts.iter().any(|b| b.id == a.id) {
                        for k in ["login", "keypass", "sudo"] {
                            secrets::delete(&a.key(k));
                        }
                    }
                }
                *old = cfg.clone();
                existed = true;
            } else {
                ss.push(cfg.clone());
                existed = false;
            }
        }
        self.drop_conn(cfg.id).await;
        self.prev.lock().unwrap().remove(&cfg.id);
        self.set_live(cfg.id, |l| {
            l.phase = "connecting".into();
            l.probed = None;
            l.docker_sudo = false;
            l.error.clear();
        });
        self.persist();
        self.emit_servers();
        self.say(if existed { format!("已更新「{}」，重新呼叫中。", cfg.title()) } else { format!("新舰船入列：{}。正在第一次呼叫…", cfg.title()) }, "info");
        self.start_loop(cfg.id);
    }

    pub async fn delete_server(&self, id: Uuid) {
        self.stop_loop(id);
        self.drop_conn(id).await;
        let removed = {
            let mut ss = self.servers.write().unwrap();
            let pos = ss.iter().position(|s| s.id == id);
            pos.map(|p| ss.remove(p))
        };
        if let Some(cfg) = removed {
            for a in &cfg.accounts {
                for k in ["login", "keypass", "sudo"] {
                    secrets::delete(&a.key(k));
                }
            }
            self.live.write().unwrap().remove(&id);
            self.sample_locks.lock().unwrap().remove(&id);
            self.persist();
            self.emit_servers();
            self.say(format!("「{}」已退出舰队（服务器本身没有任何改动）。", cfg.title()), "info");
        }
    }

    pub fn move_server(&self, id: Uuid, delta: i32) {
        {
            let mut ss = self.servers.write().unwrap();
            let Some(i) = ss.iter().position(|s| s.id == id) else { return };
            let j = (i as i32 + delta).clamp(0, ss.len() as i32 - 1) as usize;
            ss.swap(i, j);
        }
        self.persist();
        self.emit_servers();
    }

    fn set_paused(&self, id: Uuid, paused: bool) {
        let mut ss = self.servers.write().unwrap();
        if let Some(s) = ss.iter_mut().find(|s| s.id == id) {
            s.paused = paused;
        }
    }

    /// Actively hang up: stop polling and close the SSH connection. Remembered across launches.
    pub async fn disconnect(&self, id: Uuid, quiet: bool) {
        let Some(cfg) = self.server(id) else { return };
        self.stop_loop(id);
        self.set_paused(id, true);
        self.drop_conn(id).await;
        self.prev.lock().unwrap().remove(&id);
        self.set_live(id, |l| {
            l.phase = "parked".into();
        });
        self.persist();
        self.emit_servers();
        if !quiet {
            self.say(format!("已主动断开「{}」：停止采集并关闭 SSH 连接，舰船停泊。", cfg.title()), "ok");
        }
    }

    pub fn connect(self: &Arc<Self>, id: Uuid, quiet: bool) {
        let Some(cfg) = self.server(id) else { return };
        self.set_paused(id, false);
        self.set_live(id, |l| l.phase = "connecting".into());
        self.persist();
        self.emit_servers();
        if !quiet {
            self.say(format!("正在重新呼叫「{}」…", cfg.title()), "info");
        }
        self.start_loop(id);
    }

    pub async fn disconnect_all(&self) {
        let ids: Vec<Uuid> = self.servers.read().unwrap().iter().filter(|s| !s.paused).map(|s| s.id).collect();
        if ids.is_empty() {
            self.say("全舰队都已经停泊了。", "refuse");
            return;
        }
        for id in &ids {
            self.disconnect(*id, true).await;
        }
        self.say(format!("全舰队 {} 艘已断开并停泊。", ids.len()), "ok");
    }

    pub fn connect_all(self: &Arc<Self>) {
        let ids: Vec<Uuid> = self.servers.read().unwrap().iter().filter(|s| s.paused).map(|s| s.id).collect();
        if ids.is_empty() {
            self.say("没有停泊的舰船。", "refuse");
            return;
        }
        for id in &ids {
            self.connect(*id, true);
        }
        self.say(format!("正在呼叫 {} 艘停泊的舰船…", ids.len()), "info");
    }

    pub async fn switch_account(self: &Arc<Self>, id: Uuid, account: Uuid) {
        let title = {
            let mut ss = self.servers.write().unwrap();
            let Some(s) = ss.iter_mut().find(|s| s.id == id) else { return };
            let Some(a) = s.accounts.iter().find(|a| a.id == account).cloned() else { return };
            s.active_account = Some(account);
            format!("{}（{}）", a.title(), a.privilege.role_name())
        };
        self.drop_conn(id).await;
        self.set_live(id, |l| {
            l.probed = None;
            l.docker_sudo = false;
        });
        self.persist();
        self.emit_servers();
        self.say(format!("换成 {title} 登舰，正在查验权限…"), "info");
        if self.server(id).map(|s| s.paused).unwrap_or(false) {
            self.connect(id, true);
        } else {
            self.start_loop(id);
        }
    }

    pub async fn set_sudo_password(&self, id: Uuid, account: Uuid, value: Option<String>) {
        let mut cfg = match self.server(id) { Some(c) => c, None => return };
        self.apply_secrets(&mut cfg, &[SecretInput { account_id: account, kind: "sudo".into(), value: value.clone() }]);
        {
            let mut ss = self.servers.write().unwrap();
            if let Some(s) = ss.iter_mut().find(|s| s.id == id) {
                *s = cfg.clone();
            }
        }
        self.persist();
        self.emit_servers();
        self.say(if value.is_some() { "sudo 密码已存进凭据管理器，正在验证…" } else { "已删除 sudo 密码。" }, "info");
        if cfg.active().map(|a| a.id) == Some(account) && !cfg.paused {
            self.set_live(id, |l| l.probed = None);
            self.probe(id).await;
        }
    }

    pub async fn test_connection(&self, cfg: ServerConfig, secrets_in: Vec<SecretInput>) -> Result<String, String> {
        let mut cfg = cfg;
        // Use typed-but-unsaved secrets for the test, without storing them.
        let mut ep = Self::endpoint(&cfg).or_else(|_| {
            let a = cfg.active().cloned().ok_or("没有账户")?;
            Ok::<Endpoint, String>(Endpoint { host: cfg.host.clone(), port: cfg.port, user: a.user.clone(), auth: Auth::Key { path: None, pass: None } })
        })?;
        if let Some(a) = cfg.active().cloned() {
            for s in &secrets_in {
                if s.account_id != a.id { continue; }
                if let Some(v) = &s.value {
                    match s.kind.as_str() {
                        "login" if a.auth == "password" => ep.auth = Auth::Password(v.clone()),
                        "keypass" if a.auth != "password" => {
                            ep.auth = Auth::Key { path: if a.key_path.is_empty() { None } else { Some(a.key_path.clone()) }, pass: Some(v.clone()) }
                        }
                        _ => {}
                    }
                }
            }
        }
        cfg.host = cfg.host.trim().into();
        let c = Conn::connect(&ep, self.known.clone()).await.map_err(|e| e.to_string())?;
        let o = c
            .exec(r#"uname -sr; hostname; id -un; if [ "$(id -u)" -eq 0 ]; then echo '舰长 (root)'; elif sudo -n true 2>/dev/null; then echo '舰长 (免密 sudo)'; else echo '领航员或需要 sudo 密码'; fi"#, None, Duration::from_secs(15))
            .await
            .map_err(|e| e.to_string())?;
        c.close().await;
        Ok(String::from_utf8_lossy(&o.out).lines().collect::<Vec<_>>().join(" · "))
    }
}
