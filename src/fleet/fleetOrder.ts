/** Merge wall-clock events while preserving durable order within each session. */
export const orderFleetEvents = <T extends { at: number; sessionId?: string; orderKey?: bigint }>(events: readonly T[]): T[] => {
  const following: number[][] = events.map(() => []);
  const blocked = events.map(() => false);
  const bySession = new Map<string, number[]>();

  events.forEach((event, index) => {
    if (event.sessionId === undefined || event.orderKey === undefined) return;
    const indexes = bySession.get(event.sessionId) ?? [];
    indexes.push(index);
    bySession.set(event.sessionId, indexes);
  });

  for (const indexes of bySession.values()) {
    indexes.sort((a, b) => {
      const first = events[a]!.orderKey!;
      const second = events[b]!.orderKey!;
      return first < second ? -1 : first > second ? 1 : a - b;
    });
    for (let index = 1; index < indexes.length; index += 1) {
      following[indexes[index - 1]!]!.push(indexes[index]!);
      blocked[indexes[index]!] = true;
    }
  }

  const remaining = new Set(events.map((_, index) => index));
  const ordered: T[] = [];
  while (remaining.size > 0) {
    let next: number | undefined;
    for (const index of remaining) {
      if (blocked[index]) continue;
      if (next === undefined || events[index]!.at < events[next]!.at || (events[index]!.at === events[next]!.at && index < next)) {
        next = index;
      }
    }
    if (next === undefined) throw new Error('Fleet event ordering contains a cycle');
    remaining.delete(next);
    ordered.push(events[next]!);
    for (const index of following[next]!) blocked[index] = false;
  }
  return ordered;
};
