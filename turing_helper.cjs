/**
 * turing_helper.js — 从本机 WorkBuddy 桌面端自带的 Turing Shield SDK 取得设备风控 Token。
 *
 * 用途：workbuddy2api（Python 网关）需要给后端请求注入 `X-Device-Token` 头，
 * 否则敏感请求（签到 / 对话）会被上游风控识别为「非真实客户端」。设备 Token 由桌面端
 * 的 TuringShieldSDK 原生桥接生成，本脚本是 Python 侧调用该原生模块的桥梁。
 *
 * 输出（stdout，单行 JSON）：{"token": "v3:AAAA..."}；失败仅向 stderr 写错误并返回非 0。
 *
 * **SDK 目录自动发现（不写死）**：不同用户把 WorkBuddy 桌面端装在不同位置，本脚本按
 * 以下顺序查找 turing-sdk 目录（含 index.cjs 入口 + 官方 SDK 强特征）：
 *   1. 环境变量 WORKBUDDY_TURING_SDK_DIR（用户显式信任：入口 index.cjs 存在即可，可指向
 *      turing-sdk 目录或桌面端安装基目录）
 *   2. %LOCALAPPDATA% / %APPDATA% / %ProgramFiles% / %ProgramFiles(x86)% / %USERPROFILE% /
 *      %HOME% 下的 WorkBuddy 或 workbuddy 目录（严格特征校验）
 *   3. 各盘根目录扫描：默认关闭；仅在显式设置 WORKBUDDY_TURING_DRIVES 时启用（严格特征校验）
 *
 * 供应链加固（严格特征 = index.cjs 入口 + [turing_sdk.node 且 package.json 含 turing 标识，
 * 或 TuringShieldSDK.dll]），防止"目录恰好有个 index.cjs/package.json 就被 require 执行"。
 *
 * 其余可覆盖的环境变量：
 *   WORKBUDDY_TURING_CHANNEL_ID  channelId（桌面端 product.json 中 turingSdk.channelId，默认 109144）
 *   WORKBUDDY_TURING_PRODUCT_NAME 产品名（默认 WorkBuddy）
 *   WORKBUDDY_TURING_VERSION      产品版本（默认 2.0.0）
 *   WORKBUDDY_TURING_DRIVES       参与扫描的盘符列表，逗号分隔（默认空 = 不扫描盘根）
 */
"use strict";
const path = require("node:path");
const fs = require("node:fs");

// 已知的 SDK 相对路径（相对于桌面端安装基目录）
const REL_SDK_PATHS = [
  "resources/app.asar.unpacked/native/turing-sdk",
  "resources/native/turing-sdk",
];

// 查找 turing[_-]?sdk*.node 原生绑定文件（根目录或 build/Release 子目录）
function findNativeNode(dir) {
  const scanDirs = [dir, path.join(dir, "build", "Release")];
  for (const d of scanDirs) {
    try {
      const ents = fs.readdirSync(d).sort();
      const hit = ents.find((n) => /^turing[_-]?sdk.*\.node$/i.test(n));
      if (hit) return path.join(d, hit);
    } catch (_) {
      // ignore missing subdir
    }
  }
  return null;
}

// SDK 目录校验：优先 index.cjs；缺失时允许回落到裸 turing[_-]?sdk*.node。
// strict=true（自动发现）：必须满足官方 SDK 强特征（TuringShieldSDK.dll 或 package.json 含 turing 标识），
//   且无 index.cjs 时必须含 turing[_-]?sdk*.node，防止任意目录/伪造 .node 被 require 执行。
// strict=false（仅用于用户显式 WORKBUDDY_TURING_SDK_DIR 路径）：存在 index.cjs 或 turing[_-]?sdk*.node 即接受。
function looksLikeSdk(dir, strict) {
  try {
    const ents = fs.readdirSync(dir);
    const has = (re) => ents.some((n) => re.test(n));
    const hasIndex = has(/^index\.cjs$/i);
    const nativeNode = findNativeNode(dir);
    const hasNative = Boolean(nativeNode);
    if (!hasIndex && !hasNative) return false;
    if (!strict) return true;
    // 原生模块/DLL 可能在根目录，也可能在 build/Release 子目录（桌面端实际布局）
    const scanDirs = [dir, path.join(dir, "build", "Release")];
    const hasIn = (d, re) => {
      try {
        return fs.readdirSync(d).some((n) => re.test(n));
      } catch (_) {
        return false;
      }
    };
    let pkgOk = false;
    try {
      const pkg = JSON.parse(fs.readFileSync(path.join(dir, "package.json"), "utf8"));
      pkgOk = /turing/i.test(String(pkg.name || "")) || /turing/i.test(String(pkg.description || ""));
    } catch (_) {
      pkgOk = false;
    }
    const hasOfficialDll = scanDirs.some((d) => hasIn(d, /^TuringShieldSDK\.dll$/i));
    return (hasNative && pkgOk) || hasOfficialDll;
  } catch (_) {
    return false;
  }
}

