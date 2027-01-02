export type CloseAction = 'hide_to_tray' | 'quit';
export type RotateMode = 'off' | 'failover' | 'roundrobin';
export type ModelListMode = 'all' | 'available';
export type LogLevel = 'info' | 'debug' | 'trace';
export type TestProtocol = 'chat' | 'messages' | 'responses';
export type ProbeRegion = 'cn' | 'intl';

export interface AppConfig {
  close_action: CloseAction;
  auto_start_proxy: boolean;
  auto_checkin_on_start: boolean;
  start_on_boot: boolean;
  show_debug_console: boolean;
  port: number;
  desensitize: boolean;
  rotate_mode: RotateMode;
  rotate_count: number;
  model_list_mode: ModelListMode;
  api_key: string;
  log_level: LogLevel;
  log_payloads: boolean;
  listen_host: string;
  snapshots: boolean;
  snapshots_keep: number;
  device_token_intl: boolean;
  session_heartbeat: boolean;
  deepseek_pad_system: boolean;
  pinned_accounts: Record<string, string>;
  daily_token_limit: number;
  reserve_credits: number;
}

export interface LoginState {
  state: string;
  auth_url: string;
}

export interface TokenPollResult {
  code: number;
  msg: string;
  data: Record<string, unknown> | null;
  persisted?: boolean;
  persist_error?: string | null;
  account_uid?: string | null;
}

export interface AccountItem {
  uid: string;
  nickname: string;
  phone_number?: string | null;
  enterprise_name?: string | null;
  token_expires_at: number;
  token_expired: boolean;
  token_invalid_reason?: string | null;
  is_active: boolean;
  last_updated: number;
  domain?: string;
  is_intl?: boolean;
}

export interface UsagePackage {
  code: string;
  total: number;
  remain: number;
  used: number;
  unit: string;
  expire_at?: number;
  expire_day?: string;
}

export interface ExpiryBuckets {
  within_3d: number;
  within_7d: number;
  within_30d: number;
  beyond_30d: number;
  no_expiry: number;
}

export interface AccountUsageSummary {
  uid: string;
  nickname: string;
  total: number;
  remain: number;
  used: number;
  has_explicit_balance?: boolean;
  is_paid_user: boolean;
  packages: UsagePackage[];
  expiry_buckets?: ExpiryBuckets;
}

export interface ModelBadge {
  text: string;
  color: string;
  kind: 'night_free' | 'night_discount' | 'limited_free' | 'exclusive' | string;
}

export interface ModelMetaItem {
  id: string;
  name: string;
  credits: string;
  credits_cn?: string | null;
  credits_intl?: string | null;
  tags_cn?: string[] | null;
  tags_intl?: string[] | null;
  max_input_tokens: number;
  max_output_tokens: number;
  upstream_max_input_tokens?: number | null;
  supports_reasoning: boolean;
  can_disable_thinking: boolean;
  supported_efforts: string[];
  default_effort: string;
  description: string;
  tags: string[];
  badges: ModelBadge[];
  custom_context_window?: number | null;
  custom_reasoning_effort?: string | null;
  efforts_source: string;
  availability: 'available' | 'unavailable' | string;
}

export interface FallbackModelItem {
  id: string;
  target: string;
  ctx: string;
  tags: string[];
}

export interface RateLimitModelEntry {
  state?: 'limited' | 'expired' | 'normal' | string;
  isActiveAccountLimited?: boolean;
  limitedUid?: string;
  limitedNickname?: string;
  remainingSec?: number;
  resetLocal?: string;
  lastSeenLocal?: string;
  message?: string;
}

export interface RollingUsageEntry {
  reqsToday?: number;
  tokensToday?: number;
  err429_today?: number;
  reqs5h?: number;
  tokens5h?: number;
  err429_5h?: number;
}

export interface FallbackEventEntry {
  actual?: string;
  reason?: string;
  count?: number;
  lastLocal?: string;
}

export interface AccountCooldownEntry {
  uid: string;
  model: string;
  remainingSec?: number;
}

export interface RateLimitPayload {
  nightFree?: boolean;
  rotation?: {
    soonest_expire_day?: string;
    active_uid?: string;
    mode?: string;
    config_source?: string;
  };
  models?: Record<string, RateLimitModelEntry>;
  rollingUsage?: Record<string, RollingUsageEntry>;
  fallbacks?: Record<string, FallbackEventEntry>;
  server?: {
    protocols?: string[];
    maxBodyMb?: number;
    userAgent?: string;
  };
  accountCooldowns?: AccountCooldownEntry[];
}

