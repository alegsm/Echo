/** The date the provider price pages behind `rate` were read. */
export const ratesCheckedOn = '2026-12-22';

/** The Hosted models a user can choose. Each `rate` is in US dollars. */
export const providerOptions = [
  {
    id: 'groq-whisper-turbo',
    company: 'groq',
    label: 'Groq',
    model: 'whisper-large-v3-turbo',
    rate: '$0.04 per audio hour. Each request is billed for at least 10 seconds.'
  },
  {
    id: 'openai-gpt-4o-mini-transcribe',
    company: 'openai',
    label: 'OpenAI',
    model: 'gpt-transcribe',
    rate: '$0.27 per audio hour ($0.0045 per minute).'
  },
  {
    id: 'elevenlabs-scribe-v3',
    company: 'elevenlabs',
    label: 'ElevenLabs',
    model: 'scribe_v3',
    rate: '$0.20 per audio hour. Key terms from Phrasebook add 20%.'
  },
  {
    id: 'deepgram-nova-3',
    company: 'deepgram',
    label: 'Deepgram',
    model: 'nova-3',
    rate: '$0.26 per audio hour in one language ($0.0043 per minute) or $0.31 multilingual ($0.0052 per minute). Key terms from Phrasebook add $0.0013 per minute.'
  }
] as const;

export type ProviderId = (typeof providerOptions)[number]['id'];

/** Scribe v3 while its audio streams. It is a mode of that model, so it shares the ID and the key. */
export const scribeLive = {
  id: 'elevenlabs-scribe-v3',
  company: 'elevenlabs',
  label: 'ElevenLabs',
  model: 'scribe_v3_live',
  name: 'Scribe v3 Live',
  rate: '$0.22 per audio hour, billed per second.',
  setting: 'scribeMode',
  legend: 'Scribe mode',
  notice: 'Scribe v3 Live sends audio to ElevenLabs as you speak. ElevenLabs bills every second, including silence. Phrasebook terms cost extra.'
} as const;

/** Nova-3 while its audio streams, a mode like Scribe v3 Live. Its rate was read later than `ratesCheckedOn`. */
export const deepgramLive = {
  id: 'deepgram-nova-3',
  company: 'deepgram',
  label: 'Deepgram',
  model: 'nova-3-live',
  name: 'Nova-3 Live',
  rate: '$0.29 per audio hour in one language ($0.0048 per minute) or $0.35 multilingual ($0.0058 per minute), billed per second. Key terms from Phrasebook add $0.0013 per minute. Checked 2026-12-26.',
  setting: 'deepgramMode',
  legend: 'Nova-3 mode',
  notice: 'Nova-3 Live sends audio to Deepgram as you speak, including silence. Deepgram bills per second of processed audio. Phrasebook terms cost extra.'
} as const;

export type LiveModel = typeof scribeLive | typeof deepgramLive;

/** The Live version of a Hosted model, if it has one. This does not say that Live is in force. */
export function liveModel(id?: string): LiveModel | undefined {
  return [scribeLive, deepgramLive].find((live) => live.id === id);
}

/** A company with one saved key for all its models. Anthropic has no transcription model. */
export type KeyProvider = (typeof providerOptions)[number]['company'] | 'anthropic';

export function isKeyProvider(value: unknown): value is KeyProvider {
  return value === 'anthropic' || providerOptions.some((option) => option.company === value);
}

export function companyName(company: KeyProvider) {
  return providerOptions.find((option) => option.company === company)?.label ?? 'Anthropic';
}

/** Models Echo no longer offers. History rows and performance reports still name them. */
export const retiredModels = {
  'elevenlabs-scribe-v2': 'ElevenLabs Scribe v2',
  'xai-stt': 'xAI Grok Voice 2.0',
  'mistral-voxtral-3': 'Mistral Voxtral Mini 3'
} as const;

/** Removed models that no current model replaces, and whose saved keys nothing else uses. */
export const retiredProviders = { 'xai-stt': 'xAI', 'mistral-voxtral-3': 'Mistral' } as const;
export type RetiredAccount = keyof typeof retiredProviders;
export const retiredAccounts = Object.keys(retiredProviders) as RetiredAccount[];

/** The ID that owns a model's saved key. Matches `ProviderId::account` in src-tauri/src/providers/mod.rs. */
export type KeyAccount = Exclude<ProviderId, 'elevenlabs-scribe-v3'> | 'elevenlabs-scribe-v2' | RetiredAccount;
export type ProviderKeyStatus = 'unchecked' | 'valid' | 'invalid';
type ProviderKeyStatuses = Partial<Record<KeyAccount, ProviderKeyStatus>>;

export function keyAccount(id: ProviderId): KeyAccount {
  return id === 'elevenlabs-scribe-v3' ? 'elevenlabs-scribe-v2' : id;
}

/** Reads committed key metadata. Absent metadata means no key. */
export function savedKey(settings: Pick<EchoSettings, 'providerKeySaved'>, id: ProviderId) {
  return settings.providerKeySaved?.[keyAccount(id)] === true;
}

export type TranscriptionSource = 'hosted' | 'local';

/** Shown wherever the Hosted model would be named when a removed one is still saved. */
export const chooseModel = 'Choose a model';