function versionTuple(name) {
  const parts = String(name || "").match(/\d+/g);
  return parts ? parts.map((n) => parseInt(n, 10)) : [0];
}

function compareVersionDesc(a, b) {
  const va = versionTuple(a);
  const vb = versionTuple(b);
  const len = Math.max(va.length, vb.length);
  for (let i = 0; i < len; i += 1) {
    const da = va[i] || 0;
    const db = vb[i] || 0;
    if (da !== db) return db - da;
  }
  return String(b).localeCompare(String(a));
}

function listSortedVersionDirs(parent, prefixFilter) {
  try {
    return fs.readdirSync(parent, { withFileTypes: true })
      .filter((ent) => {
        if (!ent.isDirectory()) return false;
        if (ent.name.startsWith(".")) return false;
        if (prefixFilter && !ent.name.toLowerCase().startsWith(prefixFilter)) return false;
        return true;
      })
      .map((ent) => ent.name)
      .sort(compareVersionDesc)
      .map((name) => path.join(parent, name));
  } catch (_) {
    return [];
  }
}

function countTopLevelVariantKeys(raw) {
  let i = 0;
  let depth = 0;
  let count = 0;
  const skipWs = () => {
    while (i < raw.length && /\s/.test(raw[i])) i += 1;
  };
  while (i < raw.length) {
    const ch = raw[i];
    if (ch === "\"") {
      const start = i;
      i += 1;
      while (i < raw.length) {
        if (raw[i] === "\\") {
          i += 2;
          continue;
        }
        if (raw[i] === "\"") {
          i += 1;
          break;
        }
        i += 1;
      }
      if (depth === 1) {
        const token = raw.slice(start, i);
        skipWs();
        if (raw[i] === ":") {
          let decoded;
          try {
            decoded = JSON.parse(token);
          } catch (_) {
            return -1;
          }
          if (decoded === "variant") count += 1;
        }
      }
      continue;
    }
    if (ch === "{" || ch === "[") depth += 1;
    else if (ch === "}" || ch === "]") {
      depth -= 1;
      if (depth < 0) return -1;
    }
    i += 1;
  }
  return depth === 0 ? count : -1;
}

function inspectSdkVariant(dir) {
  const candidates = [
    path.join(dir, "build", "Release", "turing-sdk-variant.json"),
    path.join(dir, "turing-sdk-variant.json"),
  ];
  let resolved = null;
  for (const p of candidates) {
    let stat;
    try {
      stat = fs.lstatSync(p);
    } catch (e) {
      if (e && (e.code === "ENOENT" || e.code === "ENOTDIR")) continue;
      return { status: "invalid", variant: null };
    }
    if (!stat.isFile()) return { status: "invalid", variant: null };
    let raw;
    try {
      raw = fs.readFileSync(p, "utf8");
    } catch (_) {
      return { status: "invalid", variant: null };
    }
    const clean = raw.charCodeAt(0) === 0xfeff ? raw.slice(1) : raw;
    if (countTopLevelVariantKeys(clean) !== 1) {
      return { status: "invalid", variant: null };
    }
    let meta;
    try {
      meta = JSON.parse(clean);
    } catch (_) {
      return { status: "invalid", variant: null };
    }
    if (!meta || typeof meta !== "object" || Array.isArray(meta) || typeof meta.variant !== "string") {
      return { status: "invalid", variant: null };
    }
    const v = meta.variant.trim().toLowerCase();
    if (!v) return { status: "invalid", variant: null };
    if (resolved !== null && resolved !== v) {
      return { status: "invalid", variant: null };
    }
    resolved = v;
  }
  return resolved === null
    ? { status: "none", variant: null }
    : { status: "valid", variant: resolved };
}

function readSdkVariant(dir) {
  const res = inspectSdkVariant(dir);
  return res.status === "valid" ? res.variant : null;
}

function appendAppRootCandidates(add, appRoot) {
  for (const verDir of listSortedVersionDirs(path.join(appRoot, "versions"), null)) {
    for (const rel of REL_SDK_PATHS) add(path.join(verDir, rel));
  }
  for (const rel of REL_SDK_PATHS) add(path.join(appRoot, rel));
  for (const verDir of listSortedVersionDirs(appRoot, "app-")) {
    for (const rel of REL_SDK_PATHS) add(path.join(verDir, rel));
  }
}

