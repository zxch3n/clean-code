#!/usr/bin/env node
'use strict';

const fs = require('fs');
const path = require('path');

const TARGETS = [
  {
    pkg: 'offcut-darwin-arm64',
    rustTarget: 'aarch64-apple-darwin',
    os: ['darwin'],
    cpu: ['arm64'],
    ext: '',
  },
  {
    pkg: 'offcut-darwin-x64',
    rustTarget: 'x86_64-apple-darwin',
    os: ['darwin'],
    cpu: ['x64'],
    ext: '',
  },
  {
    pkg: 'offcut-linux-arm64-gnu',
    rustTarget: 'aarch64-unknown-linux-gnu',
    os: ['linux'],
    cpu: ['arm64'],
    libc: ['glibc'],
    ext: '',
  },
  {
    pkg: 'offcut-linux-x64-gnu',
    rustTarget: 'x86_64-unknown-linux-gnu',
    os: ['linux'],
    cpu: ['x64'],
    libc: ['glibc'],
    ext: '',
  },
  {
    pkg: '@rem2018/offcut-win32-x64-msvc',
    rustTarget: 'x86_64-pc-windows-msvc',
    os: ['win32'],
    cpu: ['x64'],
    ext: '.exe',
  },
];

function parseArgs(argv) {
  const args = {};
  for (let i = 0; i < argv.length; i++) {
    const k = argv[i];
    if (k.startsWith('--')) {
      const name = k.slice(2);
      const next = argv[i + 1];
      if (!next || next.startsWith('--')) {
        args[name] = true;
      } else {
        args[name] = next;
        i++;
      }
    }
  }
  return args;
}

function main() {
  const args = parseArgs(process.argv.slice(2));
  const version = args.version;
  const binariesDir = args['binaries-dir'];
  const outDir = args['out-dir'];

  if (!version || !binariesDir || !outDir) {
    console.error(
      'Usage: node pack-platform-packages.mjs --version <X.Y.Z> --binaries-dir <dir> --out-dir <dir>',
    );
    process.exit(1);
  }

  fs.mkdirSync(outDir, { recursive: true });

  for (const t of TARGETS) {
    const srcName = `offcut-v${version}-${t.rustTarget}${t.ext}`;
    const srcPath = path.join(binariesDir, srcName);
    if (!fs.existsSync(srcPath)) {
      console.error(`Missing binary asset: ${srcPath}`);
      process.exit(1);
    }

    const pkgDir = path.join(outDir, t.rustTarget);
    const binDir = path.join(pkgDir, 'bin');
    fs.mkdirSync(binDir, { recursive: true });

    const destBin = path.join(binDir, `offcut${t.ext}`);
    fs.copyFileSync(srcPath, destBin);
    if (!t.ext) {
      fs.chmodSync(destBin, 0o755);
    }

    const pkgJson = {
      name: t.pkg,
      version,
      description: `Prebuilt ${t.rustTarget} binary for offcut.`,
      license: 'UNLICENSED',
      os: t.os,
      cpu: t.cpu,
      ...(t.libc ? { libc: t.libc } : {}),
      files: ['bin/'],
      repository: {
        type: 'git',
        url: 'git+https://github.com/zxch3n/offcut.git',
      },
      homepage: 'https://github.com/zxch3n/offcut#readme',
      bugs: {
        url: 'https://github.com/zxch3n/offcut/issues',
      },
      publishConfig: {
        access: 'public',
      },
    };

    fs.writeFileSync(
      path.join(pkgDir, 'package.json'),
      `${JSON.stringify(pkgJson, null, 2)}\n`,
      'utf8',
    );
    fs.writeFileSync(
      path.join(pkgDir, 'README.md'),
      `# ${t.pkg}\n\nPrebuilt \`${t.rustTarget}\` binary for [offcut](https://github.com/zxch3n/offcut).\n\nInstall via the main package:\n\n\`\`\`bash\nnpx offcut\n\`\`\`\n`,
      'utf8',
    );
    console.log(`Prepared ${t.pkg}@${version} from ${srcName}`);
  }
}

main();
