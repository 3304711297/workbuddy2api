import type { RotateMode } from '../api/types';

export interface RotationSummary {
  badgeText: string;
  badgeVariant: 'info' | 'success';
  showCountInput: boolean;
  hintText: string;
}

/** 纯 UI 推导函数：不接触磁盘或 IPC，防止 change 事件发生闪回覆写。 */
export function deriveRotationSummary(mode: RotateMode, accountCount: number): RotationSummary {
  const isMulti = accountCount >= 2;
  let badgeText = '单账号模式';
  let badgeVariant: 'info' | 'success' = 'info';

  if (isMulti) {
    if (mode === 'off') {
      badgeText = '多账号 · 未启用调度';
    } else if (mode === 'failover') {
      badgeText = `多账号 · 限流避让 (${accountCount} 账号)`;
      badgeVariant = 'success';
    } else {
      badgeText = `多账号 · 负载均衡 (${accountCount} 账号)`;
      badgeVariant = 'success';
    }
  }

  const hintText = !isMulti
    ? '当前仅保存 1 个账号，轮换调度无效（N=1 等价原地不动）。请先点击「网页授权登录」添加第二个账号后启用。'
    : mode === 'off'
      ? '当前关闭调度，所有请求固定走「当前活跃」账号。切换活跃账号可在下方账号卡片点击「设为活跃」。'
      : mode === 'failover'
        ? '已开启限流避让：当前账号遇到 429/6004 冷却时，内核自动切换至下一个就绪账号并重试，无需手动干预。'
        : '已开启负载均衡：每 N 次请求在就绪账号间轮流调度，分摊单账号频控压力；遭遇限流同样自动故障转移。';

  return {
    badgeText,
    badgeVariant,
    showCountInput: mode === 'roundrobin',
    hintText,
  };
}