/** The saved Hosted model, or nothing when Echo no longer offers it. */
export function selectedProvider(settings: { providerId: string }) {
  return providerOptions.find(({ id }) => id === settings.providerId);
}

/** Hosted is active with a removed model, so Echo cannot record until the user chooses one. */
export function needsHostedModel(settings: Pick<EchoSettings, 'providerId' | 'transcriptionSource'>) {
  return settings.transcriptionSource === 'hosted' && !selectedProvider(settings);
}

export const parakeet = 'parakeet-v3-q4-k-m';
export const parakeetQ8 = 'parakeet-v3-q8-0';
export type LocalModel = typeof parakeet | typeof parakeetQ8 | 'apple-speech';

/** The installed model that may finish a Hosted dictation the provider failed. Only Apple Speech has a locale. */
export type HostedFallback = { model: typeof parakeet | typeof parakeetQ8 } | { model: 'apple-speech'; locale: string };

export function localName(model?: string, locale?: string) {
  if (model === 'apple-speech') return `Apple Speech · ${locale ?? 'Unavailable'}`;
  if (model === parakeetQ8) return 'Parakeet v3 Q8_0';
  return model === undefined || model === parakeet ? 'Parakeet v3 Q4_K_M' : 'Unavailable';
}

export function localLabel(model?: string, locale?: string) {
  return `Local · ${localName(model, locale)}`;
}

export const languageNames = {
  en: 'English', es: 'Spanish', pt: 'Portuguese', fr: 'French', de: 'German',
  it: 'Italian', nl: 'Dutch', ja: 'Japanese', ko: 'Korean', zh: 'Chinese'
} as const;
export type LanguageId = keyof typeof languageNames;
export type LanguageMode = 'automatic' | 'dynamic' | 'fixed';
/** How a Hosted model gets a recording: in finished pieces, or while the user speaks. */
export type HostedMode = 'regular' | 'live';

export type EchoSettings = {
  microphoneInput?: string;
  voiceIsolation: boolean;
  recordingSounds: boolean;
  recordingSoundVolume: number;
  localModel: LocalModel;
  appleSpeechLocale?: string;
  hostedFallback?: HostedFallback;
  scribeKeepFillers: boolean;
  /** Only counts for Scribe v3 on a Mac. */
  scribeMode: HostedMode;
  /** Only counts for Nova-3 on a Mac. */
  deepgramMode: HostedMode;
  deepgramShareAudio: boolean;
  transcriptionSource: TranscriptionSource;
  pushToTalkShortcut: string;
  fallbackShortcut?: string;
  /** Local can keep a removed model here until the user chooses a Hosted one. */
  providerId: ProviderId | RetiredAccount;
  /** Read only: Scribe v2 now opens as Scribe v3 and the user has not accepted it yet. */
  movedFromScribeV2?: boolean;
  providerKeyStatuses?: ProviderKeyStatuses;
  providerKeySaved?: Partial<Record<KeyAccount, boolean>>;
  phrasebookTerms?: string[];
  languageMode: LanguageMode;
  favoriteLanguages: LanguageId[];
  unlistedLanguage?: string;
  language?: string;
  customPrompt?: string;
  pasteAfterTranscription: boolean;
  restoreClipboard: boolean;
  recopyOnDoubleTap: boolean;
  debugLoggingEnabled: boolean;
  runInBackground: boolean;
  launchAtLogin: boolean;
  historyRetentionDays?: number;
};

const MACOS_DEFAULT_PUSH_TO_TALK_SHORTCUT = 'Fn';
const WINDOWS_DEFAULT_PUSH_TO_TALK_SHORTCUT = 'Control+Windows';

function defaultPushToTalkShortcut() {
  const platform = typeof navigator !== 'undefined' ? navigator.platform.toLowerCase() : '';
  const userAgent = typeof navigator !== 'undefined' ? navigator.userAgent.toLowerCase() : '';
  // Linux has no readable Fn key; its native chord is Control+Super, stored under the Windows name.
  return platform.includes('win') || userAgent.includes('windows') || platform.includes('linux') || userAgent.includes('linux')
    ? WINDOWS_DEFAULT_PUSH_TO_TALK_SHORTCUT
    : MACOS_DEFAULT_PUSH_TO_TALK_SHORTCUT;
}

export const defaultSettings: EchoSettings & { providerId: ProviderId } = {
  voiceIsolation: false,
  recordingSounds: false,
  recordingSoundVolume: 50,
  transcriptionSource: 'hosted',
  languageMode: 'automatic',
  favoriteLanguages: [],
  localModel: parakeet,
  scribeKeepFillers: false,
  scribeMode: 'regular',
  deepgramMode: 'regular',
  deepgramShareAudio: false,
  pushToTalkShortcut: defaultPushToTalkShortcut(),
  fallbackShortcut: 'CommandOrControl+Shift+Space',
  providerId: 'groq-whisper-turbo',
  providerKeySaved: Object.fromEntries(providerOptions.map(({ id }) => [keyAccount(id), false])),
  pasteAfterTranscription: true,
  restoreClipboard: true,
  recopyOnDoubleTap: true,
  debugLoggingEnabled: false,
  runInBackground: false,
  launchAtLogin: false,
  historyRetentionDays: 30
};
