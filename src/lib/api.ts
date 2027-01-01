import { invoke } from "@tauri-apps/api/core";
import { invalidate } from "@/lib/data-cache";
import type { ErrorLogKind, UpdateCheckResult, UpdateSnapshot } from "./types";
import type {
  AutoCheckinRunResult,
  AutoCheckinState,
  AutomationSyncMode,
  BackupRetention,
  CheckinResult,
  DiagLogSettings,
  DiagLogStatus,
  SettingsSnapshot,
  TraeAccountOverview,
  TraeAccountToken,
  TraeAccountTokenRefresh,
  TraeBackupInfo,
  WbAccountToken,
  WbAccountTokenRefresh,
  TraeAdoptMergedResult,
  TraeBrowserInfo,
  TraeCleanupReport,
  TraeCleanupScan,
  TraeCreditEntry,
  AccountTokenInfo,
  TraeCreditsResult,
  TraeDecryptReport,
  TraeDecryptedStatus,
  TraeEnsureDecrypted,
  TraeDeleteInfo,
  TraeExportedFile,
  TraeExportAllReport,
  TraeHandoffResult,
  TraeImportCandidate,
  TraeImportInspect,
  TraeImportReport,
  TraeImportResult,
  TraeBatchDeleteReport,
  TraeClientUsageSnapshot,
  TraeInstalledClient,
  TraeOAuthPending,
  TraeOAuthSessionStatus,
  TraeOAuthStartResult,
  TraeProfileRefreshResult,
  TraeScanDecryptTimings,
  TraeScanResult,
  TraeSessionDetail,
  TraeSessionInfo,
  TraeMsgSearchResult,
  CacheHitStats,
  SessionsOverview,
  SessionTextSearchResult,
  TraeEditCellResult,
  TraeEditDoc,
  TraeEditReport,
  TraeEditSaveResult,
  TraeEditTargets,
  TraeSwitchResult,
  TraeLinksPreview,
  TraeLinkOverview,
  TraeLinkAllPreview,
  TraeLinkAllReport,
  TraeGroupCandidatesReport,
  TraeSessionLinkResult,
  TraeCopyMultiReport,
  TraeUnlinkMembersResult,
  TraeDivergedLinks,
  TraeVaultMeta,
  TraeWbCleanupReport,
  TraeWbCleanupScan,
  TraeWbExportReport,
  TraeWbPreview,
  TraeWbSourceList,
  TraeWbTarget,
  TraeWorkbuddyList, TraeWorkbuddyPreviewItem, TraeWorkbuddyReport,
  WorkbuddyAccountList,
  WorkbuddySwitchPrecheck,
  WorkbuddyAutomationMergeResult,
  WorkbuddySwitchResult,
  WorkbuddySwitchSessionPlan,
  WorkbuddySwitchSessionSelection,
  WorkbuddyOAuthStart,
  WorkbuddyOAuthPoll,
  WorkbuddyImportPreview,
  WbSessionList,
  WbSessionListByAccount,
  WbSessionDetail,
  WbSessionCopyPreview,
  WbGroupCandidatesReport,
  WbGroupUnifyReport,
  WbSessionCopyMultiReport,
  WbSessionCopyReport,
  WbSessionGroup,
  WbSessionGroupsReport,
  WbSessionLinkAllReport,
  WbLinksPreview,
  WbSessionDeleteReport,
  WbEditColumn,
  WbEditDoc,
  WbEditLinesResult,
  WbEditOp,
  WbEditReport,
  WbEditSaveResult,
  WbEditTargets,
  WbCompareMode,
  Overview,
  OverviewCache,
  OverviewReclaimCache,
  WbCreditItem,
  WbCreditsResult,
  WbCreditsAccounts,
} from "./trae-types";

/** 是否为提供桌面专属能力的 Tauri 宿主（本应用仅桌面分发）。 */
export function isWebui(): boolean {
  return typeof window !== "undefined" && !("__TAURI_INTERNALS__" in window);
}

/** Tauri mobile 也注入内部 API；用现有平台 UA 约定把桌面宿主与移动宿主区分开。 */
function isMobilePlatform(): boolean {
  if (typeof navigator === "undefined") return false;
  const ua = navigator.userAgent;
  return (
    /Android|iPhone|iPad|iPod/i.test(ua) ||
    (ua.includes("Macintosh") && navigator.maxTouchPoints > 1)
  );
}

export function isDesktop(): boolean {
  return !isWebui() && !isMobilePlatform();
}

/**
 * 命令名里出现这些词 = 写操作（会让读缓存过期）。
 *
 * ⚠️ 为什么在这里做「一刀切」：页面的读缓存（`lib/data-cache`）要求「任何写之后
 * 必须失效」，而写操作有几十个入口（切号、导入、删除、续期、改名、清理…），
 * 逐个在页面里调 `invalidate` 一定会漏 —— 漏一次用户就会看到「刚切完号，列表还是旧的」。
 * 这里按命令名判断，**宁可多清**（多清只会多拉一次网络），不可漏清。
 */
const WRITE_HINTS = [
  "save",
  "create",
  "add",
  "delete",
  "remove",
  "switch",
  "import",
  "export",
  "rename",
  "revoke",
  "restore",
  "reset",
  "copy",
  "clean",
  "clear",
  "write",
  "apply",
  "update",
  "run",
  "set",
  "move",
  // `refresh` 也算：token 续期、积分刷新这类命令会改账户状态，
  // 不清缓存就会出现「续期成功、卡片上的有效期还是旧的，要手动刷新」
  // （2026-12-12 用户反馈）。
  "refresh",
];

/**
 * ⚠️ **写操作一律走这里，不要直接 `invoke`。**
 *
 * `call` 会在命令名命中写操作关键字时让 `lib/data-cache` 的读缓存失效。
 * 2026-12-07 的 bug 就是「手动填 token 走 `invoke`」→ 缓存没清 → 页面还显示 4 个账号，
 * 必须切走再切回来才刷新。
 */
function call<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  return invoke<T>(cmd, args).then((v) => {
    if (WRITE_HINTS.some((h) => cmd.includes(h))) invalidate("");
    return v;
  }) as Promise<T>;
}

// ---------------------------------------------------------------------------
// Trae 模块：账号切换 / 记录解密导出 / 彻底删除 / 交接记忆
// ---------------------------------------------------------------------------

/**
 * 列出已安装的 Trae 客户端（含登录态与安装路径）。
 *
 * **顺序已由后端排好**：使用记忆（切换次数 ×3 + 打开页面次数）**降序**，
 * 但排序键**第一段是「本机能不能把它跑起来」**—— 跑不起来的排在能跑的后面
 * （2026-10 官方把 SOLO 并进 Trae CN 后，`solo-cn` 的使用分仍最高却没有自己的程序）。
 * 前端不要再自己排序，否则换个页面顺序就变了。`usage.topPick` 供「常用」徽标使用。
 *
 * ⚠️ 界面**不显示**「已并入且本机跑不起来」的客户端 —— 那层过滤在
 * `@/lib/trae-client-list`，别在这里或组件里各写一份。
 */
export function traeListClients(refresh = false): Promise<{
  clients: TraeInstalledClient[];
  usage?: TraeClientUsageSnapshot;
}> {
  // `refresh = true` 时后端会丢掉「注册表探测」的缓存重算一次 ——
  // 用户装完客户端点「重新检测」必须真的重新看一遍系统。
  return call("trae_list_clients", { refresh });
}

/** 清空「客户端使用记忆」（排序回到内置偏好；界面上仍看不到已被摘掉的客户端）。 */
export function traeClientUsageReset(): Promise<{ ok: boolean }> {
  return call("trae_client_usage_reset");
}

/** Trae 账号总览：当前登录态 + 账号库已建档列表。 */
export function traeAccountOverview(clientKey: string): Promise<TraeAccountOverview> {
  return call("trae_account_overview", { clientKey });
}

/** 手动刷新单个账号资料（GetUserInfo 真实昵称 + 积分余额），仅在按钮点击时调用。 */
export function traeRefreshProfile(
  clientKey: string,
  accountId: string,
): Promise<TraeProfileRefreshResult> {
  return call("trae_refresh_profile", { clientKey, accountId });
}

/** 识别当前登录账号（写入账号库前调用，拿 uid 做归属）。 */
export function traeIdentifyLive(clientKey: string): Promise<Record<string, unknown>> {
  return call("trae_identify_live", { clientKey });
}

/** 把当前登录态备份进账号库（写入前自动识别 uid）。 */
export function traeBackupAccount(
  clientKey: string,
  accountId: string,
): Promise<{ ok: boolean; accountId: string; verifiedUid?: string | null; meta?: TraeVaultMeta }> {
  return call("trae_backup_account", { clientKey, accountId });
}

/**
 * 切换到账号库中的某账号（冷切换：终止进程 → 还原载体 → 重启 → daemon 判定）。
 *
 * `copySessions.items`：切号时**顺带处理**的会话，每项带处理方式：
 * - `sync` = **就地同步**已关联副本（原会话 id 不变，客户端里不会多出新对话）；
 * - `copy` = 新建副本（只有未关联的会话才这么做）；
 * - `link` = 只登记关联（目标已有同内容副本，不重复写）。
 *
 * 处理在写登录态之前完成（那时进程已停、库空闲），所以全程只重启一次客户端。
 */
export function traeSwitchTo(
  clientKey: string,
  accountId: string,
  copySessions?: {
    sourceUid: string;
    items: {
      sessionId: string;
      mode: "sync" | "copy" | "link";
      groupId?: string | null;
      direction?: string | null;
    }[];
  },
): Promise<TraeSwitchResult> {
  return call("trae_switch_to", { clientKey, accountId, copySessions });
}

/** 回滚到某账号（本质是切回它，用于切换异常后的恢复）。 */
export function traeRollbackTo(clientKey: string, accountId: string): Promise<TraeSwitchResult> {
  return call("trae_rollback_to", { clientKey, accountId });
}

/** 从账号库删除某个账号的备份（只删本地档案，不影响客户端登录态）。 */
export function traeRemoveAccount(clientKey: string, accountId: string): Promise<{ ok: boolean }> {
  return call("trae_remove_account", { clientKey, accountId });
}

/** 重命名账号库条目（按账号名管理）。 */
export function traeRenameAccount(
  clientKey: string,
  fromId: string,
  toId: string,
): Promise<{ ok: boolean; id: string }> {
  return call("trae_rename_account", { clientKey, fromId, toId });
}

/** 导出账号备份为自包含 JSON（文件内容 base64 内联）。 */
export function traeExportAccount(
  clientKey: string,
  accountId: string,
): Promise<Record<string, unknown>> {
  // ⚠️ 后端 `trae_vault::export_account` 返回的**就是整份载荷本身**
  //    （顶层 `format` / `version` / `entries` / `files`），没有 `{ok, payload}` 这层信封。
  //    以前这里声明成 `{ok,id,payload}`，前端读 `r.payload` 永远是 `undefined`
  //    ⇒ 「导出账号包」把每个账号都当成失败（2026-10-24 用户报的 oauth_* 全军覆没）。
  return call("trae_export_account", { clientKey, accountId });
}

/**
 * 导出**账号包**（写盘版）：后端把所有账号打进一个 JSON 存到磁盘，返回路径。
 *
 * 比前端拼 Blob 下载好在两点：文件有确定的落点（`~/.twin-switch/trae/exports/`），
 * 而且拿到路径就能 `traeRevealPath` 在资源管理器里定位它。
 */
export function traeExportPack(clientKey: string): Promise<{
  count: number;
  failed: { id: string; error: string }[];
  filename: string;
  path: string;
}> {
  return call("trae_export_pack", { clientKey });
}

/** 导入账号备份（自包含 JSON，preferName 可选覆盖账号名）。 */
/**
 * Trae：手动填 token 添加账号（不重走授权，不发网络请求）。
 *
 * 本地校验：三段式 JWT、payload.data.id 有值、未过期。
 * 注意：Trae 的 refreshToken 不是 JWT，原样收下。
 */
/**
 * WorkBuddy 数据目录（issue #26 第三条）：本机把 `~/.workbuddy` 挪到别的盘 / 做成 junction 时用。
 *
 * 只校验「目录存在」；是否为可用数据根看返回的 `available` / `hasProjects` / `hasDb`。
 */
/**
 * 换缓存盘之后，把**旧位置**的解密副本搬到新目录。
 *
 * `data_dir(Cache)` 只决定新文件写到哪里，不会搬已有文件；不搬的代价是 Trae 会话页
 * 仍指着旧位置那 1 GB，而且下次读会话要重新解密一遍。
 */
export function traeMoveDecrypted(clientKey: string): Promise<{
  ok: boolean;
  moved: number;
  bytes: number;
  skipped?: string[];
  failed?: string[];
  from?: string;
  to?: string;
  note?: string;
  error?: string;
}> {
  return call("trae_move_decrypted", { clientKey });
}

/** 数据目录：缓存 / 备份 / 导出 / 回收站 的默认值与当前值（核心数据不在此列）。 */
export function dataPathsGet(): Promise<{
  ok: boolean;
  core?: string;
  kinds?: { key: string; label: string; default: string; current: string; custom: boolean }[];
  error?: string;
}> {
  return invoke("data_paths_get", {});
}

/** `path` 传 null = 恢复该类的默认目录。 */
export function dataPathsSet(kind: string, path: string | null): Promise<{
  ok: boolean;
  error?: string;
  paths?: {
    core: string;
    kinds: { key: string; label: string; default: string; current: string; custom: boolean }[];
  };
}> {
  return call("data_paths_set", { kind, path });
}

/**
 * WorkBuddy **官方**请求用量（逐条请求的积分消耗，账单级）。
 *
 * 与本地快照推算的区别：这是官方口径，能按天/按模型拆开。缓存 10 分钟，`force` 跳过。
 */
export function workbuddyOfficialUsage(accountId: string, days = 31, force = false): Promise<{
  ok: boolean;
  error?: string;
  cached?: boolean;
  fetchedAt?: number;
  data?: {
    days: number;
    from: string;
    to: string;
    rows: number;
    skippedRows: number;
    truncated: boolean;
    totals: { requests: number; credit: number };
    byDay: {
      date: string;
      requests: number;
      credit: number;
      models: { model: string; requests: number; credit: number }[];
    }[];
  };
}> {
  return invoke("workbuddy_official_usage", { accountId, days, force });
}

/**
 * Trae **官方**逐条用量（`query_user_usage_group_by_session`，v1）。
 *
 * 只有带 `oauth.json` 的账号才有逐条明细（纯切换载体没有网页凭证）。
 */
export function traeOfficialUsage(
  clientKey: string,
  accountId: string,
  days = 7,
  force = false,
): Promise<{
  ok: boolean;
  error?: string;
  cached?: boolean;
  fetchedAt?: number;
  data?: {
    days: number;
    from: string;
    to: string;
    rows: number;
    skippedRows: number;
    truncated: boolean;
    totals: { requests: number; credit: number; inputTokens: number; outputTokens: number };
    byDay: {
      date: string;
      requests: number;
      credit: number;
      inputTokens: number;
      outputTokens: number;
      models: { model: string; requests: number; credit: number }[];
    }[];
  };
}> {
  return invoke("trae_official_usage", { clientKey, accountId, days, force });
}

export function workbuddyDataRootGet(): Promise<{
  ok: boolean;
  current: string;
  override?: string | null;
  available: boolean;
  hasProjects: boolean;
  hasDb: boolean;
  error?: string;
}> {
  return invoke("workbuddy_data_root_get", {});
}

/** `path` 传 null = 恢复默认 `~/.workbuddy`。 */
export function workbuddyDataRootSet(path: string | null): Promise<{
  ok: boolean;
  current: string;
  available: boolean;
}> {
  return call("workbuddy_data_root_set", { path });
}

export function traeAccountAddToken(
  clientKey: string,
  token: string,
  refreshToken?: string,
  name?: string,
): Promise<{
  ok: boolean;
  accountId: string;
  uid: string;
  name: string;
  expiresAt?: string | null;
  updated?: boolean;
  note?: string;
}> {
  return call("trae_account_add_token", {
    clientKey,
    token,
    refreshToken: refreshToken ?? null,
    name: name ?? null,
  });
}