function collectCandidateDirs() {
  const out = [];
  const add = (d) => { if (d && !out.includes(d)) out.push(d); };

  // 1) 显式覆盖（最高优先级）
  const explicit = process.env.WORKBUDDY_TURING_SDK_DIR;
  if (explicit) {
    const e = path.resolve(explicit);
    if (looksLikeSdk(e)) {
      add(e);
    } else {
      // 当作安装基目录，展开 versions/<ver>、常规相对路径与 app-<ver>
      appendAppRootCandidates(add, e);
    }
  }

  // 2) 常见安装基目录
  const bases = [];
  for (const ev of ["LOCALAPPDATA", "APPDATA", "ProgramFiles", "ProgramFiles(x86)", "USERPROFILE", "HOME"]) {
    const v = process.env[ev];
    if (v) {
      for (const appDir of ["WorkBuddy", "workbuddy", "WorkBuddyAI", "workbuddyai"]) {
        bases.push(path.join(v, appDir));
        if (ev === "LOCALAPPDATA") {
          bases.push(path.join(v, "Programs", appDir));
        }
      }
    }
  }

  // 3) 各盘根目录扫描：默认关闭（供应链加固——盘根 WorkBuddy 目录不是官方默认安装位置，
  //    宽松候选 + 盘根扫描会放大本地执行风险）。仅在显式设置 WORKBUDDY_TURING_DRIVES 时启用。
  //    支持纯盘符 C / 带冒号 C: / 完整根路径 C:\ 三种写法。
  const drives = (process.env.WORKBUDDY_TURING_DRIVES || "")
    .split(",").map((s) => s.trim()).filter(Boolean);
  for (const d of drives) {
    let root;
    if (/^[A-Za-z]$/.test(d)) {
      root = d + ":\\";          // 纯盘符 C -> C:\
    } else if (/^[A-Za-z]:$/.test(d)) {
      root = d + "\\";           // C: -> C:\
    } else if (d.endsWith("\\") || d.endsWith("/")) {
      root = d;                  // 已是根路径
    } else {
      root = d + "\\";
    }
    for (const appDir of ["workbuddy", "WorkBuddy", "workbuddyai", "WorkBuddyAI"]) {
      bases.push(path.join(root, appDir));
    }
  }

  for (const base of bases) {
    appendAppRootCandidates(add, base);
  }
  return out;
}

function findSdkDir(preferredVariant) {
  const dirs = collectCandidateDirs();
  const target = String(preferredVariant !== undefined ? preferredVariant : (process.env.WORKBUDDY_TURING_VARIANT || "domestic"))
    .trim()
    .toLowerCase();
  const wantOverseas = target === "overseas";
  // 第一轮：跳过显式 env 路径，用严格特征扫描常规安装位置；
  // domestic：优先匹配 domestic，其次无变体标记目录，跳过 overseas；
  // overseas：仅匹配显式 overseas 变体，绝不回落至 domestic 防错配。
  const explicit = process.env.WORKBUDDY_TURING_SDK_DIR ? path.resolve(process.env.WORKBUDDY_TURING_SDK_DIR) : null;
  let fallbackUnspecified = null;
  for (const dir of dirs) {
    if (explicit && path.resolve(dir) === explicit) continue;
    if (!looksLikeSdk(dir, true)) continue;
    const check = inspectSdkVariant(dir);
    if (check.status === "invalid") continue;
    if (wantOverseas) {
      if (check.status === "valid" && check.variant === "overseas") return dir;
      continue;
    }
    if (check.status === "valid" && check.variant === "domestic") return dir;
    if (check.status === "valid") continue;
    if (!fallbackUnspecified) fallbackUnspecified = dir;
  }
  if (!wantOverseas && fallbackUnspecified) return fallbackUnspecified;
  // 第二轮：显式 env 路径走用户显式信任（宽松特征：index.cjs 存在即可，但仍拒损坏/错配区域标记）
  if (explicit && looksLikeSdk(explicit, false)) {
    const check = inspectSdkVariant(explicit);
    if (check.status === "none" || (check.status === "valid" && check.variant === (wantOverseas ? "overseas" : "domestic"))) {
      return explicit;
    }
  }
  return null;
}

