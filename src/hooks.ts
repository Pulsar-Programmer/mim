import { useCallback, useEffect, useRef, useState } from "react";

const cache = new Map<string, unknown>();

/**
 * Stale-while-revalidate: shows the last result for `key` instantly when a
 * view remounts, then refreshes in the background.
 */
export function useCached<T>(
  key: string,
  fetch: () => Promise<T>,
  onError: (m: string) => void
): [T | undefined, () => Promise<boolean>] {
  const [state, setState] = useState<{ key: string; data?: T }>(() => ({
    key,
    data: cache.get(key) as T | undefined,
  }));
  const request = useRef(0);
  const reload = useCallback(() => {
    const id = ++request.current;
    return fetch()
      .then((d) => {
        if (id === request.current) {
          cache.set(key, d);
          setState({ key, data: d });
        }
        return true;
      })
      .catch((e) => {
        if (id === request.current) onError(String(e));
        return false;
      });
    // fetch is an inline closure; the key identifies it
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [key, onError]);
  useEffect(() => {
    reload();
  }, [reload]);
  // on a key switch, show that key's cached value rather than the previous key's
  const data = state.key === key ? state.data : (cache.get(key) as T | undefined);
  return [data, reload];
}

/** Two-click guard: first click arms `key` for 3s, the second runs it. */
export function useConfirm(notify: (m: string) => void, after?: () => void) {
  const [armed, setArmed] = useState<{ key: string } | null>(null);
  const running = useRef(false);
  function disarm(key: string) {
    setArmed((current) => (current?.key === key ? null : current));
  }
  async function confirm(key: string, run: () => string | void | Promise<string | void>) {
    if (running.current) return;
    if (armed?.key !== key) {
      const next = { key };
      setArmed(next);
      setTimeout(() => setArmed((current) => (current === next ? null : current)), 3000);
      return;
    }
    running.current = true;
    setArmed(null);
    try {
      const message = await run();
      if (message !== undefined) notify(message);
    } catch (e) {
      notify(String(e));
    } finally {
      running.current = false;
    }
    after?.();
  }
  return { armed: armed?.key ?? null, confirm, disarm };
}
