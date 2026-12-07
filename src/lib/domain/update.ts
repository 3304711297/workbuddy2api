export const UPDATE_PHASES = [
  'preparing',
  'fetching',
  'merging',
  'deps',
  'frontend',
  'building',
  'verifying',
  'restarting',
] as const;

export const ACTIVE_RESUME_PHASES = new Set<string>([
  'handoff-ready',
  ...UPDATE_PHASES,
  'rolling-back',
]);

export const FAILURE_HINTS: Record<string, string> = {
  'not-a-git-checkout': '当前安装目录不是 git 检出，无法自动更新。',
  'gui-exit-timeout': '应用未能在预期时间内退出，更新已中止。',
  'fetch-failed': '网络或代理不可用，无法获取远端提交。可检查代理后重试。',
  diverged: '本地存在未推送的提交，与远端分叉。请先手动处理分叉再更新。',
  'stash-failed': '工作区改动未能安全保存，为避免丢失已中止更新。',
  'deps-failed': '依赖安装失败，通常是网络问题。可检查代理后重试。',
  'frontend-build-failed': '前端构建失败，代码可能存在问题。',
  'rust-build-failed': 'Rust 编译失败，代码可能存在问题。',
  'artifact-missing': '构建未产出可执行文件，已拒绝使用。',
  'artifact-suspicious': '构建产物异常（疑似未内嵌前端），已拒绝使用。',
  'startup-unhealthy': '新版本启动后服务不可用，已回滚到更新前的版本。',
  'port-not-released': '旧服务未释放端口（残留进程占用），已中止更新以避免误判。请重启电脑后重试。',
  'updater-gone': '上次更新未正常结束（更新进程已退出）。可重新点击「检查更新」发起一次完整更新。',
  unknown: '请查看更新日志了解详情。',
};
