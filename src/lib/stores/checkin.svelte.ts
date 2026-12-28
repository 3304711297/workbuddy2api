import { invokeTauri } from '../api/tauri';
import type { CheckinAllResult } from '../api/types';
import { createSeq } from '../domain/guards';
import { toast } from './toast.svelte.ts';

let pending = $state(false);
let lastResult = $state<CheckinAllResult | null>(null);
let lastRunAt = $state<number | null>(null);
let lastAuto = $state(false);

const runSeq = createSeq();

function prefixLabel(auto: boolean): string {
  return auto ? '启动自动签到' : '一键签到';
}

function toastSummary(res: CheckinAllResult, auto: boolean): void {
  const total = res.total ?? res.results?.length ?? 0;
  const claimed = res.claimed ?? 0;
  const already = res.already_claimed ?? 0;
  const ended = res.event_ended ?? 0;
  const failed = res.failed ?? 0;
  const prefix = prefixLabel(auto);

  if (total === 0) {
    toast.push(`${prefix}：没有可签到的账号`, 'info');
    return;
  }
  if (failed === 0) {
    const parts: string[] = [];
    if (claimed > 0) parts.push(`${claimed} 个成功`);
    if (already > 0) parts.push(`${already} 个今日已签`);
    if (ended > 0) parts.push(`${ended} 个活动已结束`);
    toast.push(`${prefix}完成：${parts.join('，') || '无变化'}`, claimed > 0 ? 'success' : 'info');
    return;
  }
  const parts = [`成功 ${claimed}`, `已签 ${already}`];
  if (ended > 0) parts.push(`活动结束 ${ended}`);
  parts.push(`失败 ${failed}`);
  toast.push(`${prefix}完成：${parts.join('，')}`, 'warning');
}

export const checkin = {
  get pending(): boolean {
    return pending;
  },

  get lastResult(): CheckinAllResult | null {
    return lastResult;
  },

  get lastRunAt(): number | null {
    return lastRunAt;
  },

  get lastAuto(): boolean {
    return lastAuto;
  },

  async claimAll(
    port: number,
    opts: { auto?: boolean } = {}
  ): Promise<CheckinAllResult | null> {
    if (pending) return null;
    const auto = Boolean(opts.auto);
    const seq = runSeq.next();
    pending = true;
    try {
      const res = await invokeTauri<CheckinAllResult>('proxy_checkin_claim_all', { port });
      if (!runSeq.isCurrent(seq)) return null;
      if (!res || res.ok === false) {
        const msg = res?.error || '未知错误';
        toast.push(`${prefixLabel(auto)}失败: ${msg}`, auto ? 'warning' : 'error');
        return null;
      }
      lastResult = res;
      lastRunAt = Date.now();
      lastAuto = auto;
      toastSummary(res, auto);
      return res;
    } catch (err) {
      if (runSeq.isCurrent(seq)) {
        toast.push(
          `${prefixLabel(auto)}失败: ${String(err)}`,
          auto ? 'warning' : 'error'
        );
      }
      return null;
    } finally {
      if (runSeq.isCurrent(seq)) pending = false;
    }
  },

  clear(): void {
    runSeq.invalidate();
    pending = false;
    lastResult = null;
    lastRunAt = null;
    lastAuto = false;
  },

  resetForTest(): void {
    this.clear();
  },
};
