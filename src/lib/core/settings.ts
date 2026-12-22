export const providerOptions = [
  {
    id: 'groq-whisper-turbo',
    label: 'Groq',
    model: 'whisper-large-v3-turbo'
  },
  {
    id: 'openai-gpt-4o-mini-transcribe',
    label: 'OpenAI',
    model: 'gpt-transcribe'
  },
  {
    id: 'xai-stt',
    label: 'xAI',
    model: 'grok-voice-transcribe-2.0'
  },
  {
    id: 'elevenlabs-scribe-v2',
    label: 'ElevenLabs',
    model: 'scribe_v2'
  },
  {
    id: 'deepgram-nova-3',
    label: 'Deepgram',
    model: 'nova-3'
  },
  {
    id: 'mistral-voxtral-3',
    label: 'Mistral',
    model: 'voxtral-mini-transcribe-3-0'
  }
] as const;

export type ProviderId = (typeof providerOptions)[number]['id'];
export type ProviderKeyStatus = 'unchecked' | 'valid' | 'invalid';
type ProviderKeyStatuses = Partial<Record<ProviderId, ProviderKeyStatus>>;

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
  transcriptionSource: TranscriptionSource;
  pushToTalkShortcut: string;
  fallbackShortcut?: string;
  providerId: ProviderId;
  providerKeyStatuses?: ProviderKeyStatuses;
  providerKeySaved?: Partial<Record<ProviderId, boolean>>;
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
  pushToTalkShortcut: defaultPushToTalkShortcut(),
  fallbackShortcut: 'CommandOrControl+Shift+Space',
  providerId: 'groq-whisper-turbo',
  providerKeySaved: Object.fromEntries(providerOptions.map((provider) => [provider.id, false])),
  pasteAfterTranscription: true,
  restoreClipboard: true,
  recopyOnDoubleTap: true,
  debugLoggingEnabled: false,
  runInBackground: false,
  launchAtLogin: false,
  historyRetentionDays: 30
};
