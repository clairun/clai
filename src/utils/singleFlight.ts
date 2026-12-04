export type RefreshSource = 'explicit' | 'interval';

type Flight = { current: Promise<void>; trailing?: Promise<void> };

/** Busy polls are skipped. Explicit refreshes wait for one fresh read per key. */
export function createSingleFlight() {
  const flights = new Map<string, Flight>();

  function start(key: string, load: () => Promise<void>): Promise<void> {
    const current = Promise.resolve().then(load).finally(() => {
      if (!flight.trailing) flights.delete(key);
    });
    const flight: Flight = { current };
    flights.set(key, flight);
    return current;
  }

  return (key: string, load: () => Promise<void>, source: RefreshSource = 'explicit'): Promise<void> => {
    const flight = flights.get(key);
    if (!flight) return start(key, load);
    if (source === 'interval') return flight.current;

    const refresh = () => start(key, load);
    return flight.trailing ??= flight.current.then(refresh, refresh);
  };
}
