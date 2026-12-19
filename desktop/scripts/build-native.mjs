// Compiles the Rust Bit-Perfect N-API audio engine into desktop/out/ on Windows only:
//   native/bitperfect (Symphonia + WASAPI Exclusive) -> out/wasapi_exclusive.node
// macOS and Linux builds skip it; the app there keeps its shared Chromium output.

import { execFileSync } from 'node:child_process';
import { copyFileSync, existsSync, mkdirSync, readdirSync, statSync } from 'node:fs';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = fileURLToPath(new URL('..', import.meta.url));
const outDir = join(root, 'out');
const crateDir = join(root, 'native', 'bitperfect');

function newestSourceMtime(dir) {
  let latest = 0;
  for (const name of ['Cargo.toml', 'build.rs']) {
    const file = join(dir, name);
    if (existsSync(file)) latest = Math.max(latest, statSync(file).mtimeMs);
  }
  const srcDir = join(dir, 'src');
  if (existsSync(srcDir)) {
    for (const entry of readdirSync(srcDir, { withFileTypes: true })) {
      if (entry.isFile() && entry.name.endsWith('.rs')) {
        latest = Math.max(latest, statSync(join(srcDir, entry.name)).mtimeMs);
      }
    }
  }
  return latest;
}

function hasCargo() {
  try {
    execFileSync('cargo', ['--version'], { stdio: 'ignore' });
    return true;
  } catch {
    return false;
  }
}

function buildWindows(force) {
  const manifestPath = join(crateDir, 'Cargo.toml');
  const outPath = join(outDir, 'wasapi_exclusive.node');
  if (!existsSync(manifestPath)) return false;

  const latestSrc = newestSourceMtime(crateDir);
  if (!force && existsSync(outPath) && statSync(outPath).mtimeMs >= latestSrc) {
    return true;
  }

  if (!hasCargo()) {
    console.warn('BitChord: Rust toolchain (cargo) not found on PATH; skipping native WASAPI exclusive build.');
    return false;
  }

  mkdirSync(outDir, { recursive: true });
  execFileSync('cargo', ['build', '--release', '--manifest-path', manifestPath], {
    cwd: crateDir,
    stdio: 'inherit',
  });

  const builtDll = join(crateDir, 'target', 'release', 'wasapi_exclusive.dll');
  if (!existsSync(builtDll)) {
    throw new Error(`Expected Rust artifact not found at ${builtDll}`);
  }

  copyFileSync(builtDll, outPath);
  console.log('native/bitperfect -> out/wasapi_exclusive.node');
  return true;
}

export function buildNativeAudio({ force = false } = {}) {
  return process.platform === 'win32' ? buildWindows(force) : false;
}

export const buildNativeWasapi = buildNativeAudio;

if (process.argv[1] && fileURLToPath(import.meta.url).toLowerCase() === process.argv[1].toLowerCase()) {
  const ok = buildNativeAudio({ force: process.argv.includes('--force') });
  if (!ok && process.platform === 'win32') process.exitCode = 1;
}
