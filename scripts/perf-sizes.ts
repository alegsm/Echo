import { lstatSync, readdirSync } from 'node:fs';
import { join } from 'node:path';

export type SizeMetric = {
  name: string;
  bytes: number;
};

const isFrontendAsset = (name: string) => name.endsWith('.js') || name.endsWith('.css');

export function formatMetric(metric: SizeMetric): string {
  return `${metric.name} bytes=${metric.bytes}`;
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

export function checkFrontend(dir: string): SizeMetric[] {
  const { bytes, count } = sumFiles(dir, isFrontendAsset);
  if (count === 0) {
    throw new Error(`No .js or .css files found under ${dir}.`);
  }
  return [{ name: 'frontendBytes', bytes }];
}

export function checkMacosApp(appDir: string): SizeMetric[] {
  const { bytes: bundleBytes } = sumFiles(appDir);
  const mainInfo = lstatSync(join(appDir, 'Contents', 'MacOS', 'echo'));
  if (!mainInfo.isFile()) {
    throw new Error(`Missing regular executable Contents/MacOS/echo under ${appDir}.`);
  }
  return [
    { name: 'macMainBytes', bytes: mainInfo.size },
    { name: 'macBundleBytes', bytes: bundleBytes }
  ];
}

function run(argv: readonly string[]): number {
  const [mode, target, ...extra] = argv;
  if (!target || extra.length > 0 || (mode !== '--frontend' && mode !== '--macos-app')) {
    console.error('Usage: bun scripts/perf-sizes.ts --frontend <build-dir> | --macos-app <path-to-Echo.app>');
    return 2;
  }

  const metrics = mode === '--frontend' ? checkFrontend(target) : checkMacosApp(target);
  for (const metric of metrics) console.log(formatMetric(metric));
  return 0;
}

if (import.meta.main) {
  try {
    process.exitCode = run(process.argv.slice(2));
  } catch (error) {
    console.error(error instanceof Error ? error.message : String(error));
    process.exitCode = 2;
  }
}