export function traeImportAccount(
  clientKey: string,
  payload: Record<string, unknown>,
  preferName?: string,
): Promise<{ ok: boolean; id: string; files: number }> {
  return call("trae_import_account", {
    clientKey,
    payload,
    ...(preferName ? { preferName } : {}),
  });
}

/** 已存盘的 SQLCipher 密钥（供状态展示）。 */
export function traeSavedKey(clientKey: string): Promise<{ clientKey: string; key: string | null }> {
  return call("trae_saved_key", { clientKey });
}

/** 一键：扫描进程内存提密钥 → 校验 HMAC → 解密整库到明文 SQLite。 */
export function traeScanAndDecrypt(
  clientKey: string,
): Promise<{
  scan: TraeScanResult;
  report: TraeDecryptReport;
  /** 本次是否复用了已有快照（true = 没有重新整库解密）。 */
  reused: boolean;
  /** 分段耗时：扫描 / 解密 / 总耗时。 */
  timings: TraeScanDecryptTimings;
  decryptedDb: string;
  progress: string[];
}> {
  return call("trae_scan_and_decrypt", { clientKey });
}

/** 用已存密钥直接解密（跳过内存扫描，密钥过期会报 HMAC 失败）。 */
export function traeDecryptWithSavedKey(
  clientKey: string,
): Promise<{ report: TraeDecryptReport; decryptedDb: string }> {
  return call("trae_decrypt_with_saved_key", { clientKey });
}

/** 解密库状态（是否已生成 + 表行数概览）。 */
export function traeDecryptedStatus(clientKey: string): Promise<TraeDecryptedStatus> {
  return call("trae_decrypted_status", { clientKey });
}

/** 确保解密快照可用且与实时库一致（一致则零解密直接复用）。 */
export function traeEnsureDecrypted(clientKey: string): Promise<TraeEnsureDecrypted> {
  return call("trae_ensure_decrypted", { clientKey });
}

/** 一键回收工作文件占用：清理三处旧备份（各留最新 1 批）+ 删除可再生的解密快照。 */
export function traeCleanupWorkingFiles(): Promise<{
  freed_bytes: number;
  freed_mb: number;
  removed_entries: number;
  details: { name: string; removed: number; beforeMb?: number; freedMb: number }[];
}> {
  return call("trae_cleanup_working_files", {});
}

/** Trae 会话列表（解密库，置顶优先，其次按最后活动倒序）。 */
export function traeListSessions(
  clientKey: string,
): Promise<{ sessions: TraeSessionInfo[] }> {
  return call("trae_list_sessions", { clientKey });
}

/**
 * 会话记录页的正文搜索（用户提问 + 助手回答）。
 *
 * ⚠️ 走的是 SQLite 里的真实正文，不是元数据：`history_v2` 是流式累积表，
 * 后端已按 message_id 收窄成「最完整一帧」再匹配，单次几十到几百毫秒。
 * 前端务必**防抖**并给「搜索中」状态，别每敲一个字发一次。
 */
export function traeSearchMessages(
  clientKey: string,
  query: string,
  limit?: number,
): Promise<TraeMsgSearchResult> {
  return call("trae_search_messages", { clientKey, query, limit: limit ?? null });
}

/**
 * 单会话详情（标题 / 轮数 / 完整对话）。
 *
 * ⚠️ 记录页那个**只读的「会话详情」弹窗已撤掉**（「查看详情」按钮改成了「编辑会话」），
 * 所以这个包装函数**当前没有调用方**。保留它、而不是连后端命令一起删，是因为它是
 * 唯一一个「不进编辑态、不碰库」就能整条读会话内容的入口，排障时用得上。
 * 若哪天确认不需要，删这里的同时记得删 `src-tauri` 的 `trae_session_detail` 注册。
 */
export function traeSessionDetail(
  clientKey: string,
  sessionId: string,
): Promise<TraeSessionDetail> {
  return call("trae_session_detail", { clientKey, sessionId });
}

/** 导出单个会话为 MD 文件（导出目录内自动去重命名）。 */
export function traeExportSession(
  clientKey: string,
  sessionId: string,
): Promise<TraeExportedFile> {
  return call("trae_export_session", { clientKey, sessionId });
}

// ---------------------------------------------------------------------------
// T46 · 会话编辑器
// ---------------------------------------------------------------------------

/** 会话编辑器：读出该会话在全部相关表里的行（**只读**，不碰任何文件）。 */
export function traeSessionEditDoc(
  clientKey: string,
  sessionId: string,
): Promise<TraeEditDoc> {
  return call("trae_session_edit_doc", { clientKey, sessionId });
}

/**
 * 「关联会话」页的「查看内容」：按会话 id 取角色 + 正文的回合列表（**只读**）。
 *
 * 不需要先切到目标账号 —— Trae 多账号共用一个库，只要库能解，
 * 任何账号（包括当前没登录的）副本都能读到。
 */
export function traeSessionTurns(
  clientKey: string,
  sessionId: string,
): Promise<{
  ok: boolean;
  sessionId: string;
  title: string;
  updated: string;
  count: number;
  turns: { role: string; text: string; tools: string[] }[];
}> {
  return call("trae_session_turns", { clientKey, sessionId });
}

/**
 * 会话编辑器：分级校验（纯计算，不碰库）。
 *
 * ⚠️ 规则只有后端这一份实现 —— 前端只负责显示 `errors` / `warnings`，
 * **绝不在前端重写一遍**（同一套规则两处独立推导，必然跑偏一次）。
 */
export function traeSessionEditValidate(doc: unknown): Promise<TraeEditReport> {
  return call("trae_session_edit_validate", { doc });
}

/**
 * 会话编辑器：写回。
 *
 * ⚠️ 写库操作（结束客户端 → 备份 → 解密 → 合并 WAL → 改 → 增量回写 → 校验 → 重启），
 * 全程几十秒，界面要给足进度反馈。
 *
 * `mode`：`overwrite` 就地覆写（保持 session_id）；`insert` 同库新增（自动重映射全部 id）。
 *
 * `dirtyTables`：只有这些表会被重写，其余原样保留。**不传 = 全部重写**（旧行为，最保险）。
 * 这只是性能提示，标错不会写坏数据：少标 = 少写一张表（库里保持原样）。
 *
 * `targetUid`（S2 跨账号）：把**新增**的会话写进另一个账号。只对 `mode = "insert"` 生效，
 * 且必须是 `traeSessionEditTargets()` 列出的 uid。后端会一并改写
 * `chat_session.project_id` / `session_project.project_id` / `context.last_real_project_id`。
 */
export function traeSessionEditSave(
  doc: unknown,
  mode: "overwrite" | "insert",
  dirtyTables?: string[],
  targetUid?: string,
): Promise<TraeEditSaveResult> {
  return call("trae_session_edit_save", { doc, mode, dirtyTables, targetUid });
}

/**
 * 会话编辑器：可写入的目标账号清单（**只读**）。
 *
 * 数据源是库里的 `project.user_id`（= Trae 判定会话归属的那一列），显示名由后端
 * 统一走 `trae_vault::account_label` —— 前端**别自己截 uid 尾号**。
 */
export function traeSessionEditTargets(clientKey: string): Promise<TraeEditTargets> {
  return call("trae_session_edit_targets", { clientKey });
}

/**
 * 会话编辑器：生成一批新的 24 位 hex id（「新增回合 / 复制消息」用）。
 *
 * ⚠️ 别在前端自己造 id —— 生成规则只有一处实现。形态一旦跑偏，症状是
 * 「写入成功但客户端打不开这条会话」，属于最难查的一类问题。
 */
export function traeSessionEditNewIds(count: number): Promise<string[]> {
  return call("trae_session_edit_new_ids", { count });
}

/**
 * 会话编辑器：按需拉取一个**大字段**的完整内容（点「展开」时调）。
 *
 * 超过 32 KB 的 JSON 单元格在 `edit_doc` 里只回了 `$jsonRef` 引用
 * —— 一条会话实测 90 MB，全量塞给前端会把渲染冻死。
 */
export function traeSessionEditCell(
  clientKey: string,
  sessionId: string,
  table: string,
  column: string,
  pk: number | string,
): Promise<TraeEditCellResult> {
  return call("trae_session_edit_cell", { clientKey, sessionId, table, column, pk });
}

/** 一键导出全部会话为 zip（可跨数据源）。 */
export function traeExportAll(sources: string[]): Promise<TraeExportAllReport> {
  return call("trae_export_all", { sources });
}

// ---------------------------------------------------------------------------
// 会话包：跨机器迁移（导出 → 导入）
//
// ⚠️ 与「导出 md」不是一回事：md 只能读，包能**导回客户端**。
// 包里是明文会话内容（`pack.db` + `manifest.json`），界面上要提示妥善保管。
// ---------------------------------------------------------------------------

export interface SessionPackManifestSession {
  sessionId: string;
  title: string;
  messages: number;
  workspace: string;
  workspacePath: string;
  updated: string;
  ownerUid: string;
  hasBody: boolean;
}

export interface SessionPackManifest {
  format: string;
  format_version: number;
  exported_at: string;
  app_version: string;
  source_client: string;
  source_label: string;
  source_uid: string | null;
  sessions: SessionPackManifestSession[];
  workspaces: string[];
  tables: string[];
  kind: string;
}

export interface SessionPackPreview {
  ok: boolean;
  manifest: SessionPackManifest;
  sessionCount: number;
  sessionIds: string[];
  /** 包里没有正文的会话（导进去是空壳）。Trae 侧用 `hasBody` 推断，WB 侧由后端算。 */
  missingBody?: string[];
  /** 工作空间路径在本机不存在（只提示，仍按原路径写入）。 */
  workspacesMissing: string[];
  /** 逐个工作区（仅 WorkBuddy 包）：路径 / 本机是否存在 / 会话数，用于导入时改路径。 */
  workspaces?: { path: string; exists: boolean; sessions: number }[];
}

export interface SessionPackExportResult {
  ok: boolean;
  path: string;
  filename: string;
  sessions: number;
  rows: number;
  bytes: number;
  missingBody?: string[];
  manifest: SessionPackManifest;
}

/** 导出 Trae 会话包。`sessionIds` 省略 = 导出全部。 */
export function traeSessionPackExport(
  sources: string[],
  sessionIds?: string[],
): Promise<SessionPackExportResult> {
  return call("trae_session_pack_export", { sources, sessionIds });
}

/** 预检 Trae 会话包（只读）。 */
export function traeSessionPackPreview(zipPath: string): Promise<SessionPackPreview> {
  return call("trae_session_pack_preview", { zipPath });
}

/**
 * 导入 Trae 会话包到指定账号。
 *
 * `dstUid` 必须是**库内真实 uid**（不是账号库内部 id `oauth_xxx`）。
 */
export function traeSessionPackImport(
  zipPath: string,
  dstClientKey: string,
  dstUid: string,
  /** 跨设备路径重映射（包内源路径 → 本机路径）。不传 = 按原路径。 */
  workspaceMap?: Record<string, string>,
): Promise<{
  ok: boolean;
  copied_rows: number;
  skipped: unknown[];
  verified_sessions: number;
  target_uid: string | null;
  backupDir: string | null;
  backupMode: string;
  relaunched: boolean;
}> {
  return call("trae_session_pack_import", { zipPath, dstClientKey, dstUid, workspaceMap });
}

/** 导出 WorkBuddy 会话包。`sessionIds` 省略 = 导出全部未删除会话。 */
export function wbSessionPackExport(sessionIds?: string[]): Promise<SessionPackExportResult> {
  return call("wb_session_pack_export", { sessionIds });
}

/** 预检 WorkBuddy 会话包（只读）。 */
/**
 * 导出 Qoder 会话包。`sessionIds` 省略 = 导出该版本全部未删除会话。
 *
 * 与另两个产品同一个包格式（`manifest.kind = "qoder"`），差异只在包内是
 * 逐行的 JSON 而不是 SQLite —— 见 `qoder_session_pack.rs` 顶部说明。
 */
export function qoderSessionPackExport(
  region: string,
  sessionIds?: string[],
): Promise<SessionPackExportResult> {
  return call("qoder_session_pack_export", { region, sessionIds });
}

/** 预检 Qoder 会话包（只读）。 */
export function qoderSessionPackPreview(zipPath: string): Promise<SessionPackPreview> {
  return call("qoder_session_pack_preview", { zipPath });
}

/** 导入 Qoder 会话包到指定版本（`region` = `cn` / `global`）。 */
export function qoderSessionPackImport(
  zipPath: string,
  region: string,
): Promise<{
  ok: boolean;
  imported: number;
  messages: number;
  skipped: string[];
  backup: string;
  region: string;
  note: string;
}> {
  return call("qoder_session_pack_import", { zipPath, region });
}

export function wbSessionPackPreview(zipPath: string): Promise<SessionPackPreview> {
  return call("wb_session_pack_preview", { zipPath });
}

/** 导入 WorkBuddy 会话包到指定账号。 */
export function wbSessionPackImport(
  zipPath: string,
  dstUid: string,
  workspaceMap?: Record<string, string>,
): Promise<{
  ok: boolean;
  imported: string[];
  skipped: unknown[];
  noBody: string[];
  manifest: SessionPackManifest;
}> {
  return call("wb_session_pack_import", { zipPath, dstUid, workspaceMap: workspaceMap ?? {} });
}

/** 导出目录绝对路径（提示 / 打开用）。 */
export function traeExportDir(): Promise<string> {
  return call("trae_export_dir", {});
}

/** 在文件管理器中定位文件/目录。 */
export function traeRevealPath(path: string): Promise<void> {
  return call("reveal_path", { path });
}

/** 前端首屏就绪 → 让后端显示主窗口（启动期窗口是隐藏的，避免白屏）。幂等。 */
export function appWindowReady(): Promise<void> {
  return call("app_window_ready", {});
}

/** 删除预览：标题 / 各表行数 / 磁盘文件（只读，不删任何东西）。 */
export function traeDeleteInfo(clientKey: string, sessionId: string): Promise<TraeDeleteInfo> {
  return call("trae_delete_info", { clientKey, sessionId });
}

/** 彻底删除会话：整库备份 → 写实时加密库删行 → 同步删解密库 → 文件移入回收站。 */
export function traeDeleteSession(
  clientKey: string,
  sessionId: string,
): Promise<Record<string, unknown> & { progress?: string[] }> {
  return call("trae_delete_session", { clientKey, sessionId });
}

/**
 * **批量**彻底删除会话。
 *
 * 与单条删除是同一条链路，但整批只走一趟：一次解密、一次增量回写、**一份**整库备份。
 * 逐条调用会让备份目录按整库大小线性膨胀（删 20 条 = 20 份全库备份）。
 */
export function traeDeleteSessions(
  clientKey: string,
  sessionIds: string[],
): Promise<TraeBatchDeleteReport> {
  return call("trae_delete_sessions", { clientKey, sessionIds });
}

/** 账号维度导入候选：全部本机账号（vault + 解密库 local + 当前登录态），可自由切换目标。 */
export function traeImportCandidates(
  exclude: string,
  sessionId?: string,
): Promise<{ candidates: TraeImportCandidate[]; hints: string[] }> {
  return call("trae_import_candidates", { exclude, sessionId });
}

/** 目标账号导入就绪状态探测（不写库）。 */
export function traeImportInspect(
  clientKey: string,
  accountId: string,
): Promise<TraeImportInspect> {
  return call("trae_import_inspect", { clientKey, accountId });
}

/** 跨账号导入会话：源账号（已解密）→ 目标账号本地库（进度走 trae-import-progress 事件）。 */
export function traeImportRun(
  src: string,
  dst: string,
  uid: string | null,
  sessions: string[],
): Promise<TraeImportReport> {
  return call("trae_import_run", { src, dst, uid, sessions });
}

