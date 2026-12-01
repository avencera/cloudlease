// one shared ticker keeps every relative timestamp on the page in step and
// avoids one interval per row on a long queue list
let unixSeconds = $state(Math.floor(Date.now() / 1000));
let readers = 0;
let timer: number | undefined;

export function nowUnixSeconds(): number {
  return unixSeconds;
}

export function startClock(): () => void {
  readers += 1;
  timer ??= window.setInterval(() => {
    unixSeconds = Math.floor(Date.now() / 1000);
  }, 15_000);

  return () => {
    readers -= 1;
    if (readers > 0 || timer === undefined) return;

    window.clearInterval(timer);
    timer = undefined;
  };
}
