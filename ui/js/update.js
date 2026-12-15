// Rackbook updating itself: the words for where that stands, and the one question asked before it restarts.
import { invoke } from './api.js';
import { S } from './state.js';
import { confirm } from './ui.js';

const working = () => S.update.phase === 'downloading' || S.update.phase === 'installing';

/** A newer version is on offer, on its way in, or did not make it in last time. */
export const updatePending = () => S.update.phase === 'available' || working() || (S.update.phase === 'failed' && !!S.update.version);

export const updateBusy = () => working() || S.update.phase === 'checking';

export function updateLabel() {
  const u = S.update;
  if (u.phase === 'downloading') return `正在下载 ${Math.round((u.progress || 0) * 100)}%`;
  if (u.phase === 'installing') return '正在安装…';
  return `更新到 v${u.version}`;
}

/** One line on where things stand, for the settings page. */
export function updateNote() {
  const u = S.update;
  switch (u.phase) {
    case 'checking': return '正在查看有没有新版本…';
    case 'latest': return '已经是最新版本。';
    case 'available': return `发现新版本 v${u.version}。`;
    case 'downloading': return `正在下载 v${u.version}…`;
    case 'installing': return `正在覆盖安装 v${u.version}，装好后自动重启。`;
    case 'failed': return `上次没有成功：${u.error}`;
    default: return '';
  }
}

export async function startUpdate() {
  if (!updatePending() || working()) return;
  const ok = await confirm(`更新到 v${S.update.version} 并重启？`,
    '会下载新版本、校验签名、覆盖安装当前这一份，然后自动重新启动。所有舰船的连接和打开的终端会断开，重启后自动重新接通。', '更新并重启', false);
  if (!ok) return;
  // the status line says how it went; a failure leaves this version as it was
  invoke('install_update').catch(() => {});
}
