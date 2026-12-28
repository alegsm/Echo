import {
  MalformedStatus, type PolishClient, type PolishEnvelope, type PolishPreferences, type PromptPreview, type Strength
} from '#lib/runtime/desktop/polish-client.ts';
import type { DashboardContext } from '../context';
import type { PolishState } from './polish-controller';

export const strengths = { low: 'Low', medium: 'Medium', custom: 'Custom' };
export const languages = {
  automatic: 'Automatic', english: 'English', spanish: 'Spanish', bilingual: 'English and Spanish', unsupported: 'Unsupported'
};

type Editor = {
  saved: PolishPreferences | null;
  generation: string | null;
  strength: Strength | null;
  custom: string;
  presets: Pick<PromptPreview, 'low' | 'medium' | 'customCapacity'> | null;
  preview: PromptPreview | null;
  previewPending: boolean;
  previewFailed: boolean;
  settings: 'pending' | 'ready' | 'failed';
  reading: boolean;
  failed: boolean;
  saving: boolean;
  message: string | null;
  confirmation: string | null;
  version: number;
};

export function initialEditor(): Editor {
  return {
    saved: null, generation: null, strength: null, custom: '', presets: null, preview: null,
    previewPending: false, previewFailed: false, settings: 'pending',
    reading: false, failed: false, saving: false, message: null, confirmation: null, version: 0
  };
}

