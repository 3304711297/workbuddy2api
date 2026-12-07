export interface SeqTracker {
  next: () => number;
  isCurrent: (seq: number) => boolean;
  invalidate: () => number;
}

/** 请求序号守卫：丢弃早发出、晚返回的陈旧异步结果。 */
export function createSeq(): SeqTracker {
  let seq = 0;
  return {
    next() {
      seq += 1;
      return seq;
    },
    isCurrent(token: number) {
      return token === seq;
    },
    invalidate() {
      seq += 1;
      return seq;
    },
  };
}

export interface SingleFlightRunner {
  run: <T>(fn: () => Promise<T>) => Promise<T>;
  busy: () => boolean;
}

/** 单飞守卫：并发触发同一异步任务时复用在途 Promise，防止请求堆积。 */
export function createSingleFlight(): SingleFlightRunner {
  let inflight: Promise<unknown> | null = null;
  return {
    run<T>(fn: () => Promise<T>): Promise<T> {
      if (inflight) return inflight as Promise<T>;
      const p = (async () => await fn())().finally(() => {
        inflight = null;
      });
      inflight = p;
      return p;
    },
    busy() {
      return inflight !== null;
    },
  };
}