/**
 * 把「已并入该客户端」的客户端账号库里的账号一并带入。
 *
 * 2026-10 官方把 TRAE SOLO 并进 Trae 时（国内版 → `trae-cn`，国际版 → `trae-intl`）
 * 只搬了程序与会话，**本工具自己的账号库官方不会碰** ⇒ SOLO 下备份过的账号在承载方
 * 下看不见、切不过去。
 * `dryRun` 只预演（列出会搬哪些），一个字节都不写。
 */
export function traeVaultAdoptMerged(
  clientKey: string,
  dryRun?: boolean,
): Promise<TraeAdoptMergedResult> {
  return call("trae_vault_adopt_merged", { clientKey, dryRun });
}

/**
 * 账号的 jwt 本体与有效期（点账号头像弹窗用）。**只读、不联网。**
 *
 * 凭证取自该账号自己的档案：优先 `oauth.json`（网页登录凭证），其次它的载体
 * `storage.json`（切换来的账号）。两者都没有 ⇒ 报错，界面照实说明。
 */
export function traeAccountToken(
  clientKey: string,
  accountId: string,
): Promise<TraeAccountToken> {
  return call("trae_account_token", { clientKey, accountId });
}

/**
 * 刷新账号 token（设备签名续期 ExchangeToken）。
 *
 * ⚠️ `force = false` 时，token 剩余 > 7 天**不是失败**：返回
 * `{ ok: true, refreshed: false, reason: "fresh" }`，界面据此弹窗让用户决定要不要强制刷新。
 * 真失败（网络 / 服务端拒绝 / 写回自检不过）才抛错。
 */
export function traeAccountTokenRefresh(
  clientKey: string,
  accountId: string,
  force?: boolean,
): Promise<TraeAccountTokenRefresh> {
  return call("trae_account_token_refresh", { clientKey, accountId, force });
}

/**
 * WorkBuddy 账号 token（jwt 本体 + 有效期 + 能不能续期）。**只读、不联网。**
 *
 * 凭据取自本工具账号库（`~/.twin-switch/workbuddy-accounts.json`）。
 */
export function workbuddyAccountToken(accountId: string): Promise<WbAccountToken> {
  return call("workbuddy_account_token", { accountId });
}

/**
 * 刷新 WorkBuddy 账号 token（`POST {base}/v2/billing/meter/auth/token/refresh`）。
 *
 * 语义与 Trae 侧一致：`force = false` 且剩余 > 7 天 ⇒ 返回
 * `{ refreshed: false, reason: "fresh" }`（**不是失败**），界面据此弹「强制刷新」确认窗。
 */
export function workbuddyAccountTokenRefresh(
  accountId: string,
  force?: boolean,
): Promise<WbAccountTokenRefresh> {
  return call("workbuddy_account_token_refresh", { accountId, force });
}

/** 诊断：列出「会话的工程归属与关联表不一致」的会话（只读）。 */
export function traeFindMisalignedProjects(clientKey: string): Promise<{
  count: number;
  sessions: {
    session_id: string;
    session_project_id: string;
    chat_session_project_id: string;
  }[];
}> {
  return call("trae_find_misaligned_projects", { clientKey });
}

/** 自愈：把历史副本的工程归属对齐到其真实账号的项目（一次修干净）。 */
export function traeHealSessionProjects(clientKey: string): Promise<{
  checked: boolean;
  fixed_sessions: number;
  fixed_contexts: number;
  sessions: string[];
  /**
   * 备份目录。⚠️ **`null` = 未备份**（「设置 → 写库前整库备份」关着，默认如此），
   * 与「备份失败」（会抛错）是两回事。
   */
  backup: string | null;
  /** `"delta"` / `"full"` / `"skipped"`。 */
  backup_mode: string;
  relaunched: boolean;
  note: string;
}> {
  return call("trae_heal_session_projects", { clientKey });
}

/**
 * 自愈：把关联表里写成「本工具内部 id」的成员 uid 规范化成真实 uid，
 * 并合并「同一组里同一账号被拆成两条」的脏数据。
 *
 * 只改关联表，**不碰会话数据**，不需要结束客户端。修完之后「关联状态」
 * 才能按真实 uid 正确匹配（否则已关联的会话会被判成「未关联」，
 * 界面就只会提示「新建副本」——表现为「每切一次号多一个新对话」）。
 */
export function traeNormalizeLinkStore(clientKey: string): Promise<{
  ok: boolean;
  renamed: number;
  merged: number;
  droppedGroups: number;
  groups: number;
}> {
  return call("trae_normalize_link_store", { clientKey });
}

/**
 * 自愈：把写成「本工具内部 id」的 `project.user_id` 改回真实 uid。
 *
 * 修的是「会话在库里存在、客户端里一条都看不到」这个症状：
 * 客户端按**真实 uid**（如 `925158341882023`）取会话，而错位数据里写的是
 * 本工具账号库的内部 id（如 `oauth_882023`）。
 *
 * ⚠️ 会写库（结束客户端 → 备份 → 增量回写 → 重启），耗时几十秒。
 */
export function traeHealProjectUid(clientKey: string): Promise<{
  checked: boolean;
  fixed: number;
  sessions: string[];
  backup?: string | null;
  backup_mode?: string;
  relaunched?: boolean;
  note: string;
}> {
  return call("trae_heal_project_uid", { clientKey });
}

/**
 * 切号弹窗用：列出**当前账号**的全部会话 + 每一条与目标账号的关联状态（只读）。
 *
 * 与 WorkBuddy 的 `workbuddySwitchSessionPlan` 同名同义、同一套四态口径：
 * `linked` 已关联 / `missing` 关联断开 / `twin` 目标已有同内容副本 / `unlinked` 未关联。
 */
export function traeSwitchSessionPlan(
  clientKey: string,
  sourceUid: string,
  targetUid: string,
): Promise<{
  ok: boolean;
  error?: string;
  counts?: {
    total: number;
    linked: number;
    missing: number;
    twin: number;
    unlinked: number;
    checked: number;
  };
  sessions?: {
    sessionId: string;
    title: string;
    workspace: string;
    workspacePath: string;
    messages: number;
    updated: string;
    state: "linked" | "missing" | "twin" | "unlinked";
    stateText: string;
    defaultChecked: boolean;
    targetSessionId: string | null;
    /** 关联组 id（`syncMode == "sync"` 时后端要用它）。 */
    groupId: string | null;
    /** 处理方式：`sync` 就地同步 / `copy` 新建副本 / `link` 只登记关联。 */
    syncMode: "sync" | "copy" | "link";
    /** 同步方向（`syncMode == "sync"` 时给出，目前恒为 `to_target`）。 */
    direction: string | null;
    /** 目标那份比源新（同步会覆盖用户可能更想留的那一份）。 */
    targetAhead: boolean;
    disabled: boolean;
  }[];
}> {
  return call("trae_switch_session_plan", { clientKey, sourceUid, targetUid });
}

/**
 * 同客户端下两个账号之间的会话副本关联（只读）。
 *
 * 会读一次已解密库判定副本存活；`client_key` 是 Trae 客户端键（如 `trae-cn`）。
 */
export function traeSessionLinksPreview(
  clientKey: string,
  sourceUid: string,
  targetUid: string,
): Promise<TraeLinksPreview> {
  return call("trae_session_links_preview", { clientKey, sourceUid, targetUid });
}

/**
 * 「关联会话」页签：该客户端下**全部账号**的副本矩阵（含哪些账号还缺这份副本）。
 *
 * 与 `traeSessionLinksPreview` 的区别：那个固定一对账号、只回两端；这个把组里所有成员
 * 摆出来，界面才能画成矩阵并给「补齐到某账号」。只读。
 */
export function traeSessionLinksOverview(clientKey: string): Promise<TraeLinkOverview> {
  return call("trae_session_links_overview", { clientKey });
}

/** 解除一个关联组（只删本工具的关联记录，不动任何会话数据）。 */
export function traeSessionUnlink(
  groupId: string,
): Promise<{ ok: boolean; remaining: number }> {
  return call("trae_session_unlink", { groupId });
}

/**
 * 把一个账号从关联组里拆出去（只删这条关联记录，会话数据一个字不动）。
 *
 * 与 WorkBuddy 的 `workbuddySessionGroupUnlinkMembers` 同名同义。
 * 组里剩不到 2 份时后端会**整组删掉**（只剩一份的「关联组」没有意义），
 * 返回值里的 `groupRemoved` 就是这件事，界面据此说清「整组已解散」。
 */
export function traeSessionUnlinkMember(
  groupId: string,
  uid: string,
  clientKey: string,
): Promise<{
  ok: boolean;
  remainingMembers: number;
  groupRemoved: boolean;
}> {
  return call("trae_session_unlink_member", { groupId, uid, clientKey });
}

/**
 * 批量取消关联（支持 `dup:` 同标题聚类组与多个 uid）。
 *
 * `uids` 传空数组 = 解除整组；同标题聚类只拆掉指定账号时，剩余成员会写成正式组。
 * 只删关联记录，会话数据一个字不动。
 */
export function traeSessionUnlinkMembers(
  clientKey: string,
  groupKey: string,
  uids: string[],
): Promise<TraeUnlinkMembersResult> {
  return call("trae_session_unlink_members", { clientKey, groupKey, uids });
}

/** 多目标复制：把同一批会话复制给多个目标账号（每条生成新 id 并登记关联）。 */
export function traeSessionCopyMulti(
  clientKey: string,
  targetUids: string[],
  ids: string[],
): Promise<TraeCopyMultiReport> {
  return call("trae_session_copy_multi", { clientKey, targetUids, ids });
}

/** 一键互通：把本机所有会话补齐到其它账号并登记关联（写库，客户端在跑会被拒绝）。 */
export function traeSessionLinkAll(clientKey: string): Promise<TraeLinkAllReport> {
  return call("trae_session_link_all", { clientKey });
}

/** 只登记「同一段对话已有副本」：0 字节、不碰会话库，客户端开着也能用。 */
export function traeSessionLinkExisting(clientKey: string): Promise<TraeLinkAllReport> {
  return call("trae_session_link_existing", { clientKey });
}

/** 一键互通预览（与真跑同源，计划数一致）。 */
export function traeSessionLinkAllPreview(clientKey: string): Promise<TraeLinkAllPreview> {
  return call("trae_session_link_all_preview", { clientKey });
}

/** 「新增关联会话」候选：还没进任何关联组（含同标题聚类）的会话。 */
export function traeSessionGroupCandidates(
  clientKey: string,
): Promise<TraeGroupCandidatesReport> {
  return call("trae_session_group_candidates", { clientKey });
}

/** 把一个未关联的会话复制给目标账号并登记关联（目标已有同内容副本时只登记）。 */
export function traeSessionGroupLinkSession(
  clientKey: string,
  sessionId: string,
  targetUid: string,
): Promise<TraeSessionLinkResult> {
  return call("trae_session_group_link_session", { clientKey, sessionId, targetUid });
}

/**
 * 「同步差异」：把关联组里较新一端的内容就地覆盖到较旧一端。
 *
 * ⚠️ 这是**写库**操作（会结束客户端 → 备份 → 增量回写 → 校验 → 重启），
 * 耗时几十秒。进度走 `trae-import-progress` 事件。
 *
 * `direction` 指「以哪一端为准」：`sourceToTarget` / `targetToSource`（两端之间），
 * 或 `from:<uid>`（以这个账号的副本为准，覆盖组内**其它全部**成员 ——
 * 3 份以上的关联组只能用这条，否则第三个账号会被漏掉）。
 */
export function traeSessionSyncGroup(
  clientKey: string,
  groupId: string,
  direction: "sourceToTarget" | "targetToSource" | `from:${string}`,
): Promise<{
  ok: boolean;
  groupId: string;
  direction: string;
  /** 只覆盖一份时是被覆盖的那条会话 id；多份时为 `null`（看 `groups[]`）。 */
  keptSid: string | null;
  fromSid: string;
  /** 实际写出几份（`from:<uid>` 在 3 账号组里 = 2）。**只算成功的**。 */
  count: number;
  /**
   * 没写成的份数 + 原因。⚠️ 0 份成功且 failedCount>0 时后端会直接报错，
   * 走到这里说明是「部分成功」——界面必须把失败的几条说出来，不许只报「已完成」。
   */
  failedCount: number;
  failed: { groupId: string; error: string }[];
  removedRows: number;
  writtenRows: number;
  groups: { keptSid: string; fromSid: string; removedRows: number; writtenRows: number }[];
  pages: number;
  relaunched: boolean;
  /** ⚠️ `null` = 未备份（开关关着），与「备份失败」不是一回事。 */
  backupDir: string | null;
  backupMode: string;
  note: string;
}> {
  return call("trae_session_sync_group", { clientKey, groupId, direction });
}

/**
 * **批量**「同步差异」：一次写库周期完成多个关联组。
 *
 * 逐组调 `traeSessionSyncGroup` 会把客户端重启 N 次、备份 N 份；批量版只重启一次。
 * 同样是写库操作（会结束客户端 → 备份 → 增量回写 → 校验 → 重启），耗时几十秒。
 */
export function traeSessionSyncGroups(
  clientKey: string,
  items: { groupId: string; direction: "sourceToTarget" | "targetToSource" }[],
): Promise<{
  ok: boolean;
  count: number;
  /** 没写成的组数（单组失败已回滚，不影响其它组）。 */
  failedCount: number;
  failed: { groupId: string; error: string }[];
  groups: {
    groupId: string;
    direction: string;
    keptSid: string;
    fromSid: string;
    removedRows: number;
    writtenRows: number;
  }[];
  pages: number;
  relaunched: boolean;
  /** ⚠️ `null` = 未备份（开关关着），与「备份失败」不是一回事。 */
  backupDir: string | null;
  backupMode: string;
}> {
  return call("trae_session_sync_groups", { clientKey, items });
}

/**
 * 切号后的**分叉探测**（只读）：某 uid 参与的关联组里，哪些两端已经不一致。
 *
 * 每一项都带 `partnerUid` / `selfRole` / `suggestedDirection`，供前端弹「要不要同步」。
 * `count` 为 0 表示没有需要提醒的内容。
 */
export function traeSessionLinksDiverged(
  clientKey: string,
  uid: string,
): Promise<TraeDivergedLinks> {
  return call("trae_session_links_diverged", { clientKey, uid });
}

/** 交接记忆预览：解密库自动生成条目 → 组装文档，报告落点，不落盘。 */
export function traeHandoffPreview(args: {
  clientKey: string;
  projectPath?: string;
  sessionIds?: string[];
  nextSteps?: string[];
  keyFiles?: string[];
  note?: string;
}): Promise<TraeHandoffResult> {
  return call("trae_handoff_preview", args as unknown as Record<string, unknown>);
}

/** 写入交接记忆：项目工作目录 + 项目规则 + Trae 记忆库 topics 追加 + 工具目录归档。 */
export function traeHandoffWrite(args: {
  clientKey: string;
  projectPath?: string;
  sessionIds?: string[];
  nextSteps?: string[];
  keyFiles?: string[];
  note?: string;
}): Promise<TraeHandoffResult> {
  return call("trae_handoff_write", args as unknown as Record<string, unknown>);
}

// ---------------------------------------------------------------------------
// Trae 网页（OAuth）登录（trae_oauth_* 命令）
// ---------------------------------------------------------------------------

/** 发起 Trae 网页登录：起回环监听，返回授权页 URL（不自动打开浏览器）。 */
export function traeOauthStart(clientKey: string, name?: string): Promise<TraeOAuthStartResult> {
  return call("trae_oauth_start", {
    clientKey,
    ...(name ? { name } : {}),
  });
}

/**
 * 网页登录状态轮询（约 1.5s 一次）。
 * 收到回调时后端在本调用内驱动完成 token 交换并落库，返回终态。
 */
export function traeOauthStatus(): Promise<TraeOAuthSessionStatus> {
  return call("trae_oauth_status");
}

/** 停止网页登录监听（未启动时幂等）。 */
export function traeOauthStop(): Promise<{ ok: boolean }> {
  return call("trae_oauth_stop");
}

/** 查询是否有「已落盘但本进程没在监听」的登录会话（服务重启 / 弹层关闭后）。 */
export function traeOauthPending(): Promise<{ pending: TraeOAuthPending | null }> {
  return call("trae_oauth_pending");
}

