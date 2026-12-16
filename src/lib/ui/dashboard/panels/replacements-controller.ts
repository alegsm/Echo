import type {
  ReplacementRule, ReplacementSnapshot, ReplacementsClient
} from '#lib/runtime/desktop/replacements-client.ts';

type Field = 'heardAs' | 'write';
type Feedback = { message: string; field?: Field };
type Focus = Field | 'edit' | 'delete' | 'toggle' | 'retry' | 'alert';

export type ReplacementsState = {
  selected: boolean;
  snapshot: ReplacementSnapshot | null;
  pending: boolean;
  draft: Pick<ReplacementRule, Field>;
  edit: { index: number; revision: number } | null;
  conflict: boolean;
  error: Feedback | null;
};

export function initialReplacementsState(): ReplacementsState {
  return {
    selected: false, snapshot: null, pending: false, draft: { heardAs: '', write: '' },
    edit: null, conflict: false, error: null
  };
}

function saveError(code: unknown): Feedback {
  switch (code) {
    case 'heard_as_empty': return { field: 'heardAs', message: 'Enter the text in Heard as.' };
    case 'write_empty': return { field: 'write', message: 'Enter the replacement in Write.' };
    case 'heard_as_too_long': return { field: 'heardAs', message: 'Limit Heard as to 128 UTF-8 bytes.' };
    case 'write_too_long': return { field: 'write', message: 'Limit Write to 128 UTF-8 bytes.' };
    case 'duplicate_heard_as': return { field: 'heardAs', message: 'A rule already uses this Heard as text. Check disabled rules too.' };
    case 'too_many_rules': return { message: 'You can save up to 256 rules. Delete a rule first.' };
    default: return { message: 'Couldn’t save replacements. Try again.' };
  }
}

export function createReplacementsController(
  state: ReplacementsState, client: ReplacementsClient, focus: (target: Focus, index?: number) => Promise<void>
) {
  const hasDraft = () => !!(state.edit || state.draft.heardAs || state.draft.write);
  const stale = () => !!state.edit && (state.conflict || state.edit.revision !== state.snapshot?.revision);
  const blocked = () => !state.snapshot || state.pending || hasDraft();

  async function load() {
    if (state.pending || state.snapshot) return;
    const retry = !!state.error;
    state.pending = true;
    state.error = null;
    try {
      state.snapshot = await client.read();
      if (state.conflict) {
        state.error = { message: state.edit
          ? 'Rules changed. Copy your draft if needed, then cancel and select a rule again.'
          : 'Rules changed. Review the updated list before trying again.' };
      }
    } catch {
      state.error = { message: 'Couldn’t load replacements. Retry before making changes.' };
    } finally {
      state.pending = false;
    }
    if (state.error) await focus(state.snapshot ? 'alert' : 'retry');
    else if (retry) await focus('heardAs');
  }

  function input(field: Field, value: string) {
    if (!state.snapshot || state.pending || stale()) return;
    state.draft[field] = value;
    state.error = null;
  }

  async function edit(index: number) {
    const row = state.snapshot?.rules[index];
    if (!state.snapshot || !row || blocked()) return;
    state.edit = { index, revision: state.snapshot.revision };
    state.draft = { heardAs: row.heardAs, write: row.write };
    state.error = null;
    state.conflict = false;
    await focus('heardAs');
  }

  function reset() {
    state.edit = null;
    state.draft = { heardAs: '', write: '' };
    state.conflict = false;
    state.error = null;
  }

  async function cancel() {
    if (state.pending || !state.snapshot) return;
    const index = stale() ? undefined : state.edit?.index;
    reset();
    await focus(index === undefined ? 'heardAs' : 'edit', index);
  }

  async function save(rules: ReplacementRule[], target: Focus, index?: number) {
    if (!state.snapshot || state.pending || stale()) return;
    state.pending = true;
    state.error = null;
    try {
      state.snapshot = await client.save(state.snapshot.revision, rules);
      reset();
    } catch (error) {
      if (error === 'revision_conflict') {
        // Discard the old list, never the draft. No further mutation until a successful read.
        state.snapshot = null;
        state.conflict = true;
      } else {
        state.error = saveError(error);
      }
    } finally {
      state.pending = false;
    }
    if (!state.snapshot) return load();
    if (state.error) return focus(state.error.field ?? 'alert');
    await focus(target, index);
  }

  async function submit() {
    if (!state.snapshot || state.pending || stale()) return;
    const rules = [...state.snapshot.rules];
    if (state.edit) {
      const { index } = state.edit;
      rules[index] = { ...rules[index], ...state.draft };
      return save(rules, 'edit', index);
    }
    rules.push({ ...state.draft, enabled: true });
    return save(rules, 'heardAs');
  }

  async function toggle(index: number) {
    if (blocked() || !state.snapshot?.rules[index]) return;
    const rules = [...state.snapshot.rules];
    rules[index] = { ...rules[index], enabled: !rules[index].enabled };
    return save(rules, 'toggle', index);
  }

  async function remove(index: number) {
    if (blocked() || !state.snapshot?.rules[index]) return;
    const rules = [...state.snapshot.rules];
    rules.splice(index, 1);
    return rules.length ? save(rules, 'delete', Math.min(index, rules.length - 1)) : save(rules, 'heardAs');
  }

  return { hasDraft, stale, blocked, load, input, edit, cancel, submit, toggle, remove };
}
