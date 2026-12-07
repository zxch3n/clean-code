#!/usr/bin/env node
'use strict';

const { spawn } = require('child_process');
const fs = require('fs');

const PLATFORM_PACKAGES = {
  'darwin:arm64': { pkg: 'offcut-darwin-arm64', bin: 'bin/offcut' },
  'darwin:x64': { pkg: 'offcut-darwin-x64', bin: 'bin/offcut' },
  'linux:arm64': { pkg: 'offcut-linux-arm64-gnu', bin: 'bin/offcut' },
  'linux:x64': { pkg: 'offcut-linux-x64-gnu', bin: 'bin/offcut' },
  'win32:x64': { pkg: '@rem2018/offcut-win32-x64-msvc', bin: 'bin/offcut.exe' },
};

function resolveBinaryPath() {
  if (process.env.OFFCUT_BINARY) {
    return process.env.OFFCUT_BINARY;
  }

  const key = `${process.platform}:${process.arch}`;
  const entry = PLATFORM_PACKAGES[key];
  if (!entry) {
    console.error(`[offcut] Unsupported platform: ${process.platform} (${process.arch}).`);
    console.error('Build from source instead (Rust required):');
    console.error('  cargo install --git https://github.com/zxch3n/offcut');
    process.exit(1);
  }

  try {
    return require.resolve(`${entry.pkg}/${entry.bin}`);
  } catch {
    console.error(`[offcut] Platform binary package "${entry.pkg}" is not installed.`);
    console.error(
      'This usually happens if optional dependencies were skipped (e.g. --omit=optional or --no-optional).',
    );
    console.error('Try reinstalling without omitting optional dependencies:');
    console.error('  npx offcut');
    console.error('Or install via Homebrew / Cargo:');
    console.error('  brew install zxch3n/tap/offcut');
    console.error('  cargo install --git https://github.com/zxch3n/offcut');
    process.exit(1);
  }
}

function run() {
  const bin = resolveBinaryPath();
  if (!fs.existsSync(bin)) {
    console.error(`[offcut] Binary not found at: ${bin}`);
    process.exit(1);
  }

  const child = spawn(bin, process.argv.slice(2), {
    stdio: 'inherit',
  });
  child.on('error', (err) => {
    console.error(`[offcut] Failed to execute ${bin}: ${err.message}`);
    process.exit(1);
  });
  child.on('close', (code, signal) => {
    if (signal) {
      process.kill(process.pid, signal);
    } else {
      process.exit(code ?? 1);
    }
  });
}

run();
