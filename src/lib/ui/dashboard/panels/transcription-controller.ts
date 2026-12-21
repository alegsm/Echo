import type { DashboardContext } from '../context';

export type TranscriptionState = {
  promptDraft: string | undefined;
  savingPrompt: boolean;
  promptError: string | null;
};

export function createTranscriptionController(ctx: Pick<DashboardContext, 'settings' | 'updateSettings'>, state: TranscriptionState) {
  function currentPrompt() {
    return state.promptDraft ?? ctx.settings().customPrompt ?? '';
  }

  function validationError(error: unknown, field: string) {
    return (error instanceof Error ? error.message : error) === `invalid storage field: ${field}`;
  }

  function editPrompt(event: Event) {
    state.promptDraft = (event.currentTarget as HTMLTextAreaElement).value;
    state.promptError = null;
  }

  async function savePrompt() {
    const draft = currentPrompt();
    if (state.savingPrompt || draft === (ctx.settings().customPrompt ?? '')) return;
    state.promptError = null;
    state.savingPrompt = true;
    try {
      await ctx.updateSettings({ customPrompt: draft || undefined });
      if (state.promptDraft === draft) state.promptDraft = undefined;
    } catch (error) {
      state.promptError = validationError(error, 'customPrompt')
        ? 'Too long. Accented and non-Latin characters count extra.'
        : 'Custom prompt could not be saved. Try again.';
    } finally {
      state.savingPrompt = false;
    }
  }

  return { currentPrompt, editPrompt, savePrompt };
}
