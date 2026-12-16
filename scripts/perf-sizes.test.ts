import { expect, test } from 'bun:test';
import { mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { checkFrontend, checkMacosApp, formatMetric, readSizeLimit } from './perf-sizes';

function withTempDir(fn: (dir: string) => void) {
  const dir = mkdtempSync(join(tmpdir(), 'echo-sizes-'));
  try {
    fn(dir);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

function runCli(...args: string[]) {
  const result = Bun.spawnSync([process.execPath, join(import.meta.dir, 'perf-sizes.ts'), ...args]);
  return { code: result.exitCode, output: result.stdout.toString(), error: result.stderr.toString() };
}

test('frontend mode sums nested .js and .css files, ignores other types and symlinks, and enforces inclusive limits', () => {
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

    const outsideFile = join(outsideDir, 'linked.js');
    writeFileSync(outsideFile, 'x'.repeat(200));
    symlinkSync(outsideFile, join(buildDir, 'linked.js'));
    symlinkSync(outsideDir, join(buildDir, 'linked-dir'));

    expect(checkFrontend(buildDir, 50)).toEqual([{ name: 'frontendBytes', bytes: 35, limit: 50, ok: true }]);
    expect(checkFrontend(buildDir, 35)).toEqual([{ name: 'frontendBytes', bytes: 35, limit: 35, ok: true }]);
    expect(checkFrontend(buildDir, 34)).toEqual([{ name: 'frontendBytes', bytes: 35, limit: 34, ok: false }]);
    expect(formatMetric(checkFrontend(buildDir, 34)[0]!)).toBe('frontendBytes bytes=35 limit=34 over');
  });
});

test('macOS mode measures Contents/MacOS/echo and regular bundle files without following symlinks', () => {
  withTempDir((dir) => {
    const appDir = join(dir, 'Echo.app');
    const macosDir = join(appDir, 'Contents', 'MacOS');
    const resourcesDir = join(appDir, 'Contents', 'Resources');
    const outsideFile = join(dir, 'outside.bin');
    mkdirSync(macosDir, { recursive: true });
    mkdirSync(resourcesDir, { recursive: true });

    writeFileSync(join(macosDir, 'echo'), 'e'.repeat(100));
    writeFileSync(join(resourcesDir, 'icon.icns'), 'i'.repeat(40));
    writeFileSync(outsideFile, 'z'.repeat(500));
    symlinkSync(outsideFile, join(resourcesDir, 'linked.bin'));

    expect(checkMacosApp(appDir, { macMainBytes: 100, macBundleBytes: 140 })).toEqual([
      { name: 'macMainBytes', bytes: 100, limit: 100, ok: true },
      { name: 'macBundleBytes', bytes: 140, limit: 140, ok: true }
    ]);

    const mainOver = checkMacosApp(appDir, { macMainBytes: 99, macBundleBytes: 140 });
    expect(mainOver.map((m) => m.ok)).toEqual([false, true]);

    const bundleOver = checkMacosApp(appDir, { macMainBytes: 100, macBundleBytes: 139 });
    expect(bundleOver.map((m) => m.ok)).toEqual([true, false]);
  });
});

test('readSizeLimit ignores extra top-level sections and rejects missing or invalid numbers', () => {
  const raw = { sizes: { frontendBytes: 350000 }, timings: { startMs: 100 } };
  expect(readSizeLimit(raw, 'frontendBytes')).toBe(350000);
  expect(() => readSizeLimit(raw, 'macMainBytes')).toThrow();
  expect(() => readSizeLimit({ sizes: { frontendBytes: -1 } }, 'frontendBytes')).toThrow();
  expect(() => readSizeLimit({ sizes: { frontendBytes: '350000' } }, 'frontendBytes')).toThrow();
  expect(() => readSizeLimit({}, 'frontendBytes')).toThrow();
});

test('CLI checks a build directory against the real budgets file and exits 2 on invalid input', () => {
  withTempDir((dir) => {
    const okBuild = join(dir, 'ok-build');
    const emptyBuild = join(dir, 'empty-build');
    const overBuild = join(dir, 'over-build');
    mkdirSync(okBuild, { recursive: true });
    mkdirSync(emptyBuild, { recursive: true });
    mkdirSync(overBuild, { recursive: true });

    // The limit comes from the checked-in file, so editing a budget there never breaks this test.
    const budgets: unknown = JSON.parse(readFileSync(join(import.meta.dir, 'perf-budgets.json'), 'utf8'));
    const limit = readSizeLimit(budgets, 'frontendBytes');
    writeFileSync(join(okBuild, 'index.js'), 'a'.repeat(100));
    writeFileSync(join(emptyBuild, 'index.html'), '<html></html>');
    writeFileSync(join(overBuild, 'huge.js'), 'a'.repeat(limit + 1));
    symlinkSync(okBuild, join(dir, 'linked-build'));

    const pass = runCli('--frontend', okBuild);
    expect(pass.code).toBe(0);
    expect(pass.output.trim()).toBe(`frontendBytes bytes=100 limit=${limit} ok`);

    const fail = runCli('--frontend', overBuild);
    expect(fail.code).toBe(1);
    expect(fail.output.trim()).toBe(`frontendBytes bytes=${limit + 1} limit=${limit} over`);

    expect(runCli('--frontend', join(okBuild, 'index.js')).code).toBe(2);
    expect(runCli('--frontend', join(dir, 'linked-build')).code).toBe(2);

    expect(runCli('--frontend', join(dir, 'missing')).code).toBe(2);
    expect(runCli('--frontend', emptyBuild).code).toBe(2);
    expect(runCli('--macos-app', emptyBuild).code).toBe(2);
    expect(runCli().code).toBe(2);
    expect(runCli('--frontend', okBuild, '--extra').code).toBe(2);
  });
});
