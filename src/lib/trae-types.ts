// ---------------------------------------------------------------------------
// Trae 模块：账号切换 / 记录解密导出 的类型定义（对应 src-tauri commands.rs 的 trae_* 命令）
// ---------------------------------------------------------------------------

export interface TraeInstalledClient {
  key: string;
  label: string;
  user_data_dir: string;
  installed: boolean;
  exe: string | null;
  has_login: boolean;
  /** 已并入哪个客户端（key）；null = 仍是独立客户端。 */
  merged_into?: string | null;
  /** 本机能不能真把它跑起来（数据目录在 **且** 找得到主程序）。 */
  runnable?: boolean;
  /**
   * 这个路径是**用户手动指定**的（设置里填的），还是自动探测出来的。
   *
   * 装到自定义目录（`D:\Trae CN`、`D:\soft\Trae`…）时自动探测可能扫不到，
   * 用户在设置里指定之后这里为 `true` —— 界面要能分开显示，否则用户会以为
   * 「我明明没设，哪来的路径」。
   */
  exe_manual?: boolean;
}

/** 单个客户端的「使用记忆」（对应 `client_usage::ClientUsage`）。 */
export interface TraeClientUsageEntry {
  key: string;
  /** 打开该客户端功能页（账号页 / 会话记录页）的次数。 */
  uses: number;
  /** 成功切换 / 回滚到该客户端账号的次数。 */
  switches: number;
  lastUsedAt: number;
  /** `switches * switchWeight + uses`，越大越常用。 */
  score: number;
}

/**
 * `trae_list_clients` 里的排序快照。
 *
 * `topPick` = 排在最前**且确有使用历史**的客户端 key；全是 0 分时是 `null`
 * —— 那种情况排第一的只是内置默认值，不该给它打「常用」徽标。
 */
export interface TraeClientUsageSnapshot {
  topPick: string | null;
  switchWeight: number;
  preference: string[];
  clients: TraeClientUsageEntry[];
}

export interface TraeCarrierFile {
  rel: string;
  len: number;
}

export interface TraeVaultMeta {
  id: string;
  client: string;
  /** 账号类型：carrier（登录态载体，可切换）/ oauth（网页凭证，可合成载体后切换）。 */
  kind?: "carrier" | "oauth";
  root_dir: string;
  entries: string[];
  files: TraeCarrierFile[];
  file_count: number;
  total_bytes: number;
  created_at: string;
  last_used_at?: string | null;
  verified_uid?: string | null;
}

/** 网页（OAuth）登录得到的凭证账号内容（对应后端 oauth.json）。 */
export interface TraeOAuthAccount {
  kind: "oauth";
  id: string;
  client: string;
  displayName: string;
  uid?: string | null;
  userName?: string | null;
  avatar?: string | null;
  tokenExp?: number;
  expiredAt?: string | null;
  refreshExpiredAt?: string | null;
  deviceId?: string;
  machineId?: string;
  appVersion?: string;
  deviceSource?: string;
  host?: string;
  userRegion?: string;
  loginSource?: string;
  createdAt?: string;
  updatedAt?: string;
}

/** 账号资料（GetUserInfo 昵称 / 手机号 + 积分包明细，缓存于 profile.json）。 */
export interface TraeAccountProfile {
  /** 真实昵称（GetUserInfo ScreenName，与 Trae 界面一致）。 */
  screen_name?: string | null;
  user_id?: string | null;
  /** 脱敏手机号。 */
  mobile?: string | null;
  avatar?: string | null;
  region?: string | null;
  /** 剩余积分（user_current_entitlement_list 计算）。 */
  credits?: number | null;
  credits_total?: number | null;
  credits_used?: number | null;
  /** 逐个积分包的明细。 */
  credit_packs?: TraeCreditPack[];
  /** 积分接口是否成功（token 过期时为 false，此时 `credit_error` 有原因）。 */
  credit_ok?: boolean;
  credit_error?: string | null;
  host?: string;
  fetched_at?: string;
}

/** 一个积分包（`user_current_entitlement_list` 的一项，已被后端筛掉非积分包的权益条目）。 */
export interface TraeCreditPack {
  /** 稳定 key（entitlement_id）。 */
  key: string;
  name: string;
  /** 分组名（「每日签到」等）。 */
  group: string;
  /**
   * 总额度、已用、剩余。
   *
   * ⚠️ 这里刻意**不给 `null`**：后端的积分包判据就是「带 `credits_limit`」
   * （见 `trae_profile::parse_entitlement`），能进这个列表的包一定有额度。
   * v0.3.2 之前这里允许 `null` 并配一个 `unlimited` 标记，于是每张账号卡都多出
   * 一行「不限量 免费」—— 那是「免费方案的功能权益」被误判成积分包，
   * **Trae 根本没有不限量积分**。
   */
  total: number;
  used: number;
  remaining: number;
  /** 到期时间（毫秒）；`null` = 长期有效。 */
  expire_at: number | null;
  /** 1 = 有效。 */
  status: number;
}

/** 账号库里一个账号的积分状态（含无法查询的说明）。 */
export interface TraeCreditEntry {
  id: string;
  clientKey: string;
  uid: string;
  name: string;
  avatar: string | null;
  mobile: string | null;
  host: string | null;
  /** 有网页凭证（oauth.json）才谈得上联网查积分。 */
  queryable: boolean;
  ok: boolean;
  error: string | null;
  total: number | null;
  used: number | null;
  remaining: number | null;
  packCount: number;
  packs: TraeCreditPack[];
  /** 上次成功拉取资料的时间（毫秒）。 */
  updatedAt: number | null;
}

/** 账号库积分查询结果。 */
export interface TraeCreditsResult {
  ok: boolean;
  clientKey: string;
  accounts: TraeCreditEntry[];
  summary: { queried: number; succeeded: number; failed: number; totalRemaining: number };
  updatedAt: number | null;
  cached: boolean;
}

/** 手动刷新账号资料的结果。 */
export interface TraeProfileRefreshResult {
  id: string;
  profile: TraeAccountProfile;
  displayName?: string | null;
}

export interface TraeVaultEntry {
  id: string;
  meta: TraeVaultMeta | null;
  /** carrier（登录态载体）/ oauth（网页凭证，可合成载体后切换）。 */
  kind?: "carrier" | "oauth";
  /** kind=oauth 时的凭证详情。 */
  oauth?: TraeOAuthAccount | null;
  /** 自动获取的真实账号名（接口昵称 / oauth displayName / 载体 storage.json username）。 */
  displayName?: string | null;
  /** 接口拉取的账号资料（昵称 / 积分），网络失败时为空。 */
  profile?: TraeAccountProfile | null;
  /**
   * 本机客户端**当前登录**的是不是这个账号。
   *
   * ⚠️ 上游（`trae_account_overview`）一次算好，与 WorkBuddy 的 `isCurrent` 同源同形；
   * 界面各处**只读它**，不许再自己拼判据 —— T65 四改前前端拼的是
   * `meta.verified_uid === live.uid`，而 `meta.verified_uid` 只在切换成功时写入、
   * oauth 账号连 `meta` 都没有 ⇒ 三个账号一个「当前登录」徽标都不亮。
   */
  isCurrent: boolean;
  /**
   * 这个账号的 uid（后端 `trae_oauth::account_identity` 算出来的唯一一份）。
   *
   * ⚠️ 与 `isCurrent` 同源：徽标亮着的那张卡，卡面 uid 就是判「当前登录」用的那个 uid。
   * `null` = 读不出（载体账号的 storage 未登录 / oauth.json 缺 uid），
   * 此时前端才回退到自己解析。
   */
  uid?: string | null;
}

export interface TraeLiveAccount {
  clientKey: string;
  label: string;
  hasStorage: boolean;
  loggedIn: boolean;
  uid: string | null;
  username: string | null;
  avatarUrl: string | null;
  email: string | null;
  region: string | null;
  host: string;
  deviceId: string | null;
  machineId: string | null;
  devDeviceId: string | null;
  tokenExp: number;
  refreshExp: number;
  tokenExpText: string | null;
  refreshExpText: string | null;
  clientVersion: string | null;
  knownUids: string[];
}

export interface TraeAccountOverview {
  clientKey: string;
  loggedIn: boolean;
  running: boolean;
  live: TraeLiveAccount;
  vault: TraeVaultEntry[];
}

export type TraeSwitchOutcome = "active" | "rolled_back" | "needs_confirm";

export interface TraeSwitchResult {
  outcome: TraeSwitchOutcome;
  account_id: string;
  entries: number;
  uid: string | null;
  message: string;
  progress?: string[];
  /** 切号时顺带复制的会话数（0 = 没勾 / 没复制）。 */
  copied_sessions?: number;
  /** 会话复制失败的原因（成功或没复制时为空）。与 `message` 分开，两件事各自说清。 */
  copy_error?: string | null;
  /** 切号时自动同步会话的结果（`auto_link_trae_sessions` 开着才会有）。 */
  session_link?: TraeLinkAllReport | null;
}

export interface TraeTableStat {
  name: string;
  count: number;
}

export interface TraeDecryptReport {
  out_path: string;
  pages: number;
  total_bytes?: number;
  elapsed_ms: number;
  hmac_ok: boolean;
  tables: TraeTableStat[];
}

export interface TraeScanResult {
  found: boolean;
  key: string | null;
  address: string | null;
  candidates: number;
  scanned_mb: number;
  elapsed_ms: number;
  pid: number | null;
  /** 客户端版本（3.4.9 起改为多进程布局；读不到就是 null）。 */
  client_version: string | null;
  /** 这次实际生效的密钥存放布局。 */
  layout: "legacy" | "multi";
  message: string;
}

/** 扫描 + 解密的分段耗时（后端 `trae_scan_and_decrypt` 的 `timings`）。 */
export interface TraeScanDecryptTimings {
  scanMs: number;
  /** 复用了快照时为 0。 */
  decryptMs: number;
  /** 用户真正等待的时长（扫描 + 解密）。 */
  totalMs: number;
}

export interface TraeDecryptedStatus {
  clientKey: string;
  exists: boolean;
  path: string;
  /** 解密快照页数（来自元信息缓存）。 */
  pages?: number;
  /** 快照是否仍等于「实时库的纯解密结果」；false 表示读取时需重新解密。 */
  current?: boolean;
  tables: TraeTableStat[];
}

/** 「确保解密快照可用」的结果：reused = 本次没有做整库解密。 */
export interface TraeEnsureDecrypted {
  reused: boolean;
  path: string;
  pages: number;
  elapsed_ms: number;
  tables: TraeTableStat[];
}

export interface TraeSessionInfo {
  id: string;
  title: string;
  created: string;
  updated: string;
  turns: number;
  /** 消息总条数（chat_message 全部未删行）。列表「正文」列用它当体量指标。 */
  messages: number;
  /** 归属账号 uid（project.user_id；无归属为空串）。 */
  owner_uid: string;
  /** 归属账号显示名（昵称或 uid 尾号）。 */
  owner_label: string;
  /**
   * 归属工作空间（Trae 的 `project.name` 优先，没有名字才退回目录名）。
   * 三页共用后端 `modules::workspace` 的判定，所以同一目录在哪个页面都是同一个空间。
   */
  workspace: string;
  /** 工作空间的稳定键（`project.absolute_path` 归一化后小写）。分组只认它。 */
  workspace_key: string;
  /** 原样路径（正斜杠）。 */
  workspace_path: string;
  /** 是否被 Trae 置顶（客户端里那条「置顶」）。列表按它优先排序。 */
  pinned: boolean;
  /** 置顶时刻（秒，0 = 没置顶）。 */
  pinned_at: number;
}

/** 正文搜索里的一处命中。 */
export interface TraeMsgHit {
  /** `user` = 我提的问题，`assistant` = 回答。 */
  role: string;
  /** 命中处前后各截一段，已压成单行。 */
  snippet: string;
  at: string;
}

/** 正文搜索命中的一个会话。 */
export interface TraeMsgHitSession {
  session_id: string;
  title: string;
  owner_label: string;
  workspace: string;
  updated: string;
  pinned: boolean;
  /** 命中总处数（`items` 只带前几条做预览）。 */
  hits: number;
  items: TraeMsgHit[];
}

export interface TraeMsgSearchResult {
  query: string;
  sessions: TraeMsgHitSession[];
  matchedSessions?: number;
  truncated?: boolean;
  scanned?: number;
  elapsedMs?: number;
}

/** Trae 详情里的一个「提问 + 回答」回合（形态对齐 WbSessionTurn，好让两端共用渲染）。 */
export interface TraeSessionRound {
  userText: string;
  assistantText: string;
  /** 该回合出现过的工具调用次数。 */
  toolCalls: number;
}

export interface TraeSessionDetail {
  session_id: string;
  title: string;
  source: string;
  turns: number;
  messages: number;
  created: string;
  updated: string;
  /** 归属账号（原列表列，现挪进详情）。 */
  owner_uid: string;
  owner_label: string;
  /** 逐回合正文。 */
  rounds: TraeSessionRound[];
}

export interface TraeExportMeta {
  title: string;
  turns: number;
  messages: number;
  empty_user: number;
  empty_assistant: number;
  chars: number;
}

export interface TraeExportedFile {
  session_id: string;
  filename: string;
  path: string;
  size_kb: number;
  stats: TraeExportMeta;
}

export interface TraeExportAllReport {
  path: string;
  filename: string;
  ok: number;
  failed: string[];
  total: number;
}

export interface TraeImportCandidate {
  client_key: string;
  client_label: string;
  account_id: string;
  label: string;
  display: string | null;
  uid: string;
  kind: "carrier" | "oauth" | "live" | "local";
  db_exists: boolean;
  /** 是否为该客户端当前登录账号。 */
  is_current?: boolean;
  /** 是否为本记录所属账号（同客户端同归属，导入无意义，前端禁用）。 */
  is_source?: boolean;
  /**
   * 这个客户端能不能当导入**目标**（本机有它自己的主程序）。
   *
   * ⚠️ 与 `db_exists` 无关：2026-10 官方把 TRAE SOLO 并进 Trae CN 之后，SOLO 的库与
   * 登录态都还在（`db_exists` / `is_current` 都成立），但它已经没有自己的程序了 ——
   * 写进去**不报错**，只是客户端永远不读，用户看到的是「导进去但找不到」。
   */
  as_target?: boolean;
}

