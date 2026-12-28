import { describe, expect, test } from 'vitest';
import {
  computeTagCounts,
  describeRegionalMultipliers,
  filterModelTags,
  getModelMultiplierInfo,
  getMultiplierNum,
  getNextWindowBoundaryDelayMs,
  isNightWindowNow,
  resolveBadgeAppearance,
  sortModels,
} from '../../src/lib/domain/models';

describe('models 夜间窗口与三态倍率计算', () => {
  test('isNightWindowNow 严格按北京时间 23:00–08:00 判定', () => {
    // 23:00 CST = 15:00 UTC
    expect(isNightWindowNow(new Date('2026-12-06T15:00:00Z'))).toBe(true);
    // 07:59 CST = 23:59 UTC
    expect(isNightWindowNow(new Date('2026-12-06T23:59:00Z'))).toBe(true);
    // 08:00 CST = 00:00 UTC
    expect(isNightWindowNow(new Date('2026-12-06T00:00:00Z'))).toBe(false);
    // 22:59 CST = 14:59 UTC
    expect(isNightWindowNow(new Date('2026-12-06T14:59:00Z'))).toBe(false);
  });

  test('getNextWindowBoundaryDelayMs 对齐下一个临界点并至少带 1000ms 缓冲', () => {
    const d = getNextWindowBoundaryDelayMs(new Date('2026-12-06T14:59:30Z')); // 距 15:00 UTC 30s
    expect(d).toBe(31_000);
    const min = getNextWindowBoundaryDelayMs(new Date('2026-12-06T15:00:00Z'));
    expect(min).toBeGreaterThanOrEqual(1000);
  });

  test('getMultiplierNum 区分 0（免费）与 null（未知，绝不返回 -1）', () => {
    const day = new Date('2026-12-06T04:00:00Z'); // 12:00 CST
    expect(getMultiplierNum({ credits: '—' }, day)).toBeNull();
    expect(getMultiplierNum({ credits: undefined }, day)).toBeNull();
    expect(getMultiplierNum({ credits: '未知' }, day)).toBeNull();
    expect(getMultiplierNum({ credits: '0' }, day)).toBe(0);
    expect(getMultiplierNum({ credits: '1.5x' }, day)).toBe(1.5);
  });

  test('夜间窗口下夜间免费模型 effective=0 且状态为 night_free，夜间折扣模型状态为 night_discount', () => {
    const night = new Date('2026-12-06T16:00:00Z'); // 00:00 CST
    const day = new Date('2026-12-06T06:00:00Z'); // 14:00 CST

    const freeModel = { credits: '2.0x', tags: ['夜间免费', '双端'] };
    expect(getModelMultiplierInfo(freeModel, night)).toMatchObject({
      base: 2.0,
      effective: 0,
      effectiveRateStatus: 'night_free',
    });
    expect(getModelMultiplierInfo(freeModel, day)).toMatchObject({
      base: 2.0,
      effective: 2.0,
      effectiveRateStatus: 'normal',
    });

    const discModel = { credits: '1.5x', tags: ['夜间折扣'] };
    expect(getModelMultiplierInfo(discModel, night)).toMatchObject({
      base: 1.5,
      effective: 1.5,
      effectiveRateStatus: 'night_discount',
    });
  });

  test('sortModels 在升序与降序下都将未知倍率置底，升序时 0x 在正倍率之前', () => {
    const day = new Date('2026-12-06T06:00:00Z');
    const items = [
      { id: 'u1', credits: '—', tags: [] },
      { id: 'm2', credits: '2x', tags: [] },
      { id: 'hy3', credits: '0', tags: [] },
      { id: 'm1', credits: '0.5x', tags: [] },
    ];

    const asc = sortModels(items, 'credits', 'asc', day).map((x) => x.id);
    expect(asc).toEqual(['hy3', 'm1', 'm2', 'u1']);

    const desc = sortModels(items, 'credits', 'desc', day).map((x) => x.id);
    expect(desc).toEqual(['m2', 'm1', 'hy3', 'u1']);
  });

  test('filterModelTags 仅剔除 craft 技术标签，保留全部来源与动态业务标签', () => {
    expect(filterModelTags(['craft', ' Craft ', 'CodeBuddy', 'WorkBuddy', '双端', '夜间免费', '独家优惠'])).toEqual([
      'CodeBuddy',
      'WorkBuddy',
      '双端',
      '夜间免费',
      '独家优惠',
    ]);
  });

  test('resolveBadgeAppearance 透传上游合法 hex 色彩', () => {
    const res = resolveBadgeAppearance(
      '独家优惠',
      { badges: [{ text: '独家优惠', color: '#ff5500', kind: 'exclusive' }] },
      false
    );
    expect(res.customHexColor).toBe('#ff5500');
    expect(res.text).toContain('独家优惠');
  });

  test('computeTagCounts 按 需授权/双端/国内版/国际版 顺序排列且 resolveBadgeAppearance 区分区域语义', () => {
    const list = [
      { tags: ['国际版', '夜间免费'], availability: 'available' },
      { tags: ['国内版'], availability: 'unavailable' },
      { tags: ['双端'], availability: 'available' },
      { tags: ['国际版'], availability: 'available' },
    ];
    expect(computeTagCounts(list)).toEqual([
      { tag: '需授权', count: 1 },
      { tag: '双端', count: 1 },
      { tag: '国内版', count: 1 },
      { tag: '国际版', count: 2 },
      { tag: '夜间免费', count: 1 },
    ]);
    expect(resolveBadgeAppearance('国际版', null, false)).toMatchObject({
      variant: 'intl',
      text: '国际版',
      active: true,
    });
    expect(resolveBadgeAppearance('国内版', null, false)).toMatchObject({
      variant: 'cn',
      text: '国内版',
      active: false,
    });
    expect(resolveBadgeAppearance('双端', null, false)).toMatchObject({
      variant: 'dual',
      text: '双端',
      active: true,
    });
  });

  test('describeRegionalMultipliers 在双端倍率或夜间优惠不同时同时返回国内与国际两项', () => {
    const night = new Date('2026-12-06T16:00:00Z'); // 00:00 CST

    // 双端倍率不同且仅国内版带夜间免费：国际版绝不得被误标为夜间免费
    const diff = describeRegionalMultipliers(
      {
        credits: '0.5x',
        credits_cn: '0.5x',
        credits_intl: '1.5x',
        tags: ['双端', '夜间免费'],
        tags_cn: ['国内版', '夜间免费'],
        tags_intl: ['国际版'],
      },
      night
    );
    expect(diff.isSplit).toBe(true);
    expect(diff.entries).toHaveLength(2);
    expect(diff.entries[0].label).toBe('国内');
    expect(diff.entries[0].display.primaryText).toBe('免费 (0.00x)');
    expect(diff.entries[1].label).toBe('国际');
    expect(diff.entries[1].display.primaryText).toBe('1.5x');
    expect(diff.entries[1].display.secondaryText).toBeNull();

    // 双端数值等价（如 0.5x 与 0.50x）且无优惠差异时合并展示单行
    const same = describeRegionalMultipliers(
      {
        credits: '0.5x',
        credits_cn: '0.5x',
        credits_intl: '0.50x',
        tags: ['双端'],
        tags_cn: ['国内版'],
        tags_intl: ['国际版'],
      },
      night
    );
    expect(same.isSplit).toBe(false);
    expect(same.entries).toHaveLength(1);
    expect(same.entries[0].display.title).toContain('双端一致');

    // 单端缺少倍率（—）而另一端有明确倍率时仍需并列展示
    const partialUnknown = describeRegionalMultipliers(
      {
        credits: '—',
        credits_cn: '—',
        credits_intl: '1.2x',
        tags: ['双端'],
      },
      night
    );
    expect(partialUnknown.isSplit).toBe(true);
    expect(partialUnknown.entries[0].display.primaryText).toBe('—');
    expect(partialUnknown.entries[1].display.primaryText).toBe('1.2x');
  });
});
