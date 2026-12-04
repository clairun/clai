import { describe, expect, it, vi } from 'vitest';
import { createSingleFlight } from './singleFlight';

function pending() {
  let finish!: () => void;
  const promise = new Promise<void>((resolve) => { finish = resolve; });
  return { promise, finish };
}

describe('single-flight refresh', () => {
  it('drops every overlapping interval tick without adding a trailing read', async () => {
    const refresh = createSingleFlight();
    const slow = pending();
    const read = vi.fn(() => slow.promise);
    const first = refresh('a', read, 'interval');
    for (let tick = 0; tick < 10; tick++) refresh('a', read, 'interval');
    slow.finish();
    await first;
    expect(read).toHaveBeenCalledTimes(1);
    await refresh('a', read, 'interval');
    expect(read).toHaveBeenCalledTimes(2);
  });

  it('shares one trailing read and waits for it, including during the next flight', async () => {
    const refresh = createSingleFlight();
    const slow = pending();
    const fresh = pending();
    const read = vi.fn<() => Promise<void>>()
      .mockReturnValueOnce(slow.promise).mockReturnValueOnce(fresh.promise).mockResolvedValue(undefined);
    const first = refresh('a', read, 'interval');
    const second = refresh('a', read);
    expect(refresh('a', read)).toBe(second);
    const settled = vi.fn();
    void second.then(settled);
    await Promise.resolve();
    expect(read).toHaveBeenCalledTimes(1);
    slow.finish();
    await first;
    await Promise.resolve();
    expect(read).toHaveBeenCalledTimes(2);
    expect(settled).not.toHaveBeenCalled();
    const third = refresh('a', read);
    expect(refresh('a', read)).toBe(third);
    fresh.finish();
    await third;
    expect(settled).toHaveBeenCalledOnce();
    expect(read).toHaveBeenCalledTimes(3);
  });

  it('runs a queued refresh after a rejection and releases the key after a thrown error', async () => {
    const refresh = createSingleFlight();
    const first = refresh('a', () => Promise.reject(new Error('rejected')));
    const second = refresh('a', () => { throw new Error('thrown'); });
    await expect(first).rejects.toThrow('rejected');
    await expect(second).rejects.toThrow('thrown');
    const read = vi.fn(async () => {});
    await refresh('a', read, 'interval');
    expect(read).toHaveBeenCalledOnce();
  });

  it('reads B while A is busy and queues a return to A behind its own read', async () => {
    const refresh = createSingleFlight();
    const slow = pending();
    const readA = vi.fn(() => slow.promise);
    const first = refresh('a', readA);
    const readB = vi.fn(async () => {});
    const other = refresh('b', readB);
    const returning = refresh('a', readA);
    await other;
    expect(readB).toHaveBeenCalledOnce();
    expect(readA).toHaveBeenCalledOnce();
    slow.finish();
    await Promise.all([first, returning]);
    expect(readA).toHaveBeenCalledTimes(2);
  });
});