/** 手动粘贴授权页回调 URL 完成登录（不依赖回环监听）。 */
export function traeOauthManual(
  clientKey: string,
  callbackUrl: string,
  name?: string,
): Promise<TraeOAuthSessionStatus> {
  return call("trae_oauth_manual", {
    clientKey,
    callbackUrl,
    ...(name ? { name } : {}),
  });
}

/** 打开授权页：默认系统浏览器，或指定浏览器的私密窗口。 */
export function traeOauthOpenUrl(
  url: string,
  privateMode?: boolean,
  browser?: string,
): Promise<{ ok: boolean; private: boolean; browser?: string; browserKey?: string }> {
  return call("trae_oauth_open_url", {
    url,
    ...(privateMode ? { private: true } : {}),
    ...(browser ? { browser } : {}),
  });
}

/** 本机可用浏览器列表（私密窗口打开用）。 */
export function traeOauthBrowsers(): Promise<{ browsers: TraeBrowserInfo[] }> {
  return call("trae_oauth_browsers");
}

// ---------------------------------------------------------------------------
// 本地登录态导入（trae_import_* 命令）
// ---------------------------------------------------------------------------

/** 导入本地登录态：解密指定客户端 storage.json 的授权条目，落库为凭证账号。 */
export function traeImportLocalLogin(clientKey: string): Promise<TraeImportResult> {
  return call("trae_import_local_login", { clientKey });
}

/** 一键导入全部已安装客户端的本地登录态。 */
export function traeImportAllLocalLogins(): Promise<{ results: TraeImportResult[] }> {
  return call("trae_import_all_local_logins");
}

// ---------------------------------------------------------------------------
// 错误日志（前端崩溃 / 未捕获错误落盘，见 lib/error-report.ts）
// ---------------------------------------------------------------------------

/** 把 Tauri command 抛出的错误统一为 Error。 */
export function asError(e: unknown): string {
  if (typeof e === "string") return e;
  if (e instanceof Error) return e.message;
  return JSON.stringify(e ?? "未知错误");
}

/** 上报一条错误到本地错误日志（落盘 `~/.twin-switch/error.log`）。 */
export function logError(kind: ErrorLogKind, message: string, detail?: string): Promise<void> {
  return call<unknown>("log_error", { kind, message, detail: detail ?? null }).then(
    () => undefined,
  );
}

/** 错误日志文件路径。 */
export function getErrorLogPath(): Promise<string> {
  return call<string>("get_error_log_path");
}

/** 在文件管理器中定位错误日志（日志尚未生成时由后端打开所在目录）。 */
export function revealErrorLog(): Promise<void> {
  return call<unknown>("reveal_error_log").then(() => undefined);
}

// ---------------------------------------------------------------------------
// WorkBuddy → Trae 会话移植
// ---------------------------------------------------------------------------

/** 列出本机 WorkBuddy 会话（只读，供勾选导入）。 */
export function traeWorkbuddyList(): Promise<TraeWorkbuddyList> {
  return call("trae_workbuddy_list");
}

/** 转换预览：报告每个会话将转换出多少回合与工具步骤（只读，不写库）。 */
export function traeWorkbuddyPreview(sessions: string[]): Promise<{
  preview: TraeWorkbuddyPreviewItem[];
}> {
  return call("trae_workbuddy_preview", { sessions });
}

/**
 * 把选中的 WorkBuddy 会话移植进目标 Trae 账号本地库。
 * 会先退出目标客户端，完成后自动重启；进度走 `trae-workbuddy-progress` 事件。
 */
export function traeWorkbuddyImport(
  dst: string,
  uid: string,
  sessions: string[],
): Promise<TraeWorkbuddyReport> {
  return call("trae_workbuddy_import", { dst, uid, sessions });
}

// ---------------------------------------------------------------------------
// Trae → WorkBuddy 会话导出（反向）
// ---------------------------------------------------------------------------

/** WorkBuddy 侧现状：数据根、客户端是否在运行、可选目标账号（只读）。 */
export function traeWbExportTarget(): Promise<TraeWbTarget> {
  return call("trae_wb_export_target");
}

/** 某个 Trae 客户端里可导出的会话列表（读解密快照）。 */
export function traeWbExportSessions(clientKey: string): Promise<TraeWbSourceList> {
  return call("trae_wb_export_sessions", { clientKey });
}

/** 导出预览：报告回合数 / 工具步骤 / 将落到哪个 WorkBuddy 工作区（只读）。 */
export function traeWbExportPreview(
  clientKey: string,
  sessions: string[],
): Promise<TraeWbPreview> {
  return call("trae_wb_export_preview", { clientKey, sessions });
}

/**
 * 把选中的 Trae 会话导出成 WorkBuddy 的明文会话。
 * 会先退出 WorkBuddy 桌面版，写完再自动拉起；进度走 `trae-wb-export-progress` 事件。
 */
export function traeWbExportRun(
  clientKey: string,
  uid: string,
  sessions: string[],
): Promise<TraeWbExportReport> {
  return call("trae_wb_export_run", { clientKey, uid, sessions });
}

// ---------------------------------------------------------------------------
// WorkBuddy 本机垃圾清理（扫描 + 受控清除）
// ---------------------------------------------------------------------------

/**
 * 扫描本机 WorkBuddy 的可清理项（只读）。
 * 默认**有缓存就用缓存**（毫秒级，不按时间过期，超 10 分钟只在结果里标 `stale`）；
 * `force = true` 强制重扫 —— 只有「重新扫描」按钮和清空回收站这类动作才该传。
 */
export function traeWbCleanupScan(force = false): Promise<TraeWbCleanupScan> {
  return call("trae_wb_cleanup_scan", { force });
}

/**
 * 清理选中的项。
 * `hard = false` 移入工具回收站（可搬回）；`hard = true` 彻底删除。
 * 两种情况都会先退出 WorkBuddy 并整份备份数据库；进度走 `trae-wb-cleanup-progress`。
 */
export function traeWbCleanupPurge(
  ids: string[],
  hard: boolean,
): Promise<TraeWbCleanupReport> {
  return call("trae_wb_cleanup_purge", { ids, hard });
}

/**
 * 清空工具回收站，彻底释放被清理文件占用的空间。
 *
 * ⚠️ 后端是**逐项删 + 短退避重试 + 先清只读**的，所以这里可能拿到**部分成功**：
 * `failed_count > 0` 表示还有条目删不掉（多半是被某个进程长期占用），
 * `failed` 里是「条目名（失败原因）」。**别把这种情况当整体失败** —— 能释放的已经释放了。
 */
export function traeWbCleanupEmptyTrash(): Promise<{
  removed: number;
  bytes: number;
  dir: string;
  /** 删不掉的条目：「名称（原因）」。 */
  failed: string[];
  failed_count: number;
}> {
  return call("trae_wb_cleanup_empty_trash");
}

// ---------------------------------------------------------------------------
// 设置（`~/.twin-switch/settings.json`）
// ---------------------------------------------------------------------------

/**
 * 读设置（整库备份保留策略）。
 *
 * ⚠️ **会如实报错**：「文件不存在」= 全新安装 = 默认值；「文件在但坏了」= 抛错。
 *    调用方不能把失败当成「用了默认值」——那会让用户以为自己的设置被重置了。
 */
/** 取「正在运行的 Qoder」主程序路径（设置页「用运行中的」，按区域分开）。 */
export function qoderExeFromRunning(region: "cn" | "global"): Promise<{
  ok: boolean;
  region: string;
  path: string;
}> {
  return call("qoder_exe_from_running", { region });
}

export function settingsGet(): Promise<SettingsSnapshot> {
  return call("settings_get", {});
}

/**
 * 写设置（**增量补丁**：只写你给了的字段，没给的一律保持原样）。
 *
 * ⚠️ 别传「整个 SettingSnapshot」—— 那会把另一项用前端自己以为的值覆盖掉
 * （两个界面同时开着就会互相踩）。
 *
 * 返回**实际落盘之后**的快照（后端回读一次），调用方直接用返回值刷界面 ——
 * 这样不会出现「写成功了但界面还显示旧值」的两处不同源。
 */
export function settingsSet(patch: {
  backupRetention?: BackupRetention;
  backupBeforeWrite?: boolean;
  /**
   * 手动指定的客户端主程序路径（`clientKey → 绝对路径`）。
   *
   * ⚠️ **整表覆盖**：传「改完之后的全量映射」，某个键不存在 = 那个客户端恢复自动探测。
   * 后端会先校验「是不是一个真实存在的 .exe」，不通过就整体报错、一个都不写。
   */
  traeExe?: Record<string, string>;
  /** 手动指定的 WorkBuddy 主程序路径（空串 = 恢复自动探测）。 */
  workbuddyExe?: string;
  /** 手动指定的 Qoder 主程序路径（`cn | global → 绝对路径`，整表覆盖）。 */
  qoderExe?: Record<string, string>;
  /** 切号时是否同步 WorkBuddy 的定时任务。 */
  syncWorkbuddyAutomations?: boolean;
  /**
   * 目标账号已有同一个定时任务时怎么处理。
   *
   * `skip`（默认）= 跳过、不动目标原有那条；`overwrite` = 用当前账号的内容刷新同款。
   * 判定"同一个任务"两种模式一致：`name` + 等价 rrule（不比 prompt）。
   */
  workbuddyAutomationSyncMode?: AutomationSyncMode;
  /**
   * WorkBuddy 会话比对方式：`full` 逐行全量（默认，权威）/ `fast` 快速
   * （只比提问条数+提问内容，大库也能自动比对）。
   */
  workbuddySessionCompareMode?: WbCompareMode;
  /** 切号时是否把 WorkBuddy 会话自动同步给所有账号（写会话库）。 */
  autoLinkWorkbuddySessions?: boolean;
  /** 切号时是否把 Trae 会话自动同步给所有账号（写会话库）。 */
  autoLinkTraeSessions?: boolean;
  /** 诊断日志设置（**整块覆盖**：给全量，不是增量）。 */
  log?: DiagLogSettings;
}): Promise<SettingsSnapshot> {
  return call("settings_set", { patch });
}

// ---------------------------------------------------------------------------
// 诊断日志（默认关闭）
// ---------------------------------------------------------------------------

/** 日志现状：开关、目录、占用、每天的文件数与大小。 */
export function diagLogStatus(): Promise<DiagLogStatus> {
  return call("diag_log_status");
}

/** 最近的若干行日志（设置页「看一眼」，默认 200 行）。 */
export function diagLogTail(limit = 200): Promise<{ ok: boolean; lines: string[]; error?: string }> {
  return call("diag_log_tail", { limit });
}

/** 立即清空日志（**直接删，不进回收站**）。 */
export function diagLogClear(): Promise<{ ok: boolean; freedBytes?: number; error?: string }> {
  return call("diag_log_clear");
}

/** 打开日志目录（不存在时后端会先建出来）。 */
export function diagLogOpen(): Promise<{ ok: boolean; dir?: string; error?: string }> {
  return call("diag_log_open");
}

/**
 * 取「正在运行的客户端」的主程序路径（设置页的「用运行中的客户端」）。
 *
 * 为什么需要：Trae 允许装到任意目录，自动探测再全也可能漏；**它正在跑**本身就是
 * 最可靠的线索。没在跑时后端**如实报错**（不会回一个猜的路径）——
 * 填错路径的后果是「切换时启动了别的东西」，比「没找到」难查得多。
 */
export function traeExeFromRunning(clientKey: string): Promise<{
  ok: boolean;
  clientKey: string;
  label: string;
  path: string;
}> {
  return call("trae_exe_from_running", { clientKey });
}

/**
 * 取「正在运行的 WorkBuddy」的主程序路径（设置页 WorkBuddy 那一行的按钮）。
 *
 * 没在跑时后端**如实报错**，不会回一个猜的路径。
 */
export function workbuddyExeFromRunning(): Promise<{ ok: boolean; path: string }> {
  return call("workbuddy_exe_from_running");
}

// ---------------------------------------------------------------------------
// 客户端进程状态（账号页电源按钮的「生命周期状态」）：running = 客户端进程存在。
// 轮询用，进程消失（正常退出 / 崩溃一律同样处理）→ 界面自动回「未启动」。
// ---------------------------------------------------------------------------

/** WorkBuddy 客户端是否在跑。 */
export function workbuddyClientStatus(): Promise<{ running: boolean }> {
  return call("workbuddy_client_status");
}

/**
 * 直接启动 WorkBuddy 客户端（**不切号、不写登录态**）。
 *
 * 已在跑时不重复拉（`launched: false`），界面据此直接进「运行中」；
 * 启动后进程出现有延迟，前端靠 `useClientLifecycle` 轮询确认。
 */
export function workbuddyClientLaunch(): Promise<{
  running: boolean;
  launched: boolean;
  exe?: string;
}> {
  return call("workbuddy_client_launch");
}

/** Trae 客户端是否在跑（按 clientKey 对应的客户端探测）。 */
export function traeClientStatus(clientKey: string): Promise<{ running: boolean }> {
  return call("trae_client_status", { clientKey });
}

/**
 * 直接启动 Trae 客户端（**不切号、不写登录态**）。
 *
 * 已在跑时不重复拉（`launched: false`），界面据此直接进「运行中」；
 * 启动后进程出现有延迟，前端靠 `useClientLifecycle` 轮询确认。
 */
export function traeClientLaunch(clientKey: string): Promise<{
  running: boolean;
  launched: boolean;
  exe?: string;
}> {
  return call("trae_client_launch", { clientKey });
}

/** Qoder 客户端是否在跑（按区域探测：CN / Global 是两个独立客户端）。 */
export function qoderClientStatus(region: string): Promise<{ running: boolean }> {
  return call("qoder_client_status", { region });
}

/**
 * 直接启动 Qoder 客户端（**不切号、不写登录态**）。
 *
 * 只拉起 `region` 对应的那一个；已在跑不重复拉（`launched: false`）。
 */
export function qoderClientLaunch(region: string): Promise<{
  running: boolean;
  launched: boolean;
  exe?: string;
}> {
  return call("qoder_client_launch", { region });
}

/**
 * 一批备份的概览（只读）：增量还是整份、省了多少、**能不能还原**。
 *
 * ⚠️ 「可以还原」只听后端的 `canRestore` —— 前端别自己看目录里有没有文件。
 */
export function traeBackupInspect(backupDir: string): Promise<TraeBackupInfo> {
  return call("trae_backup_inspect", { backupDir });
}

/**
 * 把一批备份还原到实时库。
 *
 * ⚠️ 后端会：① 只认本工具自己的备份根目录；② **先停客户端**、还原完自动重启；
 * ③ 还原前先把当前库**另存一份**（还原错了还能退回）。三者都在后端兜住。
 */
export function traeBackupRestore(
  clientKey: string,
  backupDir: string,
): Promise<Record<string, unknown>> {
  return call("trae_backup_restore", { clientKey, backupDir });
}

// ---------------------------------------------------------------------------
// Trae 本机清理（会话 / 工具残留 / 客户端残留 / 回收站）
// ---------------------------------------------------------------------------

/**
 * 扫描本机 Trae 相关的可清理项（只读）。
 * 默认**有缓存就用缓存**（毫秒级，不按时间过期，超 10 分钟只在结果里标 `stale`）；
 * `force = true` 强制重扫 —— 只有「重新扫描」按钮和清空回收站这类动作才该传。
 */
export function traeCleanupScan(force = false): Promise<TraeCleanupScan> {
  return call("trae_cleanup_scan", { force });
}

/**
 * 「重置 Trae 登录态」预览（只读）：会动哪些文件、多大、当前登录是谁。
 *
 * 用于**动手前列清单**给用户确认 —— 这是删客户端登录态的操作，不能点一下就执行。
 */