export interface TraeImportInspect {
  client_key: string;
  client_label: string;
  account_id: string;
  uid: string;
  db_exists: boolean;
  running: boolean;
  key_ready: boolean;
  key_source: "saved" | "scan_available" | "missing";
  sessions_now: number;
}

/**
 * `trae_vault_adopt_merged` 里一条「已搬入」的账号。
 *
 * 背景：2026-10 官方把 TRAE SOLO 并进 Trae CN 时只搬了程序与会话，
 * **本工具自己的账号库**（`<工具目录>/trae/vault/`）官方不会碰 ⇒ SOLO 下备份过的账号
 * 在 Trae CN 下看不见、切不过去。这条记录描述搬进来的是哪一个。
 */
export interface TraeAdoptMergedItem {
  /** 源客户端 key（`solo-cn`）。 */
  from: string;
  /** 源客户端显示名。 */
  from_label: string;
  /** 源账号库里的账号 id。 */
  source_id: string;
  /** 落进目标账号库后的账号 id（预演时等于 `source_id`）。 */
  id: string;
  /** 归属 uid。 */
  uid: string | null;
  /** 实际写入的文件数（预演时无此字段）。 */
  files?: number;
}

/** 一条「没搬」的记录及原因（不要静默丢弃，界面要如实说明）。 */
export interface TraeAdoptMergedSkip {
  from: string;
  from_label: string;
  source_id: string;
  uid: string | null;
  reason: string;
}

export interface TraeAdoptMergedResult {
  target: string;
  target_label: string;
  /** true = 只预演，一个字节都没写。 */
  dry_run: boolean;
  adopted: TraeAdoptMergedItem[];
  skipped: TraeAdoptMergedSkip[];
  /**
   * 顺带**补全**的残档：老版本「一并带入」只搬了载体文件，`oauth.json` / `profile.json`
   * 没跟过来 ⇒ 账号显示成 `oauth_xxxxxx` / `0 B` / 查不了积分。这里列出补回了哪些文件。
   */
  repaired: TraeAdoptMergedRepair[];
}

/** 一条「补全残档」记录（只补目标缺的文件，绝不覆盖）。 */
export interface TraeAdoptMergedRepair {
  from: string;
  from_label: string;
  source_id: string;
  /** 目标库里那份残档的账号 id。 */
  id: string;
  uid: string | null;
  /** 补回来的文件名（`oauth.json` / `profile.json`）。 */
  files: string[];
}

// ---------------------------------------------------------------------------
// 账号 token（头像弹窗：看 / 复制 / 续期）
// ---------------------------------------------------------------------------

/** `trae_account_token`：账号的 jwt 本体与有效期。**只读、不联网。** */
export interface TraeAccountToken {
  ok: boolean;
  clientKey: string;
  id: string;
  uid: string | null;
  /** JWT 本体（`xxx.yyy.zzz`）。 */
  token: string;
  /** refresh token 明文（仅 `source = "plain"` 时有值）；用于在别处续期。 */
  refreshToken?: string | null;
  /** 到期时间（毫秒）；null = 解不出 exp。 */
  tokenExp: number | null;
  /** 这份 token 从哪儿读出来的：网页凭证 / 载体登录态。 */
  source: "oauth" | "carrier";
  /** 续期三件套（refreshToken + 设备私钥 + deviceId）齐了才为 true。 */
  canRefresh: boolean;
  /** 续期门槛（天）：剩余**大于**它就默认不刷新。 */
  thresholdDays: number;
  /** 剩余天数（负数 = 已过期）。 */
  remainingDays: number;
}

/** `trae_account_token_refresh` 的结果。 */
export interface TraeAccountTokenRefresh {
  ok: boolean;
  /** **false = 本次没刷**（token 还新鲜），不是失败 —— 界面据此弹「强制刷新」确认窗。 */
  refreshed: boolean;
  reason?: "fresh";
  force?: boolean;
  source?: "oauth" | "carrier";
  token: string;
  tokenExp: number | null;
  tokenExpBefore?: number | null;
  remainingDays: number;
  refreshExpiredAt?: number | null;
  /** 实际写回的文件（`oauth.json` / `User/globalStorage/storage.json`）。 */
  updatedFiles?: string[];
  thresholdDays?: number;
  message: string;
}

/**
 * `workbuddy_account_token` 的结果。
 *
 * 与 Trae 侧同一个形状，只有 `source` 的含义不同：WorkBuddy 的凭据就在本工具账号库里，
 * 所以这里是**凭据形态**（明文 / 加密信封 / 缺失），不是「从哪个文件读出来的」。
 */
export interface WbAccountToken {
  ok: boolean;
  id: string;
  uid: string;
  name: string;
  /** JWT 本体（`xxx.yyy.zzz`）。 */
  token: string;
  /** refresh token 明文（仅 `source = "plain"` 时有值）；用于在别处续期。 */
  refreshToken?: string | null;
  /** 到期时间（毫秒）；null = 解不出 exp。 */
  tokenExp: number | null;
  /** 刷新额度到期（毫秒）；null = 没有这个字段。 */
  refreshExpiredAt: number | null;
  /** `plain` = 明文可用；`envelope` = 加密信封解不开；`missing` = 没采到凭据。 */
  source: "plain" | "envelope" | "missing";
  /** 不能用的可读原因；null = 正常。 */
  blockedReason: string | null;
  canRefresh: boolean;
  /** 续期门槛（天）：剩余**大于**它就默认不刷新。 */
  thresholdDays: number;
  /** 剩余天数（负数 = 已过期）。 */
  remainingDays: number;
}

/** `workbuddy_account_token_refresh` 的结果（与 Trae 侧同语义）。 */
export interface WbAccountTokenRefresh {
  ok: boolean;
  refreshed: boolean;
  reason?: "fresh";
  force?: boolean;
  token: string;
  tokenExp: number | null;
  tokenExpBefore?: number | null;
  remainingDays: number;
  refreshExpiredAt?: number | null;
  updatedFiles?: string[];
  thresholdDays?: number;
  message: string;
}

/**
 * token 弹窗内部用的**归一化**形状：两个产品的差异（来源字段怎么讲、能不能刷）在
 * 各自产品页里烘成一句话，弹窗只认这一份 —— 避免弹窗里出现 `if (provider === ...)`
 * 散落在每个展示点上。
 */
export interface AccountTokenInfo {
  token: string;
  /** refresh token 明文；null/undefined = 这个账号没有可导出的。 */
  refreshToken?: string | null;
  tokenExp: number | null;
  refreshExpiredAt: number | null;
  /** 来源 / 凭据形态的一句话说明。 */
  sourceLabel: string;
  /** 不可用 / 不可刷新的可读原因；null = 正常。 */
  blockedReason: string | null;
  canRefresh: boolean;
  thresholdDays: number;
  remainingDays: number;
}

export interface TraeImportReport {
  copied_rows: number;
  sessions_requested: number;
  sessions_src: number;
  skipped: string[];
  target_client: string;
  target_label: string;
  pages: number;
  verified_sessions: number;
  /** 导入后是否已自动重启目标客户端。 */
  relaunched?: boolean;
  /**
   * 备份目录。⚠️ **`null` = 未备份**（「设置 → 写库前整库备份」关着，默认如此），
   * 与「备份失败」（会抛错）不是一回事 —— 界面必须把两者分开说。
   */
  backup_dir: string | null;
  /** `"delta"`（页级增量）/ `"full"`（整份）/ `"skipped"`（未备份）。 */
  backup_mode?: string;
  /** 源目标是否同一客户端库（同库跨账号复制）。 */
  same_db?: boolean;
  /** 本次成功登记的跨账号关联组数（仅同库复制时有值）。 */
  linked?: number;
}

// ---------------------------------------------------------------------------
// 跨账号关联（Trae）
// ---------------------------------------------------------------------------

/** 关联组里的一个副本：某账号上的某个会话。 */
export interface TraeLinkMemberInfo {
  sessionId: string;
  /** 副本是否仍然有效：会话存在、未软删、且归属账号仍是预期账号。 */
  alive: boolean;
  ownedBy?: string | null;
  title: string | null;
  /** Trae 的时间是字符串，原样透传（不做时区换算）。 */
  updated?: string | null;
  created?: string | null;
  /** 消息条数（分叉判定的主判据；不可读时为 null）。 */
  messages?: number | null;
  /**
   * 数据自检问题清单（**空 = 健康**）。判据见后端 `session_integrity`：
   * 消息缺内容行、轮次引用错位 —— 都是「客户端一定渲染不出来」的硬伤。
   * 与「分叉」正交：写坏的副本两端条数可能完全相等，光看分叉发现不了。
   */
  integrity?: string[];
}

/**
 * 两端副本的分叉状态（复制之后各自继续使用导致的差异）：
 * `none` 未分叉 · `sourceAhead` 源更靠前 · `targetAhead` 目标更靠前 ·
 * `unknown` 任一端读不到（不推断）。
 */
export type TraeLinkDivergence = "none" | "sourceAhead" | "targetAhead" | "unknown";

export interface TraeLinkGroup {
  groupId: string;
  title: unknown;
  source: TraeLinkMemberInfo;
  target: TraeLinkMemberInfo;
  verdict: "linked" | "targetMissing" | "sourceMissing" | "gone";
  /** 两端是否已分叉（见 `TraeLinkDivergence`）。 */
  divergence?: TraeLinkDivergence;
  /** 是否允许「同步差异」（两端都在且确实分叉）。 */
  canSync?: boolean;
  /** 是否允许「按对端重建」（两端都在即可，方向由用户点）。 */
  canRebuild?: boolean;
  /** 任一端自检有问题（副本数据写坏了，客户端里渲染不出来）。 */
  broken?: boolean;
  canCopy: boolean;
  defaultChecked: boolean;
  linkedAt: number;
}

export interface TraeLinksPreview {
  ok: boolean;
  storeStatus?: string;
  clientKey?: string;
  sourceUid: string;
  targetUid: string;
  count: number;
  groups: TraeLinkGroup[];
  storePath?: string;
  error?: string;
}

/** 关联组里「用哪一端覆盖哪一端」。相对**规范角色**说的，见后端 `group_members`。 */
export type TraeSyncDirection = "sourceToTarget" | "targetToSource";

/**
 * 「关联会话」矩阵里的一个成员（某个账号在这段对话上的副本）。
 *
 * ⚠️ 这是**跨产品统一形状**（WorkBuddy 的 `member_payload` 同构），Trae / Qoder 的
 *    适配层只要填齐这几个字段，就能共用同一个界面组件。
 */
export interface TraeLinkMemberRow {
  uid: string;
  /** 账号显示名（昵称 / 手机号 + uid 尾号）。 */
  accountName: string;
  sessionId: string;
  /** 这个账号里是否真的还有这条会话（存在 + 未被软删 + 归属对得上）。 */
  alive: boolean;
  title?: string | null;
  updated?: string | null;
  messages?: number | null;
  /** 数据自检问题清单（空 = 健康）；写坏的副本在客户端里渲染不出来。 */
  integrity?: string[];
  /** `latest` / `equal` / `behind` / `gone` / `unknown`。 */
  relation?: string;
  /** 关系的自然语言说明（界面原样显示，别自己再编一套）。 */
  reason?: string;
  isNewest?: boolean;
  /**
   * `unreadable` = 该账号的本地库这次没有解密，**不能**当成「副本已失效」。
   * Trae 的解密快照只覆盖一个账号的库（真机实测：不区分会把 6 组全标成缺失）。
   */
  contentState?: "ready" | "missing" | "gone" | "unreadable";
}

/** 「关联会话」矩阵里的一组（同一段对话在各账号的副本）。 */
export interface TraeLinkGroupRow {
  groupId: string;
  /** 视图来源：`link` = 正式关联组；`dup` = 同标题聚类（未登记，写库前才物化）。 */
  cluster?: "dup" | "link" | string;
  key: string;
  title: string;
  /** 归属工作空间（卡片左上角的「来源」标签）。 */
  project?: string;
  /** 组内最新更新时间（卡片右上角的相对时间用它）。 */
  updatedAt?: string;
  memberCount: number;
  accountNames: string[];
  status: "consistent" | "pending" | "diverged" | "missing" | "unknown";
  statusText: string;
  statusReason?: string;
  behindCount?: number;
  /** 「以某端为准」的默认来源（组内最新那份）。 */
  sourceSessionId: string;
  /** 组里的「规范 source」账号（最早登记的成员）：同步方向由它决定，界面不许自己猜。 */
  canonicalUid?: string;
  /**
   * 只有两端时为 `true`。**仅表示「方向可以是二选一」**，与能不能点「以此为准」无关：
   * 3 份以上的组用 `from:<uid>` 一次覆盖其它每一份（后端已支持，别再拿它禁按钮）。
   */
  pairwise?: boolean;
  canUnify: boolean;
  canCopy: boolean;
  /** 还没有这份副本的账号 —— 「补齐」按钮的候选。 */
  missingAccounts: { uid: string; label: string }[];
  missingCount: number;
  members: TraeLinkMemberRow[];
}

/** `trae_session_links_overview`：该客户端下全部账号的副本矩阵。 */
export interface TraeLinkOverview {
  ok: boolean;
  error?: string;
  storeStatus?: string;
  clientKey?: string;
  accounts?: { uid: string; label: string }[];
  counts?: {
    total: number;
    consistent: number;
    pending: number;
    missing: number;
    unknown: number;
    /** 同标题聚类（`dup:` 组）的个数。 */
    dup?: number;
  };
  groups?: TraeLinkGroupRow[];
  storePath?: string;
}

