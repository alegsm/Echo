import { localName, type HostedFallback } from '#lib/core/settings.ts';
import type { DashboardContext } from '../context';
import { languageName, type AppleController } from './apple-speech-controller';
import type { LocalModelController } from './local-model-controller';
import { selectionLocked, type ProviderOperation, type Readiness } from './provider-selection';

const install = 'Install a local model to use fallback.';
const notReady = 'Not ready. Check Local models.';
const saveFailed = 'Fallback couldn’t be saved. Check Local models and try again.';

/** One line of the select. `fallback` is what a save stores, and nothing stands for None. */
export type FallbackOption = { id: string; label: string; fallback?: HostedFallback; disabled?: boolean };
type FallbackView = {
  /** The saved choice, as the ID of its option. */
  selected: string;
  options: FallbackOption[];
  recommended: boolean;
  status: string;
  /** The status sends the user to Local models. */
  link: boolean;
};

// A select whose chosen option is gone reads as an empty string, so None needs an ID of its own.
const none: FallbackOption = { id: 'none', label: 'None' };
const optionId = (fallback?: HostedFallback) => !fallback ? none.id
  : fallback.model === 'apple-speech' ? `${fallback.model}:${fallback.locale}` : fallback.model;

/** Offers what this device can run now. A saved choice it cannot run stays, disabled, so it can be seen and cleared. */
export function fallbackView(saved: HostedFallback | undefined, models: LocalModelController[], apple: AppleController): FallbackView {
  const selected = optionId(saved);
  const locales = Object.keys(apple.view.status?.locales ?? {});
  if (saved?.model === 'apple-speech' && !locales.includes(saved.locale)) locales.push(saved.locale);
  const choices = [
    ...models.map(({ modelId, readiness }) => ({ fallback: { model: modelId }, label: localName(modelId), readiness: readiness() })),
    ...locales.map(locale => ({ fallback: { model: 'apple-speech' as const, locale },
      label: localName('apple-speech', languageName(locale)), readiness: apple.readiness(locale) }))
  ].map(choice => ({ ...choice, id: optionId(choice.fallback) }));
  const options = [none, ...choices.filter(({ id, readiness }) => readiness === 'ready' || id === selected)
    .map(({ id, label, fallback, readiness }) => ({ id, label, fallback, disabled: readiness !== 'ready' }))];

  const sources = [...models.map(model => model.readiness()), apple.readiness()];
  // Native reports a missing Apple Speech helper and some failures alike, as "unavailable", so without the Parakeet engine both mean unsupported.
  const noApple = apple.readiness() === 'unsupported' || (!apple.view.readFailed && apple.view.status?.availability === 'unavailable');
  const supported = !noApple || models.some(model => model.readiness() !== 'unsupported');
  const recommended = !saved && options.length > 1;
  const readiness = saved ? choices.find(({ id }) => id === selected)!.readiness
    : sources.find(source => source === 'checking') ?? sources.find(source => source === 'missing') ?? 'not_ready';
  const status = recommended ? '' : !supported ? 'Local fallback isn’t available on this device.'
    : readiness === 'ready' ? 'Ready on this Mac.'
    // A device can only be told apart from a build without one helper once every answer is in.
    : readiness === 'checking' || (readiness === 'unsupported' && sources.includes('checking')) ? 'Checking local models…'
    : readiness !== 'missing' ? notReady
    : saved ? 'Not installed. Choose another fallback or None.' : install;
  return { selected, options, recommended, status, link: status === install || status === notReady };
}

/** Saves one choice against the revision on screen and returns a message if it was not committed. */
export async function saveFallback(ctx: DashboardContext, operation: ProviderOperation, choice?: FallbackOption) {
  if (selectionLocked(ctx, operation)) return;
  if (!choice || choice.disabled) return saveFailed;
  const revision = ctx.settingsRevision?.();
  operation.busy = true;
  try {
    await ctx.updateSettings({ hostedFallback: choice.fallback }, revision === undefined ? undefined : { revision });
  } catch {
    // The store reloads before rejecting, so a commit whose reply was lost already shows.
    if (optionId(ctx.settings().hostedFallback) !== choice.id) return saveFailed;
  } finally {
    operation.busy = false;
  }
}

export type RecentFallbacks = { models: (string | undefined)[] };

/** An effect that keeps the failed Hosted model, if any, of each of the last three rows saved in History. */
export function watchRecentFallbacks(ctx: Pick<DashboardContext, 'runtime'>, recent: RecentFallbacks) {
  return () => {
    const runtime = ctx.runtime();
    if (!runtime) return;
    let newest = 0;
    async function read() {
      const request = ++newest;
      const rows = await runtime!.listHistory(3).catch(() => []);
      if (request === newest) recent.models = rows.map(row => row.fallbackFrom);
    }
    const unsubscribe = runtime.subscribe(event => { if (event.type === 'history_changed') void read(); });
    void read();
    return () => { newest++; unsubscribe(); };
  };
}

export function needsAttention({ models }: RecentFallbacks, providerId: string) {
  return models.length === 3 && models.every(model => model === providerId);
}
