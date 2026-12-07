export type ToastType = 'info' | 'success' | 'warning' | 'error';

export interface ToastItem {
  id: number;
  message: string;
  type: ToastType;
  leaving: boolean;
}

interface ToastTimers {
  leaveTimer: ReturnType<typeof setTimeout>;
  removeTimer: ReturnType<typeof setTimeout>;
}

const FADE_START_MS = 3000;
const REMOVE_DELAY_MS = 200;

let nextId = 0;
let list = $state<ToastItem[]>([]);
const timers = new Map<number, ToastTimers>();

function clearItemTimers(id: number): void {
  const entry = timers.get(id);
  if (!entry) return;
  clearTimeout(entry.leaveTimer);
  clearTimeout(entry.removeTimer);
  timers.delete(id);
}

function removeById(id: number): void {
  clearItemTimers(id);
  list = list.filter((item) => item.id !== id);
}

export const toast = {
  get list(): ToastItem[] {
    return list;
  },

  push(message: string, type: ToastType = 'info'): number {
    const id = ++nextId;
    list.push({
      id,
      message: String(message ?? ''),
      type,
      leaving: false,
    });

    const leaveTimer = setTimeout(() => {
      const target = list.find((item) => item.id === id);
      if (target) {
        target.leaving = true;
      }
    }, FADE_START_MS);

    const removeTimer = setTimeout(() => {
      removeById(id);
    }, FADE_START_MS + REMOVE_DELAY_MS);

    timers.set(id, { leaveTimer, removeTimer });
    return id;
  },

  dismiss(id: number): void {
    removeById(id);
  },

  clear(): void {
    for (const id of [...timers.keys()]) {
      clearItemTimers(id);
    }
    list = [];
  },
};