/** 一键互通的目标分布（按账号计数）。 */
export interface TraeLinkTargetCount {
  uid: string;
  label: string;
  count: number;
}

/** 一键互通预览（只读，不写库）。 */
export interface TraeLinkAllPreview {
  ok: boolean;
  error?: string;
  /** 只有一个账号时的说明。 */
  reason?: string;
  accounts?: { uid: string; label: string }[];
  planned?: number;
  adopted?: number;
  noBody?: number;
  noTitle?: number;
  alreadyThere?: number;
  byTarget?: TraeLinkTargetCount[];
  clientRunning?: boolean;
}

/** 一键互通结果（`link_all` / `link_existing` 同构）。 */
export interface TraeLinkAllReport {
  ok: boolean;
  error?: string;
  /** `copy` 全量 / `incremental` 只搬新会话 / `adoptOnly` 只登记已有副本。 */
  mode?: "copy" | "incremental" | "adoptOnly" | string;
  notNeeded?: boolean;
  reason?: string;
  copied?: number;
  adopted?: number;
  planned?: number;
  accounts?: { uid: string; label: string }[];
  targets?: {
    targetUid: string;
    label: string;
    ok: boolean;
    count?: number;
    requested?: number;
    linked?: number;
    error?: string;
  }[];
  failedCount?: number;
  byTarget?: TraeLinkTargetCount[];
  noBody?: number;
  noTitle?: number;
  alreadyThere?: number;
  relaunched?: boolean;
  restartError?: string;
  storePath?: string;
}

/** 新增关联会话：还没进任何关联组的候选会话。 */
export interface TraeGroupCandidate {
  sessionId: string;
  uid: string;
  accountName?: string;
  title?: string;
  project?: string;
  updatedAt?: string;
}

export interface TraeGroupCandidatesReport {
  ok: boolean;
  error?: string;
  items?: TraeGroupCandidate[];
  accounts?: { uid: string; label: string }[];
  clientRunning?: boolean;
}

/** 把未关联会话复制给目标账号并登记关联的结果。 */
export interface TraeSessionLinkResult {
  ok: boolean;
  adopted?: number;
  copied?: number;
  linked?: number;
  groupId?: string;
  groupKey?: string;
  targetSessionId?: string | null;
  relaunched?: boolean;
  targetLabel?: string | null;
  note?: string;
}

/** 多目标复制结果（每个目标独立成败）。 */
export interface TraeCopyMultiReport {
  ok: boolean;
  okCount: number;
  targetCount: number;
  count: number;
  targets: {
    targetUid: string;
    label: string;
    ok: boolean;
    count?: number;
    requested?: number;
    linked?: number;
    error?: string;
  }[];
  relaunched?: boolean;
}

/** 批量取消关联结果（支持 dup 聚类组与多 uid）。 */
export interface TraeUnlinkMembersResult {
  ok: boolean;
  title?: string;
  removed?: string[];
  removedCount?: number;
  remaining?: number;
  groupDeleted?: boolean;
  note?: string;
}

/**
 * 切号后探测到的一项：**肯定已分叉**的关联组。
 *
 * 除常规组字段外，带一组「当前账号视角」的信息，前端据此写「谁比谁新」。
 * `selfRole` 决定当前账号对应 `source` 还是 `target` —— 同步方向 DO NOT guess。
 */
export interface TraeDivergedGroup extends TraeLinkGroup {
  partnerUid: string;
  partnerLabel: string;
  selfLabel: string;
  selfRole: "source" | "target";
  /**
   * 后端建议的方向（`sourceAhead` ⇒ `sourceToTarget`）；用户仍可改。
   *
   * ⚠️ **`null` = 推不出方向**（副本写坏了 ⇒ 两端条数可能相等，谁新无从判断）。
   * 此时界面不给「（推荐）」、不预置选择，用户不点就**不下发**这条同步。
   */
  suggestedDirection: TraeSyncDirection | null;
  /** 当前账号那份的自检问题（空 = 健康）。 */
  selfIssues?: string[];
  /** 对端那份的自检问题（空 = 健康）。 */
  partnerIssues?: string[];
  selfMessages: number | null;
  selfUpdated: string | null;
  partnerMessages: number | null;
  partnerUpdated: string | null;
}

/** `trae_session_links_diverged` 的返回：`count` 为 0 表示没有需要提醒的内容。 */
export interface TraeDivergedLinks {
  ok: boolean;
  storeStatus?: string;
  error?: string;
  clientKey: string;
  uid: string;
  count: number;
  groups: TraeDivergedGroup[];
}

export interface TraeDeleteFileInfo {
  path: string;
  size_mb: number;
}

export interface TraeDeleteInfo {
  ok: boolean;
  session_id: string;
  source: string;
  title: string;
  /** 归属账号 uid（无归属为空串）。 */
  owner_uid?: string;
  /** 归属账号显示名。 */
  owner_label?: string;
  /** 该归属账号是否有云端凭证（决定是否尝试同步删除任务列表）。 */
  cloud_credential?: boolean;
  tables: TraeTableStat[];
  files: TraeDeleteFileInfo[];
  live_ok: boolean;
  note: string;
}

/** 删除结果中的云端同步状态（trae_delete_session 返回的 cloud 字段）。 */
export interface TraeCloudDeleteInfo {
  attempted?: boolean;
  ok?: boolean;
  http?: unknown;
  reason?: "no_credential" | "no_owner" | string;
  error?: string;
}

/** 批量删除结果（trae_delete_sessions）。整批只做一趟解密 / 回写 / 备份。 */
export interface TraeBatchDeleteReport {
  ok: boolean;
  source: string;
  /** 实际删掉的会话数（去重后）。 */
  count: number;
  sessions: Array<{
    session_id: string;
    title: string;
    /** 各表删掉的行数（表名 → 行数）。 */
    deleted_rows: Record<string, number>;
    /** 移入回收站的文件数。 */
    moved_files: number;
  }>;
  deleted_rows_total: number;
  wal_merged: number;
  relaunched: boolean;
  moved_detail?: string[];
  backup: string[];
  trash_dirs: string[];
  hint: string;
  /** 云端任务列表的删除汇总：逐条尽力而为，失败不影响本地结果。 */
  cloud: {
    deleted: number;
    failed: Array<{ sessionId: string; uid: string; error: string }>;
    skipped: Array<{ sessionId: string; uid?: string; reason: string }>;
  };
  progress?: string[];
}

export interface TraeHandoffItem {
  sessionId?: string;
  title?: string;
  summary?: string;
  steps?: string[];
  tools?: string[];
  progress?: string;
  [key: string]: unknown;
}

export interface TraeHandoffResult {
  ok: boolean;
  clientKey: string;
  projectPath: string;
  projectName: string;
  itemCount: number;
  totalItems: number;
  markdown?: string;
  files: string[];
  skipped: string[];
  archiveDir: string;
}

// ---------------------------------------------------------------------------
// Trae 网页（OAuth）登录（对应 commands.rs 的 trae_oauth_* 命令）
// ---------------------------------------------------------------------------

export interface TraeOAuthStartResult {
  loginUrl: string;
  port: number;
  fellBack: boolean;
  deviceSource: string;
}

export interface TraeBrowserInfo {
  key: string;
  label: string;
}

export interface TraeOAuthPending {
  clientKey: string;
  name: string | null;
  loginUrl: string;
  startedAt: number;
}

/** trae_oauth_status / trae_oauth_manual 的返回（登录会话状态 + 终态结果）。 */
export interface TraeOAuthSessionStatus {
  state: string;
  message: string;
  ok?: boolean;
  account?: string | null;
  uid?: string | null;
  duplicate?: boolean;
  carrierTwin?: string | null;
  note?: string | null;
  id?: string;
  loginUrl?: string;
  port?: number;
  fellBack?: boolean;
  startedAt?: number;
  deviceSource?: string | null;
  restored?: boolean;
  pending?: TraeOAuthPending | null;
}

/** trae_import_local_login 的返回（本地登录态导入结果）。 */
export interface TraeImportResult {
  ok: boolean;
  client: string;
  id?: string;
  uid?: string | null;
  displayName?: string;
  duplicate?: boolean;
  carrierTwin?: string | null;
  source?: string;
  storageFile?: string;
  error?: string;
}

// ---------------------------------------------------------------------------
// WorkBuddy → Trae 会话移植
// ---------------------------------------------------------------------------

/** 本机 WorkBuddy（桌面版）的一个会话（元数据来自 workbuddy.db 的 sessions 表）。 */
export interface TraeWorkbuddySession {
  /** 会话 id（带连字符的 UUID，即正文 JSONL 的文件名词干）。 */
  id: string;
  title: string;
  /** 工作目录（原样）。 */
  cwd: string;
  /** 归属账号 uid。 */
  user_id: string;
  /** 创建 / 最后更新时间（毫秒）。 */
  created_at: number;
  updated_at: number;
  model: string;
  /** 是否已在 WorkBuddy 里被删除。 */
  deleted: boolean;
  /** 磁盘上是否存在正文 JSONL。 */
  has_body: boolean;
  /** 正文文件字节数。 */
  body_bytes: number;
  /** 正文行数（只在同标题重复组内计算，其余为 0）。 */
  body_lines: number;
  /** 正文内容摘要（前 16 位十六进制；无正文为空）。 */
  content_digest: string;
  /** 同标题分组键（唯一标题时为空串）。 */
  dup_group: string;
  /** 同组内是否为最新副本（无重复时恒为 true）。 */
  is_newest: boolean;
  /** 相对最新副本的差异说明（无重复时为空串）。 */
  dup_note: string;
  /**
   * 归属工作空间：展示名（`D:/htw/签到` → `签到`；一次性目录 → `临时空间 · 10-27 22:07`）。
   *
   * ⚠️ 这三个字段由后端 `workspace_of()` 统一算出，与「会话管理 → 会话记录」页**同源**；
   *    前端不许自己从 `cwd` 切目录名，否则 `D:/x` 与 `d:\x` 会在两页拆成两个空间。
   *    旧版后端没有这几个字段（`undefined`）时，界面按 `cwd` 兜底显示、不分组。
   */
  workspace?: string;
  /** 分组键（路径归一化后的小写）。 */
  workspace_key?: string;
  /** 归一化后的路径（正斜杠）。 */
  workspace_path?: string;
}

/** WorkBuddy 账号的可展示信息（不含任何凭据；由本机多个来源合并而来）。 */
export interface TraeWbAccountInfo {
  uid: string;
  /** 主显示名：`昵称（uid …97eac1）`。 */
  label: string;
  /** 纯名字（昵称 → 手机号 → 邮箱）。 */
  name: string;
  /** 次要信息：手机号 · 账号类型 · 版本。 */
  meta: string;
  /** `personal` / `enterprise`。 */
  kind: string;
  /** `free` / `pro`。 */
  edition: string;
  /** 是否本机当前登录账号。 */
  is_primary: boolean;
  /** 名字来源（中文，便于判断可信度）。 */
  name_source: string;
}

/** WorkBuddy 来源列表。 */
export interface TraeWorkbuddyList {
  /** 本机是否具备 WorkBuddy 数据（projects/ + workbuddy.db）。 */
  available: boolean;
  data_root: string;
  /** 本机已知账号的显示名（按 user_id 查表）。 */
  accounts: TraeWbAccountInfo[];
  sessions: TraeWorkbuddySession[];
}

/** 单会话的转换预览（只读，不写库）。 */
export interface TraeWorkbuddyPreviewItem {
  session_id: string;
  ai_title: string | null;
  turns: number;
  tool_steps: number;
}

/** WorkBuddy → Trae 导入结果。 */
export interface TraeWorkbuddyReport {
  written_sessions: number;
  turns: number;
  tool_steps: number;
  pages: number;
  /** 真正被重新加密的页数（其余页沿用原密文）。 */
  changed_pages?: number;
  /** 因库增长而新增的页数。 */
  appended_pages?: number;
  /** 重写字节数（MB）。 */
  changed_mb?: number;
  /** 增量回写耗时（ms）。 */
  write_ms?: number;
  verified_sessions: number;
  target_client: string;
  target_label: string;
  target_uid: string;
  /** 导入后是否已自动重启目标客户端。 */
  relaunched?: boolean;
  /** ⚠️ `null` = 未备份（开关关着），与「备份失败」不是一回事。 */
  backup_dir: string | null;
  /** `"delta"` / `"full"` / `"skipped"`。 */
  backup_mode?: string;
}

// ---------------------------------------------------------------------------
// Trae → WorkBuddy 会话导出（反向）
// ---------------------------------------------------------------------------

/** WorkBuddy 侧的一个可选目标账号。 */
export interface TraeWbAccount {
  uid: string;
  /** 显示名：`昵称（uid …97eac1）`；名字解析不出来时退化成 `uid …97eac1`。 */
  label: string;
  /** 纯名字（昵称 → 手机号 → 邮箱），用于列表标题。 */
  name: string;
  /** 次要信息：手机号 · 账号类型 · 版本。 */
  meta: string;
  kind: string;
  edition: string;
  /** 名字来源（中文）。 */
  name_source: string;
  /** 是否本机最近活动的账号（默认选中）。 */
  is_current: boolean;
  /** 该账号现有会话数。 */
  sessions: number;
  last_active_ms: number;
}

/** WorkBuddy 侧现状（数据根 / 客户端状态 / 可选账号）。 */
export interface TraeWbTarget {
  /** 本机是否具备 WorkBuddy 数据（projects/ + workbuddy.db）。 */
  available: boolean;
  data_root: string;
  db_path: string;
  projects_dir: string;
  /** WorkBuddy 桌面版当前是否在运行（导出前会自动退出，写完再拉起）。 */
  running: boolean;
  /** 探测到的主程序路径（探测不到为 null，此时需手动启动）。 */
  exe: string | null;
  accounts: TraeWbAccount[];
  default_uid: string;
}

