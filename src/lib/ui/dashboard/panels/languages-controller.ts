import { chooseModel, languageNames, selectedProvider, type EchoSettings, type LanguageId, type LanguageMode, type ProviderId } from '#lib/core/settings.ts';
import type { DashboardContext } from '../context';

type Preferences = Pick<EchoSettings, 'languageMode' | 'language' | 'favoriteLanguages' | 'unlistedLanguage'>;
export type LanguagesState = { saving: boolean; stagedRevision?: number; error?: string; saved?: boolean };
export const languages = Object.keys(languageNames) as LanguageId[];
export const hostedLanguageNotice = 'In Dynamic mode, OpenAI, Deepgram and ElevenLabs Scribe v3 also receive your favorite languages as hints.';

export function acceptsFavorites(provider: ProviderId) {
  return provider === 'openai-gpt-4o-mini-transcribe' || provider === 'deepgram-nova-3' || provider === 'elevenlabs-scribe-v3';
}

export function unlisted(settings: Preferences) {
  const tag = settings.language;
  return tag && !Object.hasOwn(languageNames, tag) ? tag : settings.unlistedLanguage;
}

export function recognitionGuide(settings: EchoSettings) {
  if (settings.transcriptionSource === 'local') {
    if (settings.localModel === 'apple-speech') {
      return `Apple Speech always uses its installed locale (${settings.appleSpeechLocale}). Change it in Transcription.`;
    }
    return 'Parakeet always detects speech. Language settings still guide AI Correction.';
  }
  const provider = selectedProvider(settings);
  if (!provider) return `${chooseModel} in Transcription > Hosted models to see how it uses your languages.`;
  if (!acceptsFavorites(provider.id)) {
    return `${provider.label} detects speech in Dynamic mode. For multiple hints, choose OpenAI, Deepgram or ElevenLabs Scribe v3.`;
  }
  const main = provider.id === 'elevenlabs-scribe-v3'
    ? 'Your main language goes first; the others are secondary.' : 'Only ElevenLabs Scribe v3 uses your main language.';
  return `${provider.label} receives all your favorites as hints in Dynamic mode. ${main}`;
}

export function polishGuide(settings: EchoSettings) {
  const apple = settings.transcriptionSource === 'local' && settings.localModel === 'apple-speech'
    ? settings.appleSpeechLocale?.split('-')[0].toLowerCase() : undefined;
  const fixed = settings.language?.split('-')[0].toLowerCase();
  const favorites = settings.favoriteLanguages;
  if (apple && !['en', 'es'].includes(apple)) {
    return 'AI Correction skips this Apple Speech locale. Choose an installed English or Spanish locale in Transcription.';
  }
  if (apple && fixed && fixed !== apple) return 'AI Correction skips this mismatch. Match the Apple Speech language or choose Automatic.';
  if (settings.languageMode === 'dynamic') {
    return favorites.length === 2 && favorites.includes('es') && favorites.includes('en')
      ? 'ONIVO and hosted AI Correction use both languages. S1-mini skips Dynamic.'
      : 'AI Correction skips this set. Keep only English and Spanish for Dynamic AI Correction.';
  }
  if (fixed && !['en', 'es'].includes(fixed)) return 'AI Correction skips this language. Choose English or Spanish.';
  return 'ONIVO and hosted AI Correction support Automatic, English or Spanish. S1-mini needs Fixed English or Automatic with English Apple Speech.';
}

export function createLanguagesController(
  ctx: Pick<DashboardContext, 'settings' | 'settingsRevision' | 'updateSettings'>, state: LanguagesState
) {
  let disposed = false;
  const revision = () => ctx.settingsRevision?.() ?? 0;
  const staging = () => state.stagedRevision === revision();

  function cancel() {
    state.stagedRevision = undefined;
    state.error = undefined;
    state.saved = false;
  }

  async function save(mode: LanguageMode, tag?: string, favorites = ctx.settings().favoriteLanguages) {
    if (disposed || state.saving) return;
    const before = revision();
    const patch: Preferences = {
      languageMode: mode, language: tag, favoriteLanguages: [...favorites],
      unlistedLanguage: tag && !Object.hasOwn(languageNames, tag) ? undefined : unlisted(ctx.settings())
    };
    const matches = (s: EchoSettings) => s.languageMode === mode && s.language === tag
      && s.unlistedLanguage === patch.unlistedLanguage
      && s.favoriteLanguages.length === favorites.length && favorites.every((id, i) => id === s.favoriteLanguages[i]);
    state.error = undefined;
    state.saved = false;
    state.saving = true;
    try {
      const result = await ctx.updateSettings(patch, { revision: before });
      if (disposed) return;
      state.saved = matches(revision() > before ? ctx.settings() : result);
    } catch (error) {
      // The store reloads before rejecting. Only a newer matching projection
      // can confirm that a lost reply actually committed this edit.
      if (disposed) return;
      state.saved = revision() > before && matches(ctx.settings());
      if (!state.saved && (error instanceof Error ? error.message : error) === 'invalid storage field: language') {
        state.error = 'Language must be a valid language tag, such as en or pt-BR.';
      }
    } finally {
      if (!disposed) {
        state.stagedRevision = undefined;
        state.saving = false;
        if (!state.saved) state.error ??= 'Languages could not be saved. Check the current selection and try again.';
      }
    }
  }

  function chooseMode(value: string) {
    if (disposed || state.saving) return;
    cancel();
    if (value === ctx.settings().languageMode) return;
    if (value === 'fixed') state.stagedRevision = revision();
    if (value === 'automatic' || (value === 'dynamic' && ctx.settings().favoriteLanguages.length >= 2)) {
      return save(value);
    }
  }

  function favorites(next: LanguageId[]) {
    const current = ctx.settings();
    if (staging() || (current.languageMode === 'dynamic' && next.length < 2)) return;
    return save(current.languageMode, current.language, next);
  }

  return {
    staging, cancel, chooseMode,
    chooseFixed: (tag: string) => tag ? save('fixed', tag) : undefined,
    add: (id: string) => {
      const selected = ctx.settings().favoriteLanguages;
      const language = languages.find(code => code === id);
      if (language && !selected.includes(language)) return favorites([...selected, language]);
    },
    /** The first favorite is the main language. */
    makeMain: (id: string) => {
      const selected = ctx.settings().favoriteLanguages;
      const main = selected.find(code => code === id);
      if (main && main !== selected[0]) return favorites([main, ...selected.filter(code => code !== main)]);
    },
    remove: (id: LanguageId) => favorites(ctx.settings().favoriteLanguages.filter(code => code !== id)),
    dispose: () => { disposed = true; }
  };
}
