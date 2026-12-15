#!/usr/bin/env node
// Writes latest.json: the file a running Rackbook reads to learn that a newer release exists, where its
// files are, and the signatures they must match. Only signed files are offered; with none, nothing is written.
//
//   node latest-json.mjs <folder holding the build's files> <tag> <owner/repo>
import { readdirSync, readFileSync, writeFileSync } from 'node:fs';
import { basename, join } from 'node:path';
import { pathToFileURL } from 'node:url';

/** How an installed copy names the file it wants: the system, the processor, and how it was installed. */
const KINDS = [
  [/\.app\.tar\.gz$/, 'darwin', 'app'],
  [/-setup\.exe$/, 'windows', 'nsis'],
  [/\.msi$/, 'windows', 'msi'],
  [/\.AppImage$/, 'linux', 'appimage'],
  [/\.deb$/, 'linux', 'deb'],
  [/\.rpm$/, 'linux', 'rpm'],
];
// An installed copy asks for "system-processor-installer" first and plain "system-processor" second. The plain
// name is only written where there is a single kind of installer, so that a copy installed one way is never
// handed the file meant for another (a .deb install offered an AppImage would download it only to refuse it).
const ONLY_KIND = { darwin: 'app' };

function processors(name, system) {
  if (/aarch64|arm64/i.test(name)) return ['aarch64'];
  if (/x86_64|amd64|x64/i.test(name)) return ['x86_64'];
  // the Mac build is one file for both kinds of Mac
  return system === 'darwin' ? ['aarch64', 'x86_64'] : ['x86_64'];
}

/** `signed` maps each signed file's name to the text of its .sig file. */
export function manifest(signed, tag, repo, date = new Date()) {
  const platforms = {};
  for (const name of Object.keys(signed).sort()) {
    const kind = KINDS.find(([pattern]) => pattern.test(name));
    if (!kind) continue;
    const [, system, installer] = kind;
    const entry = { signature: signed[name].trim(), url: `https://github.com/${repo}/releases/download/${tag}/${encodeURIComponent(name)}` };
    for (const processor of processors(name, system)) {
      platforms[`${system}-${processor}-${installer}`] = entry;
      if (ONLY_KIND[system] === installer) platforms[`${system}-${processor}`] = entry;
    }
  }
  return { version: tag.replace(/^v/, ''), pub_date: date.toISOString(), platforms };
}

function signatures(folder) {
  const signed = {};
  for (const entry of readdirSync(folder, { recursive: true, withFileTypes: true })) {
    if (entry.isFile() && entry.name.endsWith('.sig')) {
      signed[basename(entry.name, '.sig')] = readFileSync(join(entry.parentPath ?? entry.path, entry.name), 'utf8');
    }
  }
  return signed;
}

if (import.meta.url === pathToFileURL(process.argv[1] ?? '').href) {
  const [folder, tag, repo] = process.argv.slice(2);
  if (!folder || !tag || !repo) {
    console.error('usage: latest-json.mjs <folder> <tag> <owner/repo>');
    process.exit(2);
  }
  const release = manifest(signatures(folder), tag, repo);
  const offered = Object.keys(release.platforms);
  if (!offered.length) {
    console.log('No signed files in this build, so no latest.json: installed copies will not be offered this release.');
  } else {
    writeFileSync(join(folder, 'latest.json'), JSON.stringify(release, null, 2) + '\n');
    console.log(`latest.json for ${release.version}: ${offered.join(', ')}`);
  }
}