if (require.main === module) {
  const requestedVariant = String(process.env.WORKBUDDY_TURING_VARIANT || "domestic").trim().toLowerCase();
  const sdkDir = findSdkDir(requestedVariant);
  if (!sdkDir) {
    process.stderr.write(
      "TuringShield SDK 未找到。本脚本依赖本机已安装的 WorkBuddy 桌面端自带的 TuringShieldSDK 原生模块。\n" +
      "已搜索以下候选目录（设置环境变量 WORKBUDDY_TURING_SDK_DIR 指向含 index.cjs / TuringShieldSDK.dll 的目录即可覆盖）：\n"
    );
    for (const d of collectCandidateDirs()) process.stderr.write("  - " + d + "\n");
    process.stderr.write("\n若你已安装桌面端但目录特殊，请设置 WORKBUDDY_TURING_SDK_DIR 后重试。\n");
    process.exit(1);
  }

  const preCheck = inspectSdkVariant(sdkDir);
  if (preCheck.status === "invalid" || (preCheck.status === "valid" && preCheck.variant !== requestedVariant)) {
    process.stderr.write("turing sdk variant check failed for requested variant: " + requestedVariant + "\n");
    process.stderr.write("SDK dir: " + sdkDir + "\n");
    process.exit(1);
  }

  // 独立运行时的兜底退出 watchdog（略大于 fetchDeviceToken 的 15s 超时）
  const watchdog = setTimeout(() => {
    process.stderr.write("turing helper watchdog timeout\n");
    process.exit(1);
  }, 17000);
  if (typeof watchdog.unref === "function") watchdog.unref();

  // 把 SDK 目录及其 build/Release 加入 DLL 搜索路径，提升 TuringShieldSDK.dll 解析成功率
  try {
    const extra = [sdkDir, path.join(sdkDir, "build", "Release")];
    const sep = path.delimiter;
    process.env.PATH = extra.join(sep) + sep + (process.env.PATH || "");
  } catch (_) {
    /* 忽略：PATH 增强失败不影响主流程，仅作为辅助 */
  }

  let turing;
  try {
    const indexPath = path.join(sdkDir, "index.cjs");
    if (fs.existsSync(indexPath)) {
      turing = require(sdkDir);
    } else {
      const nativeNode = findNativeNode(sdkDir);
      if (!nativeNode) {
        throw new Error("missing index.cjs and turing_sdk*.node");
      }
      turing = require(nativeNode);
    }
  } catch (e) {
    process.stderr.write("require turing sdk failed: " + (e && e.message ? e.message : String(e)) + "\n");
    process.stderr.write("SDK dir: " + sdkDir + "\n");
    process.exit(1);
  }

  const effectiveVariant = readSdkVariant(sdkDir) || requestedVariant;
  const isOverseas = effectiveVariant === "overseas";
  const channelId = parseInt(
    process.env.WORKBUDDY_TURING_CHANNEL_ID || (isOverseas ? "400111" : "109144"),
    10
  );
  const productName = process.env.WORKBUDDY_TURING_PRODUCT_NAME || (isOverseas ? "WorkBuddy AI" : "WorkBuddy");
  const productVersion = process.env.WORKBUDDY_TURING_VERSION || (isOverseas ? "5.13.4" : "2.0.0");
  const tmfServerUrl = process.env.WORKBUDDY_TURING_TMF_SERVER_URL || (isOverseas ? "https://www.turingfraud.net" : "");

  function isSupported() {
    try {
      return !turing.isSupported || turing.isSupported();
    } catch (e) {
      return false;
    }
  }

  (async () => {
    if (!isSupported()) {
      const loadErr = (typeof turing.getLoadError === "function") ? turing.getLoadError() : null;
      process.stderr.write("turing sdk not supported" + (loadErr ? (": " + loadErr) : " on this platform") + "\n");
      process.stderr.write("SDK dir: " + sdkDir + "\n");
      process.exit(1);
    }
    try {
      if (isOverseas && tmfServerUrl) {
        turing.configure(channelId, productName, productVersion, false, tmfServerUrl);
      } else {
        turing.configure(channelId, productName, productVersion, false);
      }
      const token = await turing.fetchDeviceToken({
        usingCachedMessage: true,
        includesOutdatedMessage: true,
        includesDeviceInfo: true,
        timeoutMs: 15000,
      });
      const t = (token || "").toString().trim();
      if (!t) {
        process.stderr.write("turing sdk returned empty token\n");
        process.stderr.write("SDK dir: " + sdkDir + "\n");
        process.exit(1);
      }
      process.stdout.write(JSON.stringify({ token: t }));
    } catch (e) {
      process.stderr.write("fetch device token failed: " + (e && e.message ? e.message : String(e)) + "\n");
      process.stderr.write("SDK dir: " + sdkDir + "\n");
      process.exit(1);
    }
  })();
} else {
  module.exports = { looksLikeSdk, findNativeNode, collectCandidateDirs, findSdkDir, inspectSdkVariant };
}
