import type { AppleApproval, AppleAsset, AppleSnapshot, AppleSpeechClient } from '#lib/runtime/desktop/apple-speech-client.ts';
import type { DashboardContext } from '../context';
import { recording, saveDestination, selectionLocked, type ProviderOperation, type Readiness } from './provider-selection';

export type AppleView = {
  status?: AppleSnapshot;
  draft?: string;
  reading?: boolean;
  readFailed?: boolean;
  error?: string;
  cancelling?: string;
  outcomeLocale?: string;
};

const names = new Intl.DisplayNames(['en'], { type: 'language', languageDisplay: 'standard' });
const regions = new Intl.DisplayNames(['en'], { type: 'region' });
export function languageName(tag: string) {
  // Display names are decorative. Only the exact, unmodified tag crosses IPC.
  try {
    const [language, region, extra] = tag.split('-');
    const name = region && !extra && /^[A-Z]{2}$/.test(region)
      ? names.of(language) + ' (' + regions.of(region) + ')' : names.of(tag);
    if (name && name !== tag) return name + ' · ' + tag;
  } catch { /* A newer OS may know tags this webview does not. */ }
  return tag;
}

export const assetLabels: Record<AppleAsset, string> = {
  supported: 'Not installed', installed: 'Installed', downloading: 'Downloading', unsupported: 'Unsupported'
};
export const operationLabels = { installing: 'Installing', cancelling: 'Cancelling', refreshing: 'Checking installation' };
export const outcomeLabels = {
  installed: 'Installation complete.',
  cancelled: 'Installation cancelled. macOS may keep downloaded files.',
  failed: 'Installation failed. Check the language status and try again.',
  refused: 'Installation refused. Check the language and finish dictation before trying again.',
  full: 'macOS has reached its language reservation limit. Choose an installed language.'
};

export type AppleController = ReturnType<typeof createAppleController>;

