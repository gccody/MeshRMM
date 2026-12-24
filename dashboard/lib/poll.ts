// Runs `read` every `ms` until the returned function is called, each wait
// starting once the read before it ended. A read that fails is only tried
// again: one lost request doesn't stop a page following something.
export function pollEvery(ms: number, read: () => Promise<unknown>): () => void {
  let timer: ReturnType<typeof setTimeout> | undefined;
  let stopped = false;
  const wait = () => {
    if (!stopped) timer = setTimeout(() => void read().then(wait, wait), ms);
  };
  wait();
  return () => {
    stopped = true;
    clearTimeout(timer);
  };
}