export function createCorrectionController(ctx: DashboardContext, page: PolishState, client: PolishClient,
  visible: () => boolean, locked: () => boolean, accept: (next: PolishEnvelope) => void,
  distrust: (status: MalformedStatus) => boolean, refreshStatus: () => Promise<void>, hostedBusy: () => boolean) {
  const view = page.editor;
  let readId = 0;
  let disposed = false;
  const current = () => !disposed && visible();
  const dirty = () => !!view.saved && (view.strength !== view.saved.strength
    || (view.strength === 'custom' && view.custom !== (view.saved.custom ?? '')));
  const ready = () => !!view.saved && !!view.generation && view.generation === page.status?.generation
    && page.localError !== 'unreachable' && !view.saving && !view.reading && !view.failed;
  const proof = () => [view.version, page.status?.generation, page.status?.hosted?.grantId,
    view.saved?.revision, page.inspected, ctx.settingsRevision?.()].join('/');
  const remaining = () => view.presets
    ? view.presets.customCapacity - new TextEncoder().encode(JSON.stringify(view.custom)).length + 2 : null;

  function validation() {
    if (view.strength !== 'custom') return null;
    if (!view.custom.trim()) return 'Enter instructions or start from a preset.';
    if (/\p{Cc}/u.test(view.custom.replace(/[\r\n\t]/g, ''))) return 'Remove control characters.';
    if ((remaining() ?? 0) < 0) return 'Shorten your instructions to fit.';
    return null;
  }

  function invalidate() {
    view.version++;
    view.confirmation = null;
    view.preview = null;
    view.previewPending = view.previewFailed = false;
  }

  async function preview() {
    invalidate();
    if (!current() || !ready() || !view.strength || view.settings !== 'ready') return;
    const model = page.inspected;
    const invalid = validation();
    // Off has no prompt. Custom still needs the shared preset bodies and byte limit.
    if (model === 'off' && view.strength !== 'custom') return;
    if (invalid && view.presets) return;
    const request = proof();
    view.previewPending = true;
    try {
      const result = await client.preview(model === 'off' ? page.status?.hosted?.modelId ?? 'onivo' : model,
        invalid ? 'low' : view.strength, view.custom, ctx.settings());
      if (!current() || proof() !== request) return;
      const { low, medium, customCapacity } = result;
      view.presets = { low, medium, customCapacity };
      if (!validation()) view.preview = result;
    } catch {
      if (current() && proof() === request) view.previewFailed = true;
    } finally {
      if (current() && proof() === request) view.previewPending = false;
    }
  }

  function restore(saved: PolishPreferences) {
    view.strength = saved.strength;
    view.custom = saved.custom ?? '';
    view.message = null;
  }

  async function read() {
    if (!current() || !page.status || view.saving || page.localError === 'unreachable') return;
    const id = ++readId;
    const generation = page.status.generation;
    invalidate();
    view.generation = null;
    view.reading = true;
    view.failed = false;
    try {
      const saved = await client.preferences();
      if (!current() || id !== readId) return;
      // A missed status event must never pair newer instructions with an older grant.
      const after = await client.read();
      accept(after);
      if (!current() || id !== readId) return;
      if (after.generation !== generation || page.status.generation !== generation) {
        view.failed = true;
        return;
      }
      if (!dirty()) restore(saved);
      else if (view.saved?.revision !== saved.revision) {
        view.message = 'Saved instructions changed. Review your draft before saving or cancel to load the saved version.';
      }
      view.saved = saved;
      view.generation = generation;
    } catch (error) {
      const malformed = error instanceof MalformedStatus;
      if (malformed) distrust(error);
      if (!current() || id !== readId) return;
      view.failed = true;
      if (malformed) page.localError = 'unreachable';
    } finally {
      if (current() && id === readId) {
        view.reading = false;
        if (!view.failed) void preview();
      }
    }
  }

  function edit(strength: Strength, custom = view.custom) {
    if (!current() || view.saving || !view.saved) return;
    view.strength = strength;
    view.custom = custom;
    view.message = null;
    void preview();
  }

  const canSave = () => ready() && dirty() && !locked() && !validation() && !page.reading
    && !page.localPending && !hostedBusy() && !page.hosted.stopping
    && !page.status?.operationId && view.settings === 'ready'
    && (!!view.preview || (page.inspected === 'off' && view.strength !== 'custom'));
  const canActivate = () => ready() && !dirty() && !!view.preview && !view.confirmation;

  async function save(token?: string, confirm = false) {
    const status = page.status;
    if (!status || !view.saved || !view.strength || !canSave() || token !== proof()) return;
    const grant = view.strength === 'custom' && status.hosted?.active ? status.hosted : null;
    if (confirm && (!grant || view.confirmation !== token)) return;
    if (grant && !confirm) {
      view.confirmation = token;
      return;
    }
    const args = {
      expectedRevision: view.saved.revision, generation: status.generation, strength: view.strength,
      custom: view.strength === 'custom' ? view.custom : null, confirmedGrantId: grant?.grantId ?? null
    };
    view.confirmation = view.message = null;
    view.saving = true;
    let reload = false;
    try {
      const saved = await client.savePreferences(args);
      if (disposed) return;
      view.saved = saved;
      restore(saved);
      reload = true;
    } catch (error) {
      if (disposed) return;
      reload = error === 'revision_conflict' || error === 'stale_generation' || error === 'io_failed';
      view.message = error === 'busy' ? 'Echo is busy. Wait for setup or download to finish, then save again.'
        : error === 'invalid_request' ? 'Check your instructions and try saving again.'
        : reload ? 'Couldn’t confirm the save. Review the latest settings and try again.'
        : 'Couldn’t save. Check storage access and try again.';
    } finally {
      view.saving = false;
      if (current() && (reload || status.generation !== page.status?.generation)) {
        view.generation = null;
        invalidate();
        await refreshStatus();
      }
    }
  }

  function leave() {
    readId++;
    view.reading = false;
    view.generation = null;
    invalidate();
  }

  return {
    view, dirty, ready, proof, remaining, validation, read, edit, preview, canSave, canActivate, save, leave,
    settingsChanged(status: Editor['settings']) {
      view.settings = status;
      void preview();
    },
    cancel() {
      if (!view.saved || view.saving) return;
      restore(view.saved);
      void preview();
    },
    dispose() { disposed = true; leave(); }
  };
}
