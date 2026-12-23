/** The date the provider price pages behind `rate` were read. */
export const ratesCheckedOn = '2026-12-22';

/**
 * Every Hosted model a saved destination or History row can name. `older` models leave new
 * selections but keep working. Each `rate` is in US dollars.
 */
export const providerOptions = [
  {
    id: 'groq-whisper-turbo',
    label: 'Groq',
    model: 'whisper-large-v3-turbo',
    older: false,
    rate: '$0.04 per audio hour. Each request is billed for at least 10 seconds.'
  },
  {
    id: 'openai-gpt-4o-mini-transcribe',
    label: 'OpenAI',
    model: 'gpt-transcribe',
    older: false,
    rate: '$0.27 per audio hour ($0.0045 per minute).'
  },
  {
    id: 'xai-stt',
    label: 'xAI',
    model: 'grok-voice-transcribe-2.0',
    older: true,
    rate: 'Provider billing applies.'
  },
  {
    id: 'elevenlabs-scribe-v2',
    label: 'ElevenLabs',
    model: 'scribe_v2',
    older: true,
    rate: 'Provider billing applies.'
  },
  {
    id: 'elevenlabs-scribe-v3',
    label: 'ElevenLabs',
    model: 'scribe_v3',
    older: false,
    rate: '$0.20 per audio hour. Key terms from Phrasebook add 20%.'
  },
  {
    id: 'deepgram-nova-3',
    label: 'Deepgram',
    model: 'nova-3',
    older: false,
    rate: '$0.26 per audio hour in one language ($0.0043 per minute) or $0.31 multilingual ($0.0052 per minute). Key terms from Phrasebook add $0.0013 per minute.'
  },
  {
    id: 'mistral-voxtral-3',
    label: 'Mistral',
    model: 'voxtral-mini-transcribe-3-0',
    older: true,
    rate: 'Provider billing applies.'
  }
] as const;

export type ProviderId = (typeof providerOptions)[number]['id'];
/** The ID that owns a model's saved key. Matches `ProviderId::account` in src-tauri/src/providers/mod.rs. */
export type KeyAccount = Exclude<ProviderId, 'elevenlabs-scribe-v3'>;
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

export const parakeet = 'parakeet-v3-q4-k-m';
export const parakeetQ8 = 'parakeet-v3-q8-0';
export type LocalModel = typeof parakeet | typeof parakeetQ8 | 'apple-speech';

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

export type EchoSettings = {
  microphoneInput?: string;
  voiceIsolation: boolean;
  recordingSounds: boolean;
  recordingSoundVolume: number;
  localModel: LocalModel;
  appleSpeechLocale?: string;
  scribeKeepFillers: boolean;
  deepgramShareAudio: boolean;
  transcriptionSource: TranscriptionSource;
  pushToTalkShortcut: string;
  fallbackShortcut?: string;
  providerId: ProviderId;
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

export const defaultSettings: EchoSettings = {
  voiceIsolation: false,
  recordingSounds: false,
  recordingSoundVolume: 50,
  transcriptionSource: 'hosted',
  languageMode: 'automatic',
  favoriteLanguages: [],
  localModel: parakeet,
  scribeKeepFillers: false,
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