export function traeResetLoginPreview(clientKey: string): Promise<{
  ok: boolean;
  error?: string;
  clientKey?: string;
  clientLabel?: string;
  rootDir?: string;
  running?: boolean;
  storagePath?: string;
  authKeys?: string[];
  liveUid?: string | null;
  liveLabel?: string | null;
  entries?: { rel: string; kind: string; bytes: number; files: number; leveldb: boolean; action: string }[];
  totalBytes?: number;
  backupRoot?: string;
  /** AI 命令执行记录（`ModularData/ai-agent/command-execution`）。 */
  commandTraces?: { path: string; dirs: number; files: number; bytes: number };
}> {
  return call("trae_reset_login_preview", { clientKey });
}

/** 「登录痕迹」里的一行：本机登录过的一个账号。 */
export interface TraeTraceAccount {
  uid: string;
  label: string;
  suffix: string;
  config: number;
  modelCache: number;
  artifacts: number;
  projects: number;
  sessions: number;
  isCurrent: boolean;
}

export interface TraeTracesScan {
  ok: boolean;
  clientKey: string;
  clientLabel: string;
  accounts: TraeTraceAccount[];
  total: number;
  liveUid: string | null;
  /** AI 命令执行记录：没有账号维度，只能整体清。 */
  commandTraces: { dirs: number; files: number; bytes: number };
  note: string;
}

/**
 * 清点本机登录过的账号痕迹（issue #19）。只读，走解密快照。
 *
 * 数据来源是本地会话库里带 `user_id` 的表：`user_configuration`（每个登录过的号一行）、
 * `project` / `model_config_cache` / `local_artifact`，会话数按 `project.user_id` 归集。
 */
export function traeTracesScan(clientKey: string): Promise<TraeTracesScan> {
  return call("trae_traces_scan", { clientKey });
}

/**
 * 按 uid 清掉登录痕迹。
 *
 * ⚠️ 会写库：停客户端 → 整库备份 → 解密副本删行 → 增量加密回写 → 原子替换 → 重启。
 * `withSessions` 连该账号的会话与项目一起删（**不可撤回**，但库有备份）。
 */
export function traeTracesPurge(
  clientKey: string,
  uids: string[],
  withSessions: boolean,
  withCommandLog: boolean,
): Promise<{
  ok: boolean;
  uids: string[];
  withSessions: boolean;
  stats: Record<string, number>;
  commandTracesRemoved: number;
  commandTracesBytes: number;
  /**
   * `null` = 没让清或已清干净；有值 = 「命令执行记录」这一步**真的失败**了。
   * ⚠️ 界面必须照实显示：0 条 + 无错误 ≠ 0 条 + 清不掉。
   */
  commandTracesError: string | null;
  backup: string;
  note: string;
}> {
  return call("trae_traces_purge", { clientKey, uids, withSessions, withCommandLog });
}

/**
 * 重置 Trae 客户端登录态：停客户端 → 备份 → 删 `storage.json` 里的 `iCubeAuthInfo*` 键
 * （可选连 `Local Storage/leveldb` 一起清）→ 需要时重新打开。
 *
 * ⚠️ 只清**客户端侧**登录载体：本工具的账号档案、会话数据一条不动，清完照样能切回原账号。
 */
export function traeResetLoginState(
  clientKey: string,
  includeLeveldb: boolean,
  relaunch: boolean,
  /** 顺带清掉 AI 命令执行记录（`ownerHash` 就藏在那里）。默认 true。 */
  cleanTraces = true,
): Promise<{
  ok: boolean;
  clientKey?: string;
  clientLabel?: string;
  removedKeys?: string[];
  removedDirs?: string[];
  /** 被清掉的 AI 命令执行记录目录数（issue #19）。 */
  removedTraceDirs?: number;
  freedTraceBytes?: number;
  backupDir?: string;
  backedFiles?: number;
  clientStopped?: boolean;
  clientRelaunched?: boolean;
  relaunchError?: string | null;
  note?: string;
}> {
  return call("trae_reset_login_state", { clientKey, includeLeveldb, cleanTraces, relaunch });
}

/**
 * 账号库积分的**离线快照**：只读各账号的 profile.json，不联网、毫秒级。
 * 首屏先拿它渲染。
 */
export function traeCreditsCached(clientKey?: string | null): Promise<TraeCreditsResult> {
  return call("trae_credits_cached", { clientKey: clientKey ?? null });
}

/**
 * 查询账号库积分（额度 + 逐个积分包）。
 * `force = false` 命中 5 分钟缓存直接返回；`force = true` 逐个账号真打接口。
 */
export function traeCreditsQuery(
  clientKey?: string | null,
  force = false,
): Promise<TraeCreditsResult> {
  return call("trae_credits_query", { clientKey: clientKey ?? null, force });
}

/**
 * 只刷新**一个** Trae 账号的积分（账号卡上的小刷新按钮）。
 *
 * 与 `traeCreditsQuery` 的区别：那个整批刷新所有账号并写整份磁盘缓存；
 * 这个只打该账号一次接口，返回形状与整批结果里的单条一致。
 */
export function traeCreditsOne(
  clientKey: string | null | undefined,
  id: string,
): Promise<TraeCreditEntry> {
  return call("trae_credits_one", { clientKey: clientKey ?? null, id });
}

/**
 * 一键签到（Trae / WorkBuddy 的账号）。
 *
 * `scope = "all"`（默认）签两边；`"trae"` / `"workbuddy"` 只签一边。
 * `clientKey` **只在 Trae 侧生效**，限定本客户端下的账号（账号管理页按当前选中的客户端签）。
 * `clientKey: null` = Trae 的全部客户端。
 *
 * 每个账号一条结果，`status` 六档（见 `CheckinStatus`）互不合并 ——
 * 单账号失败不会影响其它账号，也不会让整个调用抛错。
 */
/** 自动签到的状态：开关 + 今天各平台跑了没有。 */
export function autoCheckinState(): Promise<AutoCheckinState> {
  return call("auto_checkin_state");
}

/** 开/关自动签到。关掉只是不再自动跑，已签到的记录保留。 */
export function autoCheckinSet(enabled: boolean): Promise<AutoCheckinState> {
  return call("auto_checkin_set", { enabled });
}

/**
 * 让后端判断「今天还缺哪些平台」并执行。
 *
 * 首页挂载时调用一次（覆盖应用一直开着跨过零点的情况）；启动时也有一次后台调用，
 * 两处靠后端闸门保证只跑一份。
 */
export function autoCheckinMaybeRun(): Promise<AutoCheckinRunResult> {
  return call("auto_checkin_maybe_run");
}

export function checkinRun(
  scope: "all" | "trae" | "workbuddy" | "qoder" = "all",
  clientKey?: string | null,
): Promise<CheckinResult> {
  return call("checkin_run", { scope, clientKey: clientKey ?? null });
}

/**
 * 执行清理。
 * `hard = false`（默认）把文件/目录移入工具回收站（可搬回）；`hard = true` 彻底删除。
 * 选中会话时走批量删除链路（一次解密、一次增量回写、一份整库备份），本地删完再尽力同步
 * 云端记录。进度走 `trae-cleanup-progress`。
 */
export function traeCleanupPurge(
  ids: string[],
  hard: boolean,
): Promise<TraeCleanupReport> {
  return call("trae_cleanup_purge", { ids, hard });
}

/** 清空本页回收站，彻底释放磁盘。 */
export function traeCleanupEmptyTrash(): Promise<{
  ok: boolean;
  removed: number;
  before_mb: number;
  freed_bytes: number;
  freed_mb: number;
  /** 删不掉的条目：「名称（原因）」。⚠️ 原来失败是静默的，用户看到「已清空」却仍有残留。 */
  failed: string[];
  failed_count: number;
}> {
  return call("trae_cleanup_empty_trash");
}

// ---------------------------------------------------------------------------
// WorkBuddy 账号管理（国内版）
// ---------------------------------------------------------------------------

export function workbuddyAccountList(): Promise<WorkbuddyAccountList> {
  return call("workbuddy_account_list");
}

export function workbuddySwitchPrecheck(accountId: string): Promise<WorkbuddySwitchPrecheck> {
  return call("workbuddy_switch_precheck", { accountId });
}

/** 一条成长中心任务。 */
export interface WbGrowthTask {
  code: string;
  title: string;
  desc: string;
  rewardCredit: number;
  rewardEnergy: number;
  current: number;
  target: number;
  /** `not_accepted` / `accepted` / `completed` / `claimed`。 */
  acceptStatus: string;
  /** 进度已满且没领过 —— 现在点就能拿。 */
  claimable: boolean;
  /** 我们能自动完成这一条（后端判定，界面不许自己列一份）。 */
  supported: boolean;
}

/** 跑一批之后的报告。 */
export interface WbGrowthRunReport {
  runs: Array<{ code: string; ok: boolean; message: string }>;
  claimed: Array<{ code: string; title: string; credit: number; energy: number; already: boolean }>;
  totalCredit: number;
  totalEnergy: number;
  /** 跑完仍未完成、也不是我们能做的 —— 要让用户知道得自己去点。 */
  manual: WbGrowthTask[];
}

export function workbuddyGrowthTasks(accountId: string): Promise<{ ok: boolean; tasks: WbGrowthTask[] }> {
  return call("workbuddy_growth_tasks", { accountId });
}

/**
 * 跑一批成长任务（`codes` 省略 = 所有还没完成的），跑完自动领奖。
 *
 * ⚠️ 全程要几十秒（每个任务之间隔 0.9s，事件结算还要等 3s），
 * 界面必须给「进行中」状态，不能让人以为点了没反应。
 */
export function workbuddyGrowthRun(
  accountId: string,
  codes?: string[],
): Promise<WbGrowthRunReport> {
  return call("workbuddy_growth_run", { accountId, codes });
}

/**
 * 对指定关联组逐份重新比对（真读盘）。
 *
 * ⚠️ 慢是预期：4 份 × 288 MB 实测约 34 秒。所以只在弹窗打开后**后台**调用，
 * 结果回来只刷新徽标/关系，不动用户已经点过的选择。
 */
export function workbuddySessionGroupCompare(
  groupKeys: string[],
): Promise<{ ok: boolean; compared: number; skippedBytes: number; groups: WbSessionGroup[] }> {
  return call("workbuddy_session_group_compare", { groupKeys });
}

/**
 * 分歧裁决后的收尾：按选择同步，再启动客户端。
 *
 * 只在 `workbuddySwitchTo` 返回 `restartDeferred: true` 时调用 —— 那时客户端被
 * 故意留在关闭状态（用户反馈：还没确认就重启了）。
 *
 * `resolutions` 为空 = 不做任何修改、只把客户端拉起来。
 */
export function workbuddySwitchFinish(
  resolutions: { groupKey: string; sessionId: string }[],
  relaunch = true,
): Promise<{
  ok: boolean;
  applied: {
    groupKey: string;
    ok: boolean;
    error?: string;
    verified?: boolean | null;
    backupDir?: string | null;
    /** 这次真正写过的份数。 */
    synced?: number;
    /** 本来就一致、没有改动的份数。 */
    unchanged?: number;
  }[];
  relaunched: boolean;
  resolved: number;
}> {
  return call("workbuddy_switch_finish", { resolutions, relaunch });
}

export function workbuddySwitchTo(
  accountId: string,
  relaunch: boolean,
  sessions?: WorkbuddySwitchSessionSelection,
): Promise<WorkbuddySwitchResult> {
  return call("workbuddy_switch_to", { accountId, relaunch, sessions });
}

/**
 * 把当前账号下**同名同周期**的重复定时任务合并成一条。
 *
 * 为什么要单独一个入口：重复行可能就长在当前登录账号里，而同步只在切号时发生 ——
 * 当前账号不会成为切号目标，所以永远等不到"顺手治好"。
 * 语义与「覆盖」模式一致：保留最早那条的身份与运行记录，内容取最后编辑的那份，
 * 其余软删除（可恢复）。`uid` 省略 = 当前登录账号。
 */
export function workbuddyAutomationsMergeDuplicates(
  uid?: string,
): Promise<WorkbuddyAutomationMergeResult> {
  return call("workbuddy_automations_merge_duplicates", { uid: uid ?? null });
}

/**
 * 切号弹窗用：列出**当前账号**的全部会话 + 每一条与目标账号的关联状态。
 *
 * 只读。已关联的 `defaultChecked = true`（默认勾选），没关联的默认不勾，
 * 由用户主动新增 —— 这就是「勾选决定同步什么」的唯一数据源。
 */
export function workbuddySwitchSessionPlan(targetUid: string): Promise<WorkbuddySwitchSessionPlan> {
  return call("workbuddy_switch_session_plan", { targetUid });
}

export function workbuddyRollback(): Promise<{ ok: boolean; uid: string | null; restoredFrom: string }> {
  return call("workbuddy_rollback");
}

export function workbuddyImportLocal(): Promise<Record<string, unknown>> {
  return call("workbuddy_import_local");
}

/**
 * 搬家：把参考工具账号库里**有明文凭据**的账号并进本工具账号库。
 *
 * 为什么需要它：本工具账号库里的凭据是 WorkBuddy 加密信封，本地解不出明文，查不了积分；
 * 搬一次明文进来之后就与外部账号库再无关系（积分链路已完全不读它）。
 *
 * ⚠️ **由 `main.tsx` 的启动编排自动调用**，界面上没有按钮（2026-10-09 起）。
 * 所以这个函数**失败不该弹错**：对方没装那个工具、文件损坏都是常态。
 * 重复调用是幂等的（本地已是明文就落入 `kept`，不重写）。
 */
export function workbuddyImportReferenceAccounts(): Promise<{
  ok: boolean;
  /** 参考工具账号库读到了**且**能解析。false = 对方没装/没登录过/文件坏了，**不是错误**。 */
  available: boolean;
  created: number;
  updated: number;
  /** 来源记录本身不可用（加密信封 / 空 token / 无 uid）。 */
  skipped: number;
  /** 本地已经是可用的明文凭据，**刻意保留**（本地那份通常更新），不是失败。 */
  kept: number;
  /** 用户**亲手删过**的身份，刻意不搬回来（护栏生效，不是失败）。 */
  blocked: number;
  /** `created + updated`：前端只需要这一个数就能决定要不要提示、要不要刷新。 */
  imported: number;
  total: number;
  /** `available === false` 时给出的原因。 */
  note: string | null;
}> {
  return call("workbuddy_import_reference_accounts");
}

export function workbuddyRemoveAccount(accountId: string): Promise<{ ok: boolean }> {
  return call("workbuddy_remove_account", { accountId });
}

export function workbuddyRenameAccount(accountId: string, name: string): Promise<{ ok: boolean }> {
  return call("workbuddy_rename_account", { accountId, name });
}

export function workbuddyExportAccounts(): Promise<Record<string, unknown>> {
  return call("workbuddy_export_accounts");
}


/** 导出账号包（写盘版）：后端存到 `~/.twin-switch/workbuddy/exports/` 并返回路径。 */
export function workbuddyExportPack(): Promise<{
  count: number;
  filename: string;
  path: string;
}> {
  return call("workbuddy_export_pack", {});
}
export function workbuddyPreviewImport(payload: unknown): Promise<WorkbuddyImportPreview> {
  return call("workbuddy_preview_import", { payload });
}

export function workbuddyImportAccounts(payload: unknown, mode?: string): Promise<Record<string, unknown>> {
  return call("workbuddy_import_accounts", { payload, mode });
}

export function workbuddyOauthStart(): Promise<WorkbuddyOAuthStart> {
  return call("workbuddy_oauth_start");
}

export function workbuddyOauthPoll(loginId: string): Promise<WorkbuddyOAuthPoll> {
  return call("workbuddy_oauth_poll", { loginId });
}

export function workbuddyOauthStop(loginId: string): Promise<void> {
  return call("workbuddy_oauth_stop", { loginId });
}

export function workbuddyOpenUrl(url: string): Promise<{ ok: boolean }> {
  return call("workbuddy_open_url", { url });
}

// ---------------------------------------------------------------------------
// WorkBuddy 会话记录 / 复制 / 关联（国内版）
// ---------------------------------------------------------------------------

export function workbuddySessionListByAccount(): Promise<WbSessionListByAccount> {
  return call("workbuddy_session_list_by_account");
}

