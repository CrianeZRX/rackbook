import { invoke } from '../api.js';
import { active, liveOf, server } from '../state.js';
import { btn, delegate } from '../ui.js';

const apps = [[1, 'Git'], [2, 'pip'], [4, 'Conda']];
const all = apps.reduce((mask, [bit]) => mask | bit, 0);

export function mountUserProxy(el, id) {
  el.innerHTML = `<section class="card sk crew-proxy">
    <div class="head"><span class="kicker">User proxy</span><span class="h">当前用户 VPN</span></div>
    <label class="col muted small">本机 HTTP / Mixed 代理端口
      <input class="field sk mono" type="number" min="1" max="65535" step="1" placeholder="7890" data-proxy-port>
    </label>
    <div class="crew-proxy-tools" role="group" aria-label="选择使用本机 VPN 的应用">
      <label><input type="checkbox" data-proxy-bit="${all}"> 全部</label>
      ${apps.map(([bit, label]) => `<label><input type="checkbox" data-proxy-bit="${bit}"> ${label}</label>`).join('')}
    </div>
    <div class="crew-proxy-tools">
      <label><input type="checkbox" data-vpn-auto> 新终端自动加入代理</label>
    </div>
    <p class="muted small">Rackbook 保持连接即可，无需打开 App 内的终端。新开的 Bash、Zsh（含使用这些 Shell 的 VS Code 终端）和从中启动的后台任务共用 TCP、UDP 和 DNS 代理。已有终端需重开，已有任务需重新启动。</p>
    <div class="row">${btn('接通代理', { act: 'connect-proxy', cls: 'chip' })}</div>
    <div class="muted small" data-proxy-status role="status"></div>
    <details class="muted small"><summary>生效范围</summary>
      <p>当前 SSH 用户在任意终端重新运行应用即生效。Git 适用于 HTTP(S) 远程仓库。</p>
      <p>应用通过 Rackbook 的 SSH 隧道连接本机代理。关闭开关会恢复该工具此前的用户配置。</p>
      <p>自动加入只对当前 SSH 账户生效。代理断开时，可在恢复后重开终端，也可按提示手动直连。</p>
    </details>
  </section>`;

  const input = el.querySelector('[data-proxy-port]');
  const autoJoin = el.querySelector('[data-vpn-auto]');
  const message = el.querySelector('[data-proxy-status]');
  const reconnect = el.querySelector('[data-act="connect-proxy"]');
  const switches = [...el.querySelectorAll('[data-proxy-bit]')];
  let account = null, context = null, status = null, pending = false, error = '';
  let token = 0, destroyed = false;

  const port = () => input.value !== '' && input.validity.valid ? Number(input.value) : 0;
  const savedPort = () => status?.auto?.port || status?.localPort || 0;

  const render = () => {
    input.disabled = !account || pending;
    autoJoin.checked = !!status?.auto?.port;
    autoJoin.disabled = !status || pending;
    const mask = status?.tools || 0;
    for (const toggle of switches) {
      const bit = Number(toggle.dataset.proxyBit);
      toggle.checked = (mask & bit) === bit;
      toggle.indeterminate = bit === all && mask !== 0 && mask !== all;
      toggle.disabled = !status || pending;
    }
    const retry = !status && !!error;
    const changedPort = status && (port() !== savedPort() || (mask && port() !== status.localPort));
    const canApply = status && port() && (changedPort || (mask && !status.connected));
    reconnect.disabled = !account || pending || (!retry && !canApply);
    reconnect.textContent = retry ? '重新读取' : !mask && !autoJoin.checked ? '保存端口' :
      mask && !status.connected ? '接通代理' : '应用端口';
    const autoDetail = autoJoin.checked ? status.auto.connected ? ' 自动代理会话已接通。' :
      ` 自动代理等待接通。${status.auto.error || ''}` : '';
    const detail = pending ? '正在更新代理设置…' : error || (!account ? '接通服务器后可管理。' : !status ? '正在读取设置…'
      : (!mask ? autoJoin.checked ? '' : '代理已关闭。' : status.connected ? 'SSH 应用代理隧道已接通。'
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

  const save = async (command, options) => {
    if (!account || !status || pending) return;
    const request = ++token;
    pending = true; error = ''; render();
    try {
      const result = await invoke(command, { id, account, ...options });
      if (destroyed || request !== token) return;
      status = result;
      input.value = savedPort() || options.localPort || '';
    } catch (e) {
      if (destroyed || request !== token) return;
      error = e.message || String(e);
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
  const apply = (tools) => tools ? usePort(localPort => save('set_user_proxy', { localPort, tools })) :
    save('set_user_proxy', { localPort: port() || savedPort(), tools });

  const update = () => {
    const config = server(id), login = active(config);
    const next = liveOf(id).phase === 'online' && login ? JSON.stringify([config.host, config.port, login.id, login.user]) : null;
    if (next !== context) {
      context = next; ++token;
      account = next ? login.id : null;
      status = null; pending = false; error = ''; input.value = '';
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
    const bit = Number(event.target.dataset.proxyBit);
    if (bit && status) {
      const tools = event.target.checked ? status.tools | bit : status.tools & ~bit;
      apply(tools);
    }
  });
  input.addEventListener('input', () => { error = ''; render(); });
  delegate(el, { 'connect-proxy': () => {
    if (status) apply(status.tools);
    else { error = ''; render(); load(); }
  } });
  const timer = setInterval(() => {
    if (account && !pending && (status?.tools || status?.auto?.port)) load(true);
  }, 15_000);
  update();
  return { update, destroy() { destroyed = true; clearInterval(timer); } };
}
