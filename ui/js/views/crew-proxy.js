import { every } from '../watch.js';
import { invoke } from '../api.js';
import { active, liveOf, server } from '../state.js';
import { esc } from '../fmt.js';
import { sketchAll } from '../kit.js';
import { btn, confirm, delegate } from '../ui.js';

const apps = [[1, 'Git'], [2, 'pip'], [4, 'Conda']];
const websites = [[1, 'Google'], [2, 'Hugging Face'], [4, 'GitHub']];
const all = apps.reduce((mask, [bit]) => mask | bit, 0);

export function mountUserProxy(el, id) {
  el.innerHTML = `<section class="card sk crew-proxy">
    <div class="head"><span class="kicker">User proxy</span><span class="h">当前用户 VPN</span></div>
    <label class="col muted small">本机 HTTP / Mixed 代理端口
      <input class="field sk mono" type="number" min="1" max="65535" step="1" placeholder="7890" data-proxy-port>
    </label>
    <div class="crew-proxy-tools" role="group" aria-label="选择使用本机 VPN 的应用">
      <span class="muted small">应用代理</span>
      <label><input type="checkbox" data-proxy-bit="${all}"> 全部</label>
      ${apps.map(([bit, label]) => `<label><input type="checkbox" data-proxy-bit="${bit}"> ${label}</label>`).join('')}
    </div>
    <div class="crew-proxy-tools">
      <label><input type="checkbox" data-vpn-auto> 新终端自动加入全流量代理</label>
    </div>
    <div class="crew-proxy-tools" role="group" aria-label="按网站代理">
      <span class="muted small">仅代理所选网站</span>
      ${websites.map(([bit, label]) => `<label><input type="checkbox" data-site-bit="${bit}"> ${label}</label>`).join('')}
    </div>
    <div class="col crew-proxy-domains" data-site-list></div>
    <form class="row crew-proxy-editor" data-site-form>
      <input class="field sk mono" aria-label="自定义网站域名" placeholder="example.com" type="text" data-site-input>
      ${btn('添加域名', { cls: 'chip', data: 'type="submit"' })}
    </form>
    <div class="row">
      ${btn('接通代理', { act: 'connect-proxy', cls: 'chip' })}
      ${btn('取消应用', { act: 'cancel-proxy', cls: 'chip danger' })}
    </div>
    <div class="muted small" data-proxy-status role="status"></div>
    <details class="muted small"><summary>生效范围</summary>
      <p>全流量代理与网站分流二选一。网站分流适用于新终端中读取 HTTP(S) 代理变量的程序，所选域名及其子域走本机 VPN，其余网站从服务器出网。</p>
      <p>Rackbook 保持连接即可。新开的 Bash、Zsh 和使用它们的 VS Code 远程终端会生效，已有终端和任务需重开。</p>
      <p>取消应用会关闭代理、恢复先前的工具配置，并保留自定义域名。</p>
    </details>
  </section>`;

  const input = el.querySelector('[data-proxy-port]');
  const autoJoin = el.querySelector('[data-vpn-auto]');
  const message = el.querySelector('[data-proxy-status]');
  const reconnect = el.querySelector('[data-act="connect-proxy"]');
  const cancel = el.querySelector('[data-act="cancel-proxy"]');
  const switches = [...el.querySelectorAll('[data-proxy-bit]')];
  const siteSwitches = [...el.querySelectorAll('[data-site-bit]')];
  const siteList = el.querySelector('[data-site-list]');
  const siteForm = el.querySelector('[data-site-form]');
  const siteInput = siteForm.querySelector('[data-site-input]');
  let account = null, context = null, status = null, pending = false, error = '';
  let token = 0, destroyed = false, renderedDomains = '';

  const port = () => input.value !== '' && input.validity.valid ? Number(input.value) : 0;
  const savedPort = () => status?.auto?.port || status?.localPort || 0;
  const selectedSites = () => !!(status?.sites || status?.domains?.some(site => site.enabled));

  const render = () => {
    input.disabled = !account || pending;
    autoJoin.checked = !!status?.auto?.port;
    const web = selectedSites();
    autoJoin.disabled = !status || pending || web;
    const mask = status?.tools || 0;
    for (const toggle of switches) {
      const bit = Number(toggle.dataset.proxyBit);
      toggle.checked = (mask & bit) === bit;
      toggle.indeterminate = bit === all && mask !== 0 && mask !== all;
      toggle.disabled = !status || pending;
    }
    for (const toggle of siteSwitches) {
      const bit = Number(toggle.dataset.siteBit);
      toggle.checked = !!(status?.sites & bit);
      toggle.disabled = !status || pending || autoJoin.checked;
    }
    const domains = status?.domains || [];
    const signature = JSON.stringify(domains.map(site => site.domain));
    if (renderedDomains !== signature) {
      renderedDomains = signature;
      siteList.innerHTML = domains.map(({ domain }, index) => `
        <div class="row crew-proxy-domain">
          <label class="crew-proxy-domain-name"><input type="checkbox" data-site-domain="${index}"><span class="mono" data-notr>${esc(domain)}</span></label>
          ${btn('删除', { act: 'remove-site', cls: 'chip', data: `data-site-index="${index}" aria-label="删除 ${esc(domain)}"` })}
        </div>`).join('');
      sketchAll(siteList);
    }
    siteList.querySelectorAll('[data-site-domain]').forEach((toggle, index) => {
      toggle.checked = domains[index].enabled;
      toggle.disabled = !status || pending || autoJoin.checked;
    });
    siteList.querySelectorAll('button').forEach(button => { button.disabled = !status || pending; });
    siteInput.disabled = !status || pending;
    siteForm.querySelector('button').disabled = !status || pending || !siteInput.value.trim();
    cancel.disabled = !status || pending || !(mask || web || autoJoin.checked || status.session);
    const retry = !status && !!error;
    const appRelay = mask || web;
    const changedPort = status && (port() !== savedPort() || (appRelay && port() !== status.localPort));
    const canApply = status && port() && (changedPort || (appRelay && !status.connected));
    reconnect.disabled = !account || pending || (!retry && !canApply);
    reconnect.textContent = retry ? '重新读取' : !appRelay && !autoJoin.checked ? '保存端口' :
      appRelay && !status.connected ? '接通代理' : '应用端口';
    const autoDetail = autoJoin.checked ? status.auto.connected ? ' 自动代理会话已接通。' :
      ` 自动代理等待接通。${status.auto.error || ''}` : '';
    const detail = pending ? '正在更新代理设置…' : error || (!account ? '接通服务器后可管理。' : !status ? '正在读取设置…'
      : (web ? (status.connected ? '网站分流已接通。' : '网站分流等待接通。') :
        !mask ? autoJoin.checked ? '' : status.session ? '全流量代理会话已接通。' : '代理已关闭。' : status.connected ? 'SSH 应用代理隧道已接通。'
        : '应用选项已保存。请接通代理后使用。') + autoDetail);
    if (message.textContent !== detail) message.textContent = detail;
  };

  const load = async (background = false) => {
    const request = token;
    try {
      const result = await invoke('get_user_proxy', { id, account });
      if (destroyed || request !== token) return;
      status = result;
      if (!background) input.value = savedPort() || '';
    } catch (e) {
      if (destroyed || request !== token) return;
      if (background) {
        if (status) status = { ...status, connected: false, auto: { ...status.auto, connected: false } };
      } else {
        error = e.message || String(e);
      }
    }
    if (!destroyed && request === token) render();
  };

  const save = async (command, options = {}) => {
    if (!account || !status || pending) return;
    const request = ++token;
    pending = true; error = ''; render();
    try {
      const result = await invoke(command, { id, account, ...options });
      if (destroyed || request !== token) return;
      status = result;
      input.value = savedPort() || options.localPort || '';
      return true;
    } catch (e) {
      if (destroyed || request !== token) return;
      error = e.message || String(e);
      await load(true);
    } finally {
      if (!destroyed && request === token) { pending = false; render(); }
    }
  };

  const usePort = (action) => {
    const localPort = port();
    if (localPort) return action(localPort);
    error = '请填写本机 VPN 的 HTTP / Mixed 代理端口。';
    input.focus();
    render();
  };
  const apply = (tools, sites = status.sites || 0, domains = status.domains || []) => {
    const send = localPort => save('set_user_proxy', { localPort, tools, sites, domains });
    return tools || sites || domains.some(site => site.enabled) ? usePort(send) : send(port() || savedPort());
  };

  const update = () => {
    const config = server(id), login = active(config);
    const next = liveOf(id).phase === 'online' && login ? JSON.stringify([config.host, config.port, login.id, login.user]) : null;
    if (next !== context) {
      context = next; ++token;
      account = next ? login.id : null;
      status = null; pending = false; error = ''; input.value = '';
      siteInput.value = '';
      if (account) load();
    }
    render();
  };

  el.addEventListener('change', (event) => {
    if (event.target === autoJoin) {
      if (autoJoin.checked) usePort(localPort => save('set_vpn_auto_join', { localPort, enabled: true }));
      else save('set_vpn_auto_join', { localPort: savedPort(), enabled: false });
      return;
    }
    const siteBit = Number(event.target.dataset.siteBit);
    if (siteBit && status) {
      const sites = event.target.checked ? status.sites | siteBit : status.sites & ~siteBit;
      apply(status.tools, sites);
      return;
    }
    const siteIndex = event.target.dataset.siteDomain;
    if (siteIndex !== undefined && status) {
      const domains = status.domains.map((site, index) => index === Number(siteIndex)
        ? { ...site, enabled: event.target.checked } : site);
      apply(status.tools, status.sites, domains);
      return;
    }
    const bit = Number(event.target.dataset.proxyBit);
    if (bit && status) {
      const tools = event.target.checked ? status.tools | bit : status.tools & ~bit;
      apply(tools);
    }
  });
  input.addEventListener('input', () => { error = ''; render(); });
  siteInput.addEventListener('input', () => { error = ''; render(); });
  siteForm.addEventListener('submit', async (event) => {
    event.preventDefault();
    const domain = siteInput.value.trim();
    if (!status || pending || !domain) return;
    const request = account;
    const domains = [...(status.domains || []), { domain, enabled: !autoJoin.checked && !!port() }];
    if (await apply(status.tools, status.sites, domains) && request === account) {
      siteInput.value = '';
      render();
    }
  });
  delegate(el, {
    'connect-proxy': () => {
      if (status) apply(status.tools);
      else { error = ''; render(); load(); }
    },
    'cancel-proxy': async () => {
      const request = token;
      const ok = await confirm('取消应用代理设置？', '将恢复当前账户的工具设置并停止 Rackbook 代理。已打开的代理终端和任务需重开。', '取消应用');
      if (ok && request === token) save('cancel_user_proxy');
    },
    'remove-site': button => apply(status.tools, status.sites,
      status.domains.filter((_, index) => index !== Number(button.dataset.siteIndex))),
  });
  const stopRereading = every(15_000, () => {
    if (account && !pending && (status?.tools || status?.auto?.port || selectedSites())) load(true);
  });
  update();
  return { update, destroy() { destroyed = true; stopRereading(); } };
}
