import type { HostedModelId } from '#lib/runtime/desktop/polish-client.ts';
import type { PolishProvider } from '#lib/runtime/desktop/polish-credentials-client.ts';

export const providers = { groq: 'Groq', mistral: 'Mistral', anthropic: 'Anthropic' } as const;
export const speechKeys = { groq: 'groq-whisper-turbo', mistral: 'mistral-voxtral-3' } as const;
export const hostedProviders = {
  qwen: 'groq', gpt: 'groq', ministral: 'mistral', haiku: 'anthropic', sonnet: 'anthropic'
} as const satisfies Record<HostedModelId, PolishProvider>;

// USD cents per million input and billable output tokens, Dec 19, 2026.
type Pricing = { input: number; output: number };
type Choice = { name: string; detail: string; pricing?: Pricing };

export const models = {
  off: { name: 'Off', detail: 'Skip correction' },
  onivo: { name: 'ONIVO v2', detail: '0.8B · Q4_K_M' },
  s1: { name: 'S1-mini by Superwhisper', detail: 'English only' },
  qwen: { name: 'Qwen 3.8 27B', detail: 'Groq · Preview', pricing: { input: 80, output: 400 } },
  gpt: { name: 'GPT-OSS 20B', detail: 'Groq', pricing: { input: 17, output: 36 } },
  haiku: { name: 'Haiku 5.5', detail: 'Anthropic', pricing: { input: 10, output: 50 } },
  sonnet: { name: 'Sonnet 5.5', detail: 'Anthropic', pricing: { input: 200, output: 1000 } },
  ministral: { name: 'Ministral 3 3B', detail: 'Mistral', pricing: { input: 10, output: 10 } }
} satisfies Record<string, Choice>;

export type ModelId = keyof typeof models;
export function hostedId(id: ModelId): HostedModelId | null {
  return id === 'onivo' || id === 's1' || id === 'off' ? null : id;
}

export const groups = [
  { label: '', ids: ['off'] },
  { label: 'Local', ids: ['onivo', 's1'] },
  { label: 'Hosted', ids: ['qwen', 'gpt', 'haiku', 'sonnet', 'ministral'] }
] as const satisfies { label: string; ids: ModelId[] }[];

export function choice(id: ModelId): Choice {
  return models[id];
}

export const sampleFields = [
  ['count', 'Dictations'], ['input', 'Input tokens'], ['output', 'Output tokens']
] as const;
type Sample = Record<typeof sampleFields[number][0], string>;

export function estimate(sample: Sample, rates: Pricing) {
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
