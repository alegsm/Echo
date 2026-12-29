import type { HostedModelId } from '#lib/runtime/desktop/polish-client.ts';
import type { KeyProvider } from '#lib/core/settings.ts';

export const hostedProviders = {
  gpt: 'groq', haiku: 'anthropic', luna: 'openai'
} as const satisfies Record<HostedModelId, KeyProvider>;

/** What Settings says about each model's provider: what it may keep, and what a `check_limited` key check can mean. */
export const hostedNotices = {
  gpt: {
    storage: 'Groq says it does not keep this text by default, but may log it for up to 30 days to fix errors or investigate abuse.',
    limited: 'Groq refused the check. The account may have reached its rate limit.'
  },
  haiku: {
    storage: 'Anthropic says it deletes this text within 30 days, but may keep it for up to 2 years to enforce its usage policy.',
    limited: 'Anthropic refused the check. The account may have a billing problem, have reached the spending cap of its usage tier, or be sending too many requests.'
  },
  luna: {
    storage: 'Echo asks OpenAI not to store the request. OpenAI may still keep it in abuse-monitoring logs for up to 30 days.',
    limited: 'OpenAI refused the check. The account may be out of credit, over a spending limit, or sending too many requests.'
  }
} as const satisfies Record<HostedModelId, { storage: string; limited: string }>;

/** USD cents per million input and billable output tokens. */
type Rates = { input: number; output: number };
/** `asOf` is the day the provider's price page was read. */
type Choice = { name: string; detail: string; pricing?: Rates & { asOf: string } };

export const models = {
  off: { name: 'Off', detail: 'Skip correction' },
  onivo: { name: 'ONIVO v2', detail: '0.8B · Q4_K_M' },
  s1: { name: 'S1-mini by Superwhisper', detail: 'English only' },
  gpt: { name: 'GPT-OSS 20B', detail: 'Groq', pricing: { input: 17, output: 36, asOf: 'Dec 19, 2026' } },
  haiku: { name: 'Haiku 5.5', detail: 'Anthropic', pricing: { input: 10, output: 50, asOf: 'Dec 19, 2026' } },
  luna: { name: 'GPT-6 Luna', detail: 'OpenAI', pricing: { input: 10, output: 50, asOf: 'Dec 22, 2026' } }
} satisfies Record<string, Choice>;

export type ModelId = keyof typeof models;
export function hostedId(id: ModelId): HostedModelId | null {
  return id === 'onivo' || id === 's1' || id === 'off' ? null : id;
}

export const groups = [
  { label: '', ids: ['off'] },
  { label: 'Local', ids: ['onivo', 's1'] },
  { label: 'Hosted', ids: ['gpt', 'haiku', 'luna'] }
] as const satisfies { label: string; ids: ModelId[] }[];

export function choice(id: ModelId): Choice {
  return models[id];
}

export const sampleFields = [
  ['count', 'Dictations'], ['input', 'Input tokens'], ['output', 'Output tokens']
] as const;
type Sample = Record<typeof sampleFields[number][0], string>;

export function estimate(sample: Sample, rates: Rates) {
  const values = sampleFields.map(([field]) => /^\d+$/.test(sample[field]) ? Number(sample[field]) : NaN);
  const invalidFields = sampleFields.flatMap(([field], index) => Number.isSafeInteger(values[index]) ? [] : [field]);
  if (invalidFields.length) return { amount: null, invalidFields };
  const [count, input, output] = values.map(BigInt);
  // Keep even one token exact. One cent per million is 10^-8 dollars.
  const perPass = input * BigInt(rates.input) + output * BigInt(rates.output);
  const total = count * perPass;
  if (perPass > Number.MAX_SAFE_INTEGER || total > Number.MAX_SAFE_INTEGER) {
    return { amount: null, invalidFields: sampleFields.map(([field]) => field) };
  }
  const digits = String(total).padStart(9, '0');
  const amount = '$' + digits.slice(0, -8) + '.' + digits.slice(-8).replace(/0+$/, '').padEnd(2, '0');
  return { amount, invalidFields };
}