/** 某个 Trae 客户端里可导出的会话。 */
export interface TraeWbSourceSession {
  id: string;
  title: string;
  /** Trae 会话的工作目录（会原样写进 WorkBuddy 的 sessions.cwd）。 */
  cwd: string;
  /** 正文将落到 `projects/{workspace_key}/`。 */
  workspace_key: string;
  /** 工作区展示名（`D:/htw/签到` → `签到`），由后端 `workspace_of()` 统一算出。 */
  workspace?: string;
  /** 归一化后的工作目录（正斜杠），只用于悬停提示。 */
  workspace_path?: string;
  created_ms: number;
  updated_ms: number;
  /** 用户提问数（= 回合数）。 */
  turns: number;
  owner_uid: string;
  owner_label: string;
}

/** Trae 侧可导出会话列表。 */
export interface TraeWbSourceList {
  client_key: string;
  client_label: string;
  data_root: string;
  count: number;
  sessions: TraeWbSourceSession[];
}

/** 单会话的导出预览（只读，不写任何文件）。 */
export interface TraeWbPreviewItem {
  trae_id: string;
  workbuddy_id: string;
  title: string;
  cwd: string;
  workspace_key: string;
  turns: number;
  /** 源会话里真正有回答的回合数（其余回合在 Trae 里本就没有回答）。 */
  answered: number;
  tool_steps: number;
  events: number;
  bytes: number;
}

export interface TraeWbPreview {
  preview: TraeWbPreviewItem[];
  skipped: { session_id: string; reason: string }[];
}

/** 单个会话的导出结果。 */
export interface TraeWbExportedSession {
  trae_id: string;
  workbuddy_id: string;
  title: string;
  cwd: string;
  workspace_key: string;
  turns: number;
  tool_steps: number;
}

/** Trae → WorkBuddy 导出结果。 */
export interface TraeWbExportReport {
  written_sessions: number;
  turns: number;
  tool_steps: number;
  target_uid: string;
  target_label: string;
  /** 本次落到的 WorkBuddy 工作区目录名。 */
  workspaces: string[];
  sessions: TraeWbExportedSession[];
  /** 写入后 WorkBuddy 库里的会话总数。 */
  verified_sessions: number;
  /** 导出前 WorkBuddy 是否在运行。 */
  was_running: boolean;
  /** 是否已自动重新拉起 WorkBuddy。 */
  relaunched: boolean;
  backup_dir: string;
  pruned_backups: number;
}

// ---------------------------------------------------------------------------
// WorkBuddy 本机垃圾清理（扫描 + 受控清除）
// ---------------------------------------------------------------------------

/** 一条可清理项。 */
export interface TraeWbCleanupItem {
  id: string;
  /** `session` 会删库行；`file` / `dir` 只搬文件。 */
  kind: "session" | "file" | "dir";
  category: string;
  title: string;
  uid: string;
  /** 归属账号显示名（会话类才有）。 */
  owner: string;
  updated_at: number;
  bytes: number;
  detail: string;
  /** 是否建议清理（前端默认勾选）。 */
  recommended: boolean;
  /** 将被搬走 / 删除的路径（确认弹窗逐条列出）。 */
  paths: string[];
}

/** 一类可清理项。 */
export interface TraeWbCleanupCategory {
  key: string;
  title: string;
  desc: string;
  count: number;
  bytes: number;
  items: TraeWbCleanupItem[];
}

/** `~/.workbuddy` 里的占用大头（只读说明，解释「为什么这么占地方」）。 */
export interface TraeWbCleanupHolding {
  name: string;
  path: string;
  bytes: number;
  /** 本工具是否提供了清理入口。 */
  cleanable: boolean;
  note: string;
}

/** 清理扫描结果（只读）。 */
export interface TraeWbCleanupScan {
  available: boolean;
  data_root: string;
  db_path: string;
  running: boolean;
  exe: string | null;
  generated_at: number;
  log_keep_days: number;
  categories: TraeWbCleanupCategory[];
  totals: {
    count: number;
    bytes: number;
    recommended_count: number;
    recommended_bytes: number;
    sessions: number;
  };
  large_holdings: TraeWbCleanupHolding[];
  trash: { dir: string; count: number; bytes: number };
  /** 本次结果是否直接来自磁盘缓存（有缓存就用缓存，不再按时间过期）。 */
  cached?: boolean;
  /** 这份数据的生成时间（毫秒）；实时扫描时等于 `generated_at`。 */
  scannedAt?: number;
  /** 距离生成过了多久（毫秒）；实时扫描为 0。 */
  ageMs?: number;
  /** 缓存已超过 10 分钟阈值 —— 界面提示「建议重新扫描」，但**不会**自动重扫。 */
  stale?: boolean;
}

/** 清理执行结果。 */
export interface TraeWbCleanupReport {
  requested: number;
  purged: number;
  sessions: number;
  rows_deleted: number;
  files_removed: number;
  planned_bytes: number;
  hard: boolean;
  /** 彻底删除时才真正释放的字节数。 */
  reclaimed_bytes: number;
  trash_dir: string;
  backup_dir: string;
  verified_sessions: number;
  was_running: boolean;
  relaunched: boolean;
  failed: string[];
  skipped: { id: string; reason: string }[];
}

// ---------------------------------------------------------------------------
// Trae 本机清理（会话 / 工具残留 / 客户端残留 / 回收站）
// ---------------------------------------------------------------------------

/** 一条可清理项。 */
export interface TraeCleanupItem {
  id: string;
  /** `session` 会删库行；`batch` 是一组同批备份文件；`file` / `dir` 只搬文件。 */
  kind: "session" | "batch" | "file" | "dir";
  category: string;
  title: string;
  detail: string;
  bytes: number;
  bytes_mb: number;
  /** 是否建议清理（前端默认勾选）。 */
  recommended: boolean;
  /** 该项需要先关闭 Trae 客户端才能清理（缓存被进程占用）。 */
  needs_client_stop: boolean;
  client_key: string;
  client_label: string;
  /** 会话类才有。 */
  session_id: string;
  turns: number;
  owner?: string;
  owner_uid?: string;
  updated: string;
  created?: string;
  /**
   * 备份批次专用：这一批**是否超出了设置里的保留策略**。
   * ⚠️ 由后端 `settings::excess_with_reasons` 统一判定 ⇒ 与真正删文件的判据同源。
   */
  over_policy?: boolean;
  /** 备份批次专用：超出策略的原因（可能是多条，用「；」连接），例如「超过 30 天；超过保留份数（每客户端 3 份）」。 */
  policy_reason?: string;
  /**
   * 备份批次专用：是不是该客户端**最旧**的一批（最新那批不算）。
   * 清理顺序是「先从最老的清」，所以界面上给它一个「最旧」标记，让规则看得见。
   */
  oldest?: boolean;
  /**
   * 「已并入、本机已没有它自己的程序」的客户端留下的那**一条**汇总项（T61）。
   *
   * ⚠️ 为什么要有这个字段：合并后那两个 SOLO 只有历史数据，但它们的缓存本来是**逐目录**
   * 列的，真机会刷出 17 行 `TRAE SOLO CN · Cache / Code Cache / …` —— 看着像这个客户端还装着。
   * 后端把它们折成一条并打上这个标记，界面加「已并入」徽章，说明里写清「只剩历史数据、
   * 删除不会结束任何进程」。**这也是自查探针断言「影子没被拆回十几行」的钩子。**
   */
  merged_shadow?: boolean;
  /** 折成一条时吃掉的路径条数（仅 `merged_shadow` 项有）。 */
  merged_paths?: number;
  /** 将被删除 / 搬走的路径（确认弹窗逐条列出）。 */
  paths: string[];
}

/** 一类可清理项。 */
export interface TraeCleanupCategory {
  id: string;
  title: string;
  desc: string;
  count: number;
  bytes: number;
  bytes_mb: number;
  recommended_count: number;
  items: TraeCleanupItem[];
  /**
   * 「工具残留」这一类才有：当前生效的整库备份保留策略。
   * 界面直接显示它的 `summary`（后端原文），**不要自己拼** —— 否则就成了同一屏两个说法。
   */
  backup_policy?: CleanupBackupPolicy;
}

/** 清理扫描结果（只读）。 */
export interface TraeCleanupScan {
  store_root: string;
  trash_root: string;
  total_bytes: number;
  total_mb: number;
  categories: TraeCleanupCategory[];
  /** 扫描时发现的注意事项（例如客户端正在运行）。 */
  notes: string[];
  /** 本次结果是否直接来自磁盘缓存（有缓存就用缓存，不再按时间过期）。 */
  cached?: boolean;
  /** 这份数据的生成时间（毫秒）。 */
  scannedAt?: number;
  /** 距离生成过了多久（毫秒）；实时扫描为 0。 */
  ageMs?: number;
  /** 缓存已超过 10 分钟阈值 —— 界面提示「建议重新扫描」，但**不会**自动重扫。 */
  stale?: boolean;
}

/** 清理执行结果。 */
export interface TraeCleanupReport {
  ok: boolean;
  /** 是否直接彻底删除（false = 移入回收站）。 */
  hard: boolean;
  removed: number;
  freed_bytes: number;
  freed_mb: number;
  session_count: number;
  details: Array<{
    kind: string;
    category?: string;
    path?: string;
    bytes?: number;
    client?: string;
    count?: number;
  }>;
  errors: string[];
  unknown_ids: string[];
  trash_root: string;
  /** 被删除会话的云端归属（本地删完后据此同步云端记录）。 */
  session_targets?: Array<{ client_key: string; session_id: string; owner_uid: string }>;
  /** 云端同步删除的逐条结果（缺失表示本次没有会话被删）。 */
  cloud?: Array<{
    session_id: string;
    attempted: boolean;
    ok?: boolean;
    reason?: string;
    error?: string;
  }>;
}

// ---------------------------------------------------------------------------
// WorkBuddy 账号管理（国内版）
// ---------------------------------------------------------------------------

export interface WorkbuddyAccount {
  id: string;
  uid: string;
  name: string;
  nickname: string | null;
  email: string | null;
  hasToken: boolean;
  expiresAt: number | null;
  lastUsedAt: number | null;
  isCurrent: boolean;
}

export interface WorkbuddyAccountList {
  accounts: WorkbuddyAccount[];
  currentUid: string | null;
  loggedIn: boolean;
  authFilePath: string;
}

export interface WorkbuddySwitchPrecheck {
  running: boolean;
  exe: string | null;
  loggedIn: boolean;
  currentUid: string | null;
  hasToken: boolean;
  alreadyCurrent: boolean;
  authFilePath: string;
}

export interface WorkbuddySwitchResult {
  ok: boolean;
  accountId: string;
  uid: string;
  backup: string | null;
  killed: string[];
  relaunched: boolean;
  /**
   * `relaunched=false` 时的**原因**（客户端没起来）。
   *
   * 不为空时界面必须说「登录态已写入，但客户端没启动」，不能显示「切换成功已重启」。
   */
  relaunchError?: string | null;
  /**
   * 非空 = 客户端启动后**把登录态换回了这个 uid**（账号没真正切过去）。
   *
   * 常见于新 token 不被客户端接受时它回退旧账号 —— 界面要点名，别让用户以为成功了。
   */
  revertedTo?: string | null;
  /**
   * `true` = 客户端**还没启动**，因为会话语义有分歧，等用户裁决后再启。
   *
   * 界面必须弹窗让用户选，选完（或明确「不做改动」）调 `workbuddySwitchFinish`。
   */
  restartDeferred?: boolean;
  /**
   * 有分歧的关联组，**每组含全部成员**（不止源/目标两方）。
   *
   * 最新内容可能落在第三个账号上，所以让用户从整组里选标准，而不是二选一。
   */
  divergence?: WbSessionGroup[];
  /** 定时任务同步报告（`ok:false` 表示切号成功但同步失败，界面要照实说）。 */
  automationSync?: {
    ok: boolean;
    /** 整体不需要同步（同一账号 / 设置里关闭）——与 `skippedNames`（去重跳过的任务名）不同。 */
    notNeeded?: boolean;
    reason?: string;
    error?: string;
    copied?: string[];
    /**
     * **覆盖模式**下被刷新了内容的目标任务名（`skip` 模式下恒为空）。
     *
     * 与 `copied` 分开：一个是"新增了一条"，一个是"改了已有那条"，
     * 对用户的影响完全不同，混在一个数字里会看不懂。
     */
    overwritten?: string[];
    /** 这次生效的模式（`skip` / `overwrite`）—— 改了设置也能在报告里核对。 */
    mode?: AutomationSyncMode;
    /**
     * **覆盖模式**下被合并掉（软删除）的重复行所属任务名。
     *
     * 与 `overwritten` 不同：那里是"刷新了内容"，这里是"多出来的同款被并掉了"。
     * 同名同周期 = 同一个任务，所以覆盖模式下历史重复会收敛成一条。
     */
    mergedNames?: string[];
    /**
     * `skip` 模式下目标账号里"同名同周期但多余"的行数（>0 = 有重复未合并）。
     * 覆盖模式下会被合并，这个数字恒为 0。
     */
    extraDuplicates?: number;
    skippedNames?: string[];
    /** 这次切号时**设置里**是不是开着（`false` ⇒ 压根没尝试，别怪没生效）。 */
    enabled?: boolean;
    /** 切换前的账号 uid（源）。`null` = 切换前没有登录态。 */
    fromUid?: string | null;
    /** 目标账号 uid。 */
    toUid?: string;
    /** 源账号名下的任务总数；`0` = 本来就没任务（不是没同步）。 */
    sourceCount?: number;
    from?: string;
    to?: string;
  } | null;
  /**
   * 会话自动同步报告（设置里「切号时自动同步会话」打开才有实际动作）。
   *
   * ⚠️ `ok:false` = **切号成功、会话没同步**：界面必须照实说，不许吞成「切换成功」。
   */
  sessionLink?: {
    ok: boolean;
    /** 首次自动同步：只登记已有副本，不搬历史存量。 */
    firstRun?: boolean;
    /** 没做事（设置关闭 / 只有一个账号 / 已全部同步）。此时 `reason` 有话说。 */
    notNeeded?: boolean;
    reason?: string;
    error?: string;
    copied?: number;
    /** 目标账号本来就有同一段对话的副本，只登记了关联、没有复制。 */
    adopted?: number;
    planned?: number;
    skipped?: number;
    noBody?: number;
    /** 已关联副本里真正被内容同步（纯追加）改写的份数。 */
    refreshed?: number;
    /**
     * 两边**本来就已经一致**的份数。
     *
     * ⚠️ 与 `refreshSkipped` 严格分开：它代表「已经是想要的状态」，
     * 不是「没同步成功」。混在一起会让用户看到「明明没有分歧」（2026-11-02 反馈）。
     */
    refreshSame?: number;
    /** 真问题（正文缺失 / 读失败 / 写失败）—— 界面要能说清为什么没动。 */
    refreshSkipped?: Array<{
      id: string;
      title?: string;
      targetSessionId?: string;
      reason: string;
    }>;
    /**
     * 分歧：两边都有新内容，网关不替用户决定谁对。
     *
     * 界面据此弹窗让用户选「以哪边为准」；选定后走
     * `workbuddySessionGroupUnify(groupKey, 选定副本的 sessionId, true)`。
     */
    diverged?: Array<{
      id: string;
      title?: string;
      targetSessionId?: string;
      /** 源副本所属账号（刚切走的那个）。 */
      sourceUid?: string;
      /** 关联组键（`link:<组 id>`），交给 unify 用。 */
      groupKey?: string;
      reason: string;
    }>;
  } | null;
}

