import { lstatSync, readdirSync, readFileSync } from 'node:fs';
import { join } from 'node:path';

export type SizeMetric = {
  name: string;
  bytes: number;
  limit: number;
  ok: boolean;
};

export type MacosLimits = {
  macMainBytes: number;
  macBundleBytes: number;
};

const isFrontendAsset = (name: string) => name.endsWith('.js') || name.endsWith('.css');

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

export function readSizeLimit(raw: unknown, key: string): number {
  if (!isRecord(raw) || !isRecord(raw.sizes)) {
    throw new Error('Budgets file must contain a sizes object.');
  }
  const value = raw.sizes[key];
  if (typeof value !== 'number' || !Number.isSafeInteger(value) || value < 0) {
    throw new Error(`Budgets file lacks a valid non-negative integer for sizes.${key}.`);
  }
  return value;
}

export function compareSize(name: string, bytes: number, limit: number): SizeMetric {
  return { name, bytes, limit, ok: bytes <= limit };
}

export function formatMetric(metric: SizeMetric): string {
  return `${metric.name} bytes=${metric.bytes} limit=${metric.limit} ${metric.ok ? 'ok' : 'over'}`;
}

function sumFiles(dir: string, match?: (name: string) => boolean): { bytes: number; count: number } {
  // lstat: a root that is a symbolic link is refused, like every link below it is skipped.
  if (!lstatSync(dir).isDirectory()) {
    throw new Error(`Not a directory: ${dir}`);
  }
  let bytes = 0;
  let count = 0;
  const stack = [dir];
  for (let current = stack.pop(); current !== undefined; current = stack.pop()) {
    for (const name of readdirSync(current)) {
      const entryPath = join(current, name);
      const info = lstatSync(entryPath);
      if (info.isSymbolicLink()) continue;
      if (info.isDirectory()) {
        stack.push(entryPath);
      } else if (info.isFile() && (!match || match(name))) {
        bytes += info.size;
        count += 1;
      }
    }
  }
  return { bytes, count };
}

export function checkFrontend(dir: string, limit: number): SizeMetric[] {
  const { bytes, count } = sumFiles(dir, isFrontendAsset);
  if (count === 0) {
    throw new Error(`No .js or .css files found under ${dir}.`);
  }
  return [compareSize('frontendBytes', bytes, limit)];
}

export function checkMacosApp(appDir: string, limits: MacosLimits): SizeMetric[] {
  const { bytes: bundleBytes } = sumFiles(appDir);
  const mainInfo = lstatSync(join(appDir, 'Contents', 'MacOS', 'echo'));
  if (!mainInfo.isFile()) {
    throw new Error(`Missing regular executable Contents/MacOS/echo under ${appDir}.`);
  }
  return [
    compareSize('macMainBytes', mainInfo.size, limits.macMainBytes),
    compareSize('macBundleBytes', bundleBytes, limits.macBundleBytes)
  ];
}

function run(argv: readonly string[]): number {
  const [mode, target, ...extra] = argv;
  if (!target || extra.length > 0 || (mode !== '--frontend' && mode !== '--macos-app')) {
    console.error('Usage: bun scripts/perf-sizes.ts --frontend <build-dir> | --macos-app <path-to-Echo.app>');
    return 2;
  }

  const budgets: unknown = JSON.parse(readFileSync(join(import.meta.dir, 'perf-budgets.json'), 'utf8'));
  const metrics =
    mode === '--frontend'
      ? checkFrontend(target, readSizeLimit(budgets, 'frontendBytes'))
      : checkMacosApp(target, {
          macMainBytes: readSizeLimit(budgets, 'macMainBytes'),
          macBundleBytes: readSizeLimit(budgets, 'macBundleBytes')
        });

  for (const metric of metrics) console.log(formatMetric(metric));
  return metrics.every((metric) => metric.ok) ? 0 : 1;
}

if (import.meta.main) {
  try {
    process.exitCode = run(process.argv.slice(2));
  } catch (error) {
    console.error(error instanceof Error ? error.message : String(error));
    process.exitCode = 2;
  }
}
