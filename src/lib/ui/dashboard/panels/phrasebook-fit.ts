import { liveModel, selectedProvider } from '#lib/core/settings.ts';
import type { PhrasebookFit } from '#lib/core/types.ts';
import type { DashboardContext } from '../context';
import { modelLabel } from './provider-selection';

export type PhrasebookFitState = { fit?: PhrasebookFit };

/**
 * An effect that reads the fit on mount and after each committed settings revision. The last
 * answer stays while a read is pending, and only the newest read may replace or clear it.
 */
export function watchPhrasebookFit(ctx: Pick<DashboardContext, 'runtime' | 'settingsRevision'>, state: PhrasebookFitState) {
  let newest = 0;
  async function read() {
    const request = ++newest;
    let fit: PhrasebookFit | undefined;
    try { fit = await ctx.runtime()?.getPhrasebookFit(); }
    catch { /* A count that cannot be read is not shown. */ }
    if (request === newest) state.fit = fit;
  }
  return () => {
    ctx.settingsRevision?.();
    void read();
    return () => { newest++; };
  };
}

/** The line under Custom prompt, empty when the selected model takes the whole prompt. */
export function promptLine(fit?: PhrasebookFit) {
  const provider = fit?.promptCut && fit.providerId && selectedProvider({ providerId: fit.providerId });
  return provider ? `${provider.label} uses only the start of your custom prompt.` : '';
}

/** The Phrasebook line: what the selected model does with the saved terms, then the prompt. */
export function phrasebookLine(fit?: PhrasebookFit) {
  if (!fit) return '';
  return [termsLine(fit), promptLine(fit)].filter(Boolean).join(' ');
}

function termsLine({ providerId, saved, sent, live }: PhrasebookFit) {
  if (providerId === null) return 'Local models don’t use terms. Replacements still apply.';
  const provider = selectedProvider({ providerId });
  if (!saved || !provider) return '';
  // Native counted for the mode it would record with, so its answer names the model.
  const model = modelLabel((live && liveModel(providerId)) || provider);
  if (sent < saved) {
    return `${model} uses ${sent} of ${saved} ${saved === 1 ? 'term' : 'terms'}. Echo leaves out terms the model can’t take and, if space runs out, keeps the newest.`;
  }
  return saved === 1 ? `${model} uses your 1 term.` : `${model} uses all ${saved} terms.`;
}