/** 切号弹窗里「会话同步」那一栏的状态。 */
export type WorkbuddySwitchLinkState = "linked" | "missing" | "twin" | "unlinked";

export interface WorkbuddySwitchSessionRow {
  sessionId: string;
  title: string;
  updatedAt: number;
  hasBody: boolean;
  bodyBytes: number;
  cwd: string;
  state: WorkbuddySwitchLinkState;
  /** 已关联（linked/missing/twin）默认勾选；没关联的留给用户主动新增。 */
  defaultChecked: boolean;
  /** 没正文的会话复制不了 —— 界面要禁掉勾选框并说明。 */
  disabled: boolean;
  targetSessionId?: string | null;
  /**
   * 同标题重复组（空串 = 标题唯一）。
   *
   * WorkBuddy 的定时任务每次运行都新建会话、标题相同（「每日 AI 推送」），
   * 一个账号里会有好几条同名会话。`isNewest` 为 false 的是同组较旧副本：
   * 后端默认不勾（避免切一次号就搬 N 份重复副本），界面用「只看最新」默认折叠。
   */
  dupGroup?: string;
  /** 同组在**当前账号**里的份数（唯一标题为 1）。 */
  dupGroupSize?: number;
  isNewest?: boolean;
  /** `latest` 组内最新；`equal` 与最新逐行一致；`diverged` 内容不同。 */
  dupRelation?: string;
  dupNote?: string;
}

export interface WorkbuddySwitchSessionPlan {
  ok: boolean;
  error?: string;
  sourceUid: string;
  targetUid: string;
  counts: {
    total: number;
    linked: number;
    missing: number;
    twin: number;
    unlinked: number;
    /** 与逐行 `defaultChecked` 同源（已排除同标题较旧副本）。 */
    checked: number;
    /** 同标题重复组数。 */
    dupGroups?: number;
    /** 较旧副本条数。 */
    dupOlders?: number;
    /** 其中「本来会默认勾上、因重复被跳过」的条数。 */
    dupSkipped?: number;
  };
  sessions: WorkbuddySwitchSessionRow[];
}

/** 切号时传给后端的会话同步选择。 */
export interface WorkbuddySwitchSessionSelection {
  mode: "selected" | "none";
  sessionIds: string[];
}

export interface WorkbuddyOAuthStart {
  loginId: string;
  verificationUri: string;
  expiresIn: number;
}

export interface WorkbuddyOAuthPoll {
  done: boolean;
  result?: { id: string | null; uid: string | null; name: string };
  error?: string | null;
}

export interface WorkbuddyImportPreview {
  items: Array<{
    name: string;
    uid: string | null;
    action: "create" | "update";
    hasToken: boolean;
  }>;
  count: number;
}

// ---------------------------------------------------------------------------
// T46 · S4 WorkBuddy 会话编辑器
//
// 数据模型与 Trae **完全不同**：元数据是 `workbuddy.db` 的 `sessions` 一张表，
// 正文是 `projects/<工作区>/<cid>.jsonl`（**一行一个事件**）。
// 所以读分两步（回合索引 / 按行区间取完整行），写走「操作数组」（只回传改动过的行）。
// ---------------------------------------------------------------------------

/** `sessions` 表的一列（`PRAGMA table_info`）。 */
export interface WbEditColumn {
  name: string;
  type: string;
  notNull: boolean;
  pk: boolean;
  dflt: string | null;
  /** 库里是 TEXT、存的是 JSON。sessions 表目前恒为 false。 */
  json: boolean;
  /** 主键（`id`）：不可改，也不参与写回。 */
  readOnly: boolean;
}

/**
 * 正文一行派生出的种类。**由后端判定**（`workbuddy_session_edit::classify_line`），
 * 前端只按它决定画成什么卡片 —— 分类规则只有一处实现。
 */
export type WbLineKind =
  | "user" // 真实用户提问（正文包在 <user_query> 里）
  | "auto" // 客户端自动续写 / 后台任务通知（role=user 但不是用户敲的）
  | "summary" // 纯内部上下文摘要（界面上看不见）
  | "assistant" // 助手回答
  | "reasoning" // 思考
  | "tool_call" // 工具调用
  | "tool_result" // 工具结果
  | "meta" // ai-title / session-meta / file-history-snapshot
  | "message" // 其它 role 的 message
  | "unknown"
  | "bad";

/** 轻量行描述（`edit_doc` 的回合索引里用；`text` 可能被截断）。 */
export interface WbLineSummary {
  index: number;
  type: string;
  kind: WbLineKind;
  label: string;
  name: string;
  status: string;
  timestamp: number;
  bytes: number;
  textBytes: number;
  text: string;
  textTruncated: boolean;
  /** `text` 在该行 JSON 里的路径；null = 不能就地改（只能改原始 JSON）。 */
  textPath: (string | number)[] | null;
  /** 用户提问是否包在 `<user_query>…</user_query>` 里。 */
  wrapped: boolean;
  parseError: string | null;
}

/** 完整行（`edit_lines` 返回）：带解析后的 `json` 与原始文本 `raw`。 */
export interface WbEditLine extends WbLineSummary {
  raw: string;
  json: Record<string, unknown> | null;
}

/** 一个回合：从一条真实用户提问到下一条之前。 */
export interface WbEditTurn {
  index: number;
  start: number;
  /** 结束行号（不含）。 */
  end: number;
  lines: number;
  userText: string;
  replyText: string;
  tools: string[];
  time: number;
  status: string;
}

export interface WbEditBody {
  path: string;
  /** 相对 `projects/` 的工作区目录名。 */
  workspace: string;
  exists: boolean;
  bytes: number;
  lineCount: number;
}

/** 会话编辑器读模型。 */
export interface WbEditDoc {
  clientKey: string;
  sessionId: string;
  ownerUid: string;
  ownerLabel: string;
  title: string;
  /** `sessions` 行全字段（BLOB 用 `{"$blob": …}` 标记，可逆往返）。 */
  row: Record<string, unknown>;
  columns: WbEditColumn[];
  body: WbEditBody;
  turns: WbEditTurn[];
  /** 第一条用户提问之前的行号（`session-meta` / `ai-title` 常落在这里）。 */
  head: number[];
  /** 种类 → 行数（键：user / auto / summary / assistant / reasoning / toolCall / toolResult / meta / bad / message / unknown）。 */
  counts: Record<string, number>;
  /**
   * **行号 → 种类**（长度 = `body.lineCount`）。
   *
   * 前端把它回传给校验命令，后端才能在不读整份正文的前提下算出
   * 「删掉的行里有几条用户提问」（空会话硬拦）—— 判据只有后端一份。
   */
  lineKinds: WbLineKind[];
  warnings: string[];
}

/** 一次行取回的返回。 */
export interface WbEditLinesResult {
  ok: boolean;
  sessionId: string;
  from: number;
  to: number;
  lines: WbEditLine[];
}

/** 分级校验结果（后端 `validate_submit`）。 */
export interface WbEditReport {
  errors: string[];
  warnings: string[];
  errorCount: number;
  warnCount: number;
  stats: Record<string, unknown>;
}

/** 写入目标账号。 */
export interface WbEditTargetAccount {
  uid: string;
  label: string;
  sessions: number;
}

export interface WbEditTargets {
  ok: boolean;
  error?: string;
  accounts: WbEditTargetAccount[];
}

/** 写入结果。校验没过时 `ok=false` + `errors`，**不是 Err**。 */
export interface WbEditSaveResult {
  ok: boolean;
  mode?: "overwrite" | "insert";
  /** 源会话 id。 */
  sourceId?: string;
  /** 最终写入的会话 id（`insert` 模式下是新 UUID）。 */
  sessionId?: string;
  ownerUid?: string;
  ownerLabel?: string;
  lines?: number;
  bodyPath?: string;
  bodyBackup?: string;
  dbBackup?: string;
  warnings?: string[];
  /** `ok=false` 时：校验阶段说明。 */
  stage?: string;
  errors?: string[];
  /**
   * `ok=false` 时的机器判据。
   *
   * `clientRunning` = 目标账号正被 WorkBuddy 占用，后端**没有**写入，等界面确认
   * 「要不要退出客户端再写」（确认后重调并带 `closeClient: true`）。
   * 不用错误文案做匹配，改了文案就失效。
   */
  code?: "clientRunning" | string;
  /** 本次是否由本工具退出了 WorkBuddy（只有确认过才会）。 */
  clientStopped?: boolean;
  /** 退出过的话：有没有重新拉起来。 */
  clientRelaunched?: boolean;
  /** 重新拉起失败的原因（必须如实展示，不能假装开回来了）。 */
  restartError?: string;
}

/** 正文改动操作（只回传**改动过**的那几行）。 */
export type WbEditOp =
  | { op: "replace"; index: number; json: unknown }
  | { op: "delete"; indexes: number[] }
  | { op: "insert"; at: number; json: unknown }
  | { op: "append"; json: unknown };

// ---------------------------------------------------------------------------
// WorkBuddy 会话记录 / 复制 / 关联（国内版）
// ---------------------------------------------------------------------------

export interface WbSessionItem {
  id: string;
  title: string;
  cwd: string;
  /**
   * 归属的工作空间（后端 `workspace_of()` 算的展示名，取 cwd 最后一段）。
   * `cwd` 为空时是「（未归属）」，不是一个空字符串 —— 界面不要自己再猜。
   */
  workspace: string;
  /** 工作空间的稳定键（cwd 归一化后小写）。分组只认它，展示只认 `workspace`。 */
  workspaceKey: string;
  /** 原样路径（正斜杠），用于提示与快速定位目录。 */
  workspacePath: string;
  model: string;
  createdAt: number;
  updatedAt: number;
  hasBody: boolean;
  bodyBytes: number;
  dupGroup: string;
  /**
   * 同组内是否为最新副本 —— **跨账号的全局标记**（同一段对话在多账号各有一份，全局只有一份最新）。
   *
   * ⚠️ 不要用它决定「列表里显示哪一条」：某个账号的那一组可能一条都不是全局最新
   *    （真机实测「每日 AI 新闻推送」在账号 e925618e / fbd4139a 里全为 false），
   *    按它折叠会把整组折叠掉。要折叠请用 `@/lib/wb-dup` 的 `newestIdByGroup()`（本账号口径）。
   */
  isNewest: boolean;
  dupNote: string;
  /**
   * 是否在 WorkBuddy 客户端里置顶。
   *
   * 来源是客户端的侧栏快照（`~/.workbuddy/<uid>/sidebar-list-snapshot.json`），
   * 不是 `workbuddy.db`（那张 `sessions` 表没有置顶列）。所以客户端里刚置顶、
   * 还没退出重开时，这里可能还是旧值。
   */
  pinned: boolean;
}

/** 三个产品会话页共用的「正文命中一处」。 */
export interface SessionTextHit {
  /** `user` = 提问，`assistant` = 回答。 */
  role: string;
  snippet: string;
  at: number;
}

/** 三个产品会话页共用的正文搜索命中会话。 */
export interface SessionTextHitSession {
  sessionId: string;
  title: string;
  workspace: string;
  workspaceKey?: string;
  updatedAt: number;
  pinned: boolean;
  hits: number;
  items: SessionTextHit[];
  ownerUid?: string;
  ownerLabel?: string;
}

/** 三个产品会话页共用的正文搜索结果。 */
export interface SessionTextSearchResult {
  ok?: boolean;
  error?: string;
  query: string;
  sessions: SessionTextHitSession[];
  matchedSessions?: number;
  truncated?: boolean;
  /** 扫了多少个单元（Trae/Qoder = 行，WB = 文件）。 */
  scanned?: number;
  elapsedMs?: number;
}

export interface WbSessionList {
  ok: boolean;
  uid: string;
  label?: string;
  count: number;
  sessions: WbSessionItem[];
  error?: string;
}

export interface WbAccountSessions {
  uid: string;
  /** 账号显示名（昵称 / 手机号 + uid 尾号）——界面一律用它，不要用 uid 前缀。 */
  label?: string;
  count: number;
  sessions: WbSessionItem[];
}

export interface WbSessionListByAccount {
  ok: boolean;
  accounts: WbAccountSessions[];
  error?: string;
}

export interface WbSessionTurn {
  userText: string;
  assistantText: string;
  createdAt: number;
  updatedAt: number;
  events: number;
  toolCalls: number;
}

