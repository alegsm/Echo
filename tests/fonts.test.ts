import { expect, test } from 'bun:test';
import { createHash } from 'node:crypto';
import { readdirSync } from 'node:fs';

const root = new URL('../', import.meta.url);
const file = (path: string) => Bun.file(new URL(path, root));
const WOFF2_SIGNATURE = [0x77, 0x4f, 0x46, 0x32]; // 'wOF2'

const fonts = [
  {
    family: 'Inter',
    shippedFile: 'Inter-Variable.woff2',
    shippedHash: '23bcaa58fa90cdc9f4a7e24a31fec6a8afaf4d6aa11cade65e8c76773d73fb43',
    sourceFile: 'Inter-Variable.ttf',
    sourceCommit: '0b58fb370093f9a9f4ff785d94405710b79de67c',
    sourceHash: '29160a80ff49ddcab2c97711247e08b1fab27a484a329ce8b813d820dc559031',
    licenseFile: 'Inter-OFL.txt',
    style: 'normal',
    weight: '100 900',
    display: 'swap',
  },
  {
    family: 'JetBrains Mono',
    shippedFile: 'JetBrainsMono-Variable.woff2',
    shippedHash: '11038e282dd7cb983dfc4e565017f37a91041c073c8929771fb6e64d27814396',
    sourceFile: 'JetBrainsMono-Variable.ttf',
    sourceCommit: '6e4b84c976cadb3c49a40fd9a1c203e4f7fcf2da',
    sourceHash: '48715a42ec242c21e9f02692891e147d022299a52e48d5e413e1a942193ffeda',
    licenseFile: 'JetBrainsMono-OFL.txt',
    style: 'normal',
    weight: '100 800',
    display: 'swap',
  },
] as const;

function parseSourceRows(markdown: string): Record<string, string>[] {
  const tableLines = markdown
    .split('\n')
    .map(line => line.trim())
    .filter(line => line.startsWith('|') && line.endsWith('|'));
  if (tableLines.length < 3) return [];
  const splitRow = (line: string) => line.slice(1, -1).split('|').map(cell => cell.trim());
  const headers = splitRow(tableLines[0]!);
  return tableLines.slice(2).map(line => {
    const cells = splitRow(line);
    return Object.fromEntries(headers.map((header, index) => [header, cells[index] ?? '']));
  });
}

function parseFontFaces(css: string) {
  const stripped = css.replace(/\/\*[\s\S]*?\*\//g, '');
  const blockPattern = /@font-face\s*\{([^}]*)\}/gi;
  const blocks = [...stripped.matchAll(blockPattern)];
  const remainder = stripped.replace(blockPattern, '').trim();
  expect(remainder).toBe('');

  return blocks.map(match => {
    const body = match[1] ?? '';
    const declarations = body
      .split(';')
      .map(entry => entry.trim())
      .filter(Boolean)
      .map(entry => {
        const colon = entry.indexOf(':');
        expect(colon).toBeGreaterThan(0);
        return [entry.slice(0, colon).trim().toLowerCase(), entry.slice(colon + 1).trim()] as const;
      });
    const map = new Map<string, string>();
    for (const [prop, value] of declarations) {
      expect(map.has(prop)).toBe(false);
      map.set(prop, value);
    }
    return map;
  });
}

// Keep: the shipped font inventory, provenance and licenses are a bundle contract.
test('only the approved font files ship, with matching source hashes and licenses', async () => {
  expect(readdirSync(new URL('static/fonts/', root)).filter(name => /\.(ttf|otf|woff2?)$/i.test(name)).sort())
    .toEqual(fonts.map(font => font.shippedFile).sort());
  expect(readdirSync(new URL('static/fonts/licenses/', root)).sort())
    .toEqual(fonts.map(font => font.licenseFile).sort());

  const sources = await file('static/fonts/SOURCES.md').text();
  const rows = parseSourceRows(sources);
  expect(rows).toHaveLength(fonts.length);

  for (const font of fonts) {
    const row = rows.find(entry => entry['Shipped file'] === `\`${font.shippedFile}\``);
    expect(row).toBeDefined();
    expect(row!['Shipped SHA-256']).toBe(`\`${font.shippedHash}\``);
    expect(row!['Source file']).toBe(`\`${font.sourceFile}\``);
    expect(row!['Source commit']).toContain(`https://github.com/google/fonts/commit/${font.sourceCommit}`);
    expect(row!['Source SHA-256']).toBe(`\`${font.sourceHash}\``);

    const bytes = await file(`static/fonts/${font.shippedFile}`).bytes();
    expect(Array.from(bytes.subarray(0, 4))).toEqual(WOFF2_SIGNATURE);
    expect(createHash('sha256').update(bytes).digest('hex')).toBe(font.shippedHash);

    const license = await file(`static/fonts/licenses/${font.licenseFile}`).text();
    expect(license).toContain('SIL OPEN FONT LICENSE Version 1.1');
    expect(license).toContain(`The ${font.family} Project Authors`);
  }
});

// Keep: Echo never fetches a font from the network.
test('font faces load only bundled files', async () => {
  const css = await file('src/lib/styles/fonts.css').text();
  expect(css).not.toMatch(/https?:|@import|local\s*\(/i);

  const faces = parseFontFaces(css);
  expect(faces).toHaveLength(fonts.length);
  expect(css.match(/url\s*\(/gi) ?? []).toHaveLength(fonts.length);

  const actual = faces
    .map(declarations => {
      expect([...declarations.keys()].sort()).toEqual([
        'font-display',
        'font-family',
        'font-style',
        'font-weight',
        'src',
      ]);
      const familyMatch = declarations.get('font-family')!.match(/^(['"])(.+)\1$/);
      expect(familyMatch).not.toBeNull();
      const srcMatch = declarations.get('src')!.match(/^url\((['"])(\/fonts\/[^'"()\s]+)\1\)\s+format\((['"])([^'"()\s]+)\3\)$/);
      expect(srcMatch).not.toBeNull();
      return {
        family: familyMatch![2]!,
        url: srcMatch![2]!,
        format: srcMatch![4]!,
        style: declarations.get('font-style')!,
        weight: declarations.get('font-weight')!,
        display: declarations.get('font-display')!,
      };
    })
    .sort((a, b) => a.family.localeCompare(b.family));

  expect(actual).toEqual(
    fonts
      .map(font => ({
        family: font.family,
        url: `/fonts/${font.shippedFile}`,
        format: 'woff2',
        style: font.style,
        weight: font.weight,
        display: font.display,
      }))
      .sort((a, b) => a.family.localeCompare(b.family)),
  );
});
