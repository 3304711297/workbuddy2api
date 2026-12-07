export interface ConfirmOptions {
  title?: string;
  message: string;
  confirmText?: string;
  cancelText?: string;
  danger?: boolean;
}

export interface ConfirmState {
  open: boolean;
  title: string;
  message: string;
  confirmText: string;
  cancelText: string;
  danger: boolean;
}

let state = $state<ConfirmState>({
  open: false,
  title: '确认操作',
  message: '',
  confirmText: '确认',
  cancelText: '取消',
  danger: false,
});

let pendingResolver: ((result: boolean) => void) | null = null;

function settlePending(result: boolean): void {
  const resolve = pendingResolver;
  pendingResolver = null;
  if (resolve) {
    resolve(result);
  }
}

export const confirm = {
  get state(): ConfirmState {
    return state;
  },

  ask(opts: ConfirmOptions): Promise<boolean> {
    if (pendingResolver) {
      settlePending(false);
    }

    state.open = true;
    state.title = opts.title ?? '确认操作';
    state.message = opts.message;
    state.confirmText = opts.confirmText ?? '确认';
    state.cancelText = opts.cancelText ?? '取消';
    state.danger = Boolean(opts.danger);

    return new Promise<boolean>((resolve) => {
      pendingResolver = resolve;
    });
  },

  resolve(result: boolean): void {
    state.open = false;
    settlePending(result);
  },
};