/**
 * WorkBuddy 会话正文搜索（提问 + 回答）。
 *
 * ⚠️ 正文是 `~/.workbuddy/projects/**.jsonl`（本机 1.7 GB / 63 个会话），release 实测
 * 一次全扫约 3 秒。**不要跟输入框的每次按键联动**，要么回车触发、要么明确点按钮。
 */
/**
 * 缓存命中统计（网关账本 + WorkBuddy 客户端，Trae / Qoder 返回不可用及原因）。
 *
 * ⚠️ `refresh = true` 会重扫 1 GB 级会话日志（release 约数秒），只应由用户点击触发。
 */
/**
 * 会话概要：三端本地会话的数量 / 占用 / 活跃度。
 *
 * 后端要开三个库（Trae 解密 / Qoder sqlite / WorkBuddy 索引），一次调用取全部，
 * 前端不要为了几个数字再各拉一遍全量列表。
 */
export function sessionsOverview(): Promise<SessionsOverview> {
  return call("sessions_overview", {});
}

export function cacheHitStats(days?: number, refresh?: boolean): Promise<CacheHitStats> {
  return call("cache_hit_stats", { days: days ?? null, refresh: refresh ?? null });
}

export function workbuddySessionSearch(
  uid: string | null,
  query: string,
  limit?: number,
): Promise<SessionTextSearchResult> {
  return call("workbuddy_session_search", { uid, query, limit: limit ?? null });
}

// ---------------------------------------------------------------------------
// 正文搜索：预估 / 后台跑 / 进度 / 停止（命令面板用）
// ---------------------------------------------------------------------------
//
// 为什么不是「一次调用跑完」：1.7 GB 正文全扫约 3 秒，同步等只会让面板「卡住」，
// 用户既看不到进度也没法叫停。后端改成 job：start 立即返回，前端轮询 progress。

export function wbSearchEstimate(
  uid: string | null,
): Promise<{ ok: boolean; sessions: number; bytes: number; error?: string }> {
  return call("workbuddy_session_search_estimate", { uid });
}

export function wbSearchStart(
  searchId: string,
  uid: string | null,
  query: string,
  limit?: number,
): Promise<{ ok: boolean; searchId: string; totalBytes: number; sessions: number }> {
  return call("workbuddy_session_search_start", { searchId, uid, query, limit });
}

export interface WbSearchProgress {
  ok: boolean;
  done: boolean;
  cancelled: boolean;
  scannedBytes: number;
  totalBytes: number;
  /** 完成时才带结果（取走后置空）。 */
  result: {
    sessions: {
      sessionId: string;
      title: string;
      ownerLabel?: string;
      updatedAt?: number;
      items?: { role: string; snippet: string }[];
    }[];
    elapsedMs?: number;
    cancelled?: boolean;
  } | null;
}

export function wbSearchProgress(searchId: string): Promise<WbSearchProgress> {
  return call("workbuddy_session_search_progress", { searchId });
}

export function wbSearchCancel(searchId: string): Promise<{ ok: boolean }> {
  return call("workbuddy_session_search_cancel", { searchId });
}

export function workbuddySessionList(uid: string): Promise<WbSessionList> {
  return call("workbuddy_session_list", { uid });
}

export function workbuddySessionDetail(uid: string, cid: string): Promise<WbSessionDetail> {
  return call("workbuddy_session_detail", { uid, cid });
}

export function workbuddySessionExportMd(
  uid: string,
  cid: string,
): Promise<{ ok: boolean; path: string; bytes: number; turns: number; title: string }> {
  return call("workbuddy_session_export_md", { uid, cid });
}

export function workbuddySessionDelete(uid: string, ids: string[]): Promise<WbSessionDeleteReport> {
  return call("workbuddy_session_delete", { uid, ids });
}

export function workbuddySessionCopyPreview(
  sourceUid: string,
  targetUid: string,
  ids: string[],
): Promise<WbSessionCopyPreview> {
  return call("workbuddy_session_copy_preview", { sourceUid, targetUid, ids });
}

export function workbuddySessionCopy(
  sourceUid: string,
  targetUid: string,
  ids: string[],
): Promise<WbSessionCopyReport> {
  return call("workbuddy_session_copy", { sourceUid, targetUid, ids });
}

/**
 * **多目标**复制：一次把选中的会话复制给多个账号。
 *
 * 与 `workbuddySessionCopy` 的区别：那个一次只能一个目标，要复制给 3 个号就得点 3 遍
 * （每遍各备份一次整库）。这个逐目标执行、**每个目标独立成败**，结果按目标逐条返回。
 */
export function workbuddySessionCopyMulti(
  sourceUid: string,
  targetUids: string[],
  ids: string[],
  closeClient = false,
): Promise<WbSessionCopyMultiReport> {
  return call("workbuddy_session_copy_multi", {
    sourceUid,
    targetUids,
    ids,
    // true = 客户端在跑就由本工具退出它，复制完再开回来（需用户先确认）
    closeClient,
  });
}

export function workbuddySessionLinksPreview(
  sourceUid: string,
  targetUid: string,
): Promise<WbLinksPreview> {
  return call("workbuddy_session_links_preview", { sourceUid, targetUid });
}

/**
 * 一键互通：把本机所有会话补齐到所有 WorkBuddy 账号，并登记成关联组。
 *
 * 幂等：已同步过的账号不会被重复复制；副本被删掉的也不会被「复活」。
 * 客户端正在运行时后端**直接拒绝**（要写会话库），返回的错误文案可直接展示。
 */
export function workbuddySessionLinkAll(): Promise<WbSessionLinkAllReport> {
  return call("workbuddy_session_link_all", {});
}

/**
 * 只登记「同一段对话已有副本」的关联，**不复制任何文件**（0 字节）。
 *
 * 客户端在跑也能用（不碰会话库）：适合「只要关联关系、不想让磁盘翻倍」。
 */
export function workbuddySessionLinkExisting(): Promise<WbSessionLinkAllReport> {
  return call("workbuddy_session_link_existing", {});
}

/**
 * 一键互通的只读预览：与真跑**同一份计划函数**，所以两个数字必然一致。
 *
 * 只读，不写库；客户端是否在运行也一并带回来（那是唯一会被后端拒掉的情况）。
 */
/** 关联会话：按「同一段对话」聚合各账号副本（只读）。 */
export function workbuddySessionGroups(): Promise<WbSessionGroupsReport> {
  return call("workbuddy_session_groups");
}

/** 关联会话：单个组的成员明细（与列表同源）。 */
export function workbuddySessionGroupDetail(groupKey: string): Promise<WbSessionGroupsReport & WbSessionGroup> {
  return call("workbuddy_session_group_detail", { groupKey });
}

/**
 * 关联会话：**强制比对**一个组。
 *
 * 默认详情在「体积超限 / 成员过多」时不做逐行比对（只回「无法确认」），
 * 因为一份 227 MB 的正文读一次要几秒。这个接口是用户**手动确认**后才走的慢路径：
 * 真的读完整正文，因此可能要十几秒 —— 调用方必须显示「正在分析」。
 */
export function workbuddySessionGroupDetailForced(
  groupKey: string,
): Promise<WbSessionGroupsReport & WbSessionGroup> {
  return call("workbuddy_session_group_detail_forced", { groupKey });
}

/** 取消关联的结果（`workbuddy_session_unlink_members`）。 */
export interface WbSessionUnlinkReport {
  ok: boolean;
  title: string;
  /** 被移除的账号 uid。 */
  removed: string[];
  removedCount: number;
  /** 组里还剩几个账号（0 = 整组解散）。 */
  remaining: number;
  /** 组记录被整体删掉了（成员不足 2 个）。 */
  groupDeleted: boolean;
  note: string;
}

/**
 * 关联会话：**取消关联**（把指定账号从「同一段对话」里移除）。
 *
 * ⚠️ 只删关联记录，**不动任何会话数据** —— 会话仍然在各自账号名下，
 * 所以这个动作不需要关客户端、也不会备份会话库。
 *
 * `uids` 传全部成员 = 取消全部关联。
 */
export function workbuddySessionUnlinkMembers(
  groupKey: string,
  uids: string[],
): Promise<WbSessionUnlinkReport> {
  return call("workbuddy_session_unlink_members", { groupKey, uids });
}

/** 关联会话：还没纳入关联组的会话（供「新增关联会话」选择）。 */
export function workbuddySessionGroupCandidates(): Promise<WbGroupCandidatesReport> {
  return call("workbuddy_session_group_candidates");
}

/** 关联会话：以某个副本为准，覆盖组内其它账号的副本（要求客户端已关闭）。 */
export function workbuddySessionGroupUnify(
  groupKey: string,
  sourceSessionId: string,
  /** 客户端在跑时由后端主动退出它再写（用户在确认框里点过才传 true）。 */
  closeClient = false,
): Promise<WbGroupUnifyReport> {
  return call("workbuddy_session_group_unify", {
    groupKey,
    sourceSessionId,
    closeClient,
  });
}

/** 关联会话：给组里缺的账号补一份副本。 */
export function workbuddySessionGroupLinkAccount(
  groupKey: string,
  targetUid: string,
  closeClient = false,
): Promise<WbSessionLinkAllReport> {
  return call("workbuddy_session_group_link_account", {
    groupKey,
    targetUid,
    closeClient,
  });
}

/** 关联会话：把一个未关联的会话复制给目标账号（复制后自动进同一个组）。 */
export function workbuddySessionGroupLinkSession(
  sessionId: string,
  targetUid: string,
  closeClient = false,
): Promise<WbSessionLinkAllReport> {
  return call("workbuddy_session_group_link_session", {
    sessionId,
    targetUid,
    closeClient,
  });
}

export function workbuddySessionLinkAllPreview(): Promise<WbSessionLinkAllReport> {
  return call("workbuddy_session_link_all_preview", {});
}

export function workbuddySessionUnlink(groupId: string): Promise<{ ok: boolean; remaining: number }> {
  return call("workbuddy_session_unlink", { groupId });
}

export function workbuddySessionEdgeSyncDbs(): Promise<{
  items: Array<{ name: string; path: string; size: number }>;
  note: string;
}> {
  return call("workbuddy_session_edge_sync_dbs");
}

// ---------------------------------------------------------------------------
// T46 · S4 WorkBuddy 会话编辑器
// ---------------------------------------------------------------------------

/**
 * 会话编辑器（WorkBuddy）：读出元数据 + **回合索引**（只读、轻量）。
 *
 * ⚠️ 正文**不在这里**回：真机单个正文 19 MB、最大的 136 MB，整份过 IPC 会把界面冻死。
 * 每个回合的完整行走 `workbuddySessionEditLines`，只取当前看的那一个回合。
 */
export function workbuddySessionEditDoc(uid: string, cid: string): Promise<WbEditDoc> {
  return call("workbuddy_session_edit_doc", { uid, cid });
}

/** 会话编辑器（WorkBuddy）：按行区间 `[from, to)` 取完整行（后端上限一次 400 行）。 */
export function workbuddySessionEditLines(
  uid: string,
  cid: string,
  from: number,
  to: number,
): Promise<WbEditLinesResult> {
  return call("workbuddy_session_edit_lines", { uid, cid, from, to });
}

/**
 * 会话编辑器（WorkBuddy）：可写入的目标账号清单（只读）。
 *
 * 数据源与「WorkBuddy 会话记录」页一致（`sessions.user_id` 去重），显示名统一走
 * `workbuddy_accounts::label_for` —— 前端**别自己截 uid 尾号**。
 */
export function workbuddySessionEditTargets(): Promise<WbEditTargets> {
  return call("workbuddy_session_edit_targets");
}

/**
 * 会话编辑器（WorkBuddy）：分级校验（**不读文件、不开库**，毫秒级）。
 *
 * ⚠️ 规则只有后端这一份实现；前端只显示 `errors` / `warnings`。
 * `summary` 传 `edit_doc` 带回来的 `{lineCount, counts, lineKinds}`，后端靠它算
 * 「改完之后还剩几条用户提问」（空会话硬拦）。`lineKinds` 是**行号 → 种类**的数组，
 * 用于判断被删掉的行里有没有用户提问。
 *
 * 这只是快速反馈：写入前 `workbuddySessionEditSave` 还会跑一次全量校验。
 */
export function workbuddySessionEditValidate(
  ops: WbEditOp[],
  rowPatch: Record<string, unknown>,
  columns: WbEditColumn[],
  summary: Record<string, unknown>,
  sessionId: string,
): Promise<WbEditReport> {
  return call("workbuddy_session_edit_validate", {
    ops,
    rowPatch,
    columns,
    summary,
    sessionId,
  });
}

/**
 * 会话编辑器（WorkBuddy）：写回。
 *
 * ⚠️ 写盘 + 开库 + 可能结束/重启客户端，几十秒 ⇒ 界面要给足进度反馈。
 *
 * `mode`：`overwrite` 就地改这条会话；`insert` 新 UUID 造一条新会话（源会话一行不动）。
 * `targetUid`：只在 `insert` 时可用（同 Trae 侧的决定：覆写顺带换账号＝把会话悄悄搬走）。
 * `ops`：**只含改动过的那几行**，未改动的行逐字节原样保留。
 *
 * ⚠️ 后端把「写入前的全量校验」错误以 `ok=false` + `errors` **正常返回**（不是抛错），
 * 所以这里能拿到明细并展示。
 *
 * `closeClient`：用户点了「退出并保存」才传 `true` —— 后端会先退出 WorkBuddy、写完
 * **自动重新打开**。不传时若客户端正占着这个号，后端只回 `code: "clientRunning"` 不写盘。
 */
export function workbuddySessionEditSave(
  uid: string,
  cid: string,
  mode: "overwrite" | "insert",
  ops: WbEditOp[],
  rowPatch: Record<string, unknown>,
  targetUid?: string,
  closeClient?: boolean,
): Promise<WbEditSaveResult> {
  return call("workbuddy_session_edit_save", {
    uid,
    cid,
    mode,
    ops,
    rowPatch,
    targetUid,
    closeClient,
  });
}

// ---------------------------------------------------------------------------
// 首页总览 + WorkBuddy 积分（国内版）
// ---------------------------------------------------------------------------

/** 本机总览快照（只读、不联网、不触发解密）；算完会落盘到 `~/.twin-switch/cache/overview.json`。 */
export function appOverviewSnapshot(): Promise<Overview> {
  return call("app_overview_snapshot");
}

/** 只读上次落盘的总览缓存（毫秒级、不重算）；没有缓存时 `empty=true`。 */
export function appOverviewCached(): Promise<OverviewCache> {
  return call("app_overview_cached");
}

/** 把前端并行扫出的可回收空间写回总览缓存，下次首屏连这块也是热的。 */
export function appOverviewSaveReclaim(
  traeBytes: number,
  wbBytes: number,
): Promise<OverviewReclaimCache> {
  return call("app_overview_save_reclaim", { traeBytes, wbBytes });
}

/** 可查询积分的账号清单（只读）。 */
export function workbuddyCreditsAccounts(): Promise<WbCreditsAccounts> {
  return call("workbuddy_credits_accounts");
}

/** 只读积分缓存（不发请求）。 */
export function workbuddyCreditsCached(): Promise<WbCreditsResult> {
  return call("workbuddy_credits_cached");
}

/** 查询全部账号积分；force=false 时命中 5 分钟缓存。 */
export function workbuddyCreditsQuery(force?: boolean): Promise<WbCreditsResult> {
  return call("workbuddy_credits_query", { force });
}

/** 查询单个账号积分（不走缓存）。 */
export function workbuddyCreditsOne(accountId: string): Promise<WbCreditItem> {
  return call("workbuddy_credits_one", { accountId });
}

// ---------------------------------------------------------------------------
// 网络自修复（补偿机制；见 crates/wb-switch-core/src/modules/net_repair.rs）
// ---------------------------------------------------------------------------

/** 修复前诊断快照：环境代理检测结果。 */
export interface NetRepairStatus {
  /** 进程环境里是否有代理变量（HTTP(S)_PROXY / ALL_PROXY）。 */
  hasProxy: boolean;
  /** 命中的环境变量名。 */
  envKey: string | null;
  /** 环境变量的原始值（代理 URL）。 */
  proxyUrl: string | null;
  /** 解析出的 host:port。 */
  proxyAddr: string | null;
  /** TCP 探测：代理端口是否有人应答。null = 无法探测（解析失败）。 */
  alive: boolean | null;
  /** 探测失败原因。 */
  probeError: string | null;
}