export function createAppleController(
  client: AppleSpeechClient, ctx: DashboardContext, view: AppleView, operation: ProviderOperation,
  confirm: (approval: AppleApproval) => Promise<boolean>, tick: () => Promise<void>
) {
  let disposed = false;
  let unlisten: (() => void) | undefined;
  let card: HTMLElement | undefined;
  const active = () => ctx.settings().transcriptionSource === 'local' && ctx.settings().localModel === 'apple-speech';
  const locale = () => view.draft ?? ctx.settings().appleSpeechLocale ?? '';
  const locked = () => selectionLocked(ctx, operation);

  function visible() {
    return !!ctx.settings().appleSpeechLocale || view.readFailed ||
      (!!view.status && view.status.availability !== 'unsupported');
  }

  /** Reports one exact language, or without a tag whether any language is installed. */
  function readiness(tag?: string): Readiness {
    const { status, readFailed } = view;
    if (readFailed) return 'not_ready';
    if (!status) return 'checking';
    if (status.availability !== 'available') return status.availability === 'unsupported' ? 'unsupported' : 'not_ready';
    const installed = tag === undefined ? Object.values(status.locales).includes('installed') : status.locales[tag] === 'installed';
    return installed ? 'ready' : 'missing';
  }

  function attach(node: HTMLElement) {
    card = node;
    return () => { card = undefined; };
  }

  function focusLanguage() {
    (card?.querySelector<HTMLElement>('select:not([disabled]), [data-action="cancel-install"], [data-action="refresh"]') ?? card)?.focus();
  }

  async function restoreFocus(origin: HTMLElement) {
    await tick();
    if (origin !== card || disposed || document.activeElement !== document.body) return;
    const action = origin.querySelector<HTMLElement>('[data-action="cancel-install"], [data-action="apple"], [data-action="install"]');
    if (action) action.focus();
    else focusLanguage();
  }

  async function switchWithFocus(change: () => Promise<void>) {
    const origin = card;
    const focused = origin?.contains(document.activeElement);
    await change();
    if (origin && focused) await restoreFocus(origin);
  }

  function preserveFocus() {
    const origin = card;
    if (!origin?.contains(document.activeElement)) return;
    void restoreFocus(origin);
  }

  function apply(status: AppleSnapshot) {
    if (disposed || status.sequence <= (view.status?.sequence ?? -1)
      || status.sequence < (operation.appleSequence ?? -1)) return;
    preserveFocus();
    operation.appleSequence = status.sequence;
    operation.appleInstalling = !!status.operation;
    view.status = status;
    view.readFailed = false;
    view.error = undefined;
    if (status.operation) view.draft = status.operation.locale;
    view.outcomeLocale = status.outcome ? locale() : undefined;
  }

  async function read() {
    if (disposed || view.reading) return;
    const initial = view.status?.sequence;
    view.reading = true;
    try {
      if (!unlisten) {
        const stop = await client.listen(apply);
        if (disposed) return stop();
        unlisten = stop;
      }
      apply(await client.read());
    } catch {
      if (!disposed && initial === view.status?.sequence) view.readFailed = true;
    } finally {
      if (!disposed) view.reading = false;
    }
  }

  function observed(tag: string, asset: AppleAsset): AppleApproval | undefined {
    const status = view.status;
    if (!disposed && card && !view.reading && !view.readFailed && !status?.operation && status?.availability === 'available'
      && status.generation && status.revision != null && status.revision === ctx.settingsRevision?.()
      && locale() === tag && status.locales[tag] === asset && !recording(ctx)) {
      return { locale: tag, generation: status.generation, revision: status.revision };
    }
  }

  function current(approval: AppleApproval, asset: AppleAsset) {
    const next = observed(approval.locale, asset);
    return next?.generation === approval.generation && next.revision === approval.revision;
  }

  async function stale() {
    await read();
    if (!disposed) view.error = 'Settings or language status changed. Check the language and try again.';
  }

  async function install() {
    if (disposed || locked() || view.reading) return;
    const approval = observed(locale(), 'supported');
    if (!approval) return stale();
    view.error = undefined;
    operation.busy = true;
    try {
      if (!await confirm(approval)) return;
    } finally {
      operation.busy = false;
    }
    if (disposed || !card) return;
    if (!current(approval, 'supported')) return stale();
    const sequence = view.status?.sequence;
    operation.appleInstalling = true;
    try {
      apply(await client.install(approval));
    } catch {
      // A reply can be lost after progress was published. Recover the current
      // inventory, but never replace a newer terminal result or another request.
      const progress = view.status?.operation;
      if (disposed || (sequence !== view.status?.sequence && progress?.locale !== approval.locale)) return;
      await read();
      if (!disposed && !view.status?.operation && !view.status?.outcome
        && view.status?.locales[approval.locale] !== 'installed') {
        view.error = 'Couldn’t confirm installation. Check the language and try again.';
      }
    } finally {
      if (operation.appleSequence === sequence) operation.appleInstalling = false;
    }
  }

  async function cancel(id: string) {
    const running = view.status?.operation;
    if (disposed || running?.operationId !== id || running.phase !== 'installing' || view.cancelling === id) return;
    view.cancelling = id;
    try {
      apply(await client.cancel(id));
    } catch {
      if (disposed || view.status?.operation?.operationId !== id) return;
      await read();
      if (view.status?.operation?.operationId === id && view.status.operation.phase === 'installing') {
        view.error = 'Couldn’t cancel installation. Check its status and try again.';
      }
    } finally {
      if (!disposed && view.cancelling === id) view.cancelling = undefined;
    }
  }

  async function hosted() {
    if (disposed || locked() || !active()) return;
    view.error = undefined;
    const error = await saveDestination(ctx, operation, { transcriptionSource: 'hosted' });
    if (!disposed && error) view.error = error;
  }

  async function activate() {
    if (disposed || locked() || view.reading) return;
    const approval = observed(locale(), 'installed');
    if (!approval) return stale();
    view.error = undefined;
    const error = await saveDestination(ctx, operation, {
      transcriptionSource: 'local', localModel: 'apple-speech', appleSpeechLocale: approval.locale
    }, () => current(approval, 'installed'));
    if (disposed) return;
    if (error) {
      await read();
      if (!disposed) view.error = error;
    }
  }

  // Changing a provider, a key or a source invalidates the old approval revision.
  // Probe once per revision. A fresh result never resumes the original action.
  let checkedRevision: number | undefined;
  function syncRevision() {
    const revision = ctx.settingsRevision?.();
    if (revision === undefined || revision === checkedRevision || locked() || view.reading || view.readFailed
      || view.status?.availability !== 'available') return;
    checkedRevision = revision;
    if (view.status.revision !== revision) void read();
  }

  function mount() {
    void read();
    return () => { disposed = true; unlisten?.(); };
  }

  return { view, mount, attach, visible, readiness, active, locale, locked, install, cancel, read, syncRevision, focusLanguage,
    activate: () => switchWithFocus(activate), hosted: () => switchWithFocus(hosted),
    savedLocale: () => ctx.settings().appleSpeechLocale };
}