export interface WbSessionDetail {
  ok: boolean;
  session?: WbSessionItem;
  bodyPath?: string | null;
  aiTitle?: string | null;
  turnCount?: number;
  turns?: WbSessionTurn[];
  bodyError?: string;
  error?: string;
}

export interface WbSessionCopyPreviewItem {
  id: string;
  title?: string;
  available: boolean;
  reason?: string;
  hasBody?: boolean;
  bodyBytes?: number;
  alreadyLinked?: boolean;
  targetSessionId?: string | null;
}

export interface WbSessionCopyPreview {
  ok: boolean;
  sourceUid: string;
  targetUid: string;
  appRunning: boolean;
  targetIsCurrent: boolean;
  blocked: boolean;
  reason?: string | null;
  items: WbSessionCopyPreviewItem[];
  error?: string;
}

export interface WbSessionCopyReport {
  ok: boolean;
  sourceUid: string;
  targetUid: string;
  copied: Array<{
    sourceId: string;
    targetId: string;
    title: string;
    bodyPath: string;
    groupId: string;
  }>;
  skipped: Array<{ id: string; title: string; reason: string; targetSessionId: string }>;
  count: number;
  backup: string;
  edgeSyncSkipped: Array<{ name: string; path: string; size: number }>;
  note: string;
}

/**
 * 多目标复制的结果（`workbuddy_session_copy_multi`）。
 *
 * ⚠️ `ok` 是「**有没有**目标成功」，不是「全部成功」：每个目标独立成败，
 * 界面必须按 `targets[]` 逐条显示，不能用一句「已复制」盖过去。
 */
export interface WbSessionCopyMultiReport {
  ok: boolean;
  /** 成功的目标账号数。 */
  okCount: number;
  /** 去重、剔除源账号之后的目标总数。 */
  targetCount: number;
  /** 成功的那些目标里，复制成功的会话条数合计（与 `okCount` 同源，界面别自己再算）。 */
  count: number;
  sourceUid: string;
  targets: Array<{
    targetUid: string;
    ok: boolean;
    count?: number;
    backup?: string | null;
    error?: string;
    skipped?: Array<{ id: string; title: string; reason: string }>;
  }>;
  /** 本次是否由本工具退出了 WorkBuddy（用户确认过才会）。 */
  clientStopped?: boolean;
  /** 是否已自动重新打开。 */
  clientRelaunched?: boolean;
  /** 重新打开失败时的原因（不静默）。 */
  restartError?: string;
}

export interface WbSessionLinkAllReport {
  ok: boolean;
  /** 复制后所在关联组的 key（`link:<组id>`），供界面换掉手上的旧 key。 */
  groupKey?: string;
  /**
   * `copy` = 全量复制；`incremental` = 只搬新会话；`adoptOnly` = 只登记已有副本。
   */
  mode?: "copy" | "incremental" | "adoptOnly" | string;
  /** 切号流程的第一次自动同步：只登记、不复制（历史存量留给手动一键）。 */
  firstRun?: boolean;
  /** WorkBuddy 本来是开着的，是这次写入前由本工具替你退出的。 */
  clientStopped?: boolean;
  /** 写完之后本工具已经把它重新拉起来了。 */
  clientRestarted?: boolean;
  /** 自动重启失败的原因（有值就说明客户端还是关着的）。 */
  restartError?: string;
  /** 同步做完了但进度没写进设置（下次会重复登记一次，无害）。 */
  progressWarning?: string;
  /** 没有需要做的（只有一个账号 / 已经全部互通）。此时 `reason` 一定有话说。 */
  notNeeded?: boolean;
  reason?: string;
  /** 本次真正复制出去的副本数。 */
  copied: number;
  /** 目标账号本来就有的同内容副本，只登记了组关系、没有复制。 */
  adopted?: number;
  /** 目标账号已有同内容副本但已属于别的关联组 —— 不抢过来，跳过。 */
  alreadyThere?: number;
  /** 计划里要复制的条数（= 复制数 + 被跳过的条数）。 */
  planned: number;
  /** 参与的账号 uid（不含被停用的）。 */
  accounts: string[];
  byTarget?: Array<{ uid: string; label: string; count: number }>;
  skipped?: number;
  /** 没有正文文件、无法复制的会话数（如实计数，不假装成功）。 */
  noBody?: number;
  /** 预览：这次要搬的正文总字节数（按源会话大小累加）。 */
  totalBytes?: number;
  /** 预览：WorkBuddy 是否正在运行（在跑时一键互通会被后端拒绝）。 */
  clientRunning?: boolean;
  backup?: string;
  edgeSyncSkipped?: Array<{ name: string; path: string; size: number }>;
  storePath?: string;
  note?: string;
  error?: string;
}

/**
 * 关联会话：某个账号下「同一段对话」的一个副本。
 *
 * `relation` 是后端比对出来的关系，界面靠它区分「只是落后」（可安全同步）与
 * 「各写各的」（必须人选来源）。`recordCount` 为 `null` 表示没算过，不是 0 条。
 */
export interface WbGroupMember {
  uid: string;
  accountName: string;
  sessionId: string;
  title: string;
  project: string;
  updatedAt: number;
  recordCount: number | null;
  /**
   * 真实提问条数（快速比对口径）。`null` = 没算过 / 不适用（逐行口径、过期结论），
   * 不是 0 条 —— 与 `recordCount` 同款纪律。
   */
  questionCount: number | null;
  /**
   * 本次结论的比对口径：`full` 逐行（权威）/ `questions` 提问（快速，权威性低一档）
   * / 空 = 无结论。界面据此区分「完全一致」与「提问一致」。
   */
  compareBasis: "full" | "questions" | "" | string;
  /** `ready` 有正文；`missing` 库里有行、正文文件没了；`gone` 会话本身已不存在。 */
  contentState: "ready" | "missing" | "gone" | string;
  /** `latest` / `equal` / `behind` / `ahead` / `diverged` / `no-body` / `unknown`。 */
  relation: string;
  isNewest: boolean;
  digest: string;
  reason: string;
}

/** 一段对话的关联组：同一段内容在各账号下的副本集合。 */
export interface WbSessionGroup {
  key: string;
  /** 有正式关联记录时是组 id；来自同标题聚类时为 null。 */
  groupId: string | null;
  title: string;
  project: string;
  updatedAt: number;
  memberCount: number;
  accountNames: string[];
  status: "consistent" | "pending" | "diverged" | "missing" | "unknown" | string;
  statusText: string;
  /**
   * 「待同步」的原因，界面文案据此分开说：
   * `behind` = 有副本内容真的落后（可安全快进）；
   * `stale`  = 上次比对之后这份又有新内容（只有它自己的结论作废，其余仍然有效）。
   * 缺账号不再占用状态（用户要求「显示相同就行」）。
   */
  statusReason?: "behind" | "stale" | "";
  /** 内容确实落后的副本数（`statusReason === "behind"` 时 > 0）。 */
  behindCount?: number;
  /** 上次比对之后又有新内容的副本数（`statusReason === "stale"` 时 > 0）。 */
  staleCount?: number;
  /** 推荐来源副本（内容最新）。 */
  sourceSessionId: string;
  /**
   * 「内容最新」的那份：有比对结论时是权威结论，没有时退化为**按修改时间**。
   *
   * 切号时的分歧弹窗里，后端会**强制比对**这几组，所以它通常是可靠答案。
   */
  newestSessionId?: string;
  /** 按文件修改时间最新的那份（永远给，供比对不可用时兜底）。 */
  newestByTimeSessionId?: string;
  /** `content` = 有逐行比对结论；`mtime` = 只能按修改时间判。 */
  newestBasis?: "content" | "mtime";
  /**
   * 组级比对口径：`full` 逐行（权威）/ `questions` 提问（快速）/ 空 = 无结论。
   * 混合口径时后端按 `full` 报（宁低勿高），界面据此调整「一致」类文案。
   */
  compareBasis?: "full" | "questions" | "" | string;
  canUnify: boolean;
  missingAccounts: Array<{ uid: string; label: string }>;
  /** 还没有这份会话的账号数（仅用于「关联新账号」，不影响状态）。 */
  missingCount?: number;
  members: WbGroupMember[];
}

export interface WbSessionGroupsReport {
  ok: boolean;
  accounts?: Array<{ uid: string; label: string }>;
  accountTotal?: number;
  /** WorkBuddy 正在运行：此时「同步」会被后端拒绝（正文会被客户端写回）。 */
  clientRunning?: boolean;
  counts?: {
    all: number;
    pending: number;
    diverged: number;
    consistent: number;
    missing: number;
    unknown: number;
  };
  items?: WbSessionGroup[];
  note?: string;
  error?: string;
}

export interface WbGroupCandidate {
  sessionId: string;
  uid: string;
  accountName: string;
  title: string;
  project: string;
  updatedAt: number;
}

export interface WbGroupCandidatesReport {
  ok: boolean;
  items?: WbGroupCandidate[];
  accounts?: Array<{ uid: string; label: string }>;
  clientRunning?: boolean;
  error?: string;
}

export interface WbGroupUnifyReport {
  ok: boolean;
  /**
   * 同步之后的组 key。同标题簇被登记成正式关联组时 key 会从 `dup:标题`
   * 变成 `link:<组id>`，界面必须换用这个 key，否则详情打不开。
   */
  groupKey?: string;
  source?: { uid: string; sessionId: string };
  synced?: Array<{ uid: string; sessionId: string }>;
  syncedCount?: number;
  /** 被覆盖的原正文备份目录（可人工恢复）。 */
  backupDir?: string;
  dbBackup?: string;
  /** WorkBuddy 本来是开着的，是这次写入前由本工具替你退出的。 */
  clientStopped?: boolean;
  /** 写完之后本工具已经把它重新拉起来了（`clientStopped` 为真时才可能有意义）。 */
  clientRestarted?: boolean;
  /** 自动重启失败的原因（有值就说明客户端还是关着的，得让用户手动开）。 */
  restartError?: string;
  /**
   * 写入后是否**回读校验**过并确认各副本内容一致（后端真读盘算摘要，不是「我刚写过」）。
   *
   * 体积超限的组默认不比对，界面只能写「无法确认」；同步是唯一能让工具知道
   * 「现在它们确实一样」的动作，所以这个结论必须带到界面上，不能只说「同步成功」。
   */
  verified?: boolean;
  /** 校验得到的行数。 */
  verifiedLines?: number;
  /** 校验耗时（毫秒；大组要读几百 MB）。 */
  verifyMs?: number;
  /** 校验发现与来源不一致的会话 id（空 = 全部一致）。 */
  verifyMismatch?: string[];
  note?: string;
  error?: string;
}

export interface WbLinkMemberInfo {
  sessionId: string;
  alive: boolean;
  ownedBy?: string;
  title: string | null;
  updatedAt: number;
  hasBody: boolean;
}

export interface WbLinkGroup {
  groupId: string;
  title: unknown;
  source: WbLinkMemberInfo;
  target: WbLinkMemberInfo;
  verdict: "linked" | "targetMissing" | "sourceMissing" | "gone";
  canCopy: boolean;
  defaultChecked: boolean;
  linkedAt: number;
}

export interface WbLinksPreview {
  ok: boolean;
  storeStatus?: string;
  sourceUid: string;
  targetUid: string;
  count: number;
  groups: WbLinkGroup[];
  storePath?: string;
  error?: string;
}

export interface WbSessionDeleteReport {
  ok: boolean;
  uid: string;
  deleted: Array<{ id: string; title: string; bodyMoved: boolean }>;
  count: number;
  deletedAt: number;
  backup: string;
  killed: string[];
  relaunched: boolean;
  trashDir: string;
  moveErrors: string[];
}

// ---------------------------------------------------------------------------
// WorkBuddy 积分 / 积分包（国内版）
// ---------------------------------------------------------------------------

/** 一个积分包（归一化后的统一形态）。 */
export interface WbCreditResource {
  packageCode: string | null;
  packageName: string | null;
  total: number;
  remaining: number;
  used: number;
  status: number | null;
  /** 到期时间（毫秒）；null = 长期有效。 */
  expireAt: number | null;
  expired: boolean;
  /** 7 天内到期。 */
  expiringSoon: boolean;
}

/** 可查询积分的账号（不含任何凭据字段）。 */
export interface WbCreditAccountInfo {
  id: string;
  uid: string;
  name: string;
  /** plain = 明文可查；envelope = 加密信封查不了；missing = 无凭据。 */
  tokenState: "plain" | "envelope" | "missing";
  queryable: boolean;
  blockedReason: string | null;
}

/** 单账号积分查询结果。 */
export interface WbCreditItem {
  ok: boolean;
  account: WbCreditAccountInfo;
  totalCapacity?: number;
  totalRemaining?: number;
  expiringSoonRemaining?: number;
  expiredRemaining?: number;
  soonestExpireAt?: number | null;
  expiringSoon?: WbCreditResource[];
  expired?: boolean;
  packageCount?: number;
  /** 还有剩余、按到期时间升序的积分包（卡片上的「N 个积分包」用它统计）。 */
  activePackageCount?: number;
  resources?: WbCreditResource[];
  activeResources?: WbCreditResource[];
  updatedAt?: number;
  /** summary = 三路新接口；legacy = 旧单接口回退。 */
  source?: "summary" | "legacy";
  refreshed?: boolean;
  error?: string;
}

export interface WbCreditsResult {
  ok: boolean;
  accounts: WbCreditItem[];
  errors: Array<{ id: string; uid: string; name: string; error: string }>;
  updatedAt: number | null;
  cached: boolean;
  stale?: boolean;
  empty?: boolean;
  summary: {
    queried: number;
    succeeded: number;
    failed: number;
    totalCapacity?: number;
    totalRemaining?: number;
  };
}

export interface WbCreditsAccounts {
  ok: boolean;
  count: number;
  queryable: number;
  accounts: WbCreditAccountInfo[];
}

// ---------------------------------------------------------------------------
// 首页总览
// ---------------------------------------------------------------------------