/** 「尝试修复」执行结果。 */
export interface NetRepairResult {
  ok: boolean;
  /** proxy=经代理恢复；direct=已降级直连；fail=无路可走。 */
  mode: "proxy" | "direct" | "fail";
  message: string;
  /** 每一步执行过程（错误窗口里展示）。 */
  steps: string[];
  /** 失败时的人工处理建议。 */
  suggestion: string | null;
}

/** 修复前诊断：环境代理 + 端口连通性。 */
export function netRepairStatus(): Promise<NetRepairStatus> {
  return call("net_repair_status");
}

/** 执行修复：重建网络客户端 → 复测上游 → 必要时降级直连。 */
export function netRepairAttempt(): Promise<NetRepairResult> {
  return call("net_repair_attempt");
}

// ---------------------------------------------------------------------------
// 自动更新
// ---------------------------------------------------------------------------

/**
 * 当前更新状态快照。
 *
 * 与 `update-state` 事件配对使用：挂载时先拉一次（事件只在订阅**之后**发生的事
 * 才会到达，检查可能在挂载前就完成了），之后一律靠事件推送。
 */
export function updateState(): Promise<UpdateSnapshot> {
  return call("update_state");
}

/** 检查更新；`force=true`（默认）绕过 Rust 侧 6 小时缓存。 */
export function updateCheck(force = true): Promise<UpdateCheckResult> {
  return call("update_check", { force });
}

/** 开始下载更新包：立即返回，进度走 `update-state` 事件。 */
export function updateDownload(): Promise<void> {
  return call("update_download");
}

/** 安装已下载的更新包并重启应用（无包时会返回可读错误）。 */
export function updateRestart(): Promise<void> {
  return call("update_restart");
}


// ---------------------------------------------------------------------------
// 积分共享（本地额度网关 127.0.0.1:57892）
// ---------------------------------------------------------------------------

export async function gatewayStatus(): Promise<unknown> {
  return invoke("gateway_status");
}

export async function gatewayPool(): Promise<unknown> {
  return invoke("gateway_pool");
}

/** 开放 / 关闭账号池里的某个账号（关闭后不参与选号 / 换号 / 预览 / 额度汇总）。 */
export async function gatewayPoolSetOpen(
  key: string,
  open: boolean,
): Promise<{ ok: boolean; disabled: string[] }> {
  return call("gateway_pool_set_open", { key, open });
}

/** 积分共享的选号策略。 */
export type CreditPolicy = "strict" | "sticky" | "pinned" | "priority";

/**
 * 账号优先级顺序（用户在「账号池」里拖出来的）。
 *
 * 只有一条**全局**列表：通用模型按它整体排序；`trae:` 这类特定模型
 * 只在这条列表里筛出该产品的账号，相对顺序因此天然一致。
 */
export function gatewayPriorityGet(): Promise<{ order: string[] }> {
  return call("gateway_priority_get", {});
}

/** 保存优先级顺序（传**整份**列表，后端会与当前池子对账后落盘）。 */
export function gatewayPrioritySet(order: string[]): Promise<{ ok: boolean; order: string[] }> {
  return call("gateway_priority_set", { order });
}

export interface RoutingReport {
  path: string;
  exists: boolean;
  policy: CreditPolicy;
  pinned: string;
  parseError: string | null;
}

export async function gatewayRouting(): Promise<RoutingReport> {
  return invoke("gateway_routing");
}

/**
 * 写选号策略。只改传进来的字段（`undefined` 表示这次不动它）。
 *
 * `pinned` 是账号池里的 key（`产品:账号标识`），空串 = 没指定。
 */
export async function gatewayRoutingSet(
  policy?: CreditPolicy,
  pinned?: string,
): Promise<{ ok: boolean; policy: CreditPolicy; pinned: string; report: RoutingReport }> {
  return invoke("gateway_routing_set", { policy, pinned });
}

export async function gatewayPreview(model: string): Promise<unknown> {
  return invoke("gateway_preview", { model });
}

export async function gatewayKeysList(): Promise<unknown> {
  return invoke("gateway_keys_list");
}

/// 新建 Key：**明文只返回这一次**。
export async function gatewayKeyCreate(
  name: string,
  scopes: string[] = [],
): Promise<{ plaintext: string; key: unknown }> {
  return invoke("gateway_key_create", { name, scopes });
}

export async function gatewayKeyRevoke(id: string): Promise<unknown> {
  return invoke("gateway_key_revoke", { id });
}

export async function gatewayKeyRestore(id: string): Promise<unknown> {
  return invoke("gateway_key_restore", { id });
}

export async function gatewayKeyDelete(id: string): Promise<void> {
  return invoke("gateway_key_delete", { id });
}

/// 设置 Key 额度（单位 token）。传 null 表示该项不限。
export async function gatewayKeySetQuota(
  id: string,
  maxTotalTokens: number | null,
  maxDailyTokens: number | null,
): Promise<unknown> {
  return invoke("gateway_key_set_quota", { id, maxTotalTokens, maxDailyTokens });
}

/// 清零这把 Key 的累计/当日用量（不动额度；因额度被自动吊销的会一并放行）。
export async function gatewayKeyResetUsage(id: string): Promise<unknown> {
  return invoke("gateway_key_reset_usage", { id });
}

/** 导入/恢复已有 Key（由本客户端生成）：库里已有则恢复，没有则按明文重建。 */
export async function gatewayKeyImport(
  plaintext: string,
  name?: string,
  scopes?: string[],
): Promise<{ result: "created" | "restored" | "exists"; key: unknown; message: string }> {
  return invoke("gateway_key_import", {
    plaintext,
    name: name ?? null,
    scopes: scopes ?? null,
  });
}

/// 当前生效的 token 单价与峰谷档（把额度换算成金额用）。
export async function gatewayPricing(): Promise<{
  currency: string;
  inputPerMtok: number;
  outputPerMtok: number;
}> {
  return invoke("gateway_pricing");
}

export async function gatewayModelsGet(): Promise<unknown> {
  return invoke("gateway_models_get");
}

/**
 * 模型清单概览。三段的分工**不能搞混**（搞混就会「模型莫名消失」）：
 *
 * - `defaults`：**只有** GitHub 同步会整段覆盖（权威清单）
 * - `local`：本机识别到的，只做并集、**永不整段覆盖**（GitHub 没有的模型放这里）
 * - `user`：手动添加的，任何自动更新都不碰
 */
export function gatewayModelsCatalog(): Promise<{
  ok: boolean;
  version: number;
  source: string;
  updatedAt: string;
  remoteUrl: string;
  /** 备用镜像源（主源不通时自动退到这里，第一个是主源本身）。 */
  remoteMirrors?: string[];
  path: string;
  defaults: Record<string, string[]>;
  local: Record<string, string[]>;
  user: Record<string, string[]>;
  effective: Record<string, string[]>;
  defaultCount: number;
  /** 「仅本机」的模型数（GitHub 清单里没有的）。 */
  localCount?: number;
  userCount: number;
}> {
  return invoke("gateway_models_catalog");
}

/** 手动添加一个模型（写进 `user` 段）。 */
export function gatewayModelsAddUser(
  scope: string,
  model: string,
): Promise<Awaited<ReturnType<typeof gatewayModelsCatalog>>> {
  return invoke("gateway_models_add_user", { scope, model });
}

/** 删除手动添加的模型（默认段由 GitHub 同步管，这里删不了）。 */
export function gatewayModelsRemoveUser(
  scope: string,
  model: string,
): Promise<Awaited<ReturnType<typeof gatewayModelsCatalog>>> {
  return invoke("gateway_models_remove_user", { scope, model });
}

/**
 * 删除一个「仅本机」的模型（`local` 段）。
 *
 * 本机识别只增不减（某个产品今天没登录，它的模型不该因此消失），
 * 所以清理只能靠用户手动点。下次识别若又扫到，会再加回来 —— 那是正确行为。
 */
export function gatewayModelsRemoveLocal(
  scope: string,
  model: string,
): Promise<Awaited<ReturnType<typeof gatewayModelsCatalog>>> {
  return invoke("gateway_models_remove_local", { scope, model });
}

/**
 * 从 GitHub 拉模型清单，覆盖 `defaults`（`user` 段原样保留）。
 *
 * 失败时不写任何东西 —— 本地清单继续可用，界面把原因照实说出来。
 */
export function gatewayModelsSyncRemote(): Promise<{
  ok: boolean;
  source?: string;
  url?: string;
  scopes?: number;
  models?: number;
  updatedAt?: string;
  userKept?: number;
  /** 主源不通、退到镜像源时为 true（界面要说明，别让用户以为主源也通了）。 */
  mirrored?: boolean;
}> {
  return invoke("gateway_models_sync_remote");
}

export async function gatewayModelsSet(value: unknown): Promise<void> {
  return invoke("gateway_models_set", { value });
}

/**
 * 模型显示名表：`{ 作用域: { 上游代号: 界面显示名 } }`。
 *
 * Qoder 上游只认 `dfmodel` 这类代号，而它自己客户端里显示的是 `DeepSeek-Flash` ——
 * 不把显示名带出来，用户对着两个列表根本对不上号。
 */
export async function gatewayModelLabels(): Promise<Record<string, Record<string, string>>> {
  return invoke("gateway_model_labels");
}

export async function gatewayUpstreamsGet(): Promise<unknown> {
  return invoke("gateway_upstreams_get");
}

export async function gatewayUpstreamsSet(value: unknown): Promise<void> {
  return invoke("gateway_upstreams_set", { value });
}


/// 自动识别本机客户端里的模型（附带每家来源说明）。
///
/// `public` = 对外公开名：Qoder 给客户端里显示的名字（`GLM-5.3`），其余家等于 `model`。
/// 界面分组、复制、`/v1/models` 都只认它，代号不外露。
export async function gatewayModelsDiscover(): Promise<{
  models: {
    scope: string;
    product: string;
    model: string;
    display: string;
    public: string;
    source: string;
  }[];
  reports: { product: string; scope: string; found: number; note: string }[];
}> {
  return invoke("gateway_models_discover");
}

/// 已勾选的模型。
export async function gatewayModelsSelected(): Promise<Record<string, string[]>> {
  return invoke("gateway_models_selected");
}

/// 保存勾选结果。
export async function gatewayModelsSave(map: Record<string, string[]>): Promise<void> {
  return invoke("gateway_models_save", { map });
}


// ---------------------------------------------------------------------------
// Qoder 账号（国内 / 国际两套账号库）
// ---------------------------------------------------------------------------

export async function qoderRegions(): Promise<unknown> {
  return invoke("qoder_regions");
}

export async function qoderAccountsList(region?: string): Promise<unknown> {
  return invoke("qoder_accounts_list", { region: region ?? null });
}

export async function qoderAccountAdd(
  region: string,
  uid: string,
  name: string,
  token: string,
  email?: string | null,
): Promise<unknown> {
  return invoke("qoder_account_add", { region, uid, name, token, email: email ?? null });
}

export async function qoderAccountRemove(region: string, id: string): Promise<unknown> {
  return invoke("qoder_account_remove", { region, id });
}

export async function qoderAccountRestore(region: string, id: string): Promise<unknown> {
  return invoke("qoder_account_restore", { region, id });
}

export async function qoderAccountSetToken(
  region: string,
  id: string,
  token: string,
): Promise<unknown> {
  return invoke("qoder_account_set_token", { region, id, token });
}

export async function qoderAccountRefresh(region: string, id: string): Promise<unknown> {
  return invoke("qoder_account_refresh", { region, id });
}

/// 批量刷新一个区域的额度（串行查，单个失败不影响其它账号）。
export async function qoderAccountsRefreshAll(region: string): Promise<unknown> {
  return invoke("qoder_accounts_refresh_all", { region });
}

/**
 * 近 N 天 / 自定义日期范围的每日积分收支（本机快照算出来的，不是官方用量）。
 *
 * 三个平台一起算（Trae / WorkBuddy / Qoder），口径：额度减少记「支出」，
 * 增加（充值 / 签到 / 周期重置）记「收入」，净变化 = 收入 - 支出。
 * `from`/`to`（YYYY-MM-DD，含端点）两个都给才走自定义范围，否则按 `days` 近 N 天。
 * `platform`：all / trae / workbuddy / qoder，all 与缺省都算全部。
 */
export type CreditPlatform = "all" | "trae" | "workbuddy" | "qoder";

export function qoderCreditHistory(
  days = 7,
  from?: string | null,
  to?: string | null,
  platform: CreditPlatform = "all",
): Promise<{
  ok: boolean;
  rangeMode: "days" | "custom";
  windowDays: number;
  from?: string | null;
  to?: string | null;
  platform?: string | null;
  days: {
    date: string;
    day: string;
    income: number;
    expense: number;
    net: number;
    /** 当日各平台拆分：仅非零平台出现。 */
    parts?: Record<string, { income: number; expense: number }>;
  }[];
  accounts: { platform: string; uid: string; name: string; region: string; used: number }[];
  platformTotals?: Record<string, { income: number; expense: number }>;
  totalUsed: number;
  totalIncome: number;
  totalNet: number;
  resetEvents: number;
  points: number;
  /** 各平台在窗口内的原始采样点数（不是差额条数）。用来区分「没采到」和「点不够」。 */
  pointsByPlatform?: Record<string, number>;
  sampledAt: number;
  enoughData: boolean;
  file: string;
}> {
  return invoke("qoder_credit_history", {
    days,
    from: from ?? null,
    to: to ?? null,
    platform,
  });
}


// Qoder 浏览器登录（设备授权 + PKCE）
export async function qoderLoginStart(region: string): Promise<{
  loginId: string;
  verificationUri: string;
  expiresInSecs: number;
}> {
  return invoke("qoder_login_start", { region });
}

export async function qoderLoginPoll(
  region: string,
  loginId: string,
): Promise<{ done: boolean; result?: unknown; error?: string }> {
  return invoke("qoder_login_poll", { region, loginId });
}

export async function qoderLoginCancel(loginId: string): Promise<boolean> {
  return invoke("qoder_login_cancel", { loginId });
}


// Qoder 账号包导出 / 导入 / 签到
export async function qoderAccountsExport(region: string): Promise<{
  count: number;
  filename: string;
  path: string;
  json: string;
}> {
  return invoke("qoder_accounts_export", { region });
}

export async function qoderImportPreview(
  region: string,
  jsonText: string,
): Promise<{
  region: string;
  total: number;
  items: { index: number; uid: string; name: string; hasToken: boolean }[];
  rejected: { index: number; uid: string; reason: string }[];
}> {
  return invoke("qoder_import_preview", { region, json: jsonText });
}

export async function qoderImportApply(
  region: string,
  jsonText: string,
  indexes?: number[] | null,
): Promise<{ imported: number; updated: number; skipped: number; rejected: unknown[] }> {
  return invoke("qoder_import_apply", { region, json: jsonText, indexes: indexes ?? null });
}

export async function qoderCheckinAll(region: string): Promise<{
  claimed: number;
  already: number;
  blocked: number;
  blockedReason?: string;
  failed: number;
  messages: string[];
  failures: string[];
}> {
  return invoke("qoder_checkin_all", { region });
}


// Qoder token 刷新 / 改名 / 设为默认
export async function qoderTokenRefresh(region: string, id: string): Promise<unknown> {
  return invoke("qoder_token_refresh", { region, id });
}

/**
 * Qoder 账号 token 弹窗的数据：与 Trae / WorkBuddy **同一个形状**（`AccountTokenInfo`）。
 * 三个产品的令牌弹窗是同一个组件，按 `provider` 分流取值。
 */
export function qoderAccountToken(region: string, id: string): Promise<AccountTokenInfo> {
  return invoke("qoder_account_token", { region, id });
}

/**
 * Qoder 账号 token 续期，返回与 Trae / WorkBuddy 同一形状的刷新结果
 * （共用弹窗只认 `{ refreshed, remainingDays, message, tokenExp… }`）。
 */
