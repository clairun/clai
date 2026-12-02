import type { AssistantMessage } from '../generated/bindings';

type Changes = Map<string, AssistantMessage | null>;
type PendingReads = { journals: Set<Changes>; unrecovered: string[] };
const reads = new Map<string, PendingReads>();

function promptText(message?: AssistantMessage | null) {
  if (message?.role !== 'user') return '';
  return message.content
    .filter((part) => part.type === 'text')
    .map((part) => part.text)
    .join('')
    .trim();
}

// A tail read and an older-page read can overlap. Each needs exactly the
// mutations received during its own lifetime, even for an as-yet unloaded row.
export function beginMessagePageRead(sessionId: string) {
  const pending: PendingReads = reads.get(sessionId) ?? { journals: new Set(), unrecovered: [] };
  reads.set(sessionId, pending);
  const changes: Changes = new Map();
  pending.journals.add(changes);
  return {
    changes,
    takeDeletedPrompt(page: Map<string, AssistantMessage>) {
      for (let i = pending.unrecovered.length - 1; i >= 0; i--) {
        const id = pending.unrecovered[i]!;
        if (changes.get(id) !== null) continue;
        const text = promptText(page.get(id));
        if (text) {
          // All concurrent reads share the deletion order. Once recovered,
          // neither this deletion nor an earlier one can refill the composer.
          pending.unrecovered.splice(0, i + 1);
          return text;
        }
      }
    },
    finish() {
      pending.journals.delete(changes);
      if (!pending.journals.size) reads.delete(sessionId);
    },
  };
}

export function noteMessageChange(sessionId: string, id: string, message: AssistantMessage) {
  for (const changes of reads.get(sessionId)?.journals ?? []) changes.set(id, message);
}

export function noteMessageDeletion(sessionId: string, id: string, removed?: AssistantMessage) {
  const pending = reads.get(sessionId);
  let message = removed;
  let alreadyDeleted = false;
  for (const changes of pending?.journals ?? []) {
    const prior = changes.get(id);
    alreadyDeleted ||= prior === null;
    message ??= prior ?? undefined;
    changes.set(id, null);
  }
  const text = promptText(message);
  if (pending && text) pending.unrecovered.length = 0;
  else if (pending && !message && !alreadyDeleted) pending.unrecovered.push(id);
  return text;
}
