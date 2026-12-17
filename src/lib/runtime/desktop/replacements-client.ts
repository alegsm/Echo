import type { NativeCaptureBoundary } from '#lib/runtime/desktop/native-capture-client.ts';

export type ReplacementRule = { heardAs: string; write: string; enabled: boolean };
export type ReplacementSnapshot = { revision: number; rules: ReplacementRule[] };

/** Dashboard only. Rust validates and returns the committed order and spelling. */
export function createReplacementsClient(boundary: Pick<NativeCaptureBoundary, 'invoke'>) {
  return {
    read: () => boundary.invoke<ReplacementSnapshot>('get_replacement_rules'),
    save: (expectedRevision: number, rules: ReplacementRule[]) =>
      boundary.invoke<ReplacementSnapshot>('save_replacement_rules', { request: { expectedRevision, rules } })
  };
}

export type ReplacementsClient = ReturnType<typeof createReplacementsClient>;