export interface OverviewTraeDecrypted {
  exists: boolean;
  current: boolean;
  path: string;
  pages: number;
  tableCount: number;
  createdMs: number;
  sessionCount: number | null;
  dbBytes: number;
}

export interface OverviewTraeCredits {
  /** 该客户端账号库里的账号数。 */
  accountCount: number;
  /** 其中有多少个能联网查积分（有网页凭证）。 */
  queryable: number;
  /** 其中有多少个已经拉到过积分数据。 */
  withData: number;
  /** 合计剩余积分（只算拉取成功的账号）。 */
  totalRemaining: number;
  /** 最近一次成功拉取的时间（毫秒）；从没拉过是 null。 */
  updatedAt: number | null;
}

export interface OverviewTraeClient {
  key: string;
  label: string;
  installed: boolean;
  exe: string | null;
  userDataDir: string;
  hasLogin: boolean;
  /** 已并入哪个客户端（key）；null = 仍是独立客户端。 */
  mergedInto?: string | null;
  /** 本机能不能真把它跑起来（数据目录在 **且** 找得到主程序）。 */
  runnable?: boolean;
  /** 当前登录账号显示名（真实昵称 + uid 尾号）；未登录或读不出是 null。 */
  loginLabel: string | null;
  running: boolean;
  processCount: number;
  accounts: number;
  /** 该客户端自己的积分摘要（离线读 profile.json，不联网）。 */
  credits: OverviewTraeCredits;
  decrypted: OverviewTraeDecrypted;
}

export interface OverviewWorkbuddyAccount {
  id: string;
  uid: string;
  name: string;
  tokenState: "plain" | "envelope" | "missing";
  queryable: boolean;
  isCurrent: boolean;
  lastUsedAt: number | null;
}

export interface Overview {
  ok: boolean;
  generatedAt: number;
  trae: {
    clients: OverviewTraeClient[];
    installedClients: number;
    runningClients: number;
    accountTotal: number;
    sessionTotal: number;
    anyDecrypted: boolean;
    /** 排在最前且确有使用历史的客户端 key（全 0 分时是 null）——用来打「常用」徽标。 */
    topPick: string | null;
  };
  workbuddy: {
    running: boolean;
    processCount: number;
    processes: Array<{ name: string; pid: number }>;
    exe: string | null;
    loggedIn: boolean;
    currentUid: string;
    currentLabel: string | null;
    authFilePath: string;
    authFileExists: boolean;
    authFileBytes: number;
    accounts: OverviewWorkbuddyAccount[];
    accountCount: number;
    queryableCount: number;
    sessionCount: number | null;
    deletedSessionCount: number | null;
    bodyFileCount: number;
    dbPath: string;
    dbBytes: number;
    dbExists: boolean;
    lastSwitch: Record<string, unknown> | null;
  };
  credits: WbCreditsResult;
  notes: string[];
}

/** 落盘的「可回收空间」结果（前端扫完后写回缓存，下次首屏直接可用）。 */
export interface OverviewReclaimCache {
  traeBytes: number;
  wbBytes: number;
  totalBytes: number;
  /** 扫描完成时间（ms）。 */
  at: number;
}

/**
 * 只读总览缓存（`app_overview_cached`）。
 *
 * 启动时先拿它渲染界面（毫秒级），再后台调 `app_overview_snapshot` 刷新。
 * `empty = true` 表示本机还没写过缓存（首次运行 / 缓存被删），此时只能走实时计算。
 */
export interface OverviewCache {
  ok: boolean;
  empty: boolean;
  /** 这份缓存是什么时候算出来的（ms）；`empty` 时为 null。 */
  generatedAt: number | null;
  /** 距今多久（ms）；`empty` 时为 null。 */
  ageMs: number | null;
  snapshot: Overview | null;
  reclaim: OverviewReclaimCache | null;
}


// ---------------------------------------------------------------------------
// T46 · 会话编辑器
// ---------------------------------------------------------------------------

/** 会话编辑器：一列的元数据（来自 `PRAGMA table_info` + JSON 文本列判定）。 */
export interface TraeEditColumn {
  name: string;
  /** 声明类型（TEXT / INTEGER / …；可能为空）。 */
  type: string;
  notNull: boolean;
  pk: boolean;
  /**
   * 该列带 UNIQUE 索引 —— 也就是这张表的**身份列**。
   *
   * 光看 `pk` 不够：真机上 `chat_message` 的主键是自增 `id`，真正唯一的是
   * `message_id`（TEXT + UNIQUE），漏掉它就撞 `UNIQUE constraint failed`。
   * 「新增 / 复制一行」时这些列必须换成新值，映射漏一列就会被后端校验当场拦下。
   */
  unique: boolean;
  dflt: string | null;
  /**
   * 该列在库里是 TEXT，存的却是一段 JSON —— 读取时已解成真正的树，
   * 写入时再序列化回文本。前端因此可以按结构化表单渲染 `content` / `context`。
   */
  json: boolean;
  /** 自增主键（`id`）：不显示为可改，也不参与写回（交给 SQLite 分配）。 */
  readOnly: boolean;
}

/** 会话编辑器：一张表在该会话里的全部行。 */
export interface TraeEditTable {
  name: string;
  /** `session` = 用 session_id 取行；`message` = 用 message_id 间接取行。 */
  scope: "session" | "message";
  editable: boolean;
  /** `fts_*` 检索镜像：改动只影响搜索命中，不影响会话内容。 */
  derived: boolean;
  /**
   * 本表有多少个单元格被折叠成了「大字段引用」（`$jsonRef`）。
   * 真机实测：`chat_message_task.content` 单行可达 9.8 MB，一条会话合计 74 MB，
   * 全量塞给前端会把渲染冻死 —— 超过 32 KB 的单元格只回引用，点「展开」才拉内容。
   */
  refCount: number;
  columns: TraeEditColumn[];
  rows: Record<string, unknown>[];
}

/**
 * 大字段引用：超过阈值的 JSON 单元格不回内容，只回这个对象。
 *
 * ⚠️ 不展开就**原样保留**（写回时后端按 `pk` 回查原文），展开后才能改。
 * 所以前端可以放心地把它当「值」原样传来传去。
 */
export interface TraeJsonRef {
  $jsonRef: {
    /** 原行主键（SQLite INTEGER 主键，回查用）。 */
    pk: number | string;
    /** 原文字节数，用于提示体积、判断「没动过」。 */
    bytes: number;
    /** 开头一小段，让用户看得出这是什么。 */
    preview: string;
  };
}

/** 按需展开一个大字段的返回。 */
export interface TraeEditCellResult {
  ok: boolean;
  bytes: number;
  /** 解析好的 JSON 树（不是 JSON 文本时原样返回字符串）。 */
  value: unknown;
}

/** 会话编辑器：一条会话的完整可编辑文档。 */
export interface TraeEditDoc {
  clientKey: string;
  clientLabel: string;
  sessionId: string;
  title: string;
  /** 归属账号 uid（无归属为 null）。 */
  ownerUid: string | null;
  tables: TraeEditTable[];
  /** 表名 → 行数。 */
  counts: Record<string, number>;
  /** 全会话折叠成引用的单元格总数。 */
  refCount: number;
  /** 读取阶段的告警（例如库里缺 chat_message 表导致某些表被跳过）。 */
  warnings: string[];
}

/** 分级校验结果：`errors` 硬拦（不修好不让写），`warnings` 只提醒。 */
export interface TraeEditReport {
  ok: boolean;
  errors: string[];
  warnings: string[];
}

/** 跨账号写入时的一个候选目标账号。 */
export interface TraeEditTargetAccount {
  uid: string;
  /** 显示名（后端统一走 `trae_vault::account_label`，前端别自己截 uid）。 */
  label: string;
  /** 该账号在库里的工程数。 */
  projects: number;
  /** 该账号在库里的会话数。 */
  sessions: number;
}

/** 「跨账号写入」可选的目标账号清单。 */
export interface TraeEditTargets {
  clientKey: string;
  accounts: TraeEditTargetAccount[];
}

/** 写入结果。 */
export interface TraeEditSaveResult {
  ok: boolean;
  mode: "overwrite" | "insert";
  /** 源会话 id。 */
  sourceSessionId: string;
  /** 最终写入的会话 id（`insert` 模式下是新生成的）。 */
  sessionId: string;
  /** 是否做了 id 重映射（`insert` 模式为 true）。 */
  idRemapped: boolean;
  /** 跨账号写入的目标账号 uid（没跨账号时为 null）。 */
  targetUid: string | null;
  /** 表名 → 写入行数。 */
  tables: Record<string, number>;
  rows: number;
  /** 覆写模式下清掉的旧行数。 */
  removedRows: number;
  /**
   * 覆写模式下**原样保留**（用户没改）的表名。
   * 只改标题时这里会是除 `chat_session` 外的全部表 —— 也就是说那 74 MB 一行都没动。
   */
  skippedTables: string[];
  walMerged: number;
  pages: number;
  changedPages: number;
  /** 写入前的整库备份文件。 */
  backup: string[];
  relaunched: boolean;
  warnings: string[];
}

/**
 * 跨**客户端**写入的一个候选目标账号（T46 · S5，只给两个「数据迁移」页用）。
 *
 * ⚠️ 与 `TraeEditTargetAccount` / `WbEditTargetAccount` 的区别：那两个是**同客户端**的
 * 另一个账号；这个是**对面客户端**的账号。
 */
export interface CrossWriteAccount {
  uid: string;
  /** 目标 Trae 客户端的 key；WorkBuddy 侧是空串。 */
  clientKey: string;
  /**
   * `clientKey` 对应的**客户端显示名**（`Trae CN（国内版）` / `Trae（国际版）` / `WorkBuddy`）。
   *
   * ⚠️ 必须与账号名分开给：**Trae CN 与 TRAE SOLO CN 是两个客户端**，本机 3 个 uid 在两个
   * 客户端下各有一份（实测），混在一个账号下拉里既分不清、也选不对（见 [`crossKeyOf`]）。
   */
  clientLabel: string;
  /** 账号显示名，形如 `张三（uid …97eac1）`；**不含客户端名**（客户端由 `clientLabel` 单独给）。 */
  label: string;
  /** 该账号在本机没有会话库 ⇒ 写进去必然失败，界面上标注出来。 */
  noDb?: boolean;
}

/**
 * 跨端写入目标的**唯一标识**：`${clientKey}::${uid}`。
 *
 * ⚠️⚠️ 绝不能只用 `uid`：同一个 uid 会同时出现在 Trae CN 与 TRAE SOLO CN 两个客户端下
 * （实测本机 `…223728` / `…717036`… 都是两套）。老实现按 `uid` 反查账号，
 * `find()` 命中的是列表里第一个同名账号 ⇒ **选了 SOLO 却写到 IDE 库**。
 */
export function crossKeyOf(a: { clientKey: string; uid: string }): string {
  return `${a.clientKey}::${a.uid}`;
}

/**
 * 编辑器页脚的「跨客户端写入」能力（T46 · S5）。
 *
 * 数据迁移页传了它之后，页脚的同客户端「写入方式 / 写入到账号」会被替换成
 * 「写入到 <`toLabel`> 账号」—— 因为那两个页面要的就是**把这条会话搬到对面**。
 *
 * 落地方式遵循设计文档 §6 的约定「跨端写入复用现有导入链路」：
 * ① 有改动先把改动写回**源**会话（导入链路读的是源库里的内容，绕不过去）；
 * ② 再调用目标方向的既有迁移命令把它搬过去。**源会话不会被删。**
 */
export interface CrossWriteTarget {
  /** 目标客户端显示名："Trae" / "WorkBuddy"。 */
  toLabel: string;
  /**
   * 候选目标账号（平铺）。
   *
   * ⚠️ 账号清单里可能有**多个客户端**（Trae 侧就有国内版与国际版）——编辑器会按
   * `clientKey` 自动分组，先让用户选客户端、再列该客户端下的账号，不会混在一个下拉里。
   */
  accounts: CrossWriteAccount[];
  /** 目标账号清单读取失败的原因（非空只提示）。 */
  accountsError?: string | null;
  /** 目标侧当前不可写的原因（本机没有该客户端 / 没有数据），非空即禁用。 */
  blocked?: string | null;
  /** 默认选中的目标账号（[`crossKeyOf`] 形态）。 */
  defaultKey?: string | null;
  /**
   * 把这条会话搬到目标账号。返回一行结果说明（写进编辑器的写入日志）。
   * ⚠️ 调用**之前**编辑器已经把改动写回源会话了。
   */
  push: (target: CrossWriteAccount) => Promise<string>;
}

/**
 * 整库备份保留策略（T62）。
 *
 * ⚠️ 键名 **camelCase**，与后端 `settings::BackupRetention` 的 serde 命名、以及磁盘上
 * `~/.twin-switch/settings.json` 里的键**完全一致**（三处同一个形状，不会出现
 * 「界面存了 A、后端读的是 B」）。
 *
 * 它管的是「删会话 / 编辑回写 / 导入 / 导出」这四条链路留下的整库备份（每批 ≈ 300 MB）。
 */
export interface BackupRetention {
  /** 总开关。关掉 ⇒ 完全不自动清理（备份只增不减，到清理页逐批手动删）。 */
  enabled: boolean;
  /** **时间**：早于这个天数的批次清掉。`0` = 不按时间判。 */
  keepDays: number;
  /** **份数**：每个客户端各自保留多少批，超出的旧批清掉。`0` = 不按份数判。 */
  keepCount: number;
  /** **容量**：每个备份目录最多留多少 MB，从新到旧累加超出后更旧的清掉。`0` = 不按容量判。 */
  maxTotalMb: number;
}