export function qoderAccountTokenRefresh(region: string, id: string): Promise<TraeAccountTokenRefresh> {
  return invoke("qoder_account_token_refresh", { region, id });
}

export async function qoderAccountRename(
  region: string,
  id: string,
  name: string,
): Promise<unknown> {
  return invoke("qoder_account_rename", { region, id, name });
}

export async function qoderAccountSwitch(
  region: string,
  id: string,
): Promise<{ ok: boolean; defaultUid?: string; note: string; launched?: string | null }> {
  return invoke("qoder_account_switch", { region, id });
}


/// 从本机 Qoder 客户端导入登录态 —— 自动识别国内版 / 国际版，各写各的库。
export async function qoderImportLocal(): Promise<
  Record<
    "cn" | "global",
    {
      imported: number;
      updated: number;
      accounts: { uid: string; name: string; source: string }[];
      failed: { uid: string; error: string }[];
      reason?: string;
    }
  >
> {
  return invoke("qoder_import_local");
}


// Qoder 会话记录（只读本地 SQLite）
export async function qoderSessionsList(
  region: string,
  includeArchived = false,
): Promise<
  {
    id: string;
    title: string;
    cwd: string;
    model: string;
    createdAt: number;
    updatedAt: number;
    archived: boolean;
    messageCount: number;
    bytes: number;
    source: string;
    importedFrom: string | null;
  }[]
> {
  return invoke("qoder_sessions_list", { region, includeArchived });
}

/**
 * Qoder 会话正文搜索（提问 + 回答）。
 *
 * 正文在 `chat_session_messages.payload_json.parts[type=text]`，库很小（本机 32 条消息），
 * 实测毫秒级，可以跟防抖联动。
 */
export async function qoderSessionSearch(
  region: string,
  query: string,
  limit?: number,
): Promise<SessionTextSearchResult> {
  return call("qoder_session_search", { region, query, limit: limit ?? null });
}

export async function qoderSessionDetail(
  region: string,
  sessionId: string,
): Promise<{
  id: string;
  region: string;
  meta: { title: string; cwd: string; model: string; createdAt: number; updatedAt: number } | null;
  messages: {
    messageId: string;
    role: string;
    text: string;
    thinking: string | null;
    toolCount: number;
    createdAt: number;
    status: string;
  }[];
}> {
  return invoke("qoder_session_detail", { region, sessionId });
}

export async function qoderSessionsCounts(): Promise<Record<"cn" | "global", number>> {
  return invoke("qoder_sessions_counts");
}


// Qoder 会话写操作（客户端在跑时会拒绝；写前自动备份库）
export async function qoderSessionRename(
  region: string,
  sessionId: string,
  title: string,
): Promise<{ ok: boolean; backup: string; title: string }> {
  return invoke("qoder_session_rename", { region, sessionId, title });
}

export async function qoderSessionDelete(
  region: string,
  sessionId: string,
): Promise<{ ok: boolean; backup: string; soft: boolean }> {
  return invoke("qoder_session_delete", { region, sessionId });
}

/**
 * 批量真删会话。**单条也走这里** —— 只有一条写入路径，行为与批量完全一致
 * （后端一次关客户端、一次备份、一个事务、一次重启）。
 */
export async function qoderSessionDeleteMany(
  region: string,
  sessionIds: string[],
): Promise<{
  ok: boolean;
  backup: string;
  deletedSessions: number;
  deletedMessages: number;
  /** 选中的会话里，库里已经不存在的（列表过期或被客户端删了）。 */
  missing?: string[];
  requested?: number;
  hard?: boolean;
  verified?: boolean;
  clientRelaunch?: {
    ok: boolean;
    action?: "launched" | "already-running" | "skipped";
    exe?: string;
    error?: string;
    wasRunning?: boolean;
  };
}> {
  return invoke("qoder_session_delete_many", { region, sessionIds });
}

export async function qoderSessionDuplicate(
  region: string,
  sessionId: string,
): Promise<{ ok: boolean; id: string }> {
  return invoke("qoder_session_duplicate", { region, sessionId });
}


/**
 * Qoder 机器身份（`cosy-machine*` 头）状态。
 *
 * 服务端按这组头决定下发不下发「每天领积分」：缺了就只有社区活动（VIEW_DETAILS）。
 * 三个关键值客户端运行时才生成、不落盘，但**本机装了 Qoder 就能让客户端自带组件现取**
 * （`resources\umid\runtime-info`），所以新设备装好客户端即可签到，不必从别的机器搬。
 */
export interface QoderMachineStatus {
  path: string;
  machineCode: boolean;
  machineToken: boolean;
  machineType: boolean;
  machineId: boolean;
  autoMachineId: { cn: string | null; global: string | null };
  hostname: string;
  machineOs: string;
  /** 这份身份从哪来：config（抓包/导入）/ umid（本机客户端现取）。 */
  source?: { cn: "config" | "umid" | null; global: "config" | "umid" | null };
  /** 客户端版本（`cosy-version` 实际会发的值）。 */
  clientVersion?: string | null;
  /** 现取通道诊断：组件路径、是否跑通、失败原因。 */
  probe?: Record<string, unknown>;
  /** 有没有可用的完整身份（config 或 umid 任一路径）。 */
  ready: boolean;
}

export function qoderMachineStatus(): Promise<QoderMachineStatus> {
  return invoke("qoder_machine_status");
}

/**
 * 导出本机机器身份（一整份，交给另一台电脑导入）。
 *
 * ⚠️ 返回值含 `machineToken`（服务端签发的设备凭据），界面要提示别外传。
 */
export function qoderMachineExport(): Promise<Record<string, unknown> & { format?: string }> {
  return invoke("qoder_machine_export");
}

/** 导入机器身份（覆盖本机配置）。`raw` 是导出的那份 JSON 文本。 */
export function qoderMachineImport(raw: string): Promise<{
  ok: boolean;
  path: string;
  status: QoderMachineStatus;
}> {
  return invoke("qoder_machine_import", { raw });
}

/// 存该账号的 Cosy 设备身份（抓包里 cosy-machinetoken / cosy-machinetype）。
export async function qoderAccountSetCosy(
  region: string,
  id: string,
  machineToken: string,
  machineType: string,
): Promise<unknown> {
  return invoke("qoder_account_set_cosy", { region, id, machineToken, machineType });
}


/**
 * 积分共享总开关（关闭会真的停掉网关）。
 *
 * 命令层会**等到端口真的起来 / 真的停掉**才返回，所以这里带 `status`：
 * 调用方直接用它更新界面，不必再 poll 一次（两段式刷新最容易前后矛盾）。
 */
export async function gatewaySetEnabled(
  enabled: boolean,
): Promise<{ enabled: boolean; status: unknown }> {
  return invoke("gateway_set_enabled", { enabled });
}


/** 实时监控：KPI。速率都按窗口秒数折算（`tok/s`、`req/min`）。 */
export interface GatewayLiveKpi {
  windowSecs: number;
  requests: number;
  rpm: number;
  inTokPerSec: number;
  outTokPerSec: number;
  failed: number;
  /**
   * 被中断的请求（客户端点了停止 / 连接断开）。
   *
   * 刻意**不并入 `requests` / `failed`**：中断既不算成功也不算失败，更没有 token。
   * 面板用它来解释「为什么窗口里全是 0」—— 不是你点的时候统计坏了，是请求被停了。
   */
  aborted: number;
  queued: number;
  active: number;
  /** 首字**均值**（桶里只存了和与个数，不是中位数）。 */
  ttftAvgMs: number;
  ttftSamples: number;
}

export interface GatewayLivePoint {
  t: number;
  inTok: number;
  outTok: number;
  requests: number;
  failed: number;
}

export interface GatewayLiveActive {
  model: string;
  scope: string;
  key: string;
  elapsedMs: number;
  ttftMs: number | null;
  /** `waiting` = 还没吐首字；`streaming` = 已经在输出。 */
  phase: "waiting" | "streaming";
  /** 已收上游原始字节（含 SSE/JSON 开销，**不是 token**）。 */
  gotBytes: number;
}

export interface GatewayLiveKeyRow {
  key: string;
  keyId: string;
  promptTokens: number;
  completionTokens: number;
  requests: number;
  active: number;
}

export interface GatewayLiveAlert {
  level: "info" | "warn" | "error";
  kind: string;
  text: string;
  hint: string;
}

export interface GatewayLiveSnapshot {
  kpi: GatewayLiveKpi;
  series: GatewayLivePoint[];
  active: GatewayLiveActive[];
  keys: GatewayLiveKeyRow[];
  alerts: GatewayLiveAlert[];
  sampledAt: number;
}

/**
 * 实时监控快照（内存态，不读磁盘）。
 *
 * `windowSecs` 支持 60 / 300 / 3600。前端每秒拉一次；页面不可见时不要拉。
 */
export async function gatewayLiveStats(windowSecs = 60): Promise<GatewayLiveSnapshot> {
  return invoke("gateway_live_stats", { windowSecs });
}

/**
 * 局域网共享开关。开了才绑 `0.0.0.0`（同网段其它设备能连），默认只绑回环。
 *
 * ⚠️ 改绑定地址会**重启网关**，正在生成的对话会断（返回值里带最新 `status`）。
 */
export async function gatewaySetLan(
  lan: boolean,
): Promise<{ lan: boolean; enabled: boolean; status: unknown }> {
  return invoke("gateway_set_lan", { lan });
}


/** 改 Qoder 会话里一条消息的正文。 */
export async function qoderSessionUpdateMessage(
  region: string,
  sessionId: string,
  messageId: string,
  text: string,
): Promise<unknown> {
  return invoke("qoder_session_update_message", { region, sessionId, messageId, text });
}

/** 删除 Qoder 会话里的一条消息。 */
export async function qoderSessionDeleteMessage(
  region: string,
  sessionId: string,
  messageId: string,
): Promise<unknown> {
  return invoke("qoder_session_delete_message", { region, sessionId, messageId });
}


/** 首页 Qoder 概况。 */
export async function qoderHomeSummary(): Promise<{
  accounts: number;
  credits: number | null;
  /** 有额度账号里最近一次积分更新时间（ms）；没有任何已知额度时为 null。 */
  creditsUpdatedAt: number | null;
  regions: { region: string; label: string; accounts: number; usable: number; credits: number | null; hasClient: boolean }[];
  sessions: Record<string, number>;
  running: boolean;
  processCount: number;
}> {
  return invoke("qoder_home_summary");
}


/** Qoder 本机数据：扫可清理项。 */
export async function qoderCleanupScan(): Promise<{
  sides: {
    region: string;
    label: string;
    dataRoot: string | null;
    bytes: number;
    items: {
      key: string;
      label: string;
      path: string;
      bytes: number;
      defaultOn: boolean;
      note: string;
      /** 「清空回收站」项：勾选后是硬删，不可恢复。 */
      isTrash?: boolean;
    }[];
  }[];
}> {
  return invoke("qoder_cleanup_scan");
}

/** Qoder 本机数据清理（只删勾选项）。 */
export async function qoderCleanupRun(region: string, keys: string[]): Promise<unknown> {
  return invoke("qoder_cleanup_run", { region, keys });
}


/** 清空 Qoder 清理页的回收站（硬删，不可恢复）。 */
export async function qoderCleanupEmptyTrash(): Promise<{ ok: boolean; freed: number }> {
  return invoke("qoder_cleanup_empty_trash");
}


/** 手动添加 WorkBuddy 账号：直接粘 access_token（可选 refresh_token），不走授权流程。 */
export async function workbuddyAccountAddToken(args: {
  accessToken: string;
  refreshToken?: string;
  domain?: string;
  name?: string;
}): Promise<{
  ok: boolean;
  accountId: string | null;
  uid: string | null;
  nickname: string | null;
  domain: string | null;
  expiresAt: number | null;
  refreshExpiresAt: number | null;
}> {
  return call("workbuddy_account_add_token", args);
}


/** 使用说明页的真机自检（每步都是现场真实结果）。 */
export async function gatewayGuideSelftest(args: {
  key?: string;
  model?: string;
}): Promise<{
  ok: boolean;
  error?: string;
  steps: { id: string; label: string; ok: boolean; detail: string; model?: string; sample?: string[] }[];
  models: { count: number; sample: string[] };
  chat: { ok: boolean; ms?: number; status?: number; content?: string; error?: string } | null;
  checkedAt: number;
}> {
  return invoke("gateway_guide_selftest", args);
}

// ---------------------------------------------------------------------------
// 青龙面板（token / 环境变量提交）
// ---------------------------------------------------------------------------

export interface QinglongConfigView {
  enabled: boolean;
  url: string;
  clientId: string;
  hasSecret: boolean;
  secretMasked: string;
  envTrae: string;
  envWb: string;
  envQoder: string;
}

export interface QinglongStatus {
  enabled: boolean;
  connected?: boolean;
  base?: string;
  envs?: number;
  envTrae?: string;
  envWb?: string;
  envQoder?: string;
  error?: string;
}

/** 提交结果：覆盖（updated）或新增（created）。 */
export interface QinglongSubmitResult {
  action: "updated" | "created";
  envName: string;
  ids?: unknown[];
  matched?: number;
  remark?: string;
  id?: number;
}

/** 通用变量提交遇到同名时：列出既有条目让用户选「覆盖哪条 / 追加」。 */
export interface QinglongEnvChoice {
  needChoice: true;
  envName: string;
  existing: { id: number; remarks: string; valuePreview: { len: number } }[];
}

export async function qinglongConfigGet(): Promise<QinglongConfigView> {
  return invoke("qinglong_config_get");
}

/** 保存配置；`clientSecret` 传 null/空 = 保留原值。 */
export async function qinglongConfigSet(args: {
  enabled?: boolean;
  url?: string;
  clientId?: string;
  clientSecret?: string | null;
  envTrae?: string;
  envWb?: string;
  envQoder?: string;
}): Promise<{ saved: boolean }> {
  return invoke("qinglong_config_set", {
    enabled: args.enabled ?? null,
    url: args.url ?? null,
    clientId: args.clientId ?? null,
    clientSecret: args.clientSecret ?? null,
    envTrae: args.envTrae ?? null,
    envWb: args.envWb ?? null,
    envQoder: args.envQoder ?? null,
  });
}

export async function qinglongStatus(): Promise<QinglongStatus> {
  return invoke("qinglong_status");
}

export async function qinglongSubmitToken(
  provider: string,
  token: string,
  remark: string,
): Promise<QinglongSubmitResult> {
  return invoke("qinglong_submit_token", { provider, token, remark: remark || null });
}

export async function qinglongSubmitEnv(args: {
  name: string;
  value: string;
  remarks?: string;
  mode?: "update" | "append";
  envId?: number;
}): Promise<QinglongSubmitResult | QinglongEnvChoice> {
  return invoke("qinglong_submit_env", {
    name: args.name,
    value: args.value,
    remarks: args.remarks ?? null,
    mode: args.mode ?? null,
    envId: args.envId ?? null,
  });
}

// ---------------------------------------------------------------------------
// 全量备份 / 恢复（issue #33）
// ---------------------------------------------------------------------------

/** 导出全量备份（三产品账号 + 设置 + 模型清单）。⚠️ 文件含明文凭据。 */
export function backupExportAll(): Promise<{
  path: string;
  filename: string;
  counts: { trae: number; workbuddy: number; qoder: number; total: number };
  hasSettings: boolean;
  hasModels: boolean;
  note: string;
}> {
  return call("backup_export_all", {});
}

/** 从全量备份 JSON 文本导入（账号合并、设置覆盖、模型清单不覆盖）。 */
export function backupImportAll(payload: string): Promise<{
  ok: boolean;
  trae: { created: number; updated: number; failed: unknown[] };
  workbuddy: { created?: number; updated?: number; skipped?: number; count?: number };
  qoder: { created: number; skipped: number; failed: unknown[] };
  settingsRestored: boolean;
  modelsRestored: boolean;
  modelsNote: string;
}> {
  return call("backup_import_all", { payload });
}
