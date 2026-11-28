use std::sync::{Arc, RwLock, Weak};
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};
use tauri::Url;
use tokio::io::{self, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{watch, Semaphore};
use uuid::Uuid;

use crate::vpn_udp;

pub(crate) const ALL_TOOLS: u8 = 7;
pub(crate) const ALL_SITES: u8 = 7;
const MAX_HEADERS: usize = 32 * 1024;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CustomSite {
    pub domain: String,
    pub enabled: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SiteProxy {
    pub port: u16,
    pub sites: u8,
    pub tools: u8,
    #[serde(default)]
    pub domains: Vec<CustomSite>,
}

impl SiteProxy {
    pub fn active(&self) -> bool {
        self.sites != 0 || self.domains.iter().any(|site| site.enabled)
    }

    fn matches(&self, host: &str) -> bool {
        site_matches(self.sites, host) || self.domains.iter().any(|site| site.enabled && domain_matches(host, &site.domain))
    }

    pub fn normalize(&mut self) -> Result<(), String> {
        for i in 0..self.domains.len() {
            let domain = normalized_domain(&self.domains[i].domain).ok_or("请填写有效的网站域名（例如 example.com）")?;
            if self.domains[..i].iter().any(|site| site.domain == domain) {
                return Err(format!("已添加域名 {domain}"));
            }
            self.domains[i].domain = domain;
        }
        Ok(())
    }
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProxyStatus {
    pub local_port: u16,
    pub tools: u8,
    pub connected: bool,
    pub auto: crate::vpn_session::AutoStatus,
    pub sites: u8,
    pub domains: Vec<CustomSite>,
    pub session: bool,
}

const READ_PROFILE: &str = r#"sh -c 'f="$HOME/.config/rackbook/vpn-proxy/profile"
if [ -f "$f" ]; then cat "$f"; fi'"#;

impl ProxyStatus {
    pub fn parse(output: &str) -> (Self, &str) {
        let mut lines = output.lines();
        let mut fields = lines.next().unwrap_or_default().split_whitespace();
        let local_port = fields.next().and_then(|value| value.parse().ok()).unwrap_or(0);
        let tools = fields.next().and_then(|value| value.parse().ok()).filter(|&n| n <= ALL_TOOLS).unwrap_or(0);
        let url = lines.next().unwrap_or_default();
        (Self { local_port, tools, ..Default::default() }, url)
    }
}

pub(crate) async fn read_status(connection: &crate::ssh::Conn) -> Result<ProxyStatus, String> {
    let out = connection.exec(READ_PROFILE, None, Duration::from_secs(10)).await.map_err(|e| e.to_string())?;
    if out.code != 0 {
        return Err("读取当前用户的代理设置失败".into());
    }
    let text = String::from_utf8_lossy(&out.out);
    let (mut status, url) = ProxyStatus::parse(&text);
    let settings = connection.site_proxy();
    status.connected = (status.tools != 0 || settings.active()) && connection.proxy_matches(status.local_port, url);
    status.sites = settings.sites;
    status.domains = settings.domains;
    status.auto = connection.automatic_vpn_status();
    status.session = connection.has_vpn_session();
    Ok(status)
}

pub(crate) fn install_script(local_port: u16, tools: u8, web: bool, url: &str) -> String {
    let script = include_str!("vpn_profile.py");
    format!("local_port = {local_port}\ntools = {tools}\nsites = {}\nproxy_url = {url:?}\n{script}", u8::from(web))
}

pub(crate) struct ProxyRelay {
    pub local_port: u16,
    pub remote_port: u16,
    token: String,
    authorization: Option<String>,
    sites: RwLock<SiteProxy>,
    ssh: Option<Weak<crate::ssh::SshHandle>>,
    stop: watch::Sender<bool>,
    slots: Semaphore,
}

impl ProxyRelay {
    pub fn new(local_port: u16, remote_port: u16, sites: SiteProxy, ssh: &Arc<crate::ssh::SshHandle>) -> Arc<Self> {
        let token = Uuid::new_v4().simple().to_string();
        let authorization = STANDARD.encode(format!("rackbook:{token}"));
        Arc::new(Self {
            local_port, remote_port, token, authorization: Some(authorization),
            sites: RwLock::new(sites), ssh: Some(Arc::downgrade(ssh)),
            stop: watch::channel(false).0, slots: Semaphore::new(32),
        })
    }

    /// An SSH Unix socket within the current user's private directory supplies access control.
    pub(crate) fn private_session(local_port: u16) -> Arc<Self> {
        Arc::new(Self {
            local_port, remote_port: 0, token: String::new(), authorization: None,
            sites: RwLock::new(SiteProxy::default()), ssh: None,
            stop: watch::channel(false).0, slots: Semaphore::new(96),
        })
    }

    pub fn url(&self) -> String {
        format!("http://rackbook:{}@127.0.0.1:{}", self.token, self.remote_port)
    }

    pub fn splits_sites(&self) -> bool {
        self.sites.read().unwrap().active()
    }

    pub fn set_sites(&self, sites: SiteProxy) {
        *self.sites.write().unwrap() = sites;
    }

    pub fn stop(&self) {
        self.stop.send_replace(true);
    }

    pub async fn serve(&self, mut remote: impl AsyncRead + AsyncWrite + Unpin) {
        let Ok(_permit) = self.slots.try_acquire() else { return };
        let mut stop = self.stop.subscribe();
        if *stop.borrow() { return; }
        tokio::select! {
            _ = stop.changed() => {}
            _ = self.relay(&mut remote) => {}
        }
        let _ = remote.shutdown().await;
    }

    async fn relay(&self, remote: &mut (impl AsyncRead + AsyncWrite + Unpin)) -> io::Result<()> {
        let Ok(Ok(request)) = tokio::time::timeout(Duration::from_secs(10), read_request(remote)).await else {
            return Ok(());
        };
        let Some(mut header) = authorize(&request, self.authorization.as_deref()) else {
            return remote.write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"Rackbook\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
        };
        if self.authorization.is_none() && header.split(|&c| c == b'\n').next()
            .and_then(|line| std::str::from_utf8(line).ok())
            .and_then(|line| line.strip_prefix("CONNECT "))
            .and_then(|line| line.split_ascii_whitespace().next()) == Some(vpn_udp::GATEWAY) {
            remote.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").await?;
            return vpn_udp::serve(remote, self.local_port).await;
        }
        if self.splits_sites() {
            let Some(target) = SiteTarget::parse(&header) else {
                return remote.write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\nContent-Length: 0\r\n\r\n").await;
            };
            let matched = self.sites.read().unwrap().matches(&target.host);
            if !matched {
                let Some(ssh) = self.ssh.as_ref().and_then(Weak::upgrade) else { return Ok(()); };
                let channel = tokio::time::timeout(Duration::from_secs(8), ssh.channel_open_direct_tcpip(
                    target.host.as_str(), u32::from(target.port), "127.0.0.1", u32::from(self.remote_port),
                )).await;
                let Ok(Ok(channel)) = channel else {
                    return remote.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                };
                let mut upstream = channel.into_stream();
                if target.connect {
                    remote.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").await?;
                    upstream.write_all(&header[target.body_offset..]).await?;
                } else {
                    upstream.write_all(&target.origin_request(&header)).await?;
                }
                io::copy_bidirectional(remote, &mut upstream).await?;
                return Ok(());
            }
            let uri = if target.connect { &target.authority } else { &target.absolute };
            header = target.http_request(&header, uri);
        }
        let upstream = TcpStream::connect(("127.0.0.1", self.local_port));
        let Ok(Ok(mut upstream)) = tokio::time::timeout(Duration::from_secs(5), upstream).await else {
            return remote.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
        };
        upstream.write_all(&header).await?;
        io::copy_bidirectional(remote, &mut upstream).await?;
        Ok(())
    }
}

fn site_matches(sites: u8, host: &str) -> bool {
    let groups: [(u8, &[&str]); 3] = [
        (1, &["google.com", "googleapis.com", "gstatic.com", "googleusercontent.com", "ggpht.com", "gvt1.com"]),
        (2, &["huggingface.co", "hf.co"]),
        (4, &["github.com", "githubusercontent.com", "githubassets.com", "github.io", "ghcr.io"]),
    ];
    groups.iter().any(|(bit, domains)| sites & bit != 0 && domains.iter().any(|domain| domain_matches(host, domain)))
}

fn domain_matches(host: &str, domain: &str) -> bool {
    let host = host.trim_end_matches('.');
    host == domain || host.strip_suffix(domain).is_some_and(|prefix| prefix.ends_with('.'))
}

fn normalized_domain(input: &str) -> Option<String> {
    let input = input.trim().trim_start_matches("*.");
    if input.is_empty() || input.contains(['/', '\\', '@', ' ', '?', '#', ':', '%']) { return None; }
    let url = Url::parse(&format!("https://{input}")).ok()?;
    let host = url.host_str()?.trim_end_matches('.');
    if host.len() > 253 || !host.contains('.') || host.parse::<std::net::IpAddr>().is_ok() ||
        !host.split('.').all(|label| !label.is_empty() && label.len() <= 63 &&
            !label.starts_with('-') && !label.ends_with('-') &&
            label.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')) {
        return None;
    }
    Some(host.to_owned())
}

struct SiteTarget {
    host: String,
    port: u16,
    authority: String,
    absolute: String,
    path: String,
    connect: bool,
    body_offset: usize,
}

impl SiteTarget {
    fn parse(request: &[u8]) -> Option<Self> {
        let end = request.windows(4).position(|bytes| bytes == b"\r\n\r\n")?;
        let headers = std::str::from_utf8(&request[..end]).ok()?;
        let mut fields = headers.lines().next()?.split_ascii_whitespace();
        let connect = fields.next()? == "CONNECT";
        let target = fields.next()?;
        let url = if connect {
            if target.contains(['/', '\\', '@', '?', '#']) ||
                target.rsplit_once(':')?.1.parse::<u16>().is_err() { return None; }
            Url::parse(&format!("https://{target}")).ok()?
        } else {
            let url = Url::parse(target).ok()?;
            if url.scheme() != "http" || url.fragment().is_some() { return None; }
            url
        };
        if !url.username().is_empty() || url.password().is_some() { return None; }
        let host = url.host_str()?.trim_start_matches('[').trim_end_matches(']').to_owned();
        let port = url.port_or_known_default()?;
        if port == 0 { return None; }
        let authority = match if connect { Some(port) } else { url.port() } {
            Some(port) => format!("{}:{port}", url.host_str()?),
            None => url.host_str()?.to_owned(),
        };
        let mut path = url.path().to_owned();
        if let Some(query) = url.query() {
            path.push('?');
            path.push_str(query);
        }
        Some(Self { host, port, authority, absolute: url.into(), path, connect, body_offset: end + 4 })
    }

    fn origin_request(&self, request: &[u8]) -> Vec<u8> {
        self.http_request(request, &self.path)
    }

    fn http_request(&self, request: &[u8], uri: &str) -> Vec<u8> {
        let headers = std::str::from_utf8(&request[..self.body_offset - 4]).unwrap();
        let mut lines = headers.split("\r\n");
        let mut first = lines.next().unwrap().split_ascii_whitespace();
        let method = first.next().unwrap();
        let version = first.nth(1).unwrap();
        let mut rewritten = format!("{method} {uri} {version}\r\nHost: {}\r\n", self.authority);
        for line in lines {
            if !line.split_once(':').is_some_and(|(name, _)| name.trim().eq_ignore_ascii_case("host")) {
                rewritten.push_str(line);
                rewritten.push_str("\r\n");
            }
        }
        rewritten.push_str("\r\n");
        let mut rewritten = rewritten.into_bytes();
        rewritten.extend_from_slice(&request[self.body_offset..]);
        rewritten
    }
}

async fn read_request(remote: &mut (impl AsyncRead + Unpin)) -> io::Result<Vec<u8>> {
    let mut request = Vec::new();
    let mut chunk = [0; 2048];
    while request.len() < MAX_HEADERS {
        let count = remote.read(&mut chunk).await?;
        if count == 0 { break; }
        let from = request.len().saturating_sub(3);
        request.extend_from_slice(&chunk[..count]);
        if request[from..].windows(4).any(|bytes| bytes == b"\r\n\r\n") {
            return Ok(request);
        }
    }
    Err(io::Error::new(io::ErrorKind::InvalidData, "Incomplete proxy request"))
}

fn authorize(request: &[u8], secret: Option<&str>) -> Option<Vec<u8>> {
    let end = request.windows(4).position(|bytes| bytes == b"\r\n\r\n")?;
    let mut headers = std::str::from_utf8(request.get(..end)?).ok()?.split("\r\n");
    let line = headers.next()?;
    let mut fields = line.split_ascii_whitespace();
    let method = fields.next()?;
    let target = fields.next()?;
    if !fields.next()?.starts_with("HTTP/1.") || fields.next().is_some() { return None; }
    let connect = method == "CONNECT";
    if !connect && !target.starts_with("http://") { return None; }

    let mut authorized = secret.is_none();
    let mut clean = format!("{line}\r\n");
    for line in headers {
        let (name, value) = line.split_once(':')?;
        if name.eq_ignore_ascii_case("proxy-authorization") {
            if let Some(secret) = secret {
                let mut credential = value.split_ascii_whitespace();
                authorized = credential.next()?.eq_ignore_ascii_case("basic") &&
                    credential.next()? == secret && credential.next().is_none();
            }
        } else if connect || !["connection", "proxy-connection"].iter().any(|key| name.eq_ignore_ascii_case(key)) {
            clean.push_str(line);
            clean.push_str("\r\n");
        }
    }
    if !authorized { return None; }
    if !connect { clean.push_str("Connection: close\r\nProxy-Connection: close\r\n"); }
    clean.push_str("\r\n");
    let mut bytes = clean.into_bytes();
    bytes.extend_from_slice(&request[end + 4..]);
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_proxy_credentials_at_the_ssh_relay() {
        let request = b"CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443\r\nProxy-Authorization: Basic a1b2\r\n\r\nremaining";
        assert!(authorize(request, Some("different")).is_none());
        let forwarded = b"CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443\r\n\r\nremaining";
        assert_eq!(authorize(request, Some("a1b2")).unwrap(), forwarded);
        assert_eq!(authorize(request, None).unwrap(), forwarded);
        assert!(authorize(b"GET / HTTP/1.1\r\nProxy-Authorization: Basic a1b2\r\n\r\n", Some("a1b2")).is_none());
    }

    #[test]
    fn matches_only_enabled_domain_groups_and_custom_domains() {
        let mut settings = SiteProxy {
            sites: 2 | 4,
            domains: vec![
                CustomSite { domain: " *.Research.Example. ".into(), enabled: true },
                CustomSite { domain: "disabled.example".into(), enabled: false },
            ],
            ..Default::default()
        };
        settings.normalize().unwrap();
        assert!(settings.matches("cas-server.xethub.hf.co"));
        assert!(settings.matches("objects.githubusercontent.com"));
        assert!(settings.matches("downloads.research.example."));
        assert!(!settings.matches("www.google.com"));
        assert!(!settings.matches("disabled.example"));
        assert!(!settings.matches("notresearch.example"));
        assert!(!settings.matches("github.com.unrelated.example"));
        settings.domains.push(CustomSite { domain: "research.example".into(), enabled: false });
        assert!(settings.normalize().is_err());
        assert!(normalized_domain("http://example.com/page").is_none());
    }

    #[test]
    fn splits_requests_by_target_and_preserves_origin_path_body_and_port() {
        let request = b"POST http://API.Example.com:8090/a?b=c HTTP/1.1\r\nHost: ignored.test\r\nContent-Length: 4\r\n\r\ndata";
        let target = SiteTarget::parse(request).unwrap();
        assert_eq!((target.host.as_str(), target.port), ("api.example.com", 8090));
        assert_eq!(target.origin_request(request),
            b"POST /a?b=c HTTP/1.1\r\nHost: api.example.com:8090\r\nContent-Length: 4\r\n\r\ndata");
        let request = b"CONNECT [2001:db8::10]:443 HTTP/1.1\r\n\r\nhello";
        let target = SiteTarget::parse(request).unwrap();
        assert!(target.connect);
        assert_eq!(target.host, "2001:db8::10");
        assert_eq!(target.authority, "[2001:db8::10]:443");
        assert_eq!(&request[target.body_offset..], b"hello");
        assert!(SiteTarget::parse(b"CONNECT github.com@bad.test:443 HTTP/1.1\r\n\r\n").is_none());
    }

    #[tokio::test]
    #[ignore = "requires permission to bind loopback sockets"]
    async fn private_tunnel_round_trips_udp_through_socks() {
        use tokio::net::{TcpListener, UdpSocket};
        let socks = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = socks.local_addr().unwrap().port();
        let upstream = tokio::spawn(async move {
            let (mut control, _) = socks.accept().await.unwrap();
            let mut greeting = [0; 3];
            control.read_exact(&mut greeting).await.unwrap();
            assert_eq!(greeting, [5, 1, 0]);
            control.write_all(&[5, 0]).await.unwrap();
            let mut associate = [0; 10];
            control.read_exact(&mut associate).await.unwrap();
            assert_eq!(&associate[..4], &[5, 3, 0, 1]);
            let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let [high, low] = socket.local_addr().unwrap().port().to_be_bytes();
            control.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, high, low]).await.unwrap();
            let mut data = [0; 64];
            let (n, source) = socket.recv_from(&mut data).await.unwrap();
            assert_eq!(&data[..n], &[0, 0, 0, 1, 1, 1, 1, 1, 0, 53, 10, 20]);
            socket.send_to(&[0, 0, 0, 1, 1, 1, 1, 1, 0, 53, 20, 10], source).await.unwrap();
            let mut eof = [0];
            assert_eq!(control.read(&mut eof).await.unwrap(), 0);
        });
        let (mut client, server) = tokio::io::duplex(1024);
        tokio::spawn(async move { ProxyRelay::private_session(port).serve(server).await });
        let exchange = async {
            client.write_all(format!("CONNECT {} HTTP/1.1\r\n\r\n", vpn_udp::GATEWAY).as_bytes()).await.unwrap();
            let headers = b"HTTP/1.1 200 Connection established\r\n\r\n";
            let mut reply = vec![0; headers.len()];
            client.read_exact(&mut reply).await.unwrap();
            assert_eq!(reply, headers);
            client.write_all(&[0, 12, 2, 0, 9, 1, 1, 1, 1, 1, 0, 53, 10, 20]).await.unwrap();
            let mut frame = [0; 14];
            client.read_exact(&mut frame).await.unwrap();
            assert_eq!(frame, [0, 12, 2, 0, 9, 1, 1, 1, 1, 1, 0, 53, 20, 10]);
            drop(client);
            upstream.await.unwrap();
        };
        tokio::time::timeout(Duration::from_secs(5), exchange).await.unwrap();
    }
}