/** 诊断日志设置。字段名与 `settings.json` / 后端结构**完全一致**（camelCase）。 */
export interface DiagLogSettings {
  /** 总开关。默认 `false`。 */
  enabled: boolean;
  /** `error` = 只记失败（默认）；`info` = 连正常流程一起记（量大，只建议短期开）。 */
  level: "error" | "info";
  /** 保留天数：早于今天-N 天的日期文件夹整个删掉。`0` = 不按天删。 */
  maxDays: number;
  /** 每个日期文件夹最多留几份文件（超出删最旧的）。`0` = 不按份数删。 */
  maxFiles: number;
  /** 单个文件上限（MB），写满轮转。`0` = 不轮转。 */
  maxMb: number;
}

/** 日志现状（`diag_log_status`）：占用与每天的文件数，设置页直接展示。 */
export interface DiagLogStatus {
  ok: boolean;
  enabled?: boolean;
  level?: string;
  maxDays?: number;
  maxFiles?: number;
  maxMb?: number;
  /** 日志根目录绝对路径。 */
  dir?: string;
  totalBytes?: number;
  totalFiles?: number;
  /** 每天的目录（按日期倒序）。 */
  days?: Array<{ day: string; bytes: number; files: number }>;
  error?: string;
}

/**
 * 「目标账号已有同一个定时任务」时的处理方式（`settings.json` 的
 * `workbuddyAutomationSyncMode`）。
 *
 * - `skip`（默认）：跳过，目标账号原有那条一动不动 —— 与历史行为一致；
 * - `overwrite`：用当前账号（源）的内容刷新目标同款，保留目标行的 id / 创建时间。
 *
 * ⚠️ 两种模式判定「同一个任务」的口径一致：`name` + 等价 rrule（不比 prompt）且未被删除。
 */
export type AutomationSyncMode = "skip" | "overwrite";

/**
 * WorkBuddy 会话比对方式（`settings.json` 的 `workbuddySessionCompareMode`）。
 *
 * - `full`（默认）：逐行全量比对 —— 权威结论；单文件 32 MB 以上自动比对会退化为「未比对」；
 * - `fast`：快速比对 —— 只比「用户提问条数 + 提问内容」，单文件上限放宽到 3 GB，
 *   大库自动比对不再退化；权威性低于逐行，界面按 `compareBasis` 区分。
 */
export type WbCompareMode = "full" | "fast";

/**
 * `workbuddy_automations_merge_duplicates` 的返回。
 *
 * 把**同一个账号**下同名同周期的重复任务合并成一条：保留创建最早那条的身份与
 * 运行记录，内容取最后编辑的那份，其余软删除（`deleted_at`，可恢复）。
 */
export interface WorkbuddyAutomationMergeResult {
  ok: boolean;
  /** 被整理的账号 uid。 */
  uid: string;
  /** 有几组重复（= 有几个任务名需要合并）。0 = 本来就是干净的。 */
  groups: number;
  /** 合并掉（软删除）了几行。 */
  merged: number;
  /** 涉及的任务名（每组一个）。 */
  names: string[];
}

/** 设置快照（`settings_get` / `settings_set` 的返回，两者**同形**）。 */
export interface SettingsSnapshot {
  ok: boolean;
  backupRetention: BackupRetention;
  /**
   * 后端生成的策略原文 —— **与真正删文件的判据同源**，界面直接显示它，
   * 别自己再拼一句（那就是「同一屏两个说法」）。
   */
  summary: string;
  /**
   * **写库前是否留一份整库备份**（T66）。默认 `false`。
   *
   * ⚠️ 关掉的只是「留历史版本」，不影响数据安全 —— 库位替换走原子替换
   * （`trae_backup::swap_in_place`），失败会自动回滚。
   */
  backupBeforeWrite: boolean;
  /** 与 `backupBeforeWrite` 同源的一句话（后端生成，界面直接显示）。 */
  beforeWriteSummary: string;
  /**
   * **切号时是否把 WorkBuddy 的定时任务同步给新账号**（默认 `true`）。
   *
   * 定时任务按 `owner_user_id` 归属，切号后原任务在客户端里会「消失」；
   * 开启后本工具会把它们复制给新账号（去重，不会越积越多）。
   */
  syncWorkbuddyAutomations: boolean;
  /**
   * 目标账号已有同一个任务时怎么处理（`skip` = 跳过，`overwrite` = 覆盖）。
   *
   * 判定「同一个任务」两种模式一致：`name` + 等价 rrule（不比 prompt）。
   */
  workbuddyAutomationSyncMode: AutomationSyncMode;
  /** 与 `workbuddyAutomationSyncMode` 同源的中文文案（后端给，界面别自己拼）。 */
  workbuddyAutomationSyncModeLabel: string;
  /** WorkBuddy 会话比对方式（`full` 逐行全量 / `fast` 快速，默认 `full`）。 */
  workbuddySessionCompareMode: WbCompareMode;
  /** 与 `workbuddySessionCompareMode` 同源的中文文案（后端给，界面别自己拼）。 */
  workbuddySessionCompareModeLabel: string;
  /**
   * 切号时是否把 WorkBuddy 会话自动同步给所有账号（写会话库，默认关）。
   *
   * 打开后每次切号（客户端已关、还没重启那一刻）会自动补齐缺失的会话副本；
   * 新装与老用户升级都是关 —— 这是写库操作，必须本人亲手打开。
   */
  autoLinkWorkbuddySessions: boolean;
  /**
   * 切号时是否把 Trae 会话自动同步给所有账号（写会话库，默认关）。
   * 打开后每次切号只增量同步新产生的会话（`trae_link_since` 起点）。
   */
  autoLinkTraeSessions: boolean;
  /**
   * **诊断日志**设置（2026-10-26 新增，**默认关闭**）。
   *
   * 用途：有用户报「账号刷新失败 / 401」而开发侧复现不了 —— 只能让出问题那台机器
   * 自己留证据。默认关：把运行细节写进磁盘必须由用户亲手打开。
   */
  log: DiagLogSettings;
  /** 日志根目录（`<store>/logs`），界面「打开文件夹」用。 */
  logDir: string;
  /** `settings.json` 的绝对路径（读坏时用户能自己去看）。 */
  path: string;
  /**
   * 用户**手动指定**的客户端主程序路径：`clientKey → 绝对路径`。
   *
   * 只有用户真按了「保存」才会出现；没有某个键 = 那个客户端走自动探测。
   * 装到自定义目录（非 `%LOCALAPPDATA%\Programs` / `Program Files`）时靠它。
   */
  traeExe: Record<string, string>;
  /** 手动指定的 WorkBuddy 主程序路径（空串 = 没指定，走自动探测）。 */
  workbuddyExe: string;
  /**
   * 手动指定的 Qoder 主程序路径：`cn | global → 绝对路径`（空 = 走自动探测）。
   *
   * ⚠️ 两个区域的程序名不同（`Qoder CN.exe` / `Qoder.exe`），后端保存时会按区域校验，
   * 填另一个版本的路径会被拒绝 —— 否则「切换国内版」会去启动国际版。
   */
  qoderExe: Record<string, string>;
  /**
   * 自动探测到的 WorkBuddy 主程序；`null` = 没找到。
   *
   * ⚠️ 与真正启动时用的是**同一个出口**（`workbuddy_switch::resolve_exe`），
   * 所以这里显示的路径就是「点了按钮要启动的那个」，不会两处不同源。
   */
  workbuddyDetected: string | null;
}

/** `trae_backup_inspect` 的返回：一批备份能不能还原、省了多少。 */
export interface TraeBackupInfo {
  dir: string;
  /** `"delta"`（页级增量）/ `"full"`（整份）/ `"unknown"`（老格式认不出）。 */
  mode: string;
  /** 这一份在磁盘上实际占的字节数。 */
  bytes: number;
  /** 备份时原库的字节数（= 整份备份本该占的大小）。 */
  originalBytes: number | null;
  /** 增量里记了多少个变动页；整份备份为 `null`。 */
  changedPages: number | null;
  createdAt: number | null;
  note: string;
  /** ⚠️ 界面上的「可以还原」**只读这个字段**，别自己看目录里有没有文件。 */
  canRestore: boolean;
  /** 不能还原的理由（`canRestore` 为 `true` 时是空串）。 */
  reason: string;
}

/** 「工具残留」这一类头上的保留策略（与 `BackupRetention` 同源，多一句摘要）。 */
export interface CleanupBackupPolicy extends BackupRetention {
  summary: string;
  /**
   * **写库前是否留整库备份**（T66）。默认 `false`。
   *
   * 清理页是用户「发现备份占了盘」的第一现场，所以这里也要把它带出来 ——
   * 否则用户只能看到一堆旧备份，不知道新备份其实已经默认不做了。
   */
  beforeWrite: boolean;
}

// ---------------------------------------------------------------------------
// 每日签到（Trae / WorkBuddy）
// ---------------------------------------------------------------------------

/**
 * 一个账号的签到结果状态。
 *
 * ⚠️ 这六档**绝不允许在界面上合并**：
 * - `success`     —— 这次真的签到 / 领取成功；
 * - `already`     —— 今天已经签过（**正常**，不是失败）；
 * - `skipped`     —— token 已过期，**一个请求都没发**就跳过；
 * - `unavailable` —— 这个账号压根签不了（没有网页凭证 / 凭据是加密信封 / 活动功能关闭）；
 * - `inactive`    —— 当前没有进行中的签到活动；
 * - `failed`      —— 真的失败了。
 *
 * 「跳过」和「失败」长得一样，就等于告诉用户「失败了」—— 而它其实连试都没试。
 */
export type CheckinStatus =
  | "success"
  | "already"
  | "skipped"
  | "unavailable"
  | "inactive"
  /** 本机缺前置条件（目前：Qoder 没装客户端 ⇒ 取不到设备身份）。不是账号问题。 */
  | "need_client"
  | "failed";

/** 一个账号的签到结果。 */
export interface CheckinItem {
  client: "trae" | "workbuddy" | "qoder";
  /** Trae 侧才有（账号库按 `clientKey/<id>` 分目录）。 */
  clientKey: string;
  id: string;
  uid: string;
  name: string;
  status: CheckinStatus;
  /** 面向用户的一句话（含失败的具体原因）。 */
  message: string;
  /** 本次到账积分；`null` = **未知**（接口没给），与 `0` 不是一回事。 */
  gained: number | null;
  /** 当前余额；`null` = 未知。 */
  balance: number | null;
  /** 传输层失败是 `0`，与「服务端回了 4xx」是两回事。 */
  httpStatus: number;
  /** 服务端业务码；`null` = 响应里没有。 */
  code: number | null;
}

/** 汇总。⚠️ 分档计数与上面七档一一对应，禁止把 `skipped` 并进 `failed`。 */
/** 自动签到：某个平台当日的记录。`record` 为 `null` = 今天还没跑过。 */
export interface AutoCheckinScopeState {
  scope: "trae" | "workbuddy" | "qoder";
  done: boolean;
  record: {
    at: number;
    trigger: string;
    summary: CheckinSummary;
    items: CheckinItem[];
  } | null;
}

export interface AutoCheckinState {
  enabled: boolean;
  today: string;
  scopes: AutoCheckinScopeState[];
  history: { date: string; scopes: string[] }[];
}

/** `maybeRun` 的返回：这次真跑了哪些、跳过了哪些。 */
export interface AutoCheckinRunResult {
  ran: string[];
  skipped: string[];
  /** `disabled` = 没开；`busy` = 另一份正在跑；空串 = 正常跑完。 */
  reason: "" | "disabled" | "busy";
  state: AutoCheckinState;
}

export interface CheckinSummary {
  total: number;
  success: number;
  already: number;
  skipped: number;
  unavailable: number;
  inactive: number;
  /** 本机缺前置条件（Qoder 设备身份取不到）—— 要单独提示用户去装客户端。 */
  needClient: number;
  failed: number;
  /** 本次合计到账积分（`null` 的那些不计入）。 */
  gained: number;
}

/** `checkin_run` 的返回。 */
export interface CheckinResult {
  ok: boolean;
  scope: string;
  clientKey: string;
  startedAt: number;
  finishedAt: number;
  items: CheckinItem[];
  summary: CheckinSummary;
}

/** 缓存命中统计里的一端（网关 / WorkBuddy）；`observed` = 上报过缓存字段的请求数。 */
export interface CacheHitSide {
  available: boolean;
  /** 不可用时的原因（Trae / Qoder 恒有，必须展示给用户）。 */
  reason?: string;
  requests?: number;
  observed?: number;
  input?: number;
  output?: number;
  cached?: number;
  files?: number;
  bytes?: number;
  elapsedMs?: number;
  scannedAt?: string;
  fromCache?: boolean;
  note?: string;
  byDay?: { date: string; input: number; cached: number; observed: number; requests: number }[];
  byModel?: { model: string; input: number; cached: number; observed: number; requests: number }[];
}

/** `cache_hit_stats` 的返回：两根能算的账 + 两端「不可用及原因」。 */
export interface CacheHitStats {
  ok?: boolean;
  error?: string;
  days: number;
  gateway?: CacheHitSide;
  workbuddy?: CacheHitSide;
  trae?: CacheHitSide;
  qoder?: CacheHitSide;
}

/** 会话概要里的一端的数字（`decryptedBytes` 只有 Trae 有：那是本工具的解密副本）。 */
export interface SessionsOverviewPlatform {
  platform: "trae" | "workbuddy" | "qoder" | string;
  count: number;
  /** 会话正文总量（WB / Qoder 有，Trae 恒为 0 —— 它的正文在 SQLite 里）。 */
  bytes: number;
  /** 本工具的解密副本大小（仅 Trae）。口径不同，**不与 bytes 相加**。 */
  decryptedBytes: number;
  active7d: number;
  stale30d: number;
  newestAt: number | null;
  /** 读不到时的原因（数字不完整时非空）。 */
  note: string | null;
}

/** `sessions_overview` 的返回。 */
export interface SessionsOverview {
  ok?: boolean;
  error?: string;
  generatedAt?: number;
  total?: { count: number; contentBytes: number; active7d: number; stale30d: number };
  platforms?: SessionsOverviewPlatform[];
}
