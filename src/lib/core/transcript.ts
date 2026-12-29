import type { EchoErrorCode } from './types';

type InsertionMode = 'pasted' | 'copied' | 'manual' | 'failed';

type TranscriptTiming = {
  recordingMs: number;
  blobReadyMs: number;
  uploadMs: number;
  stopToTranscriptMs: number;
  historyWriteMs?: number;
  providerMs?: number;
  backendMs?: number;
};

type TranscriptAudioMetadata = {
  mimeType: string;
  byteSize: number;
};

export type TranscriptRecord = {
  id: string;
  text: string;
  createdAt: string;
  durationMs: number;
  providerId: string;
  providerModel?: string;
  /** The Hosted model that failed before a local one wrote this text. */
  fallbackFrom?: string;
  language?: string;
  prompt?: string;
  timings: TranscriptTiming;
  audio: TranscriptAudioMetadata;
  insertionMode: InsertionMode;
  /** History retains browser records created before the desktop-only runtime. */
  source: 'web' | 'desktop';
  errorCode?: EchoErrorCode;
};

/** A transcript as the dashboard's History list shows it. */
export type HistoryEntry = TranscriptRecord & {
  /** The text before the AI Correction that changed it. Only the list carries it, never a result, state or event. */
  originalText?: string;
};
