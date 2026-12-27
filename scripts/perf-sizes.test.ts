import { expect, test } from 'bun:test';
import { mkdirSync, mkdtempSync, rmSync, symlinkSync, truncateSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { checkFrontend, checkMacosApp } from './perf-sizes';

function withTempDir(fn: (dir: string) => void) {
  const dir = mkdtempSync(join(tmpdir(), 'echo-sizes-'));
  try {
    fn(dir);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

function writeSized(path: string, bytes: number) {
  writeFileSync(path, '');
  truncateSync(path, bytes);
}

function writeApp(appDir: string, mainBytes: number, helperBytes: number) {
  const macosDir = join(appDir, 'Contents', 'MacOS');
  mkdirSync(macosDir, { recursive: true });
  writeSized(join(macosDir, 'echo'), mainBytes);
  writeSized(join(macosDir, 'echo-apple-speech'), helperBytes);
  writeSized(join(macosDir, 'echo-local-engine'), helperBytes);
}

function runCli(...args: string[]) {
  const result = Bun.spawnSync([process.execPath, join(import.meta.dir, 'perf-sizes.ts'), ...args]);
  return { code: result.exitCode, output: result.stdout.toString(), error: result.stderr.toString() };
}

test('frontend mode sums nested .js and .css files and ignores other types and symlinks', () => {
  withTempDir((dir) => {
    const buildDir = join(dir, 'build');
    const nestedDir = join(buildDir, '_app', 'immutable');
    const outsideDir = join(dir, 'outside');
    mkdirSync(nestedDir, { recursive: true });
    mkdirSync(outsideDir, { recursive: true });

    writeFileSync(join(buildDir, 'app.js'), 'a'.repeat(10));
    writeFileSync(join(nestedDir, 'chunk.css'), 'b'.repeat(25));
    writeFileSync(join(nestedDir, 'chunk.js.map'), 'm'.repeat(100));
    writeFileSync(join(buildDir, 'index.html'), 'h'.repeat(100));
    writeFileSync(join(buildDir, 'font.woff2'), 'f'.repeat(100));
    writeFileSync(join(buildDir, 'logo.png'), 'p'.repeat(100));
    writeFileSync(join(buildDir, 'upper.JS'), 'u'.repeat(100));

    const outsideFile = join(outsideDir, 'linked.js');
    writeFileSync(outsideFile, 'x'.repeat(200));
    symlinkSync(outsideFile, join(buildDir, 'linked.js'));
    symlinkSync(outsideDir, join(buildDir, 'linked-dir'));

    expect(checkFrontend(buildDir)).toEqual([{ name: 'frontendBytes', bytes: 35 }]);
  });
});

test('macOS mode measures Contents/MacOS/echo and regular bundle files without following symlinks', () => {
  withTempDir((dir) => {
    const appDir = join(dir, 'Echo.app');
    const resourcesDir = join(appDir, 'Contents', 'Resources');
    const outsideFile = join(dir, 'outside.bin');
    mkdirSync(resourcesDir, { recursive: true });

    writeApp(appDir, 100, 20);
    writeFileSync(join(resourcesDir, 'icon.icns'), 'i'.repeat(40));
    writeFileSync(outsideFile, 'z'.repeat(500));
    symlinkSync(outsideFile, join(resourcesDir, 'linked.bin'));

    expect(checkMacosApp(appDir)).toEqual([
      { name: 'macMainBytes', bytes: 100 },
      { name: 'macBundleBytes', bytes: 180 }
    ]);
  });
});

test('CLI prints exact byte counts and exits 0 for small and large artifacts', () => {
  withTempDir((dir) => {
    // The large sizes sit just above the removed caps: 500,000, 16,000,000 and 20,000,000 bytes.
    for (const { label, frontend, main, helper } of [
      { label: 'small', frontend: 100, main: 100, helper: 20 },
      { label: 'large', frontend: 500_001, main: 16_000_001, helper: 2_000_000 }
    ]) {
      const buildDir = join(dir, `${label}-build`);
      const appDir = join(dir, `${label}.app`);
      mkdirSync(buildDir);
      writeSized(join(buildDir, 'index.js'), frontend);
      writeApp(appDir, main, helper);

      expect(runCli('--frontend', buildDir)).toEqual({ code: 0, output: `frontendBytes bytes=${frontend}\n`, error: '' });
      expect(runCli('--macos-app', appDir)).toEqual({
        code: 0,
        output: `macMainBytes bytes=${main}\nmacBundleBytes bytes=${main + 2 * helper}\n`,
        error: ''
      });
    }
  });
});

test('CLI exits 2 with only an error message on invalid arguments, roots and executables', () => {
  withTempDir((dir) => {
    const okBuild = join(dir, 'ok-build');
    const emptyBuild = join(dir, 'empty-build');
    const okApp = join(dir, 'ok.app');
    const linkedMainApp = join(dir, 'linked-main.app');
    const directoryMainApp = join(dir, 'directory-main.app');
    mkdirSync(okBuild);
    mkdirSync(emptyBuild);
    mkdirSync(join(linkedMainApp, 'Contents', 'MacOS'), { recursive: true });
    mkdirSync(join(directoryMainApp, 'Contents', 'MacOS', 'echo'), { recursive: true });

    writeFileSync(join(okBuild, 'index.js'), 'a'.repeat(100));
    writeFileSync(join(emptyBuild, 'index.html'), '<html></html>');
    writeApp(okApp, 100, 20);
    symlinkSync(okBuild, join(dir, 'linked-build'));
    symlinkSync(okApp, join(dir, 'linked.app'));
    symlinkSync(join(okApp, 'Contents', 'MacOS', 'echo'), join(linkedMainApp, 'Contents', 'MacOS', 'echo'));

    for (const args of [
      [],
      ['--frontend'],
      ['--unknown', okBuild],
      ['--frontend', okBuild, '--extra'],
      ['--frontend', join(okBuild, 'index.js')],
      ['--frontend', join(dir, 'linked-build')],
      ['--frontend', join(dir, 'missing')],
      ['--frontend', emptyBuild],
      ['--macos-app', emptyBuild],
      ['--macos-app', join(dir, 'linked.app')],
      ['--macos-app', linkedMainApp],
      ['--macos-app', directoryMainApp]
    ]) {
      const { code, output, error } = runCli(...args);
      expect({ args, code, output, hasError: error.trim() !== '' }).toEqual({ args, code: 2, output: '', hasError: true });
    }
  });
});