export interface CheckinClaimResult {
  ok: boolean;
  credit?: number;
  streak_days?: number;
  status?: 'already_claimed' | 'event_ended' | 'not_eligible' | string;
  error?: string;
  msg?: string;
}

export interface CheckinStatusResult {
  ok: boolean;
  data?: {
    today_checked_in?: boolean;
    active?: boolean;
    end_time?: string;
  };
}

export interface CheckinAllAccountResult {
  uid: string;
  nickname?: string;
  ok: boolean;
  status?: 'claimed' | 'already_claimed' | 'event_ended' | 'not_eligible' | 'error' | string;
  credit?: number;
  streak_days?: number;
  code?: number;
  msg?: string;
  error?: string;
  auth_invalid?: boolean;
}

export interface CheckinAllResult {
  ok: boolean;
  total?: number;
  claimed?: number;
  already_claimed?: number;
  event_ended?: number;
  failed?: number;
  results?: CheckinAllAccountResult[];
  error?: string;
}

export interface TestChatResult {
  success: boolean;
  model: string;
  response: string;
  latency_ms: number;
  ttft_ms?: number | null;
  error?: string | null;
  protocol: string;
  region?: ProbeRegion | string | null;
  account_uid?: string | null;
  account_label?: string | null;
}

export interface UsageBucket {
  ts: number;
  requests: number;
  ok: number;
  failed: number;
  input_tokens: number;
  output_tokens: number;
}

export interface UsageStatsSummary {
  today: {
    requests: number;
    ok: number;
    failed: number;
    input_tokens: number;
    output_tokens: number;
    input_missing?: number;
    output_missing?: number;
  };
  overall: {
    requests: number;
    ok: number;
    failed: number;
    input_tokens: number;
    output_tokens: number;
    input_missing?: number;
    output_missing?: number;
    avg_latency_ms: number;
    p50_latency_ms?: number | null;
    p95_latency_ms?: number | null;
    tps: number;
    tps_samples: number;
  };
  hourly: UsageBucket[];
}

export interface UsageEventItem {
  ts: number;
  model: string;
  ok: boolean;
  input_tokens?: number | null;
  output_tokens?: number | null;
  latency_ms: number;
  ttft_ms?: number | null;
  error?: string | null;
  retry_count?: number;
  retry_reason?: string | null;
  requested_model?: string | null;
  actual_model?: string | null;
  fallback_reason?: string | null;
}

export interface UsageModelAnalysis {
  model: string;
  requests: number;
  ok: number;
  failed: number;
  input_tokens: number;
  output_tokens: number;
  avg_latency_ms: number;
}

export interface UsageEventsResponse {
  items: UsageEventItem[];
  total: number;
  page: number;
  page_size: number;
  total_pages: number;
  analysis?: {
    models?: UsageModelAnalysis[];
  };
}

export interface SnapshotItem {
  id: string;
  ts: number;
  endpoint: string;
  model?: string;
  ok?: boolean;
  latency_ms?: number | null;
  req?: unknown;
  resp?: unknown;
  error?: string | null;
  replay?: boolean;
}

export interface SnapshotsListResponse {
  snapshots: SnapshotItem[];
  total: number;
}

export interface SnapshotReplayResponse {
  status: number;
  excerpt?: string;
  latency_ms: number;
}

export interface AgentStatus {
  hermes_installed: boolean;
  hermes_configured: boolean;
  hermes_config_path: string;
  hermes_proxy_base_url: string;
  zcode_installed: boolean;
  zcode_provider_registered: boolean;
  zcode_service_online: boolean;
  zcode_cli_path: string;
  zcode_v2_path: string;
}

export interface HermesEndpointGuide {
  installed: boolean;
  config_path: string;
  current_provider: string;
  current_model: string;
  current_base_url: string;
  current_api_key_configured: boolean;
  target_base_url: string;
  target_api_key: string;
  target_model: string;
  yaml_snippet: string;
  steps: string[];
}

export interface ZCodeGuide {
  base_url: string;
  api_format: string;
  api_key: string;
  models: string[];
  steps: string[];
}

export interface UpdateCommit {
  sha: string;
  summary: string;
  author: string;
  at: number;
}

export interface AppUpdateInfo {
  supported: boolean;
  reason?: string | null;
  branch: string;
  current_sha: string;
  target_sha?: string | null;
  behind?: number | null;
  update_available: boolean;
  dirty: boolean;
  commits: UpdateCommit[];
  update_root: string;
  fetched_at: number;
  error?: string | null;
  message?: string | null;
  latest_version?: string | null;
  release_url?: string | null;
}

export interface AppUpdateState {
  phase: string;
  message?: string;
  failure_kind?: string;
  detail?: string;
}
