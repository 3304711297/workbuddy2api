#!/usr/bin/env node
/**
 * WorkBuddy2API 社区反代生态借鉴项目看门巡检脚本。
 *
 * 读取 tools/upstream-sources.json，查询各借鉴仓库默认分支的最新提交，
 * 与本地已记录的基线 SHA 对比，生成 upstream-report.md 并输出 GITHUB_OUTPUT。
 * 纯 Node 内置能力实现，支持在本地与 GitHub Actions 环境直接运行。
 */

import fs from 'node:fs';
import path from 'node:path';
import { execFileSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
export const REPO_ROOT = path.resolve(__dirname, '..');
export const SOURCES_FILE = path.join(REPO_ROOT, 'tools', 'upstream-sources.json');
export const REPORT_PATH = path.join(REPO_ROOT, 'upstream-report.md');

export function getToken() {
  const envTok = process.env.GITHUB_TOKEN || process.env.GH_TOKEN;
  if (envTok && envTok.trim()) {
    return envTok.trim();
  }
  try {
    const out = execFileSync('gh', ['auth', 'token'], {
      stdio: ['ignore', 'pipe', 'ignore'],
      encoding: 'utf8',
      timeout: 5000,
    }).trim();
    if (out) return out;
  } catch {
    // ignore missing gh cli
  }
  return '';
}

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

export async function apiGet(url, token) {
  const headers = {
    'User-Agent': 'WorkBuddy2API-Upstream-Watch',
    Accept: 'application/vnd.github+json',
  };
  if (token) {
    headers.Authorization = `Bearer ${token}`;
  }

  let lastStatus = 0;
  for (let attempt = 0; attempt < 2; attempt += 1) {
    try {
      const resp = await fetch(url, {
        headers,
        signal: AbortSignal.timeout(20000),
      });
      if (resp.ok) {
        const data = await resp.json();
        return [data, resp.status || 200];
      }
      lastStatus = resp.status;
      if (resp.status === 404) {
        return [null, 404];
      }
    } catch {
      lastStatus = 0;
    }
    await sleep(1500 * (attempt + 1));
  }
  return [null, lastStatus];
}

function normalizeApiResponse(rawRes) {
  if (Array.isArray(rawRes) && rawRes.length === 2 && typeof rawRes[1] === 'number') {
    return rawRes;
  }
  if (rawRes === null || rawRes === undefined) {
    return [null, 0];
  }
  return [rawRes, 200];
}

export function lintSources(data) {
  const errors = [];
  if (!data || typeof data !== 'object' || Array.isArray(data)) {
    return ['根节点必须为 JSON 对象'];
  }
  const sources = data.sources;
  if (!sources || typeof sources !== 'object' || Array.isArray(sources) || Object.keys(sources).length === 0) {
    return ["缺少非空的 'sources' 字典"];
  }
  for (const [sid, cfg] of Object.entries(sources)) {
    if (!cfg || typeof cfg !== 'object' || Array.isArray(cfg)) {
      errors.push(`${sid}: 配置项必须为字典`);
      continue;
    }
    if (!cfg.repo) {
      errors.push(`${sid}: 缺少必填字段 'repo'`);
    }
    if (!cfg.last_synced_commit) {
      errors.push(`${sid}: 缺少必填字段 'last_synced_commit'`);
    }
  }
  return errors;
}

export async function checkSource(sid, cfg, token, fetchFn = apiGet) {
  const repo = cfg.repo;
  const lastCommit = (cfg.last_synced_commit || '').trim();
  const lastSha = (cfg.last_synced_sha || '').trim();
  const baseline = (lastSha || lastCommit).slice(0, 8);

  if (cfg.archived) {
    return {
      id: sid,
      name: cfg.name ?? sid,
      repo,
      status: 'archived',
      last_commit: baseline,
      latest_commit: 'N/A',
      commit_msg: '已归档：上游停更，看门移交下游（保留基线作历史溯源）',
      commit_date: '',
      has_update: false,
      compare_url: '',
      absorbed: cfg.absorbed ?? '',
      note: cfg.note ?? '',
    };
  }

  const branch = (cfg.branch || '').trim();
  const url = branch
    ? `https://api.github.com/repos/${repo}/commits/${branch}`
    : `https://api.github.com/repos/${repo}/commits`;

  let [headItem, statusCode] = normalizeApiResponse(await fetchFn(url, token));
  if (Array.isArray(headItem)) {
    headItem = headItem.length > 0 ? headItem[0] : null;
  }

  if (!headItem || typeof headItem !== 'object' || !headItem.sha) {
    let fallbackStatus;
    [headItem, fallbackStatus] = normalizeApiResponse(
      await fetchFn(`https://api.github.com/repos/${repo}/commits`, token)
    );
    if (Array.isArray(headItem)) {
      headItem = headItem.length > 0 ? headItem[0] : null;
    }
    if (fallbackStatus !== 0) {
      statusCode = fallbackStatus;
    }
  }

  if (!headItem || typeof headItem !== 'object' || !headItem.sha) {
    if (statusCode === 404) {
      return {
        id: sid,
        name: cfg.name ?? sid,
        repo,
        status: 'not_found',
        last_commit: baseline,
        latest_commit: 'N/A',
        commit_msg: '上游仓库不可访问 (404 Not Found，疑似删库/转私有；保留基线)',
        commit_date: '',
        has_update: false,
        compare_url: '',
        absorbed: cfg.absorbed ?? '',
        note: cfg.note ?? '',
      };
    }
    return {
      id: sid,
      name: cfg.name ?? sid,
      repo,
      status: 'query_failed',
      last_commit: baseline,
      latest_commit: 'N/A',
      commit_msg: '查询上游失败',
      commit_date: '',
      has_update: false,
      compare_url: '',
      absorbed: cfg.absorbed ?? '',
      note: cfg.note ?? '',
    };
  }

  const latestSha = headItem.sha || '';
  const latestShort = latestSha.slice(0, 8);
  const rawMsg = headItem.commit?.message || '';
  const commitMsg = rawMsg.split(/\r?\n/)[0].slice(0, 65);
  const commitDate = (headItem.commit?.committer?.date || '').slice(0, 10);

  const hasUpdate = Boolean(latestShort && baseline && latestShort !== baseline);
  const compareUrl = hasUpdate ? `https://github.com/${repo}/compare/${baseline}...${latestShort}` : '';

  return {
    id: sid,
    name: cfg.name ?? sid,
    repo,
    status: hasUpdate ? 'updated' : 'current',
    last_commit: baseline,
    latest_commit: latestShort,
    commit_msg: commitMsg,
    commit_date: commitDate,
    has_update: hasUpdate,
    compare_url: compareUrl,
    absorbed: cfg.absorbed ?? '',
    note: cfg.note ?? '',
  };
}

function formatCstTime(date = new Date()) {
  const cst = new Date(date.getTime() + 8 * 3600 * 1000);
  const y = cst.getUTCFullYear();
  const m = String(cst.getUTCMonth() + 1).padStart(2, '0');
  const d = String(cst.getUTCDate()).padStart(2, '0');
  const hh = String(cst.getUTCHours()).padStart(2, '0');
  const mm = String(cst.getUTCMinutes()).padStart(2, '0');
  return `${y}-${m}-${d} ${hh}:${mm}`;
}

const NOTICES_URL = 'https://github.com/3304711297/workbuddy2api/blob/main/THIRD_PARTY_NOTICES.md';

export function buildReportMarkdown({
  nowStr,
  updates = [],
  failures = [],
  notFoundList = [],
}) {
  const reportLines = [
    '# 🔔 WorkBuddy2API 借鉴项目上游更新报告',
    '',
    `> 生成时间：${nowStr}（北京时间） · 配置文件：\`tools/upstream-sources.json\``,
    '>',
    `> **跟进 SOP**：仅列出**有新提交**的活跃仓库；审查对应上游的新提交 Diff 是否有可借鉴机制。**每次吸收新改动落地时，必须同步更新 [\`THIRD_PARTY_NOTICES.md\`](${NOTICES_URL}) 的对应来源、借鉴项、提交哈希与落点说明**，并推进 \`tools/upstream-sources.json\` 中对应条目的 \`last_synced_commit\` / \`last_synced_sha\` 后推 \`main\`。无待跟进项且全部查询成功时，CI 会自动关闭本 Issue。`,
    '>',
    `> **溯源与归档**：历史已吸收内容、已归档仓库及 404 仓库统一维护于 [\`THIRD_PARTY_NOTICES.md\`](${NOTICES_URL})，本报告不再重复展示无新提交仓库与已吸收明细。`,
  ];
  if (failures.length > 0) {
    reportLines.push(
      `>\n> ⚠️ **注意**：本次巡检有 ${failures.length} 项上游仓库查询异常（受网络抖动或 GitHub API 限额影响），已标记为降级巡检并保留既有基线。`
    );
  }
  if (notFoundList.length > 0) {
    reportLines.push(
      `>\n> ℹ️ **说明**：检测到 ${notFoundList.length} 项活跃仓库返回 404 Not Found（疑似删库、更名或设为私有）；请核实后将其迁入 [\`THIRD_PARTY_NOTICES.md\`](${NOTICES_URL}) 的归档/404 名录，并从 \`tools/upstream-sources.json\` 移除。`
    );
  }

  if (updates.length > 0) {
    reportLines.push('');
    reportLines.push('## 概览（仅含新提交）');
    reportLines.push('');
    reportLines.push('| 项目 / 借鉴源 | 仓库 | 本地基线 | 上游最新 | 状态 |');
    reportLines.push('|---------------|------|----------|----------|------|');
    for (const r of updates) {
      reportLines.push(`| ${r.name} | \`${r.repo}\` | \`${r.last_commit}\` | \`${r.latest_commit}\` | 🔴 有新提交 |`);
    }

    reportLines.push('');
    reportLines.push('## 明细与对比链接');
    reportLines.push('');
    for (const r of updates) {
      reportLines.push(`### ${r.name} (\`${r.repo}\`)`);
      reportLines.push('');
      reportLines.push(`- 上游最新：**\`${r.latest_commit}\`**（${r.commit_date}）${r.commit_msg}`);
      reportLines.push(`- 本地基线：\`${r.last_commit}\``);
      reportLines.push(`- 变更对比：${r.compare_url}`);
      reportLines.push(
        `- 跟进方式：审查 Diff；**若吸收新改动，必须同步更新 [\`THIRD_PARTY_NOTICES.md\`](${NOTICES_URL}) 相关内容**，并将 \`tools/upstream-sources.json\` 中该项的 \`last_synced_commit\` / \`last_synced_sha\` 推进为 \`${r.latest_commit}\` 后提交推送。`
      );
      reportLines.push('');
    }
  } else {
    reportLines.push('');
    reportLines.push('本次巡检无活跃仓库产生新提交。');
    reportLines.push('');
  }

  if (failures.length > 0) {
    reportLines.push('## 查询异常（降级保留，未自动收口）');
    reportLines.push('');
    for (const r of failures) {
      reportLines.push(`- \`${r.repo}\`（本地基线 \`${r.last_commit}\`）：查询上游失败，保持当前基线。`);
    }
    reportLines.push('');
  }

  if (notFoundList.length > 0) {
    reportLines.push('## 新发现 404 仓库（待核实并迁入 THIRD_PARTY_NOTICES.md）');
    reportLines.push('');
    for (const r of notFoundList) {
      reportLines.push(`- \`${r.repo}\`（本地基线 \`${r.last_commit}\`）：返回 404 Not Found，请核实后登记至 [\`THIRD_PARTY_NOTICES.md\`](${NOTICES_URL}) §7.2 并从 \`tools/upstream-sources.json\` 移除。`);
    }
    reportLines.push('');
  }

  const footerParts = [`**待跟进项目数：${updates.length}**`];
  if (failures.length > 0) {
    footerParts.push(`**查询失败数：${failures.length}**`);
  }
  if (notFoundList.length > 0) {
    footerParts.push(`**新 404 待迁出：${notFoundList.length}**`);
  }
  reportLines.push('---');
  reportLines.push(footerParts.join(' · '));

  return reportLines.join('\n');
}

export async function main(argv = process.argv.slice(2)) {
  const data = JSON.parse(fs.readFileSync(SOURCES_FILE, 'utf8'));
  if (argv.includes('--lint')) {
    const errs = lintSources(data);
    if (errs.length > 0) {
      for (const e of errs) {
        process.stderr.write(`❌ ${e}\n`);
      }
      return 1;
    }
    console.log(`✅ upstream-sources.json 校验通过：共 ${Object.keys(data.sources || {}).length} 个借鉴源。`);
    return 0;
  }

  const sources = data.sources || {};
  const token = getToken();
  const nowStr = formatCstTime();
  console.log(`=== 开始巡检 ${Object.keys(sources).length} 个反代生态借鉴仓库（北京时间：${nowStr}）===`);

  const results = [];
  const updates = [];
  const notFoundList = [];
  const failures = [];
  const archivedList = [];

  for (const [sid, cfg] of Object.entries(sources)) {
    const res = await checkSource(sid, cfg, token);
    results.push(res);
    let icon;
    if (res.has_update) {
      updates.push(res);
      icon = '🔴';
    } else if (res.status === 'archived') {
      archivedList.push(res);
      icon = '🗄️';
    } else if (res.status === 'not_found') {
      notFoundList.push(res);
      icon = '⚠️';
    } else if (res.status === 'query_failed') {
      failures.push(res);
      icon = '⚠️';
    } else {
      icon = '✅';
    }
    console.log(`${icon} [${res.name}] ${res.repo}: ${res.last_commit} -> ${res.latest_commit} (${res.commit_msg})`);
  }

  console.log(
    `\n巡检结束：共发现 ${updates.length} 项存在上游新提交待评估，${notFoundList.length} 项仓库 404 挂起，${failures.length} 项查询失败，${archivedList.length} 项已归档。`
  );

  const report = buildReportMarkdown({
    nowStr,
    updates,
    failures,
    notFoundList,
  });

  fs.writeFileSync(REPORT_PATH, report, 'utf8');

  const ghOutput = process.env.GITHUB_OUTPUT;
  if (ghOutput) {
    const out = [
      `has_updates=${updates.length > 0 ? 'true' : 'false'}`,
      `update_count=${updates.length}`,
      `has_query_failures=${failures.length > 0 ? 'true' : 'false'}`,
      `query_failure_count=${failures.length}`,
      `has_not_found=${notFoundList.length > 0 ? 'true' : 'false'}`,
      `not_found_count=${notFoundList.length}`,
      '',
    ].join('\n');
    fs.appendFileSync(ghOutput, out, 'utf8');
  }

  return 0;
}

if (process.argv[1] && path.resolve(process.argv[1]) === __filename) {
  main()
    .then((code) => {
      process.exitCode = code;
    })
    .catch((err) => {
      console.error(err);
      process.exitCode = 1;
    });
}
