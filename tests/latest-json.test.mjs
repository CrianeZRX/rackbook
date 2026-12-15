import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { manifest } from '../.github/scripts/latest-json.mjs';

const script = new URL('../.github/scripts/latest-json.mjs', import.meta.url).pathname;

test('every way of installing gets the file that can update it', () => {
  const release = manifest({
    'Rackbook.app.tar.gz': 'MAC\n', 'Rackbook_2.4.0_x64-setup.exe': 'NSIS', 'Rackbook_2.4.0_x64_zh-CN.msi': 'MSI',
    'Rackbook_2.4.0_amd64.AppImage': 'APPIMAGE', 'Rackbook_2.4.0_amd64.deb': 'DEB', 'notes.txt': 'ignored',
  }, 'v2.4.0', 'someone/rackbook', new Date('2027-01-02T03:04:05Z'));
  assert.equal(release.version, '2.4.0');
  assert.equal(release.pub_date, '2027-01-02T03:04:05.000Z');
  const at = (key) => [release.platforms[key]?.signature, release.platforms[key]?.url.split('/').pop()];
  // one Mac file serves both kinds of Mac
  for (const key of ['darwin-aarch64', 'darwin-x86_64', 'darwin-aarch64-app', 'darwin-x86_64-app']) assert.deepEqual(at(key), ['MAC', 'Rackbook.app.tar.gz']);
  assert.deepEqual(at('windows-x86_64-nsis'), ['NSIS', 'Rackbook_2.4.0_x64-setup.exe']);
  assert.deepEqual(at('windows-x86_64-msi'), ['MSI', 'Rackbook_2.4.0_x64_zh-CN.msi']);
  assert.deepEqual(at('linux-x86_64-appimage'), ['APPIMAGE', 'Rackbook_2.4.0_amd64.AppImage']);
  assert.deepEqual(at('linux-x86_64-deb'), ['DEB', 'Rackbook_2.4.0_amd64.deb']);
  // a copy installed one way is never pointed at the file for another
  assert.equal(release.platforms['windows-x86_64'], undefined);
  assert.equal(release.platforms['linux-x86_64'], undefined);
  assert.equal(Object.keys(release.platforms).length, 8);
  assert.equal(release.platforms['windows-x86_64-nsis'].url, 'https://github.com/someone/rackbook/releases/download/v2.4.0/Rackbook_2.4.0_x64-setup.exe');
});

test('signatures are found wherever the build left them, and an unsigned build offers nothing', () => {
  const dir = mkdtempSync(join(tmpdir(), 'rackbook-latest-'));
  try {
    execFileSync(process.execPath, [script, dir, 'v2.4.0', 'someone/rackbook']);
    assert.equal(existsSync(join(dir, 'latest.json')), false);
    mkdirSync(join(dir, 'Rackbook-macos-universal', 'bundle', 'macos'), { recursive: true });
    writeFileSync(join(dir, 'Rackbook-macos-universal', 'bundle', 'macos', 'Rackbook.app.tar.gz.sig'), 'SIGNED\n');
    writeFileSync(join(dir, 'Rackbook-macos-universal', 'bundle', 'macos', 'Rackbook.app.tar.gz'), 'x');
    execFileSync(process.execPath, [script, dir, 'v2.4.0', 'someone/rackbook']);
    const release = JSON.parse(readFileSync(join(dir, 'latest.json'), 'utf8'));
    assert.equal(release.platforms['darwin-aarch64'].signature, 'SIGNED');
    assert.deepEqual(Object.keys(release.platforms).sort(), ['darwin-aarch64', 'darwin-aarch64-app', 'darwin-x86_64', 'darwin-x86_64-app']);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
