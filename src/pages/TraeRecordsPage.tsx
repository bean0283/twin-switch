import { Fragment, useCallback, useEffect, useMemo, useRef, useState } from "react";
import { useNavigate, useSearchParams } from "react-router-dom";
import { toast } from "sonner";
import {
  AlertTriangle,
  Archive,
  PackageOpen,
  ArrowLeft,
  ArrowRight,
  ChevronDown,
  ChevronRight,
  Copy,
  Database,
  Eye,
  FileDown,
  FolderCog,
  FolderOpen,
  HardDrive,
  KeyRound,
  Layers,
  LayoutList,
  Link2,
  Link2Off,
  Loader2,
  Pencil,
  Pin,
  Plus,
  RefreshCw,
  ScanSearch,
  Search,
  ScrollText,
  Trash2,
  Wrench,
  X,
} from "lucide-react";
import { listen } from "@tauri-apps/api/event";

import { TraeClientSwitcher, type TraeClientOption } from "@/components/trae-client-switcher";
import { TraeSessionEditor } from "@/components/trae-session-editor";
import { SessionLinkGroups } from "@/components/session-link-groups";
import { ConfirmDialog, type ConfirmSpec } from "@/components/confirm-dialog";
import {
  SessionPackImportDialog,
  type PackTarget,
} from "@/components/session-pack-import-dialog";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from "@/components/ui/card";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Collapsible, CollapsibleContent, CollapsibleTrigger } from "@/components/ui/collapsible";
import { ResizableDialogContent } from "@/components/ui/resizable-dialog-content";
import { Input } from "@/components/ui/input";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import * as api from "@/lib/api";
import { revealExported } from "@/lib/reveal";
import { resolveSelectableKey } from "@/lib/trae-client-list";
import { readStored, STORAGE_PREFIX, writeStored } from "@/lib/storage-keys";
import { cn } from "@/lib/utils";
import type {
  TraeBatchDeleteReport,
  TraeCloudDeleteInfo,
  TraeDecryptedStatus,
  TraeDeleteInfo,
  TraeImportReport,
  TraeInstalledClient,
  TraeLinkAllPreview,
  TraeLinkAllReport,
  TraeGroupCandidate,
  TraeGroupCandidatesReport,
  TraeLinkGroup,
  TraeLinkGroupRow,
  TraeLinkMemberRow,
  TraeLinkOverview,
  TraeLinksPreview,
  TraeSessionDetail,
  TraeSessionInfo,
  TraeMsgHitSession,
} from "@/lib/trae-types";

/** 关联组状态 → 文案与配色（与 WorkBuddy 侧保持一致，改一处即两端同步）。 */
const VERDICT: Record<string, { label: string; tone: string }> = {
  linked: { label: "两端都在", tone: "bg-emerald-500/10 text-emerald-600 border-emerald-500/30" },
  targetMissing: { label: "目标缺副本", tone: "bg-amber-500/10 text-amber-600 border-amber-500/30" },
  sourceMissing: { label: "源已失效", tone: "bg-muted text-muted-foreground" },
  gone: { label: "两端都不在", tone: "bg-muted text-muted-foreground" },
};

/**
 * 分叉状态展示：复制之后两端各自继续使用，内容会分叉。
 * `none` / `unknown` 不给徽章（前者无信息量，后者是读不到、不该暗示「可同步」）。
 */
const DIVERGENCE: Record<string, { label: string; tone: string; hint: string }> = {
  sourceAhead: {
    label: "源更新",
    tone: "bg-sky-500/10 text-sky-600 border-sky-500/30",
    hint: "源账号那份更新，可同步给目标账号",
  },
  targetAhead: {
    label: "目标更新",
    tone: "bg-violet-500/10 text-violet-600 border-violet-500/30",
    hint: "目标账号那份更新，可同步回源账号",
  },
};

/** 「副本已分叉」提醒的「不再提示」记忆键（值 `"1"` = 静音）。 */
const SK_DIVERGENCE_MUTED = `${STORAGE_PREFIX}.trae-divergence-muted`;

/** 长 id 的缩写（仅用于展示会话 id；账号名一律走 owner_label）。 */
function shortId(id: string): string {
  return id.length > 10 ? `${id.slice(0, 8)}…` : id;
}

export default function TraeRecordsPage() {
  // ⚠️ **必须放在所有 `useState` 之前**：命令面板跳转过来的 `?q=` / `?content=` / `?uid=`
  // 要在 state 的惰性初值里读。放到后面会变成 TDZ（`Cannot access 'sp' before initialization`，
  // 压缩后显示成 `Cannot access 'l' before initialization`）——2026-12-09 页面崩溃的根因。
  const [sp] = useSearchParams();

  const [clients, setClients] = useState<TraeInstalledClient[]>([]);
  /** 排在最前且**确有使用历史**的客户端（全 0 分时是 null）——只用来打「常用」徽标。 */
  const [usageTopPick, setUsageTopPick] = useState<string | null>(null);
  const [clientKey, setClientKey] = useState<string | null>(null);
  const [status, setStatus] = useState<TraeDecryptedStatus | null>(null);
  const [sessions, setSessions] = useState<TraeSessionInfo[] | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  /**
   * 上次成功读取的时间戳。
   *
   * 与 WorkBuddy 会话记录页同款：用户得能分辨「眼前这份是刚读的」还是「上次的」。
   * 两边不允许一个显示一个不显示 —— 那会让人以为 Trae 这边的数据更旧。
   */
  const [loadedAt, setLoadedAt] = useState(0);
  /** 会话包导入弹窗：打开时才去拉账号清单（不必每次进页面都多一次请求）。 */
  const [packOpen, setPackOpen] = useState(false);
  const [packTargets, setPackTargets] = useState<PackTarget[]>([]);
  /**
   * 账号库里的账号（有登录凭据的那些）。
   *
   * 复制/关联的账号下拉以它为准 —— 不能从会话反推，否则「还没有任何会话」的
   * 目标账号会凭空消失，而那正是要复制的对象。
   */
  const [vaultAccounts, setVaultAccounts] = useState<{ uid: string; name: string }[]>([]);
  const [busyLabel, setBusyLabel] = useState("");
  const [decryptProgress, setDecryptProgress] = useState<string[]>([]);
  // 快照无法与实时库对齐时的提示（例如没有已存密钥）
  const [decryptHint, setDecryptHint] = useState("");
  // 归属账号筛选（会话列表）
  const [ownerFilter, setOwnerFilter] = useState("");
  // 搜索 / 工作空间（与 WorkBuddy 会话页同一套交互）：
  // `wsFilter === ""` = 全部空间；`byWorkspace` = 按空间分组视图（默认开，和客户端列表一致）。
  // 命令面板搜会话会跳过来并带 `?q=`：把关键词填进搜索框，用户落地就看到筛选结果，
  // 不用再手动输入一遍（这是「搜到 → 打开」这段体验的最后一公里）。
  const [query, setQuery] = useState(() => sp.get("q") ?? "");
  const [wsFilter, setWsFilter] = useState("");
  const [byWorkspace, setByWorkspace] = useState(true);
  // 只看置顶（Trae 客户端里手动置顶的那几条；`chat_session.is_pinned`）
  const [pinnedOnly, setPinnedOnly] = useState(false);
  // 正文搜索：关键词 → 该会话的命中（用户提问 + 助手回答）。
  // 元数据本地筛，正文走后端查库；两者合并成「这条会话要不要显示」。
  const [contentHits, setContentHits] = useState<Map<string, TraeMsgHitSession>>(new Map());
  const [contentSearching, setContentSearching] = useState(false);
  const [contentInfo, setContentInfo] = useState<{ scanned: number; elapsedMs: number } | null>(null);
  // 导出目录（默认路径提示 + 打开按钮）
  const [exportDir, setExportDir] = useState("");
  const navigate = useNavigate();
  // 解密库的表清单默认收起（~180 张表的标签墙会占掉半屏）
  const [tablesOpen, setTablesOpen] = useState(false);
  const tableRows = useMemo(
    () => (status?.tables ?? []).reduce((sum, t) => sum + (t.count ?? 0), 0),
    [status],
  );

  // 删除 对话框
  // T46 会话编辑器：`editSeed` = 要点编辑的会话（列表行上点「编辑」时带过来）。
  const [editOpen, setEditOpen] = useState(false);
  const [editSeed, setEditSeed] = useState<string | null>(null);
  /**
   * 只读详情（行上「查看」）。
   *
   * 与 WorkBuddy 会话页**同一个交互**：点眼睛 → 弹窗按回合列出「提问 / 回答 / 工具调用次数」，
   * 不进编辑态、不碰库。以前这里放的是「导入到其他账号的本地库」，
   * 那个动作和上面的「复制关联」重复（都是把一条会话复制到另一个账号的库），
   * 2026-11-04 用户要求撤掉，换成查看。
   */
  const [detail, setDetail] = useState<TraeSessionDetail | null>(null);
  /** 正在读详情的那一条（行级 loading，不牵连同页其它行 —— 与 WorkBuddy 一致）。 */
  const [detailBusy, setDetailBusy] = useState<string | null>(null);
  /**
   * 待删除的会话。
   *
   * 1 条 = 单条删除，先走 `trae_delete_info` 逐表预检；
   * 多条 = 批量删除，整批只做**一趟**（一次解密、一次增量回写、**一份**整库备份），
   * 所以不做逐条预检，改为在弹窗里汇总说明。
   */
  const [deleteTargets, setDeleteTargets] = useState<TraeSessionInfo[]>([]);
  const [deleteInfo, setDeleteInfo] = useState<TraeDeleteInfo | null>(null);
  const [deleteProgress, setDeleteProgress] = useState<string[]>([]);
  const [batchReport, setBatchReport] = useState<TraeBatchDeleteReport | null>(null);

  /**
   * 会话列表的勾选（批量删除用）。
   *
   * 不叫 `selected`：本页已有的 `selected` 是「当前选中的客户端」，同名会撞。
   */
  const [recordSel, setRecordSel] = useState<Set<string>>(new Set());
  /** 「未选中就导出全部」的二次确认（误触一次就是几十 MB 明文包）。 */
  const [confirmExportAll, setConfirmExportAll] = useState<ConfirmSpec | null>(null);
  /** 迁移模式：复制成功后删掉源会话（「搬走」而不是「留一份」）。默认关。 */
  const [moveSrc, setMoveSrc] = useState(false);
  const [confirmMove, setConfirmMove] = useState<ConfirmSpec | null>(null);

  // 跨账号关联（同客户端、两个账号之间的会话副本关系）
  const [linkSrcUid, setLinkSrcUid] = useState<string>("");
  const [linkDstUid, setLinkDstUid] = useState<string>("");
  const [links, setLinks] = useState<TraeLinksPreview | null>(null);
  const [linksLoading, setLinksLoading] = useState(false);

  // 「复制与关联」页签里的批量会话复制（同客户端跨账号）。
  // 与 WorkBuddy 侧同构：源账号勾选会话 → 以新 id 复制给目标账号，源账号一行不动。
  const [copySel, setCopySel] = useState<Set<string>>(new Set());
  const [copyBusy, setCopyBusy] = useState(false);
  const [copyReport, setCopyReport] = useState<TraeImportReport | null>(null);
  const [copyProgress, setCopyProgress] = useState<string[]>([]);
  /// 复制页的搜索词 / 空间筛选 / 视图（与「会话记录」页同一套交互与口径）。
  /// 用户 2026-10-31 要求「与 WorkBuddy 风格一致，不要自创类型」——所以这里
  /// 照 `WorkbuddyRecordsPage` 的 `copyQuery`/`copyWs`/`copyByWorkspace` 三条来。
  const [copyQuery, setCopyQuery] = useState("");
  const [copyWs, setCopyWs] = useState("");
  const [copyByWorkspace, setCopyByWorkspace] = useState(true);

  // 工程归属自愈（历史副本遗留的 session_project.project_id 不一致）
  const [healBusy, setHealBusy] = useState<"check" | "heal" | null>(null);
  const [healReport, setHealReport] = useState<string>("");

  // 差异同步：把关联组里较新一端的内容就地覆盖到较旧一端（写库，会重启客户端）
  const [syncBusy, setSyncBusy] = useState<string | null>(null);

  /**
   * 「跨账号关联」卡片是否展开。**默认收起**（与 WorkBuddy 复制页一致）。
   *
   * 为什么收起：这块是低频操作（看关联组、就地同步），却常驻半屏，
   * 把上面的「会话复制」列表挤得只剩三四行 —— 用户 2026-10-26 在 WB 侧提过同样的问题，
   * 2026-10-31 又要求 Trae 侧「与 WorkBuddy 风格一致」，所以两边一起收起。
   */
  const [linkOpen, setLinkOpen] = useState(false);

  // 「关联会话」页签：该客户端下**全部账号**的副本矩阵（与「复制与关联」那对固定账号不同）。
  const [linkOv, setLinkOv] = useState<TraeLinkOverview | null>(null);
  const [linkOvLoading, setLinkOvLoading] = useState(false);
  const [linkOvError, setLinkOvError] = useState<string | null>(null);
  /** 正在操作的组（组内按钮全禁用，避免连点）。 */
  const [linkOvBusy, setLinkOvBusy] = useState<string | null>(null);
  const [linkOvBusyNote, setLinkOvBusyNote] = useState("");

  // ── 全账号互通（对齐 WorkBuddy 的一键互通 + 切号自动同步） ──────────────
  const [linkPreview, setLinkPreview] = useState<TraeLinkAllPreview | null>(null);
  const [linkAllReport, setLinkAllReport] = useState<TraeLinkAllReport | null>(null);
  const [linkAllBusy, setLinkAllBusy] = useState(false);
  /** `null` = 设置还没读到；切号自动同步 Trae 会话（默认关）。 */
  const [autoLinkTrae, setAutoLinkTrae] = useState<boolean | null>(null);

  // 复制页：多目标复制（对齐 WorkBuddy 的 copy_sessions_multi）
  const [copyDstSel, setCopyDstSel] = useState<Set<string>>(new Set());

  // 「关联会话」页签：新增关联会话（候选 + 目标账号）
  const [candOpen, setCandOpen] = useState(false);
  const [candData, setCandData] = useState<TraeGroupCandidatesReport | null>(null);
  const [candLoading, setCandLoading] = useState(false);
  const [candQuery, setCandQuery] = useState("");
  const [candSel, setCandSel] = useState<string>("");
  const [candTarget, setCandTarget] = useState<string>("");
  const [candBusy, setCandBusy] = useState(false);

  // 进入「复制与关联」时，若有已分叉的副本，弹一次提醒（可勾选不再提示）。
  const [divergencePrompt, setDivergencePrompt] = useState<
    { groups: TraeLinkGroup[] } | null
  >(null);
  const [divergencePromptMuted, setDivergencePromptMuted] = useState<boolean>(
    () => readStored(SK_DIVERGENCE_MUTED) === "1",
  );
  // 每次进页面只提醒一次（同一轮会话内不重复弹）。
  const divergencePrompted = useRef(false);

  // 一键互通确认（写库,可能复制多个副本）
  const [confirmLink, setConfirmLink] = useState<ConfirmSpec | null>(null);

  useEffect(() => {
    // 同 workbuddy-import-card：`listen()` 异步，StrictMode 下首轮清理拿不到 un，
    // 会残留一个监听器把每条进度事件投递两遍。
    let active = true;
    let un: (() => void) | undefined;
    void listen<{ line: string }>("trae-import-progress", (e) => {
      // 这个事件源原来是「单会话导入 + 批量复制」两条进度共用的；
      // 单会话那个入口 2026-11-04 已撤掉（与「复制关联」重复），现在只喂批量复制。
      setCopyProgress((prev) => [...prev, e.payload.line]);
    }).then((u) => {
      if (active) un = u;
      else u();
    });
    return () => {
      active = false;
      un?.();
    };
  }, []);

  /**
   * 打开只读详情（行上的眼睛）。
   *
   * 和 WorkBuddy 会话页同一条路径：走 `trae_session_detail` 把整条会话读出来，
   * 只读、不改库。错误只弹 toast，不把页面打成错误态 —— 单条读失败不该影响整页。
   */
  async function openDetail(s: TraeSessionInfo) {
    if (!clientKey) return;
    setDetailBusy(s.id);
    try {
      setDetail(await api.traeSessionDetail(clientKey, s.id));
    } catch (e) {
      toast.error("读取会话详情失败", { description: api.asError(e) });
    } finally {
      setDetailBusy(null);
    }
  }

  async function loadClients() {
    try {
      const { clients, usage } = await api.traeListClients();
      setClients(clients);
      setUsageTopPick(usage?.topPick ?? null);
      // ⚠️ 顺序**已经由后端排好**（使用记忆 + 能不能跑起来，降序）⇒ 取可见列表第一个。
      //    前端不要再自己写一套「trae-cn 优先」的规则：同一件事被两处推导必然不一致。
      //    ⚠️ 必须走 `resolveSelectableKey`：记忆里可能还留着已被摘掉的客户端
      //    （2026-10 SOLO 并入 Trae CN 后 `solo-cn` 的使用分仍最高，但它没有自己的程序、
      //    已不进标签条），写 `prev ?? first` 会把它一直用下去，选中态与标签条对不上。
      setClientKey((prev) => resolveSelectableKey(prev, clients));
    } catch (cause) {
      setError(api.asError(cause));
    }
  }

  useEffect(() => {
    void loadClients();
    api
      .traeExportDir()
      .then(setExportDir)
      .catch(() => setExportDir(""));
  }, []);

  async function refresh(key: string) {
    setLoading(true);
    setError(null);
    setDecryptHint("");
    try {
      // 快照与实时库一致时**零解密**直接复用；只有确实不一致（客户端写过且已 checkpoint）
      // 才重新解密。早期版本每次刷新都无条件整库解密 ~279 MB 并逐表 count(*)，
      // 那正是「会话记录加载很慢」的主因。
      let st = await api.traeDecryptedStatus(key);
      if (st.exists) {
        try {
          const res = await api.traeEnsureDecrypted(key);
          st = { ...st, tables: res.tables, pages: res.pages, current: true };
        } catch (cause) {
          // 无已存密钥 / 密钥过期：沿用现有明文快照（列表可能不是最新）
          setDecryptHint(api.asError(cause));
        }
        const { sessions } = await api.traeListSessions(key);
        setSessions(sessions);
      } else {
        setSessions(null);
      }
      setStatus(st);
      // 只在**成功读完会话列表**之后才打时间戳：
      // 读失败还更新「读取于」等于骗人（用户会以为数据是新的）。
      setLoadedAt(Date.now());
      // 账号清单单独拉、失败不影响会话列表：
      // 它只用于「复制/关联」页签的下拉，读不到时由那段界面自己提示。
      //
      // ⚠️ 这里**保留 uid 为空的账号**（不过滤），只把「算不出 uid」的数量交给界面提示。
      // 直接过滤掉会让用户看到「明明有 3 个账号，却提示账号不足」，无从判断原因。
      try {
        const ov = await api.traeAccountOverview(key);
        setVaultAccounts(
          (ov.vault ?? []).map((e) => ({
            uid: e.uid ?? "",
            name: e.displayName || (e.kind === "oauth" ? e.oauth?.displayName ?? e.id : e.id),
          })),
        );
      } catch {
        setVaultAccounts([]);
      }
    } catch (cause) {
      setError(api.asError(cause));
    } finally {
      setLoading(false);
    }
  }

  useEffect(() => {
    if (clientKey) void refresh(clientKey);
  }, [clientKey]);

  async function runBusy(label: string, fn: () => Promise<void>) {
    setBusy(true);
    setBusyLabel(label);
    try {
      await fn();
    } finally {
      setBusy(false);
      setBusyLabel("");
    }
  }

  async function onScanAndDecrypt() {
    if (!clientKey || busy) return;
    setDecryptProgress([]);
    await runBusy("扫描进程内存并解密", async () => {
      try {
        const res = await api.traeScanAndDecrypt(clientKey);
        setDecryptProgress(res.progress ?? []);
        const ok = res.report.hmac_ok;
        // ⚠️ 报**总耗时**，不是只报解密那一段：以前体感近 20s、提示 4.4s，
        // 因为扫描（占大头）根本没算进去。
        const t = res.timings;
        const totalS = ((t?.totalMs ?? res.report.elapsed_ms) / 1000).toFixed(1);
        const detail = t
          ? `扫描 ${(t.scanMs / 1000).toFixed(1)}s + ${
              res.reused ? "复用快照" : `解密 ${(t.decryptMs / 1000).toFixed(1)}s`
            }`
          : `${res.report.pages} 页`;
        toast.success(ok ? "解密成功" : "密钥校验未通过", {
          description: `${res.report.pages} 页 · ${res.report.tables.length} 张表 · 总耗时 ${totalS}s（${detail}）`,
        });
        await refresh(clientKey);
      } catch (cause) {
        toast.error("扫描并解密失败", { description: api.asError(cause) });
      }
    });
  }

  async function onDecryptSaved() {
    if (!clientKey || busy) return;
    await runBusy("使用已存密钥解密", async () => {
      try {
        const res = await api.traeDecryptWithSavedKey(clientKey);
        toast.success("解密成功", {
          description: `${res.report.pages} 页 · ${res.report.tables.length} 张表`,
        });
        await refresh(clientKey);
      } catch (cause) {
        toast.error("解密失败", { description: api.asError(cause) });
      }
    });
  }

  /**
   * 打开「导入会话包」：先把账号清单拉好。
   *
   * 目标是**库内真实 uid**（`project.user_id` 认这个），不是账号库内部 id
   * （`oauth_882023` 那种——写进去客户端一条都看不到，2026-10-31 踩过）。
   * `TraeVaultEntry.uid` 正是后端 `uid_of_account` 算出来的那个。
   */
  async function openPackDialog() {
    if (!clientKey || busy) return;
    try {
      const ov = await api.traeAccountOverview(clientKey);
      const list: PackTarget[] = (ov.vault ?? [])
        .map((e) => ({
          uid: e.uid ?? "",
          name: e.displayName || (e.kind === "oauth" ? e.oauth?.displayName ?? e.id : e.id),
          isCurrent: e.isCurrent === true,
        }))
        .filter((t) => t.uid !== "");
      setPackTargets(list);
      setPackOpen(true);
    } catch (cause) {
      toast.error("读取账号清单失败", { description: api.asError(cause) });
    }
  }

  /**
   * 导出会话包（可回灌）。
   *
   * ⚠️ 与单条「导出 MD」不是一回事：md 只能读，这个包能导入回客户端，
   * 用于把本机会话迁到另一台电脑。
   *
   * **勾了就只导勾的**（2026-11-10 用户要求，与 WorkBuddy 页同一口径）：
   * 一次只想带走几条时，不该被逼着导出来几十 MB 的全量包。
   */
  async function onExportPack() {
    if (!clientKey || busy) return;
    const ids = recordSel.size > 0 ? Array.from(recordSel) : undefined;
    await runBusy("导出会话包", async () => {
      try {
        const res = await api.traeSessionPackExport([clientKey], ids);
        const mb = (res.bytes / 1_048_576).toFixed(1);
        toast.success(
          ids ? `已导出选中的 ${res.sessions} 个会话` : `已导出 ${res.sessions} 个会话`,
          {
            description: `${res.filename}（${mb} MB）· 包内含明文对话内容，请妥善保管`,
          },
        );
        // 导出完直接把文件夹弹到用户面前（所有平台统一，见 lib/reveal.ts）。
        void revealExported(res.path);
      } catch (cause) {
        toast.error("导出会话包失败", { description: api.asError(cause) });
      }
    });
  }

  /**
   * 导出入口：没勾选就导出**该客户端全部会话**，先问一句再动手。
   *
   * 后端 `session_ids = None` 走的是该客户端整库（只排 deleted），
   * 与界面上的搜索/工作空间筛选无关 —— 不确认的话很容易以为导的是眼前这几条。
   */
  function askExportPack() {
    if (recordSel.size > 0) {
      void onExportPack();
      return;
    }
    const total = sessions?.length ?? 0;
    const shown = visibleSessions?.length ?? total;
    setConfirmExportAll({
      title: `没有勾选会话，将导出全部 ${total} 个`,
      description: (
        <>
          会导出该客户端<b>全部 {total} 个会话</b>，包内含明文对话内容。
          {shown !== total && (
            <span className="mt-1.5 block">
              当前筛选只显示 {shown} 个 —— 导出<b>不受筛选影响</b>，仍是全部 {total} 个。
            </span>
          )}
          <span className="mt-1.5 block">只想带走几条，请先在列表里勾选。</span>
        </>
      ),
      confirmLabel: "导出全部",
      run: () => void onExportPack(),
    });
  }

  async function onExportSession(s: TraeSessionInfo) {
    if (!clientKey || busy) return;
    await runBusy("导出 MD", async () => {
      try {
        const res = await api.traeExportSession(clientKey, s.id);
        toast.success("已导出会话", {
          description: `${res.filename}（${res.size_kb} KB）\n${res.path}`,
        });
        void revealExported(res.path);
      } catch (cause) {
        toast.error("导出失败", { description: api.asError(cause) });
      }
    });
  }

  /** 回收工具自己的工作文件：旧整库备份 + 可再生的解密快照。 */
  async function onCleanup() {
    if (busy) return;
    await runBusy("清理工作文件", async () => {
      try {
        const res = await api.traeCleanupWorkingFiles();
        if (res.freed_mb <= 0) {
          toast.info("没有可清理的旧文件", {
            description: "备份只保留最新 1 批，已是精简状态。",
          });
          return;
        }
        toast.success(`已回收 ${res.freed_mb} MB`, {
          description: [
            ...res.details.map((d) => `${d.name}：-${d.freedMb} MB`),
            "解密快照已删除，需要查看会话时再点一次「扫描并解密」即可重建。",
          ].join("\n"),
        });
        // 快照被删了，刷新后列表会回到「未解密」状态（需重新解密）
        if (clientKey) await refresh(clientKey);
      } catch (cause) {
        toast.error("清理失败", { description: api.asError(cause) });
      }
    });
  }

  /**
   * 打开删除确认。
   *
   * 单条会先做一次逐表预检（读解密库，只读）；批量不做 —— N 条就是 N 次预检，
   * 而批量删除本来就是「一趟走完」，逐条预检既慢又给不出更有用的信息。
   */
  async function openDelete(targets: TraeSessionInfo[]) {
    if (!clientKey || targets.length === 0) return;
    setDeleteProgress([]);
    setDeleteTargets(targets);
    setDeleteInfo(null);
    if (targets.length !== 1) return;
    try {
      const info = await api.traeDeleteInfo(clientKey, targets[0].id);
      setDeleteInfo(info);
    } catch (cause) {
      toast.error("删除预检失败", { description: api.asError(cause) });
      setDeleteTargets([]);
    }
  }

  function closeDelete() {
    setDeleteTargets([]);
    setDeleteInfo(null);
  }

  async function confirmDelete() {
    if (!clientKey || deleteTargets.length === 0 || busy) return;
    const targets = deleteTargets;
    setBusy(true);
    try {
      if (targets.length === 1) {
        const res = await api.traeDeleteSession(clientKey, targets[0].id);
        setDeleteProgress((res.progress ?? []).map((l) => String(l)));
        const cloud = res.cloud as TraeCloudDeleteInfo | undefined;
        const relaunched = res.relaunched ? " · 已自动重启客户端" : " · 客户端未自动重启";
        if (cloud?.attempted && cloud.ok === false) {
          toast.warning(`已删除本地会话「${targets[0].title}」`, {
            description: `云端任务列表删除失败（不影响本地结果）：${cloud.error ?? "未知原因"}${relaunched}`,
          });
        } else {
          toast.success(`已彻底删除会话「${targets[0].title}」`, {
            description: `实时库与解密库已同步删除，文件已移入回收站目录（可恢复）。${relaunched}`,
          });
        }
      } else {
        const res = await api.traeDeleteSessions(
          clientKey,
          targets.map((t) => t.id),
        );
        setBatchReport(res);
        setDeleteProgress((res.progress ?? []).map((l) => String(l)));
        const cloudNote = res.cloud.deleted
          ? ` · 云端任务列表已清 ${res.cloud.deleted} 条`
          : "";
        const cloudFail = res.cloud.failed.length
          ? ` · 云端失败 ${res.cloud.failed.length} 条（不影响本地结果）`
          : "";
        toast.success(`已彻底删除 ${res.count} 个会话`, {
          description: `整批只做了一趟备份 / 解密 / 回写，文件已移入回收站（可恢复）${cloudNote}${cloudFail}`,
        });
      }
      closeDelete();
      setRecordSel(new Set());
      await refresh(clientKey);
    } catch (cause) {
      toast.error("删除失败", { description: api.asError(cause) });
    } finally {
      setBusy(false);
    }
  }

  const selected = clients.find((c) => c.key === clientKey);

  /**
   * 切换条的入参。字段名在这里做一次「线上结构 → 组件结构」的翻译，
   * 免得共用组件被 `trae_list_clients` 的 snake_case 绑住。
   * 「常用」只认后端下发的那一个 key，前端不另算。
   */
  const clientOptions = useMemo<TraeClientOption[]>(
    () =>
      clients.map((c) => ({
        key: c.key,
        label: c.label,
        installed: c.installed,
        hasLogin: c.has_login,
        // 合并后的客户端（如 SOLO → Trae CN）要戴「已并入」徽标。
        mergedInto: c.merged_into,
        runnable: c.runnable,
        top: c.key === usageTopPick,
      })),
    [clients, usageTopPick],
  );

  const ownerOptions = sessions
    ? Array.from(new Set(sessions.map((s) => s.owner_label))).sort()
    : [];

  // ---------------------------------------------------------------------------
  // 工作空间：归并 / 搜索 / 分组（与 WorkBuddy 会话页同一套口径）
  // ---------------------------------------------------------------------------
  //
  // 空间键与展示名都由后端 `modules::workspace` 给（Trae 优先用 `project.name`），
  // 前端只按 `workspace_key` 分组、用 `workspace` 显示 —— 不重复实现路径归一化，
  // 否则同一目录在不同页面会被拆成两个空间。

  /** 当前客户端涉及的工作空间（最近活动的排前面）。 */
  const wsOptions = useMemo(() => {
    const map = new Map<
      string,
      { key: string; label: string; path: string; count: number; last: string }
    >();
    for (const s of sessions ?? []) {
      const key = s.workspace_key ?? "";
      // Trae 的时间是 `YYYY-MM-DD HH:mm:ss` 字符串，可以直接比字典序
      const at = s.updated || "";
      const cur = map.get(key);
      if (cur) {
        cur.count += 1;
        if (at > cur.last) cur.last = at;
      } else {
        map.set(key, {
          key,
          label: s.workspace || "（未归属）",
          path: s.workspace_path || "",
          count: 1,
          last: at,
        });
      }
    }
    const list = [...map.values()];
    // 同名空间（两个不同目录都叫 `bin`）补一级目录区分
    const dup = new Map<string, number>();
    for (const w of list) dup.set(w.label, (dup.get(w.label) ?? 0) + 1);
    return list
      .map((w) => {
        if ((dup.get(w.label) ?? 0) <= 1) return w;
        const segs = (w.path || "").split("/").filter(Boolean);
        return { ...w, label: segs.slice(-2).join("/") || w.label };
      })
      .sort((a, b) => b.last.localeCompare(a.last) || a.label.localeCompare(b.label));
  }, [sessions]);

  /**
   * 正文搜索：关键词 → 命中的会话（防抖 400 ms）。
   *
   * ⚠️ 只有 2 个字以上才查库：单字会把全库扫一遍，而且结果必然是一屏噪音。
   * ⚠️ 失败时**保留上一次结果**、只清掉统计行 —— 搜索失败不等于「没有这条会话」，
   *    把列表清空会让用户以为内容丢了。
   */
  useEffect(() => {
    const q = query.trim();
    if (!clientKey || !status?.exists || q.length < 2) {
      setContentHits(new Map());
      setContentInfo(null);
      setContentSearching(false);
      return;
    }
    let alive = true;
    setContentSearching(true);
    const timer = window.setTimeout(() => {
      void api
        .traeSearchMessages(clientKey, q, 300)
        .then((r) => {
          if (!alive) return;
          const next = new Map<string, TraeMsgHitSession>();
          for (const hit of r.sessions ?? []) next.set(hit.session_id, hit);
          setContentHits(next);
          setContentInfo({ scanned: r.scanned ?? 0, elapsedMs: r.elapsedMs ?? 0 });
        })
        .catch(() => {
          if (alive) setContentInfo(null);
        })
        .finally(() => {
          if (alive) setContentSearching(false);
        });
    }, 400);
    return () => {
      alive = false;
      window.clearTimeout(timer);
    };
  }, [clientKey, query, status?.exists]);

  const visibleSessions = useMemo(() => {
    const q = query.trim().toLowerCase();
    const raw = query.trim();
    return (sessions ?? []).filter((s) => {
      if (ownerFilter && s.owner_label !== ownerFilter) return false;
      if (wsFilter && (s.workspace_key ?? "") !== wsFilter) return false;
      if (pinnedOnly && !s.pinned) return false;
      if (!q) return true;
      const metaHit = [s.title, s.workspace, s.workspace_path, s.id, s.owner_label].some((v) =>
        (v ?? "").toLowerCase().includes(q),
      );
      // 元数据命中直接留；否则看正文里有没有（正文结果由后端给）。
      return metaHit || (raw.length >= 2 && contentHits.has(s.id));
    });
  }, [sessions, ownerFilter, wsFilter, query, pinnedOnly, contentHits]);

  /** 按空间分组（分组顺序 = 组内第一条的时间，列表本来就按最后活动倒序）。 */
  const wsGroups = useMemo(() => {
    const map = new Map<
      string,
      { key: string; label: string; path: string; items: TraeSessionInfo[] }
    >();
    for (const s of visibleSessions) {
      const key = s.workspace_key ?? "";
      const g = map.get(key);
      if (g) g.items.push(s);
      else
        map.set(key, {
          key,
          label: s.workspace || "（未归属）",
          path: s.workspace_path || "",
          items: [s],
        });
    }
    const order = new Map(wsOptions.map((w, i) => [w.key, i]));
    return [...map.values()].sort(
      (a, b) => (order.get(a.key) ?? 999) - (order.get(b.key) ?? 999) || a.label.localeCompare(b.label),
    );
  }, [visibleSessions, wsOptions]);

  /** 表格要渲染的「块」：分组视图按空间分块；平铺视图合成一块。 */
  const renderGroups = byWorkspace
    ? wsGroups
    : [{ key: "__flat__", label: "", path: "", items: visibleSessions }];

  // ---------------------------------------------------------------------------
  // 窗口化渲染：一次只往 DOM 里放 `shown` 条
  // ---------------------------------------------------------------------------
  //
  // 为什么要它：一个 Trae 会话库可以上千条，全量 <TableRow> 就是上万个 DOM 节点 ——
  // 滚动、勾选、搜索过滤都在抖。表格本身不适合真虚拟滚动（table 布局靠浏览器算列宽，
  // 绝对定位行会把列错开），所以这里用「按预算切片 + 显示更多」：
  // 首屏只渲染前 100 条，剩下的点一下再加 100。
  //
  // ⚠️ 勾选与「全选」仍作用于**全部**数据（只影响渲染，不影响语义）。
  const WINDOW_STEP = 100;
  const [shownCount, setShownCount] = useState(WINDOW_STEP);
  const windowed = useMemo(() => {
    let budget = shownCount;
    const out = renderGroups
      .map((g) => {
        const take = Math.max(0, Math.min(budget, g.items.length));
        budget -= take;
        return { ...g, items: g.items.slice(0, take), hidden: g.items.length - take };
      })
      .filter((g) => g.items.length > 0);
    return out;
  }, [renderGroups, shownCount]);
  const hiddenTotal = Math.max(0, (visibleSessions?.length ?? 0) - shownCount);

  // 换客户端 / 换筛选 / 换搜索词时回到首屏窗口，别把上次展开的 1000 条留着。
  useEffect(() => {
    setShownCount(WINDOW_STEP);
  }, [clientKey, query, ownerFilter, byWorkspace]);

  // ---------------------------------------------------------------------------
  // 批量删除的勾选
  // ---------------------------------------------------------------------------
  //
  // ⚠️ 勾选与「可见行」是两件事：账号筛选会把一部分勾中的行藏起来。
  //    所以：① 表头「全选」只作用于**当前可见**的行；② 切换筛选 / 切客户端一律清空勾选，
  //    否则用户会在看不见那些行的情况下把它们删掉。
  const pickedSessions = useMemo(
    () => (visibleSessions ?? []).filter((s) => recordSel.has(s.id)),
    [visibleSessions, recordSel],
  );
  const allVisiblePicked =
    (visibleSessions?.length ?? 0) > 0 && pickedSessions.length === visibleSessions?.length;

  function toggleRecordSel(id: string) {
    setRecordSel((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  }

  /** 表头全选：未全选 ⇒ 选中当前可见的全部；已全选 ⇒ 清空。 */
  function toggleSelectAll() {
    setRecordSel(allVisiblePicked ? new Set() : new Set((visibleSessions ?? []).map((s) => s.id)));
  }

  // 切客户端 / 换筛选后清空勾选（理由见上）。依赖里放的是「会改变可见集合」的那两个。
  useEffect(() => {
    setRecordSel(new Set());
  }, [clientKey, ownerFilter, wsFilter, query, pinnedOnly]);

  // 列表刷新后把已经不存在的会话 id 从勾选里摘掉（例如在别处删过了）。
  useEffect(() => {
    if (!sessions) return;
    const alive = new Set(sessions.map((s) => s.id));
    setRecordSel((prev) => {
      const next = new Set([...prev].filter((id) => alive.has(id)));
      return next.size === prev.size ? prev : next;
    });
  }, [sessions]);

  // 批量删除弹窗里的汇总：按归属账号分组 + 正文条数合计。
  const batchOwners = useMemo(() => {
    const m = new Map<string, number>();
    for (const s of deleteTargets) {
      const k = s.owner_label || "（无归属）";
      m.set(k, (m.get(k) ?? 0) + 1);
    }
    return [...m.entries()].sort((a, b) => b[1] - a[1]);
  }, [deleteTargets]);
  const batchMessages = deleteTargets.reduce((n, s) => n + (s.messages ?? 0), 0);

  /**
   * 关联用的账号列表：需要 **uid**（不是 label），因为关联表按 uid 记录。
   *
   * ⚠️⚠️ **不能只从 `sessions` 反推**（以前的写法就是这样，是个真 bug）：
   * 没有会话的账号根本不会出现在列表里，于是「目标账号还是空的」被误判成
   * 「账号不足」，而**目标账号空着恰恰是最需要复制的场景**
   * （2026-11-01 用户反馈：另一个账号没会话就复制不了）。
   *
   * 现在以**账号库**（有登录凭据的账号）为准，`sessions` 只用来给每个账号
   * 标一个「已有 N 条会话」——0 条也照常出现、照常可选。
   */
  const linkAccounts = useMemo(() => {
    const counts = new Map<string, number>();
    for (const s of sessions ?? []) {
      const uid = s.owner_uid?.trim();
      if (uid) counts.set(uid, (counts.get(uid) ?? 0) + 1);
    }
    const out = new Map<string, { uid: string; label: string; count: number }>();
    for (const a of vaultAccounts) {
      const uid = a.uid.trim();
      if (!uid) continue;
      out.set(uid, { uid, label: a.name, count: counts.get(uid) ?? 0 });
    }
    // 会话里出现过、但账号库还没算出 uid 的账号也补进来：
    // 否则那些会话就选不中当源（宁可多一个条目，也不能让已有会话消失）。
    for (const [uid, n] of counts) {
      if (!out.has(uid)) out.set(uid, { uid, label: `uid …${uid.slice(-6)}`, count: n });
    }
    return Array.from(out.values()).sort((a, b) => a.label.localeCompare(b.label, "zh-CN"));
  }, [sessions, vaultAccounts]);

  /** 账号库里有、但 uid 还没解析出来的账号数（只用于提示，不参与选号）。 */
  const unresolvedAccounts = useMemo(
    () => vaultAccounts.filter((a) => !a.uid.trim()).length,
    [vaultAccounts],
  );

  // 下拉默认值：有至少两个账号时自动选中前两个，省掉用户两次点击。
  useEffect(() => {
    if (linkAccounts.length === 0) return;
    setLinkSrcUid((prev) => (prev && linkAccounts.some((a) => a.uid === prev) ? prev : linkAccounts[0].uid));
    setLinkDstUid((prev) => {
      if (prev && linkAccounts.some((a) => a.uid === prev)) return prev;
      return (linkAccounts[1] ?? linkAccounts[0]).uid;
    });
  }, [linkAccounts]);

  const loadLinks = useCallback(async () => {
    if (!clientKey || !linkSrcUid || !linkDstUid) {
      setLinks(null);
      return;
    }
    if (linkSrcUid === linkDstUid) {
      setLinks(null);
      return;
    }
    setLinksLoading(true);
    try {
      const res = await api.traeSessionLinksPreview(clientKey, linkSrcUid, linkDstUid);
      setLinks(res);
    } catch (cause) {
      setLinks({ ok: false, error: api.asError(cause), sourceUid: linkSrcUid, targetUid: linkDstUid, count: 0, groups: [] });
    } finally {
      setLinksLoading(false);
    }
  }, [clientKey, linkSrcUid, linkDstUid]);

  // 切到「复制与关联」页签、或改了账号才去查——这是个读库操作，不该在每次
  // 会话列表刷新时顺手跑一遍（同 workbuddy 侧的做法）。
  const [tab, setTab] = useState("records");
  useEffect(() => {
    if (tab !== "links") return;
    void loadLinks();
  }, [tab, loadLinks]);

  // ── 「关联会话」页签：全账号矩阵 ─────────────────────────────────────────
  const loadLinkOverview = useCallback(async () => {
    if (!clientKey) return;
    setLinkOvLoading(true);
    setLinkOvError(null);
    try {
      const r = await api.traeSessionLinksOverview(clientKey);
      if (!r.ok) throw new Error(r.error || "读取关联会话失败");
      setLinkOv(r);
    } catch (cause) {
      setLinkOvError(api.asError(cause));
    } finally {
      setLinkOvLoading(false);
    }
  }, [clientKey]);

  useEffect(() => {
    if (tab !== "groups") return;
    void loadLinkOverview();
  }, [tab, loadLinkOverview]);

  /** 把这段对话补一份到某个账号（同客户端跨账号复制，复制成功会自动登记关联）。 */
  async function linkCopyTo(group: TraeLinkGroupRow, targetUid: string) {
    if (!clientKey || !group.sourceSessionId) return;
    setLinkOvBusy(group.key);
    setLinkOvBusyNote("正在补齐副本（会先退出客户端，写完自动重启）…");
    try {
      const res = await api.traeImportRun(clientKey, clientKey, targetUid, [
        group.sourceSessionId,
      ]);
      const label = linkOv?.accounts?.find((a) => a.uid === targetUid)?.label ?? targetUid;
      toast.success(`已补到 ${label}`, {
        description: `写入 ${res.copied_rows} 行 · 校验会话 ${res.verified_sessions} 个 · ${
          res.relaunched ? "已自动重启客户端" : "客户端未自动重启"
        }`,
      });
      await loadLinkOverview();
    } catch (cause) {
      toast.error("补齐失败", { description: api.asError(cause) });
    } finally {
      setLinkOvBusy(null);
      setLinkOvBusyNote("");
    }
  }

  /** 以某个成员为准覆盖其它副本（多账号组一次覆盖到其它每一份）。 */
  async function linkUnifyFrom(group: TraeLinkGroupRow, member: TraeLinkMemberRow) {
    if (!clientKey) return;
    // ⚠️ 用 `from:<uid>`，不用 sourceToTarget / targetToSource：那两种是「两端之间」
    // 的方向，3 份以上的关联组表达不出「以第三份为准」，后端只会覆盖第一个 target，
    // 界面看着成功、第三份却还是旧内容。`from:<uid>` 由后端展开覆盖其它每一份。
    const others = Math.max(0, (group.members?.length ?? 2) - 1);
    setLinkOvBusy(group.key);
    setLinkOvBusyNote(
      others > 1
        ? `正在以「${member.accountName}」的副本为准，覆盖另外 ${others} 份…`
        : `正在以「${member.accountName}」的副本为准覆盖…`,
    );
    try {
      const r = await api.traeSessionSyncGroup(clientKey, group.groupId, `from:${member.uid}`);
      // 部分失败（某一份没写成、已回滚那一份）必须说出来，不能只报「已同步」。
      if ((r.failedCount ?? 0) > 0) {
        toast.warning(`已同步 ${r.count} 份，${r.failedCount} 份失败`, {
          description: r.failed.map((f) => f.error).join("；").slice(0, 300),
        });
      } else {
        toast.success("已同步", {
          description: `以「${member.accountName}」为准，覆盖 ${r.count ?? 1} 份 · 清理 ${r.removedRows ?? 0} 行`,
        });
      }
      await loadLinkOverview();
    } catch (cause) {
      toast.error("同步失败", { description: api.asError(cause) });
    } finally {
      setLinkOvBusy(null);
      setLinkOvBusyNote("");
    }
  }

  async function linkUnlinkGroup(group: TraeLinkGroupRow) {
    setLinkOvBusy(group.key);
    try {
      const r = await api.traeSessionUnlink(group.groupId);
      toast.success("已解除关联", { description: `剩余 ${r.remaining} 组` });
      await loadLinkOverview();
    } catch (cause) {
      toast.error("解除关联失败", { description: api.asError(cause) });
    } finally {
      setLinkOvBusy(null);
    }
  }

  /** 把一个账号从关联组里拆出去（只删关联记录，会话数据一个字不动）。 */
  async function linkUnlinkMember(group: TraeLinkGroupRow, member: TraeLinkMemberRow) {
    // 与 `loadLinkOverview` 同一个守卫：没有选中的客户端就没法定位这条成员记录。
    if (!clientKey) {
      toast.error("先选择一个客户端");
      return;
    }
    setLinkOvBusy(group.key);
    try {
      const r = await api.traeSessionUnlinkMembers(clientKey, group.key, [member.uid]);
      if (r.groupDeleted) {
        // 后端在剩不到 2 份时会整组删掉：要说明白，否则用户以为组还在。
        toast.success("已取消关联，整组已解散", {
          description: `${member.accountName} 已从这条关联里拆出；组里只剩不到两份，关联组一并删除了（会话数据没动）`,
        });
      } else {
        toast.success("已取消关联", {
          description: `${member.accountName} 已拆出，组里还剩 ${r.remaining ?? 0} 个账号（会话数据没动）`,
        });
      }
      await loadLinkOverview();
    } catch (cause) {
      toast.error("取消关联失败", { description: api.asError(cause) });
    } finally {
      setLinkOvBusy(null);
    }
  }

  // ── 全账号互通：预览 + 一键 + 仅登记 + 切号自动同步开关 ───────────────
  const loadLinkPreview = useCallback(async () => {
    if (!clientKey) {
      setLinkPreview(null);
      return;
    }
    try {
      const r = await api.traeSessionLinkAllPreview(clientKey);
      setLinkPreview(r);
    } catch (cause) {
      setLinkPreview({ ok: false, error: api.asError(cause) });
    }
  }, [clientKey]);

  useEffect(() => {
    if (tab !== "links" || !clientKey) return;
    void loadLinkPreview();
  }, [tab, clientKey, loadLinkPreview]);

  useEffect(() => {
    if (tab !== "links") return;
    let alive = true;
    void api
      .settingsGet()
      .then((s) => {
        if (alive) setAutoLinkTrae(!!s.autoLinkTraeSessions);
      })
      .catch(() => {
        if (alive) setAutoLinkTrae(null);
      });
    return () => {
      alive = false;
    };
  }, [tab]);

  /** 统一把一次互通结果报出去（两个入口共用）。 */
  async function reportLink(r: TraeLinkAllReport) {
    setLinkAllReport(r);
    const adopted = r.adopted ?? 0;
    if (r.notNeeded) {
      toast.info(r.reason || "所有会话都已在各账号之间关联");
    } else if ((r.copied ?? 0) === 0 && adopted > 0) {
      toast.success(`已登记 ${adopted} 组关联`, {
        description: "这些账号本来就有同一段对话的副本，没有复制新的",
      });
    } else {
      const extra = adopted > 0 ? `，另登记 ${adopted} 组已有副本` : "";
      toast.success(`已互通 ${r.copied ?? 0} 个会话副本${extra}`, {
        description: `写到 ${r.byTarget?.length ?? 0} 个账号，源会话未做任何改动${
          r.relaunched ? " · 已自动重启客户端" : ""
        }`,
      });
    }
    if (r.restartError) {
      toast.warning("客户端没能自动重启", { description: r.restartError });
    }
    await Promise.all([loadLinks(), loadLinkOverview(), loadLinkPreview()]);
  }

  async function runLinkAll(skipConfirm = false) {
    if (!clientKey || linkAllBusy) return;
    if (!skipConfirm && (linkPreview?.planned ?? 0) > 0) {
      setConfirmLink({
        title: "一键互相关联会写入会话库",
        description: (
          <>
            将把 <b>{linkPreview?.planned}</b> 个会话副本复制到其它账号，并登记成关联组。
            写入前会结束 Trae（若在运行），写完自动重启；源会话不会改动。
          </>
        ),
        confirmLabel: "开始互通",
        run: () => void runLinkAll(true),
      });
      return;
    }
    setLinkAllBusy(true);
    try {
      await reportLink(await api.traeSessionLinkAll(clientKey));
    } catch (cause) {
      toast.error("一键互通失败", { description: api.asError(cause) });
    } finally {
      setLinkAllBusy(false);
    }
  }

  async function runLinkExisting() {
    if (!clientKey || linkAllBusy) return;
    setLinkAllBusy(true);
    try {
      await reportLink(await api.traeSessionLinkExisting(clientKey));
    } catch (cause) {
      toast.error("登记失败", { description: api.asError(cause) });
    } finally {
      setLinkAllBusy(false);
    }
  }

  async function toggleAutoLinkTrae(next: boolean) {
    const prev = autoLinkTrae;
    setAutoLinkTrae(next);
    try {
      const s = await api.settingsSet({ autoLinkTraeSessions: next });
      setAutoLinkTrae(!!s.autoLinkTraeSessions);
      toast.success(next ? "已开启：切号时自动同步 Trae 会话" : "已关闭：切号时不再自动同步 Trae 会话", {
        description: next
          ? "每次切换账号都会增量同步新产生的会话（Trae 关闭期间写入）"
          : "仍可在本页手动点「一键互相关联」",
      });
    } catch (cause) {
      setAutoLinkTrae(prev);
      toast.error(api.asError(cause));
    }
  }

  // ── 多目标复制 ───────────────────────────────────────────────────────
  function toggleCopyDst(uid: string) {
    setCopyDstSel((prev) => {
      const next = new Set(prev);
      if (next.has(uid)) next.delete(uid);
      else next.add(uid);
      return next;
    });
  }

  async function runCopyMulti() {
    if (!clientKey || copySel.size === 0 || copyBusy) return;
    const targets = Array.from(copyDstSel).filter((u) => u !== linkSrcUid);
    if (targets.length === 0) return;
    setCopyBusy(true);
    setCopyProgress([]);
    setCopyReport(null);
    try {
      const r = await api.traeSessionCopyMulti(clientKey, targets, Array.from(copySel));
      const failed = r.targets.filter((t) => !t.ok);
      const relaunchNote = r.relaunched ? "已自动重启客户端" : "";
      if (failed.length === 0) {
        toast.success(`已复制 ${r.count} 个会话到 ${r.okCount} 个账号`, {
          description: ["源账号数据未做任何改动", relaunchNote].filter(Boolean).join(" · "),
        });
      } else if (r.okCount > 0) {
        toast.warning(`${r.okCount}/${r.targetCount} 个账号复制成功`, {
          description: `${failed.length} 个失败：${failed.map((f) => f.label).join("、")}`,
        });
      } else {
        toast.error("复制全部失败", { description: failed[0]?.error ?? "未知原因" });
      }
      setCopySel(new Set());
      await Promise.all([loadLinks(), loadLinkOverview()]);
      await refresh(clientKey);
    } catch (cause) {
      toast.error("复制失败", { description: api.asError(cause) });
    } finally {
      setCopyBusy(false);
    }
  }

  // ── 新增关联会话（候选 + 目标账号） ──────────────────────────────────
  const loadCandidates = useCallback(async () => {
    if (!clientKey) return;
    setCandLoading(true);
    try {
      const r = await api.traeSessionGroupCandidates(clientKey);
      setCandData(r);
      if (!r.ok) toast.error("读取候选会话失败", { description: r.error });
    } catch (cause) {
      setCandData({ ok: false, error: api.asError(cause) });
      toast.error("读取候选会话失败", { description: api.asError(cause) });
    } finally {
      setCandLoading(false);
    }
  }, [clientKey]);

  function openCandidates() {
    if (!clientKey) return;
    setCandOpen(true);
    setCandSel("");
    setCandTarget("");
    setCandQuery("");
    void loadCandidates();
  }

  const candFiltered = useMemo(() => {
    const q = candQuery.trim().toLowerCase();
    const items = candData?.items ?? [];
    if (!q) return items;
    return items.filter((c: TraeGroupCandidate) =>
      [c.title, c.project, c.accountName, c.sessionId]
        .filter(Boolean)
        .some((s) => String(s).toLowerCase().includes(q)),
    );
  }, [candData, candQuery]);

  const candSelItem = useMemo(
    () => (candData?.items ?? []).find((c) => c.sessionId === candSel) ?? null,
    [candData, candSel],
  );

  async function runLinkCandidate() {
    if (!clientKey || !candSel || !candTarget || candBusy) return;
    setCandBusy(true);
    try {
      const r = await api.traeSessionGroupLinkSession(clientKey, candSel, candTarget);
      toast.success(r.adopted ? "已登记关联" : "已复制并登记关联", {
        description: r.note ?? "",
      });
      setCandOpen(false);
      await Promise.all([loadLinkOverview(), loadLinks(), loadLinkPreview()]);
    } catch (cause) {
      toast.error("关联失败", { description: api.asError(cause) });
    } finally {
      setCandBusy(false);
    }
  }

  // 关联结果回来后，若发现已分叉的副本就弹一次提醒。
  //
  // ⚠️ 只在**关联数据刚加载完**时判一次（`divergencePrompted` 挡住后续刷新重复弹）：
  // 用户可能只是点了「刷新」看一眼，不该每次都被弹窗打断。
  // 用户勾了「不再提示」则彻底静音。
  useEffect(() => {
    if (!links?.ok || divergencePrompted.current || divergencePromptMuted) return;
    const diverged = links.groups.filter(
      (g) => g.divergence === "sourceAhead" || g.divergence === "targetAhead",
    );
    if (diverged.length === 0) return;
    divergencePrompted.current = true;
    setDivergencePrompt({ groups: diverged });
  }, [links, divergencePromptMuted]);

  async function unlink(group: TraeLinkGroup) {
    try {
      const res = await api.traeSessionUnlink(group.groupId);
      toast.success("已解除关联", { description: `剩余 ${res.remaining} 组` });
      await loadLinks();
    } catch (cause) {
      toast.error("解除关联失败", { description: api.asError(cause) });
    }
  }

  /** 源账号名下的会话（列表已含全部账号，这里按 owner_uid 过滤）。 */
  const copySrcSessions = useMemo(
    () => (sessions ?? []).filter((s) => (s.owner_uid ?? "").trim() === linkSrcUid),
    [sessions, linkSrcUid],
  );

  /** 源账号涉及的工作空间（最近活动的在前；同名空间补一级目录区分）。
   *
   * 与 [`wsOptions`] 同一套口径，只是数据源换成「源账号的会话」：
   * 空间键与展示名仍由后端 `modules::workspace` 给，前端不做路径归一化。
   */
  const copyWsOptions = useMemo(() => {
    const map = new Map<
      string,
      { key: string; label: string; path: string; count: number; last: string }
    >();
    for (const s of copySrcSessions) {
      const key = s.workspace_key ?? "";
      // Trae 的时间是 `YYYY-MM-DD HH:mm:ss` 字符串，可以直接比字典序
      const at = s.updated || "";
      const cur = map.get(key);
      if (cur) {
        cur.count += 1;
        if (at > cur.last) cur.last = at;
      } else {
        map.set(key, {
          key,
          label: s.workspace || "（未归属）",
          path: s.workspace_path || "",
          count: 1,
          last: at,
        });
      }
    }
    const list = [...map.values()];
    const dup = new Map<string, number>();
    for (const w of list) dup.set(w.label, (dup.get(w.label) ?? 0) + 1);
    return list
      .map((w) => {
        if ((dup.get(w.label) ?? 0) <= 1) return w;
        const segs = (w.path || "").split("/").filter(Boolean);
        return { ...w, label: segs.slice(-2).join("/") || w.label };
      })
      .sort((a, b) => b.last.localeCompare(a.last) || a.label.localeCompare(b.label));
  }, [copySrcSessions]);

  /** 搜索 + 空间筛选后的源会话（勾选只作用于这些行）。
   *
   * ⚠️ 「可见」与「勾选」是两件事：筛选把行藏起来时，已勾中的不动
   * （和会话记录页的批量删除同一条口径），否则用户切一下筛选就被清空选择。
   */
  const copyVisible = useMemo(() => {
    const q = copyQuery.trim().toLowerCase();
    return copySrcSessions.filter((s) => {
      if (copyWs && (s.workspace_key ?? "") !== copyWs) return false;
      if (!q) return true;
      return [s.title, s.workspace, s.workspace_path, s.id].some((v) =>
        (v ?? "").toLowerCase().includes(q),
      );
    });
  }, [copySrcSessions, copyWs, copyQuery]);

  /** 按空间分组的渲染块（分组顺序跟着 `copyWsOptions`）；平铺视图合成一块。 */
  const copyRenderGroups = useMemo(() => {
    if (!copyByWorkspace) {
      return [{ key: "__flat__", label: "", path: "", items: copyVisible }];
    }
    const map = new Map<
      string,
      { key: string; label: string; path: string; items: TraeSessionInfo[] }
    >();
    for (const s of copyVisible) {
      const key = s.workspace_key ?? "";
      const g = map.get(key);
      if (g) g.items.push(s);
      else
        map.set(key, {
          key,
          label: s.workspace || "（未归属）",
          path: s.workspace_path || "",
          items: [s],
        });
    }
    const order = new Map(copyWsOptions.map((w, i) => [w.key, i]));
    return [...map.values()].sort(
      (a, b) => (order.get(a.key) ?? 999) - (order.get(b.key) ?? 999) || a.label.localeCompare(b.label),
    );
  }, [copyByWorkspace, copyVisible, copyWsOptions]);

  function toggleCopy(id: string) {
    setCopySel((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  }

  /**
   * 可复制的会话 id（「无正文」的复制过去也是空壳，不参与全选）。
   *
   * 用户反馈：几百条会话一条条点不动 —— 全选必须只选**真能复制**的那些，
   * 否则一次全选就会带上一堆必然跳过的空会话，选完还得手动剔。
   *
   * ⚠️ 只算**当前可见**的行：筛选到某个空间后点全选，不该把别的空间也选上
   * （那会让「复制到目标账号」突然带上几百条没在眼前出现过的会话）。
   */
  const copyableIds = useMemo(
    () => copyVisible.filter((s) => (s.messages ?? 0) > 0).map((s) => s.id),
    [copyVisible],
  );
  const allCopyPicked = copyableIds.length > 0 && copyableIds.every((id) => copySel.has(id));
  const someCopyPicked = !allCopyPicked && copyableIds.some((id) => copySel.has(id));

  /** 全选 / 取消全选（只动可复制的那些，其它行的勾选状态保持原样）。 */
  function toggleAllCopy() {
    setCopySel((prev) => {
      if (allCopyPicked) {
        const next = new Set(prev);
        for (const id of copyableIds) next.delete(id);
        return next;
      }
      return new Set([...prev, ...copyableIds]);
    });
  }

  /**
   * 批量复制：同客户端跨账号 ⇒ src == dst == 当前 clientKey，只把目标账号 uid 传下去
   * （后端据此判定同库复制、生成新 id）。进度走 `trae-import-progress` 事件。
   */
  async function runCopy(move = false) {
    if (!clientKey || copySel.size === 0 || linkSrcUid === linkDstUid || copyBusy) return;
    const ids = Array.from(copySel);
    setCopyBusy(true);
    setCopyProgress([]);
    setCopyReport(null);
    try {
      const res = await api.traeImportRun(clientKey, clientKey, linkDstUid, ids);
      setCopyReport(res);
      setCopySel(new Set());
      toast.success(`已复制 ${res.verified_sessions} 个会话`, {
        description: `目标：${res.target_label} · 写入 ${res.copied_rows} 行 · 登记关联 ${res.linked ?? 0} 组 · ${res.relaunched ? "已自动重启客户端" : "客户端未自动重启"}`,
      });
      await loadLinks();

      // ── 迁移模式：复制成功后再删源会话 ──
      //
      // ⚠️ 为什么分成两步而不是后端一次做完：删除是**不可逆**动作，必须等复制**确实成功**
      // 之后再做（复制失败就绝不能动源）。两步的代价是中途失败会留下「副本已在、源还在」，
      // 那是可恢复的状态；反过来（先删后复制）失败就是数据丢失。
      if (move) {
        try {
          const del = await api.traeDeleteSessions(clientKey, ids);
          toast.success(`已迁移 ${res.verified_sessions} 个会话`, {
            description: `源账号的 ${ids.length} 条已删除 · ${del.backup.length > 0 ? "已整库备份" : "未开启写库前备份"}`,
          });
          await refresh(clientKey);
        } catch (cause) {
          // 复制成功但删除失败：**如实说清现状**，别让用户以为迁移完成了。
          toast.error("已复制，但源会话没删掉", {
            description: `副本已在目标账号；源账号这 ${ids.length} 条仍在。原因：${api.asError(cause)}`,
          });
        }
      }
    } catch (cause) {
      toast.error("复制失败", { description: api.asError(cause) });
    } finally {
      setCopyBusy(false);
    }
  }

  /** 点「复制」：勾了迁移就先问一句（删除不可逆），再走 `runCopy(true)`。 */
  function onCopyClick() {
    if (!moveSrc) {
      void runCopy();
      return;
    }
    setConfirmMove({
      title: "迁移会删除源会话",
      description: (
        <>
          先把这 <b>{copySel.size}</b> 条复制到目标账号，<b>成功后</b>再删除源账号里的同一批会话。
          删除前会整库备份（若设置里开着「写库前备份」），但删除本身不可撤销。
          如果复制失败，源会话一条都不会动。
        </>
      ),
      confirmLabel: "迁移",
      tone: "destructive",
      run: () => void runCopy(true),
    });
  }

  /** 只读检查：有多少会话的工程归属与关联表不一致。 */
  async function runHealCheck() {
    if (!clientKey || healBusy) return;
    setHealBusy("check");
    setHealReport("");
    try {
      const res = await api.traeFindMisalignedProjects(clientKey);
      if (res.count === 0) {
        setHealReport("检查完成：所有会话的工程归属都一致，无需修复。");
        toast.success("归属一致，无需修复");
      } else {
        setHealReport(
          `发现 ${res.count} 条归属不一致的会话（这些在 Trae 里可能删不掉、重启后复活）：` +
            res.sessions.map((s) => shortId(s.session_id)).join("、"),
        );
        toast.warning(`发现 ${res.count} 条归属不一致`);
      }
    } catch (cause) {
      setHealReport(`检查失败：${api.asError(cause)}`);
      toast.error("检查失败", { description: api.asError(cause) });
    } finally {
      setHealBusy(null);
    }
  }

  /** 一键修复：备份整库 → 对齐工程归属 → 增量回写 → 重启客户端。 */
  async function runHeal() {
    if (!clientKey || healBusy) return;
    setHealBusy("heal");
    setHealReport("");
    setCopyProgress([]);
    try {
      // ⓪ 先规范化关联表：把写成内部 id 的成员 uid 改回真实 uid，
      //    并合并「同一组里同一账号出现两次」的脏数据。
      //    ⚠️ 这一步不碰会话数据、不用停客户端，但**必须最先做**：
      //    关联表对不上，界面就判不出「已关联」，只会提示「新建副本」，
      //    于是每切一次号客户端里就多出一个新对话。
      let linkNote = "";
      try {
        const n = await api.traeNormalizeLinkStore(clientKey);
        if (n.renamed > 0 || n.merged > 0) {
          linkNote = `已规范 ${n.renamed} 条关联 uid、合并 ${n.merged} 条重复成员。`;
        }
      } catch (cause) {
        linkNote = `关联表规范化失败（跳过）：${api.asError(cause)}。`;
      }

      // ① 再把「project.user_id 写成本工具内部 id」的错位改回真实 uid。
      //    ⚠️ 必须先修这个：不修的话会话在客户端里根本看不到，
      //    后面「对齐工程归属」修了也没用（客户端压根不认那个账号）。
      let uidNote = "";
      try {
        const uidFix = await api.traeHealProjectUid(clientKey);
        if (uidFix.fixed > 0) {
          uidNote = `已修正 ${uidFix.fixed} 个工程的账号归属（涉及 ${uidFix.sessions.length} 条会话）。`;
        }
      } catch (cause) {
        // 这一步失败**不阻断**后面：工程归属对齐本身也能修一部分问题。
        uidNote = `账号归属修正失败（跳过）：${api.asError(cause)}。`;
      }

      // ② 再对齐工程归属（历史副本挂在源账号旧项目下那个老问题）。
      const res = await api.traeHealSessionProjects(clientKey);
      const msg =
        linkNote +
        uidNote +
        (res.fixed_sessions === 0
          ? "检查完成：没有需要修复的会话。"
          : `已修复 ${res.fixed_sessions} 条会话的工程归属` +
            (res.fixed_contexts > 0 ? `、${res.fixed_contexts} 条会话上下文` : "") +
            `。${res.relaunched ? "客户端已自动重启。" : "请手动启动客户端查看。"}`);
      setHealReport(msg);
      if (res.fixed_sessions === 0 && !uidNote.startsWith("已修正") && !linkNote.startsWith("已规范")) {
        toast.success("没有需要修复的会话");
      } else {
        toast.success("修复完成", { description: msg });
      }
      await refresh(clientKey);
    } catch (cause) {
      setHealReport(`修复失败：${api.asError(cause)}`);
      toast.error("修复失败", { description: api.asError(cause) });
    } finally {
      setHealBusy(null);
    }
  }

  /**
   * 同步差异：把较新一端的内容就地覆盖到较旧一端（**写库**，会重启客户端）。
   *
   * `direction` 指的是「以哪一端为准」：`sourceToTarget` = 把源的内容刷到目标，
   * `targetToSource` = 反过来。与界面上的「源更新 / 目标更新」徽章对应。
   */
  async function runSync(
    g: TraeLinkGroup,
    direction: "sourceToTarget" | "targetToSource",
  ) {
    if (!clientKey || syncBusy) return;
    const fromLabel = direction === "sourceToTarget" ? "源账号" : "目标账号";
    const toLabel = direction === "sourceToTarget" ? "目标账号" : "源账号";
    setSyncBusy(g.groupId);
    setCopyProgress([]);
    try {
      const res = await api.traeSessionSyncGroup(clientKey, g.groupId, direction);
      if ((res.failedCount ?? 0) > 0) {
        toast.warning("同步未完成", {
          description: res.failed.map((f) => f.error).join("；").slice(0, 300),
        });
      } else {
        toast.success("同步完成", {
          description:
            `已用${fromLabel}的内容覆盖${toLabel}（会话 id 保持 ${shortId(res.keptSid ?? "")}）` +
            ` · 重写 ${res.writtenRows} 行 · ${res.relaunched ? "客户端已自动重启" : "请手动启动客户端"}`,
        });
      }
      await loadLinks();
    } catch (cause) {
      toast.error("同步失败", { description: api.asError(cause) });
    } finally {
      setSyncBusy(null);
    }
  }

  /** 勾选「不再提示」：写进 localStorage，下次进页面直接静音。 */
  function muteDivergencePrompt() {
    writeStored(SK_DIVERGENCE_MUTED, "1");
    setDivergencePromptMuted(true);
  }

  return (
    <div className="mx-auto w-full max-w-6xl space-y-4 px-4 py-6">
      {/*
        顶部与 WorkBuddy 会话记录页**同一套骨架**（用户要求两边风格统一，以 WB 为准）：
        Card 包住「图标 + 标题 + 描述」，右侧一列放按钮组与读取时间。
        ⚠️ 改这里的结构时请同步 WB 页 —— 两边一旦分叉，用户会以为是两个不同的功能。
      */}
      <Card>
        <CardHeader className="flex flex-row items-start justify-between gap-4 space-y-0">
          <div className="space-y-1">
            <CardTitle className="flex items-center gap-2 text-base">
              <ScrollText className="size-4" />
              Trae 会话记录
            </CardTitle>
            <CardDescription>
              从客户端进程内存提取 SQLCipher 密钥并解密本地库，查看、导出会话包 / MD、彻底删除会话。
              删除前整库备份需在「设置 → 写库前整库备份」里开启（默认关闭）。
            </CardDescription>
          </div>
          <div className="flex shrink-0 flex-col items-end gap-1">
            <div className="flex items-center gap-2">
              <Button
                variant="outline"
                size="sm"
                onClick={askExportPack}
                disabled={busy || !status?.exists || !sessions?.length}
                title={
                  recordSel.size > 0
                    ? `只导出勾选的 ${recordSel.size} 个会话（可回灌，用于跨电脑迁移）`
                    : "导出成可回灌的会话包（zip 内含会话数据库 + 清单），用于跨电脑迁移；先勾选就只导那几条"
                }
              >
                <Archive className="size-4" />
                {recordSel.size > 0 ? `导出选中 (${recordSel.size})` : "导出会话包"}
              </Button>
              <Button
                variant="outline"
                size="sm"
                onClick={() => void openPackDialog()}
                disabled={busy}
                title="从会话包导入会话（跨电脑迁移用）"
              >
                <PackageOpen className="size-4" />
                导入会话包
              </Button>
            </div>
            <div className="flex items-center gap-2">
              <Button
                variant="outline"
                size="sm"
                onClick={() => clientKey && void refresh(clientKey)}
                disabled={busy}
                title="重新读取会话库"
              >
                <RefreshCw className={cn("size-4", loading && "animate-spin")} />
                刷新
              </Button>
              <Button
                variant="outline"
                size="sm"
                onClick={() => void onCleanup()}
                disabled={busy}
                title="清理工具产生的旧整库备份与可再生的解密快照，回收磁盘"
              >
                <HardDrive className="size-4" />
                清理工作文件
              </Button>
            </div>
            {loadedAt > 0 && (
              <span className="text-xs text-muted-foreground">
                {loading
                  ? "后台更新中…"
                  : `读取于 ${new Date(loadedAt).toLocaleTimeString("zh-CN", { hour12: false })}`}
              </span>
            )}
          </div>
        </CardHeader>
      </Card>

      {/* 导出目录提示（当前生效路径 + 打开 / 改目录）。
          ⚠️ 路径来自后端 `trae_export_dir`，它读的是「设置 → 数据目录」里的导出根，
          所以这里显示什么，文件就真写在哪里（别再本地拼 `~/.twin-switch/trae/export`）。 */}
      {exportDir ? (
        <div className="flex flex-wrap items-center gap-2 rounded-lg border bg-muted/40 px-3 py-2 text-xs text-muted-foreground">
          <span className="min-w-0 flex-1 break-all">
            导出目录：
            <code className="ml-1 font-mono">{exportDir}</code>
          </span>
          <Button
            variant="outline"
            size="sm"
            className="h-6 gap-1 px-2 text-xs"
            onClick={() => void api.traeRevealPath(exportDir)}
          >
            <FolderOpen className="size-3.5" />打开
          </Button>
          <Button
            variant="ghost"
            size="sm"
            className="h-6 gap-1 px-2 text-xs"
            onClick={() => navigate("/settings#data-paths")}
            title="到「设置 → 数据目录」把导出目录换到别的盘"
          >
            <FolderCog className="size-3.5" />改目录
          </Button>
        </div>
      ) : null}

      {/* 客户端选择：顺序只由后端排序决定（使用记忆 + 能不能跑起来）。
          ⚠️ 与首页共用 `<TraeClientSwitcher>` —— 顺序 /「常用」徽标 / 置灰规则，
          以及「已并入且本机跑不起来的客户端不进标签条」，都只有那一处实现。
          耗时写库期间整条禁用：切到一半换客户端会让进度与结果对不上。 */}
      <TraeClientSwitcher
        clients={clientOptions}
        value={clientKey}
        onChange={setClientKey}
        disabled={busy}
        label="Trae 客户端（会话记录）"
      />

      <Tabs value={tab} onValueChange={setTab}>
        <TabsList>
          <TabsTrigger value="records">会话记录</TabsTrigger>
          <TabsTrigger value="links">复制与关联</TabsTrigger>
          <TabsTrigger value="groups">关联会话</TabsTrigger>
        </TabsList>

        <TabsContent value="records" className="space-y-4">

      {error ? (
        <Alert variant="destructive">
          <AlertTriangle className="size-4" />
          <AlertTitle>加载失败</AlertTitle>
          <AlertDescription>{error}</AlertDescription>
        </Alert>
      ) : null}

      {/* 解密状态 */}
      {loading ? (
        <Skeleton className="h-24 rounded-xl" />
      ) : status ? (
        <Card>
          <CardHeader className="pb-2">
            <CardTitle className="flex items-center gap-2 text-base">
              <Database className="size-4" />
              解密库状态
              {status.exists ? (
                <Badge className="bg-emerald-500/15 text-emerald-600">已解密</Badge>
              ) : (
                <Badge variant="secondary">未解密</Badge>
              )}
            </CardTitle>
            <CardDescription className="break-all font-mono text-xs">{status.path}</CardDescription>
          </CardHeader>
          <CardContent className="space-y-3">
            {decryptHint ? (
              <p className="text-xs text-amber-600">
                已沿用上次的解密快照（{status.pages ?? 0} 页），列表可能不是最新：{decryptHint}
              </p>
            ) : null}
            {status.exists ? (
              <Collapsible open={tablesOpen} onOpenChange={setTablesOpen}>
                {/* 表清单默认收起：~180 张表的标签墙会占掉半屏，而它只在排查时才看得上。
                    收起时用一行摘要交代规模，需要时一键展开。 */}
                <div className="flex flex-wrap items-center gap-x-3 gap-y-1.5">
                  <span className="text-xs text-muted-foreground tabular-nums">
                    {status.tables.length} 张表 · {tableRows.toLocaleString("zh-CN")} 行
                  </span>
                  <CollapsibleTrigger asChild>
                    <Button variant="ghost" size="sm" className="h-7 gap-1 px-2 text-xs">
                      {tablesOpen ? (
                        <ChevronDown className="size-3.5" />
                      ) : (
                        <ChevronRight className="size-3.5" />
                      )}
                      {tablesOpen ? "收起明细" : "展开明细"}
                    </Button>
                  </CollapsibleTrigger>
                </div>
                <CollapsibleContent>
                  <div className="mt-2 flex max-h-60 flex-wrap gap-1.5 overflow-y-auto rounded-lg border bg-muted/30 p-2.5">
                    {status.tables.map((t) => (
                      <Badge key={t.name} variant="outline">
                        {t.name}：{t.count}
                      </Badge>
                    ))}
                  </div>
                </CollapsibleContent>
              </Collapsible>
            ) : (
              <Alert>
                <KeyRound className="size-4" />
                <AlertTitle>尚未解密</AlertTitle>
                <AlertDescription>
                  需要提取 SQLCipher 密钥。请先启动并登录 {selected?.label}，再执行一键解密。
                </AlertDescription>
              </Alert>
            )}
            <div className="flex flex-wrap items-center gap-2">
              <Button onClick={() => void onScanAndDecrypt()} disabled={busy}>
                {busy ? <Loader2 className="size-4 animate-spin" /> : <ScanSearch className="size-4" />}
                扫描密钥并解密
              </Button>
              <Button variant="outline" onClick={() => void onDecryptSaved()} disabled={busy}>
                用已存密钥解密
              </Button>
              {busy ? (
                <span className="flex items-center gap-1.5 text-xs text-muted-foreground">
                  <Loader2 className="size-3.5 animate-spin" />
                  {busyLabel || "处理中…"}
                </span>
              ) : null}
            </div>
            {decryptProgress.length ? (
              <pre className="max-h-40 overflow-auto rounded-lg bg-muted/60 p-3 text-xs leading-5 text-muted-foreground">
                {decryptProgress.join("\n")}
              </pre>
            ) : null}
          </CardContent>
        </Card>
      ) : null}

      {/* 会话列表 */}
      {!loading && status?.exists ? (
        <Card>
          {/* 工具栏与 WorkBuddy 会话记录页**同构**：第一行筛选、第二行视图切换 + 统计徽标。
              用户要求两边风格统一（以 WB 为准），所以这里不再用「标题 + 右侧塞满控件」的旧布局。
              Trae 侧没有「合并同标题」—— 它靠 groupId 精确关联，不靠标题猜，少这一个控件是功能差异。 */}
          <CardHeader className="space-y-2 pb-3">
            <div className="flex flex-wrap items-center gap-2">
              <span className="text-sm text-muted-foreground">账号</span>
              <select
                value={ownerFilter}
                onChange={(e) => setOwnerFilter(e.target.value)}
                className="h-9 min-w-[180px] rounded-md border border-input bg-background px-3 text-sm"
                title="按归属账号筛选"
              >
                <option value="">全部账号（{ownerOptions.length}）</option>
                {ownerOptions.map((o) => (
                  <option key={o} value={o}>
                    {o}
                  </option>
                ))}
              </select>

              {/* 搜索：标题/空间/id 本地即时筛，**正文**（提问 + 回答）走后端查库（防抖 400ms）。
                  两字起才查正文 —— 单字会把全库扫一遍且结果全是噪音。 */}
              <div className="relative">
                <Search className="pointer-events-none absolute top-1/2 left-2.5 size-4 -translate-y-1/2 text-muted-foreground" />
                <Input
                  value={query}
                  onChange={(e) => setQuery(e.target.value)}
                  placeholder="搜索标题 / 空间 / 会话 id / 对话内容"
                  className="h-9 w-[290px] pl-8 pr-8 text-sm"
                  title="标题与空间本地匹配；两个字符以上会同时搜索对话正文（提问与回答）"
                />
                {contentSearching ? (
                  <Loader2 className="absolute top-1/2 right-2 size-4 -translate-y-1/2 animate-spin text-muted-foreground" />
                ) : query ? (
                  <button
                    type="button"
                    title="清除搜索"
                    className="absolute top-1/2 right-2 -translate-y-1/2 text-muted-foreground"
                    onClick={() => setQuery("")}
                  >
                    <X className="size-4" />
                  </button>
                ) : null}
              </div>

              {/* 只看置顶：Trae 客户端里手动置顶的会话（`chat_session.is_pinned`）。 */}
              <Button
                size="sm"
                variant={pinnedOnly ? "default" : "outline"}
                className="h-9"
                aria-pressed={pinnedOnly}
                title="只显示在 Trae 客户端里置顶过的会话"
                onClick={() => setPinnedOnly((v) => !v)}
                data-action="pinned-only"
              >
                <Pin className="size-4" />
                只看置顶
                <span className="ml-1 tabular-nums opacity-70">
                  {(sessions ?? []).filter((s) => s.pinned).length}
                </span>
              </Button>

              {/* 工作空间筛选（数量与分组表头同源：都来自当前 sessions） */}
              <select
                value={wsFilter}
                onChange={(e) => setWsFilter(e.target.value)}
                className="h-9 max-w-[240px] rounded-md border border-input bg-background px-3 text-sm"
                title="按工作空间筛选"
              >
                <option value="">全部工作空间（{wsOptions.length}）</option>
                {wsOptions.map((w) => (
                  <option key={w.key} value={w.key}>
                    {w.label} · {w.count}
                  </option>
                ))}
              </select>
            </div>

            <div className="flex flex-wrap items-center gap-2">
              <span className="text-xs text-muted-foreground">
                {sessions
                  ? `共 ${sessions.length} 个会话，按最后活动倒序`
                  : "正在读取…"}
              </span>

              {/* 视图切换：按空间分组 / 平铺 */}
              <div className="ml-auto flex items-center gap-0.5 rounded-md border p-0.5">
                <button
                  type="button"
                  className={cn(
                    "flex items-center gap-1 rounded px-2 py-1 text-xs",
                    byWorkspace
                      ? "bg-muted font-medium text-foreground"
                      : "text-muted-foreground hover:bg-muted/60",
                  )}
                  onClick={() => setByWorkspace(true)}
                >
                  <Layers className="size-3.5" />
                  按空间
                </button>
                <button
                  type="button"
                  className={cn(
                    "flex items-center gap-1 rounded px-2 py-1 text-xs",
                    !byWorkspace
                      ? "bg-muted font-medium text-foreground"
                      : "text-muted-foreground hover:bg-muted/60",
                  )}
                  onClick={() => setByWorkspace(false)}
                >
                  <LayoutList className="size-3.5" />
                  平铺
                </button>
              </div>
              <Badge variant="secondary">
                {visibleSessions && sessions && visibleSessions.length !== sessions.length
                  ? `${visibleSessions.length} / ${sessions.length} 条`
                  : `${sessions?.length ?? 0} 条`}
              </Badge>
              {wsOptions.length > 0 && <Badge variant="outline">{wsOptions.length} 个空间</Badge>}
            </div>
          </CardHeader>
          <CardContent className="space-y-3">
            {visibleSessions && visibleSessions.length ? (
              // 列结构对齐 WorkBuddy 会话列表：勾选 / 标题 / 更新时间 / 正文 / 操作。
              // 归属账号、轮数、最后活动、创建时间都挪进详情弹窗（列表越干净越好扫）。
              // 列宽策略也照 WorkBuddy：**只给操作列定宽、标题列限上限**，其余自由伸缩 ——
              // 多给几个固定宽会让窄窗口下总宽下不来，操作按钮被挤出可视区。
              <div className="space-y-3">
                <div className="rounded-lg border border-border">
                  <Table>
                    <TableHeader>
                      <TableRow>
                        <TableHead className="w-10">
                          {/* 全选只作用于**当前可见**的行（筛选后看不见的行不该被顺手删掉）。 */}
                          <input
                            type="checkbox"
                            className="size-4 cursor-pointer align-middle"
                            aria-label="全选当前列表"
                            title="全选当前列表"
                            checked={allVisiblePicked}
                            ref={(el) => {
                              if (el) el.indeterminate = pickedSessions.length > 0 && !allVisiblePicked;
                            }}
                            onChange={toggleSelectAll}
                          />
                        </TableHead>
                        <TableHead>标题</TableHead>
                        <TableHead>更新时间</TableHead>
                        <TableHead>正文</TableHead>
                        <TableHead className="w-40 text-right">操作</TableHead>
                      </TableRow>
                    </TableHeader>
                    <TableBody>
                      {windowed.map((g) => (
                        <Fragment key={g.key}>
                          {/* 分组表头（只有「按空间」视图才画）。点一下 = 只看这个空间。 */}
                          {byWorkspace ? (
                            <TableRow className="bg-muted/50">
                              <TableCell colSpan={5} className="py-1.5">
                                <button
                                  type="button"
                                  className="flex w-full items-center gap-2 text-left"
                                  title="只看这个工作空间"
                                  onClick={() => setWsFilter(g.key)}
                                >
                                  <FolderOpen className="size-3.5 shrink-0 text-muted-foreground" />
                                  <span className="shrink-0 text-xs font-semibold">{g.label}</span>
                                  <Badge variant="secondary" className="shrink-0">
                                    {g.items.length}
                                  </Badge>
                                  <span className="truncate text-xs text-muted-foreground" title={g.path}>
                                    {g.path}
                                  </span>
                                </button>
                              </TableCell>
                            </TableRow>
                          ) : null}
                          {g.items.map((s) => (
                        <TableRow key={s.id} data-picked={recordSel.has(s.id) ? "1" : undefined}>
                          <TableCell className="w-10">
                            <input
                              type="checkbox"
                              className="size-4 cursor-pointer align-middle"
                              aria-label={`选择「${s.title || "无标题"}」`}
                              checked={recordSel.has(s.id)}
                              onChange={() => toggleRecordSel(s.id)}
                            />
                          </TableCell>
                          <TableCell className="max-w-[420px]">
                            <div className="flex items-center gap-1.5">
                              {/* 置顶标记：与 Trae 客户端一致，列表本来就把置顶排在最前 */}
                              {s.pinned ? (
                                <Pin
                                  className="size-3.5 shrink-0 text-primary"
                                  aria-label="已置顶"
                                />
                              ) : null}
                              <span className="truncate font-medium" title={s.title}>
                                {s.title || "（无标题）"}
                              </span>
                            </div>
                            <div className="flex items-center gap-1.5">
                              {!byWorkspace ? (
                                <span className="inline-flex shrink-0 items-center gap-1 rounded border px-1 py-0.5 text-[11px] text-muted-foreground">
                                  <FolderOpen className="size-3" />
                                  {s.workspace || "（未归属）"}
                                </span>
                              ) : null}
                              <span className="truncate font-mono text-[11px] text-muted-foreground">
                                {s.id}
                              </span>
                            </div>
                            {/* 正文命中：给一行预览 + 命中处数（一段就够了，多了行高会炸）。
                                只有关键词 ≥2 字时后端才会返回，所以平时这一行不占位。 */}
                            {contentHits.get(s.id) ? (
                              <div className="mt-0.5 flex items-start gap-1.5 text-[11px] text-muted-foreground">
                                <Badge variant="secondary" className="shrink-0">
                                  正文 {(contentHits.get(s.id)?.hits ?? 0) + " 处"}
                                </Badge>
                                <span
                                  className="min-w-0 truncate"
                                  title={(contentHits.get(s.id)?.items ?? [])
                                    .map((it) => `${
                                      it.role === "user" ? "提问" : "回答"}：${it.snippet}`)
                                    .join("\n")}
                                >
                                  {contentHits.get(s.id)?.items?.[0]
                                    ? `${
                                        contentHits.get(s.id)?.items[0].role === "user"
                                          ? "提问"
                                          : "回答"
                                      }：${contentHits.get(s.id)?.items[0].snippet}`
                                    : ""}
                                </span>
                              </div>
                            ) : null}
                          </TableCell>
                          <TableCell className="whitespace-nowrap text-xs text-muted-foreground">
                            {s.updated || "—"}
                          </TableCell>
                          <TableCell className="whitespace-nowrap text-xs text-muted-foreground">
                            {s.messages ? `${s.messages.toLocaleString("zh-CN")} 条` : "无正文"}
                          </TableCell>
                          <TableCell>
                            <div className="flex items-center justify-end gap-1">
                              {/* 「查看详情」已按要求换成**编辑会话**：点哪条就编哪条。
                                  编辑器里能看到的内容本来就和详情一样（左栏回合 / 右栏会话式正文），
                                  再单独留一个只读详情弹窗就是两个入口指向同一件事。 */}
                              <Button
                                size="sm"
                                variant="ghost"
                                onClick={() => {
                                  setEditSeed(s.id);
                                  setEditOpen(true);
                                }}
                                title="编辑这条会话（左栏回合 / 右栏会话式正文，可改任意字段、增删回合与消息）"
                              >
                                <Pencil className="size-4" />
                              </Button>
                              {/* 与 WorkBuddy 会话页同一套按钮、同一个顺序：
                                  编辑 → 查看 → 导出 → 删除。别单独调换其中两个。 */}
                              <Button
                                size="sm"
                                variant="ghost"
                                onClick={() => void openDetail(s)}
                                disabled={busy || detailBusy === s.id}
                                title="查看会话详情（只读：按回合列出提问 / 回答 / 工具调用次数，不碰库）"
                              >
                                {detailBusy === s.id ? (
                                  <Loader2 className="size-4 animate-spin" />
                                ) : (
                                  <Eye className="size-4" />
                                )}
                              </Button>
                              <Button size="sm" variant="ghost" onClick={() => void onExportSession(s)} disabled={busy} title="导出 MD">
                                <FileDown className="size-4" />
                              </Button>
                              <Button
                                size="sm"
                                variant="ghost"
                                className="text-destructive"
                                onClick={() => void openDelete([s])}
                                title="彻底删除（若已开启「写库前整库备份」则先备份一份）"
                              >
                                <Trash2 className="size-4" />
                              </Button>
                            </div>
                          </TableCell>
                        </TableRow>
                          ))}
                        </Fragment>
                      ))}
                    </TableBody>
                  </Table>
                  {/* 窗口化渲染的出口：还有没显示的就说清楚还剩多少，别让用户以为列表就这么多。 */}
                  {hiddenTotal > 0 ? (
                    <div className="flex items-center justify-center gap-2 border-t bg-muted/20 px-3 py-2 text-xs text-muted-foreground">
                      还有 {hiddenTotal.toLocaleString("zh-CN")} 条未显示
                      <Button
                        variant="outline"
                        size="sm"
                        onClick={() => setShownCount((n) => n + WINDOW_STEP)}
                      >
                        再显示 {Math.min(WINDOW_STEP, hiddenTotal)} 条
                      </Button>
                    </div>
                  ) : null}
                </div>

                {/* 批量操作条：有勾选才出现（与 WorkBuddy 会话列表同款）。 */}
                {pickedSessions.length > 0 ? (
                  <div className="flex flex-wrap items-center justify-between gap-2 rounded-md border bg-muted/40 px-3 py-2 text-sm">
                    <span>
                      已选 {pickedSessions.length} 个会话
                      {recordSel.size > pickedSessions.length ? (
                        <span className="ml-1 text-xs text-muted-foreground">
                          （另有 {recordSel.size - pickedSessions.length} 个被当前筛选藏起，已忽略）
                        </span>
                      ) : null}
                    </span>
                    <div className="flex items-center gap-2">
                      <Button
                        variant="outline"
                        size="sm"
                        onClick={askExportPack}
                        disabled={busy}
                        title={`把勾选的 ${pickedSessions.length} 条导出成可回灌的会话包（跨电脑迁移用）`}
                      >
                        <Archive className="size-4" />
                        导出所选
                      </Button>
                      <Button variant="ghost" size="sm" onClick={() => setRecordSel(new Set())} disabled={busy}>
                        取消选择
                      </Button>
                      <Button
                        variant="destructive"
                        size="sm"
                        disabled={busy}
                        onClick={() => void openDelete(pickedSessions)}
                        title="整批只做一趟：一次解密、一次回写、最多一份整库备份（取决于「写库前整库备份」开关）"
                      >
                        {busy ? <Loader2 className="size-4 animate-spin" /> : <Trash2 className="size-4" />}
                        删除所选
                      </Button>
                    </div>
                  </div>
                ) : null}
              </div>
            ) : (
              /* ⚠️「筛选后为空」与「本来就没有会话」必须长得不一样：前者给清除入口。 */
              <div className="space-y-2">
                <p className="text-sm text-muted-foreground">
                  {sessions?.length
                    ? `没有匹配的会话 —— 筛选后 0 条，该客户端共 ${sessions.length} 条。${
                        contentInfo
                          ? `（正文已扫 ${contentInfo.scanned.toLocaleString("zh-CN")} 条，${
                              contentInfo.elapsedMs
                            } ms）`
                          : ""
                      }`
                    : "解密库中没有会话记录。"}
                </p>
                {sessions?.length ? (
                  <Button
                    size="sm"
                    variant="outline"
                    onClick={() => {
                      setQuery("");
                      setWsFilter("");
                      setOwnerFilter("");
                      setPinnedOnly(false);
                    }}
                  >
                    清除搜索与筛选
                  </Button>
                ) : null}
              </div>
            )}
          </CardContent>
        </Card>
      ) : null}

      {/* 上次批量删除的结果（与 WorkBuddy 会话列表同款留存）。 */}
      {batchReport ? (
        <Card>
          <CardHeader className="pb-2">
            <CardTitle className="text-sm">上次批量删除结果</CardTitle>
          </CardHeader>
          <CardContent className="space-y-1 text-xs text-muted-foreground">
            <p>
              删除 {batchReport.count} 个会话 · 共 {batchReport.deleted_rows_total} 行 · 移入回收站{" "}
              {batchReport.sessions.reduce((n, s) => n + (s.moved_files ?? 0), 0)} 个文件
            </p>
            <p className="break-all">
              备份：
              {batchReport.backup.length
                ? batchReport.backup.join("、")
                : "未备份（「设置 → 写库前整库备份」已关闭）"}
            </p>
            <p className="break-all">回收站：{batchReport.trash_dirs.join("、") || "—"}（文件可还原）</p>
            <p>
              云端任务列表：已清 {batchReport.cloud.deleted} 条
              {batchReport.cloud.failed.length ? ` · 失败 ${batchReport.cloud.failed.length} 条` : ""}
              {batchReport.cloud.skipped.length
                ? ` · 跳过 ${batchReport.cloud.skipped.length} 条（无云端凭证）`
                : ""}
            </p>
            {batchReport.cloud.failed.length ? (
              <p className="text-destructive">
                {batchReport.cloud.failed
                  .slice(0, 3)
                  .map((f) => `${f.sessionId.slice(0, 8)}…：${f.error}`)
                  .join("；")}
              </p>
            ) : null}
            <p>{batchReport.relaunched ? "客户端已自动重启。" : "客户端未自动重启，可手动启动。"}</p>
          </CardContent>
        </Card>
      ) : null}

        </TabsContent>

        <TabsContent value="links" className="space-y-4">
          {linkAccounts.length < 2 ? (
            <Alert>
              <Link2Off className="size-4" />
              <AlertTitle>账号不足</AlertTitle>
              <AlertDescription>
                复制与关联需要在同一个客户端下<b>至少两个账号</b>（有登录凭据即可，
                目标账号还没有会话也没关系 —— 复制正是给它建会话）。
                当前只识别到 {linkAccounts.length} 个
                {linkAccounts.length === 1 ? `（${linkAccounts[0].label}）` : ""}
                ，请先在 {selected?.label ?? "Trae"} 里再登录一个账号。
                {unresolvedAccounts > 0 ? (
                  <>
                    {" "}
                    另有 {unresolvedAccounts} 个账号还没解析出 uid（账号库里存在，但登录态没读出来），
                    请切到该账号一次再回来。
                  </>
                ) : null}
              </AlertDescription>
            </Alert>
          ) : (
            <>

              <Card>
                <CardHeader className="pb-3">
                  <CardTitle className="text-base">会话复制</CardTitle>
                  <CardDescription>
                    把源账号勾选的会话以<b>新 id</b> 复制给目标账号：源账号数据一行不改，
                    副本正文里的会话 id 同步替换为新 id，复制成功后自动登记跨账号关联。
                  </CardDescription>
                </CardHeader>
                <CardContent className="space-y-3">
                  <div className="flex flex-wrap items-center gap-3">
                    <label className="flex items-center gap-2 text-sm">
                      <span className="text-muted-foreground">源账号</span>
                      <select
                        value={linkSrcUid}
                        onChange={(e) => {
                          setLinkSrcUid(e.target.value);
                          setCopySel(new Set());
                          // 空间筛选跟着源账号走：留着上一个账号的空间键，
                          // 新账号下多半不存在，表格会直接空掉（看着像「这个账号没会话」）。
                          setCopyWs("");
                        }}
                        className="h-8 max-w-56 rounded-md border border-border bg-background px-2 text-xs"
                      >
                        {linkAccounts.map((a) => (
                          <option key={a.uid} value={a.uid}>
                            {a.label}（{a.count} 条会话）
                          </option>
                        ))}
                      </select>
                    </label>
                    <span className="text-muted-foreground">→</span>
                    <label className="flex items-center gap-2 text-sm">
                      <span className="text-muted-foreground">目标账号</span>
                      <select
                        value={linkDstUid}
                        onChange={(e) => {
                          setLinkDstUid(e.target.value);
                          setCopySel(new Set());
                        }}
                        className="h-8 max-w-56 rounded-md border border-border bg-background px-2 text-xs"
                      >
                        {linkAccounts.map((a) => (
                          <option key={a.uid} value={a.uid}>
                            {a.label}（{a.count === 0 ? "还没有会话" : `${a.count} 条会话`}）
                          </option>
                        ))}
                      </select>
                    </label>
                    <Button
                      variant="outline"
                      size="sm"
                      className="ml-auto"
                      onClick={() => void loadLinks()}
                      disabled={linksLoading || linkSrcUid === linkDstUid}
                    >
                      {linksLoading ? (
                        <Loader2 className="size-4 animate-spin" />
                      ) : (
                        <RefreshCw className="size-4" />
                      )}
                      刷新
                    </Button>
                  </div>

                  {/* 多目标复制（对齐 WorkBuddy 的「复制到多个账号」）：与单目标并列，互不影响。 */}
                  <div className="flex flex-wrap items-center gap-2 rounded-md border bg-muted/30 px-3 py-2">
                    <span className="text-xs text-muted-foreground">复制到多个账号：</span>
                    {linkAccounts
                      .filter((a) => a.uid !== linkSrcUid)
                      .map((a) => (
                        <label key={a.uid} className="flex items-center gap-1.5 text-xs">
                          <input
                            type="checkbox"
                            className="size-3.5"
                            checked={copyDstSel.has(a.uid)}
                            disabled={copyBusy}
                            onChange={() => toggleCopyDst(a.uid)}
                          />
                          {a.label}
                        </label>
                      ))}
                    <Button
                      size="sm"
                      variant="outline"
                      className="ml-auto"
                      disabled={
                        copyBusy ||
                        copySel.size === 0 ||
                        Array.from(copyDstSel).filter((u) => u !== linkSrcUid).length === 0
                      }
                      onClick={() => void runCopyMulti()}
                      title="把勾选的会话复制给所有已勾选的目标账号（每个目标独立成败）"
                    >
                      {copyBusy ? (
                        <Loader2 className="size-4 animate-spin" />
                      ) : (
                        <Copy className="size-4" />
                      )}
                      复制到所选
                      {copyDstSel.size > 0 ? `（${copyDstSel.size}）` : ""}
                    </Button>
                  </div>

                  {linkSrcUid === linkDstUid && (
                    <Alert>
                      <AlertTriangle className="size-4" />
                      <AlertTitle>源账号与目标账号相同</AlertTitle>
                      <AlertDescription>请选择一个不同的目标账号。</AlertDescription>
                    </Alert>
                  )}

                  {/* 搜索 + 空间筛选 + 视图切换：与 WorkBuddy「复制与关联」**逐项对齐**
                      （同一套 Input / 同一组图标 / 同一种切换按钮），不做自创样式。 */}
                  <div className="flex flex-wrap items-center gap-2">
                    <div className="relative">
                      <Search className="pointer-events-none absolute top-1/2 left-2 size-3.5 -translate-y-1/2 text-muted-foreground" />
                      <Input
                        value={copyQuery}
                        onChange={(e) => setCopyQuery(e.target.value)}
                        placeholder="搜索标题 / 工作空间 / 会话 id"
                        className="h-9 w-[230px] pl-7 pr-7 text-sm"
                      />
                      {copyQuery ? (
                        <button
                          type="button"
                          title="清除搜索"
                          className="absolute top-1/2 right-1.5 -translate-y-1/2 text-muted-foreground"
                          onClick={() => setCopyQuery("")}
                        >
                          <X className="size-3.5" />
                        </button>
                      ) : null}
                    </div>

                    <select
                      value={copyWs}
                      onChange={(e) => setCopyWs(e.target.value)}
                      className="h-9 max-w-[220px] rounded-md border border-input bg-background px-2 text-sm"
                      title="按工作空间筛选"
                    >
                      <option value="">全部工作空间（{copyWsOptions.length}）</option>
                      {copyWsOptions.map((w) => (
                        <option key={w.key} value={w.key}>
                          {w.label} · {w.count}
                        </option>
                      ))}
                    </select>

                    <div className="flex items-center gap-0.5 rounded-md border p-0.5">
                      <button
                        type="button"
                        className={cn(
                          "flex items-center gap-1 rounded px-1.5 py-0.5 text-xs",
                          copyByWorkspace
                            ? "bg-muted font-medium"
                            : "text-muted-foreground hover:bg-muted/60",
                        )}
                        onClick={() => setCopyByWorkspace(true)}
                      >
                        <Layers className="size-3" />
                        按空间
                      </button>
                      <button
                        type="button"
                        className={cn(
                          "flex items-center gap-1 rounded px-1.5 py-0.5 text-xs",
                          !copyByWorkspace
                            ? "bg-muted font-medium"
                            : "text-muted-foreground hover:bg-muted/60",
                        )}
                        onClick={() => setCopyByWorkspace(false)}
                      >
                        <LayoutList className="size-3" />
                        平铺
                      </button>
                    </div>

                    {(copyQuery || copyWs) && (
                      <span className="text-xs text-muted-foreground">
                        {copyVisible.length} / {copySrcSessions.length} 条
                      </span>
                    )}
                  </div>

                  {copySrcSessions.length === 0 ? (
                    <p className="py-4 text-center text-sm text-muted-foreground">
                      该账号名下没有会话可复制
                    </p>
                  ) : (
                    <div
                      className={cn(
                        "overflow-auto rounded-md border",
                        // 与 WorkBuddy 同一条口径：关联卡片收起时把腾出的高度给列表，
                        // 展开时回到 20rem。用 vh 不写死像素，窗口大小不同也不会有半屏空白。
                        linkOpen ? "max-h-80" : "max-h-[max(20rem,calc(100vh-24rem))]",
                      )}
                    >
                      <table className="w-full text-sm">
                        <thead className="sticky top-0 border-b bg-muted/40 text-xs text-muted-foreground">
                          <tr>
                            <th className="w-10 px-3 py-2">
                              {/* 全选框：只选「可复制」的会话，半选态表示部分勾选 */}
                              <input
                                type="checkbox"
                                className="size-4 cursor-pointer disabled:cursor-not-allowed"
                                aria-label={allCopyPicked ? "取消全选" : "全选可复制的会话"}
                                title={
                                  allCopyPicked
                                    ? `取消全选（${copyableIds.length} 条可复制）`
                                    : `全选可复制的 ${copyableIds.length} 条`
                                }
                                disabled={copyableIds.length === 0 || copyBusy}
                                checked={allCopyPicked}
                                ref={(el) => {
                                  if (el) el.indeterminate = someCopyPicked;
                                }}
                                onChange={toggleAllCopy}
                              />
                            </th>
                            <th className="px-3 py-2 text-left font-medium">会话</th>
                            <th className="px-3 py-2 text-left font-medium">工作空间</th>
                            <th className="w-32 px-3 py-2 text-left font-medium">复制状态</th>
                          </tr>
                        </thead>
                        <tbody>
                          {copyRenderGroups.map((g) => (
                            <Fragment key={g.key}>
                              {/* 分组表头（只有「按空间」视图才画）。点一下 = 只看这个空间。
                                  样式与 WorkBuddy 复制页的分组行逐项一致。 */}
                              {copyByWorkspace ? (
                                <tr className="bg-muted/50">
                                  <td colSpan={4} className="px-3 py-1.5">
                                    <button
                                      type="button"
                                      className="flex w-full items-center gap-2 text-left"
                                      title="只看这个工作空间"
                                      onClick={() => setCopyWs(g.key)}
                                    >
                                      <FolderOpen className="size-3.5 shrink-0 text-muted-foreground" />
                                      <span className="shrink-0 text-xs font-semibold">
                                        {g.label}
                                      </span>
                                      <Badge variant="secondary" className="shrink-0">
                                        {g.items.length}
                                      </Badge>
                                      <span
                                        className="truncate text-xs text-muted-foreground"
                                        title={g.path}
                                      >
                                        {g.path}
                                      </span>
                                    </button>
                                  </td>
                                </tr>
                              ) : null}
                              {g.items.map((s) => {
                                const disabled = !s.messages;
                                return (
                                  <tr
                                    key={s.id}
                                    className="border-b last:border-0 hover:bg-muted/30"
                                  >
                                    <td className="px-3 py-2">
                                      <input
                                        type="checkbox"
                                        className="size-4"
                                        disabled={disabled}
                                        checked={copySel.has(s.id)}
                                        onChange={() => toggleCopy(s.id)}
                                      />
                                    </td>
                                    <td className="max-w-[420px] px-3 py-2">
                                      <div className="truncate font-medium" title={s.title}>
                                        {s.title || "(无标题)"}
                                      </div>
                                      <div className="truncate text-xs text-muted-foreground">
                                        {s.updated} · {s.messages.toLocaleString("zh-CN")} 条
                                      </div>
                                    </td>
                                    <td className="max-w-[240px] px-3 py-2">
                                      <div
                                        className="truncate text-xs text-muted-foreground"
                                        title={s.workspace_path}
                                      >
                                        {s.workspace || "（未归属）"}
                                      </div>
                                    </td>
                                    <td className="px-3 py-2 text-xs">
                                      {!s.messages ? (
                                        <span className="text-muted-foreground">无正文</span>
                                      ) : (
                                        <span className="text-muted-foreground">可复制</span>
                                      )}
                                    </td>
                                  </tr>
                                );
                              })}
                            </Fragment>
                          ))}
                          {/* 筛选后 0 条：要在**表格里**说，别把表格整个撤掉 ——
                              撤掉的话筛选框会跟着消失，用户连「改回来」的地方都找不到。 */}
                          {copyVisible.length === 0 ? (
                            <tr>
                              <td
                                colSpan={4}
                                className="px-3 py-8 text-center text-xs text-muted-foreground"
                              >
                                {copyQuery.trim()
                                  ? `没有匹配「${copyQuery.trim()}」的会话 —— 筛选后 0 条，该账号共 ${copySrcSessions.length} 条。`
                                  : "这个工作空间下没有会话。"}
                              </td>
                            </tr>
                          ) : null}
                        </tbody>
                      </table>
                    </div>
                  )}

                  <div className="flex flex-wrap items-center gap-x-3 gap-y-2 rounded-md border bg-muted/40 px-3 py-2 text-sm">
                    <span>已选 {copySel.size} 个会话</span>
                    <button
                      type="button"
                      onClick={toggleAllCopy}
                      disabled={copyableIds.length === 0 || copyBusy}
                      className="text-xs text-primary underline-offset-2 hover:underline disabled:cursor-not-allowed disabled:text-muted-foreground disabled:no-underline"
                    >
                      {allCopyPicked ? "取消全选" : `全选可复制的 ${copyableIds.length} 条`}
                    </button>
                    {/* 迁移模式：复制成功后删掉源会话（「搬走」而不是「留一份」）。 */}
                    <label
                      className="flex cursor-pointer items-center gap-1.5 text-xs text-muted-foreground"
                      title="复制到目标账号后删除源账号里的同一批会话（不可撤销，删除前会整库备份）"
                    >
                      <input
                        type="checkbox"
                        className="size-3.5 accent-destructive"
                        checked={moveSrc}
                        disabled={copyBusy}
                        onChange={(e) => setMoveSrc(e.target.checked)}
                      />
                      迁移（删源）
                    </label>
                    <Button
                      size="sm"
                      className="ml-auto"
                      disabled={
                        copyBusy || copySel.size === 0 || linkSrcUid === linkDstUid
                      }
                      onClick={onCopyClick}
                    >
                      {copyBusy ? (
                        <Loader2 className="size-4 animate-spin" />
                      ) : (
                        <Copy className="size-4" />
                      )}
                      {moveSrc ? "迁移到目标账号" : "复制到目标账号"}
                    </Button>
                  </div>

                  {copyProgress.length > 0 && (
                    <div className="max-h-40 overflow-auto rounded-md border bg-muted/30 p-3 font-mono text-xs text-muted-foreground">
                      {copyProgress.map((line, i) => (
                        <div key={i}>{line}</div>
                      ))}
                    </div>
                  )}

                  {copyReport && (
                    <Alert>
                      <Copy className="size-4" />
                      <AlertTitle>复制完成</AlertTitle>
                      <AlertDescription>
                        目标：{copyReport.target_label} · 写入 {copyReport.copied_rows} 行 ·
                        校验 {copyReport.verified_sessions} 个会话 · 登记关联{" "}
                        {copyReport.linked ?? 0} 组 ·{" "}
                        {copyReport.relaunched ? "已自动重启客户端" : "客户端未自动重启"}
                        {copyReport.skipped.length > 0 && ` · 跳过 ${copyReport.skipped.length} 个`}
                      </AlertDescription>
                    </Alert>
                  )}
                </CardContent>
              </Card>

              {linkSrcUid === linkDstUid ? (
                <Alert>
                  <AlertTriangle className="size-4" />
                  <AlertDescription>源账号与目标账号相同，请选择不同的两个账号。</AlertDescription>
                </Alert>
              ) : (
                <Card>
                  <CardHeader className="pb-3">
                    <div className="flex items-start justify-between gap-3">
                      <div className="min-w-0 space-y-1.5">
                        <CardTitle className="text-base">跨账号关联</CardTitle>
                        <CardDescription>
                          复制过的会话会自动登记成一个关联组。复制之后两端各自继续聊天会
                          <b>分叉</b>，这里会标出「源更新 / 目标更新」，并可<b>就地同步</b>
                          （覆盖内容但保持会话 id 不变）。
                          {linkOpen
                            ? null
                            : "（默认收起：关联组列表点右侧「展开」查看）"}
                        </CardDescription>
                      </div>
                      <div className="flex shrink-0 items-center gap-2">
                        {!linkOpen && (links?.groups.length ?? 0) > 0 ? (
                          <span className="rounded-full border bg-muted/50 px-2 py-0.5 text-[11px] text-muted-foreground">
                            {links?.groups.length} 组
                          </span>
                        ) : null}
                        <Button
                          variant="outline"
                          size="sm"
                          aria-expanded={linkOpen}
                          title={linkOpen ? "收起跨账号关联" : "展开跨账号关联"}
                          onClick={() => setLinkOpen((v) => !v)}
                        >
                          <ChevronDown
                            className={cn("size-4 transition-transform", linkOpen && "rotate-180")}
                          />
                          {linkOpen ? "收起" : "展开"}
                        </Button>
                      </div>
                    </div>
                  </CardHeader>
                  {linkOpen ? (
                  <CardContent className="space-y-3">
                    {/* ── 全账号互通（与 WorkBuddy 会话记录页同位：跨账号关联卡展开后的第一块）──
                        把本机所有会话补一份到其它账号并登记关联；开关落 settings.json，
                        切号流程自己会问后端，页面关着也生效。 */}
                    <div className="rounded-lg border bg-muted/30 px-3 py-3">
                      <div className="flex flex-wrap items-start justify-between gap-3">
                        <div className="min-w-0">
                          <div className="text-sm font-medium">全账号互通</div>
                          <p className="mt-1 text-xs text-muted-foreground">
                            把本机所有会话补一份到其它账号，并登记成关联组 —— 之后任意账号登录都能看到
                            同一批会话。已同步过的不会重复复制；在某个账号里主动删掉的副本不会被自动恢复。
                          </p>
                        </div>
                        <div className="flex shrink-0 flex-wrap items-center gap-2">
                          <Button
                            size="sm"
                            onClick={() => void runLinkAll()}
                            disabled={linkAllBusy || linkPreview?.ok === false}
                          >
                            {linkAllBusy ? (
                              <Loader2 className="size-4 animate-spin" />
                            ) : (
                              <Link2 className="size-4" />
                            )}
                            一键互相关联
                          </Button>
                          <Button
                            size="sm"
                            variant="outline"
                            onClick={() => void runLinkExisting()}
                            disabled={linkAllBusy || linkPreview?.ok === false}
                            title="只登记「同一段对话已有副本」，0 字节、不碰会话库，客户端开着也能用"
                          >
                            仅登记已有副本
                          </Button>
                          <Button
                            size="sm"
                            variant="ghost"
                            onClick={() => void loadLinkPreview()}
                            disabled={linkAllBusy}
                          >
                            <RefreshCw className="size-4" />
                            刷新预览
                          </Button>
                        </div>
                      </div>
                      {linkPreview?.ok === false && (
                        <p className="mt-2 text-xs text-destructive">{linkPreview.error}</p>
                      )}
                      {linkPreview?.reason && (
                        <p className="mt-2 text-xs text-muted-foreground">{linkPreview.reason}</p>
                      )}
                      {linkPreview && linkPreview.ok !== false && !linkPreview.reason && (
                        <p className="mt-2 text-xs text-muted-foreground">
                          {(linkPreview.planned ?? 0) > 0 ? (
                            <>
                              将复制 {linkPreview.planned} 个副本
                              {(linkPreview.byTarget?.length ?? 0) > 0 &&
                                `（${linkPreview.byTarget?.map((t) => `${t.label} ${t.count} 个`).join(" · ")}）`}
                              {(linkPreview.adopted ?? 0) > 0 &&
                                `；另 ${linkPreview.adopted} 组已有副本只需登记`}
                            </>
                          ) : (linkPreview.adopted ?? 0) > 0 ? (
                            <>
                              {linkPreview.adopted} 组已有副本只需登记，不会复制新副本
                            </>
                          ) : (
                            "没有需要补的会话"
                          )}
                          {(linkPreview.alreadyThere ?? 0) > 0 &&
                            `；${linkPreview.alreadyThere} 个已在别的关联组，未改动`}
                          {(linkPreview.noBody ?? 0) > 0 && `；${linkPreview.noBody} 个无正文，跳过`}
                        </p>
                      )}
                      {linkPreview?.clientRunning && (
                        <p className="mt-1 text-xs text-amber-600">
                          Trae 正在运行 —— 一键互通要写会话库，请先退出（用本工具切号时会自动关它）
                        </p>
                      )}

                      <label className="mt-3 flex cursor-pointer items-start gap-2.5 border-t pt-3">
                        <input
                          type="checkbox"
                          className="mt-0.5"
                          checked={autoLinkTrae ?? false}
                          disabled={autoLinkTrae === null}
                          onChange={(e) => void toggleAutoLinkTrae(e.target.checked)}
                        />
                        <span className="min-w-0">
                          <span className="text-sm font-medium">切换账号时自动同步所有账号</span>
                          <span className="mt-0.5 block text-xs text-muted-foreground">
                            开启后每次切号（Trae 已关闭、还没重启的那一刻）自动同步
                            <b className="font-medium text-foreground">之后新产生的会话</b>
                            —— 历史存量请先用上面的「一键互相关联」补齐一次。这一步会写会话库，默认关闭。
                            {autoLinkTrae === null && (
                              <span className="text-destructive">
                                {" "}
                                （设置读取失败，开关不可用 —— 这不是「已关闭」）
                              </span>
                            )}
                          </span>
                        </span>
                      </label>

                      {linkAllReport && (
                        <div className="mt-3 space-y-1 border-t pt-3 text-xs text-muted-foreground">
                          {linkAllReport.notNeeded ? (
                            <p>{linkAllReport.reason || "没有需要补的会话"}</p>
                          ) : (
                            <>
                              {(linkAllReport.copied ?? 0) > 0 && (
                                <p>本次复制 {linkAllReport.copied} 个副本</p>
                              )}
                              {(linkAllReport.adopted ?? 0) > 0 && (
                                <p>
                                  登记 {linkAllReport.adopted} 组已有副本
                                  （目标账号本来就有同一段对话，没有复制）
                                </p>
                              )}
                              {(linkAllReport.alreadyThere ?? 0) > 0 && (
                                <p>
                                  {linkAllReport.alreadyThere} 个账号的同内容副本已属于别的关联组，未改动
                                </p>
                              )}
                              {(linkAllReport.byTarget?.length ?? 0) > 0 && (
                                <p>
                                  {linkAllReport.byTarget
                                    ?.map((t) => `${t.label} ${t.count} 个`)
                                    .join(" · ")}
                                </p>
                              )}
                              {(linkAllReport.noBody ?? 0) > 0 && (
                                <p>{linkAllReport.noBody} 个会话没有正文，未复制</p>
                              )}
                              {(linkAllReport.noTitle ?? 0) > 0 && (
                                <p>{linkAllReport.noTitle} 个会话没有标题，无法判定为同一段对话</p>
                              )}
                              {(linkAllReport.failedCount ?? 0) > 0 && (
                                <p className="text-destructive">
                                  {linkAllReport.failedCount} 个账号写入失败：{linkAllReport.reason}
                                </p>
                              )}
                            </>
                          )}
                          {linkAllReport.restartError && (
                            <p className="text-amber-600">{linkAllReport.restartError}</p>
                          )}
                        </div>
                      )}
                    </div>

                    {linksLoading && !links ? (
                      <Skeleton className="h-24 rounded-lg" />
                    ) : links?.error ? (
                      <Alert variant="destructive">
                        <AlertTriangle className="size-4" />
                        <AlertDescription>{links.error}</AlertDescription>
                      </Alert>
                    ) : !links || links.groups.length === 0 ? (
                      <p className="py-4 text-center text-sm text-muted-foreground">
                        这两个账号之间还没有关联记录
                      </p>
                    ) : (
                      <div className="overflow-x-auto rounded-md border">
                        <table className="w-full text-sm">
                          <thead className="border-b bg-muted/40 text-xs text-muted-foreground">
                            <tr>
                              <th className="px-3 py-2 text-left font-medium">会话</th>
                              <th className="w-44 px-3 py-2 text-left font-medium">状态</th>
                              <th className="w-36 px-3 py-2 text-left font-medium">源副本</th>
                              <th className="w-36 px-3 py-2 text-left font-medium">目标副本</th>
                              <th className="w-24 px-3 py-2 text-right font-medium">操作</th>
                            </tr>
                          </thead>
                          <tbody>
                            {links.groups.map((g) => {
                              const v = VERDICT[g.verdict] ?? VERDICT.gone;
                              const dv = g.divergence ? DIVERGENCE[g.divergence] : undefined;
                              const syncing = syncBusy === g.groupId;
                              // 数据自检：写坏的副本在客户端里**渲染不出来**。
                              // 它与「分叉」正交 —— 两端条数可能完全相等，分叉徽章不亮，
                              // 用户就卡在「同步过了，客户端还是显示不全」。
                              const srcIssues = g.source.integrity ?? [];
                              const tgtIssues = g.target.integrity ?? [];
                              const broken =
                                g.broken ?? (srcIssues.length > 0 || tgtIssues.length > 0);
                              const brokenHint = [
                                srcIssues.length > 0
                                  ? `源账号：${srcIssues.join("；")}`
                                  : "",
                                tgtIssues.length > 0
                                  ? `目标账号：${tgtIssues.join("；")}`
                                  : "",
                              ]
                                .filter(Boolean)
                                .join("\n");
                              return (
                                <tr key={g.groupId} className="border-b last:border-0">
                                  <td className="max-w-[300px] px-3 py-2">
                                    <div className="truncate font-medium" title={String(g.title ?? "")}>
                                      {(g.title as string) || "(无标题)"}
                                    </div>
                                    <div className="truncate font-mono text-xs text-muted-foreground">
                                      {shortId(g.source.sessionId)}
                                    </div>
                                  </td>
                                  <td className="px-3 py-2">
                                    <div className="flex flex-wrap items-center gap-1">
                                      <span className={cn("inline-block whitespace-nowrap rounded border px-2 py-0.5 text-xs", v.tone)}>
                                        {v.label}
                                      </span>
                                      {/* 分叉徽章：两端都在时才有意义；`none`/`unknown` 不显示（不给错误暗示）。 */}
                                      {dv && g.verdict === "linked" && (
                                        <span
                                          className={cn("inline-block whitespace-nowrap rounded border px-2 py-0.5 text-xs", dv.tone)}
                                          title={dv.hint}
                                        >
                                          {dv.label}
                                        </span>
                                      )}
                                      {broken && (
                                        <span
                                          className="inline-block whitespace-nowrap rounded border border-destructive/30 bg-destructive/10 px-2 py-0.5 text-xs text-destructive"
                                          title={brokenHint}
                                        >
                                          副本数据错位
                                        </span>
                                      )}
                                    </div>
                                  </td>
                                  <td className="px-3 py-2 text-xs text-muted-foreground">
                                    {g.source.alive ? (
                                      <>
                                        <div>{g.source.updated || "—"}</div>
                                        <div className="text-[11px]">
                                          {typeof g.source.messages === "number"
                                            ? `${g.source.messages.toLocaleString("zh-CN")} 条`
                                            : "—"}
                                        </div>
                                        {srcIssues.length > 0 && (
                                          <div
                                            className="text-[11px] text-destructive"
                                            title={srcIssues.join("\n")}
                                          >
                                            ⚠️ {srcIssues.join("；")}
                                          </div>
                                        )}
                                      </>
                                    ) : (
                                      "已失效"
                                    )}
                                  </td>
                                  <td className="px-3 py-2 text-xs text-muted-foreground">
                                    {g.target.alive ? (
                                      <>
                                        <div>{g.target.updated || "—"}</div>
                                        <div className="text-[11px]">
                                          {typeof g.target.messages === "number"
                                            ? `${g.target.messages.toLocaleString("zh-CN")} 条`
                                            : "—"}
                                        </div>
                                        {tgtIssues.length > 0 && (
                                          <div
                                            className="text-[11px] text-destructive"
                                            title={tgtIssues.join("\n")}
                                          >
                                            ⚠️ {tgtIssues.join("；")}
                                          </div>
                                        )}
                                      </>
                                    ) : (
                                      "无副本"
                                    )}
                                  </td>
                                  <td className="px-3 py-2">
                                    <div className="flex items-center justify-end gap-1">
                                      {/* 已分叉 ⇒ 提供「以某一端为准」的同步按钮（写库、会重启客户端）。
                                          ⚠️ 副本**数据错位**时也必须给：错位时两端条数可能完全相等
                                          （分叉判据失效），智能按钮不亮用户就**无法自救**。 */}
                                      {g.canRebuild && (g.divergence === "sourceAhead" || broken) && (
                                        <Button
                                          variant="ghost"
                                          size="sm"
                                          disabled={syncBusy !== null}
                                          title={
                                            broken
                                              ? "用源账号的内容重建目标副本（修复数据错位，会话 id 不变）"
                                              : "用源账号的内容覆盖目标账号（会话 id 不变）"
                                          }
                                          onClick={() => void runSync(g, "sourceToTarget")}
                                        >
                                          {syncing ? (
                                            <Loader2 className="size-4 animate-spin" />
                                          ) : (
                                            <ArrowRight className="size-4" />
                                          )}
                                        </Button>
                                      )}
                                      {g.canRebuild && (g.divergence === "targetAhead" || broken) && (
                                        <Button
                                          variant="ghost"
                                          size="sm"
                                          disabled={syncBusy !== null}
                                          title={
                                            broken
                                              ? "用目标账号的内容重建源副本（修复数据错位，会话 id 不变）"
                                              : "用目标账号的内容覆盖源账号（会话 id 不变）"
                                          }
                                          onClick={() => void runSync(g, "targetToSource")}
                                        >
                                          {syncing ? (
                                            <Loader2 className="size-4 animate-spin" />
                                          ) : (
                                            <ArrowLeft className="size-4" />
                                          )}
                                        </Button>
                                      )}
                                      <Button
                                        variant="ghost"
                                        size="sm"
                                        title="解除关联（只删记录，不动会话数据）"
                                        onClick={() => void unlink(g)}
                                      >
                                        <Link2Off className="size-4" />
                                      </Button>
                                    </div>
                                  </td>
                                </tr>
                              );
                            })}
                          </tbody>
                        </table>
                      </div>
                    )}
                    {links?.storePath && (
                      <p className="text-xs text-muted-foreground">
                        关联记录：{links.storePath}（只删记录，不动会话数据）
                      </p>
                    )}
                  </CardContent>
                  ) : null}
                </Card>
              )}

              {/* 工程归属自愈：早前版本的同库复制漏改 session_project.project_id，
                  副本被挂在源账号的旧项目下 ⇒ 在 Trae 客户端里删不掉、重启后记录复活。
                  复制逻辑已修，这里负责把**历史副本**的脏数据一次清干净。 */}
              <Card>
                <CardHeader className="pb-3">
                  <CardTitle className="text-base">副本工程归属自愈</CardTitle>
                  <CardDescription>
                    检查副本记录的项目归属是否与其所属账号一致。不一致会导致在 Trae
                    客户端里删不掉、重启后记录又出现。
                  </CardDescription>
                </CardHeader>
                <CardContent className="space-y-3">
                  <div className="flex flex-wrap items-center gap-2">
                    <Button
                      variant="outline"
                      size="sm"
                      disabled={healBusy !== null || !clientKey}
                      onClick={() => void runHealCheck()}
                    >
                      {healBusy === "check" ? (
                        <Loader2 className="size-4 animate-spin" />
                      ) : (
                        <Search className="size-4" />
                      )}
                      检查归属
                    </Button>
                    <Button
                      size="sm"
                      disabled={healBusy !== null || !clientKey}
                      title="会（视「写库前整库备份」开关）备份整库后回写，并自动重启客户端"
                      onClick={() => void runHeal()}
                    >
                      {healBusy === "heal" ? (
                        <Loader2 className="size-4 animate-spin" />
                      ) : (
                        <Wrench className="size-4" />
                      )}
                      一键修复归属
                    </Button>
                  </div>
                  {healReport && (
                    <p className="text-xs text-muted-foreground">{healReport}</p>
                  )}
                </CardContent>
              </Card>
            </>
          )}
        </TabsContent>

        {/* ── 关联会话：全账号矩阵（补齐 / 以某端为准 / 解除） ─────────── */}
        <TabsContent value="groups" className="space-y-4">
          {!clientKey ? (
            <p className="text-sm text-muted-foreground">先在上方选择 Trae 客户端</p>
          ) : (
            <>
            <Button size="sm" variant="outline" className="w-fit" onClick={openCandidates}>
              <Plus className="size-4" />
              新增关联会话
            </Button>
            <SessionLinkGroups
              productLabel="Trae"
              accounts={linkOv?.accounts ?? []}
              groups={linkOv?.groups ?? []}
              loading={linkOvLoading}
              error={linkOvError}
              storePath={linkOv?.storePath}
              busyGroup={linkOvBusy}
              busyNote={linkOvBusyNote}
              note="同一段对话在每个账号里各有一份副本（会话 id 不同）。这里把它们摆在一起看谁落后、谁缺，并按需补齐或以某一份为准。判据只有「消息条数 + 更新时间」—— Trae 的正文在加密库里，不做逐行内容比对，所以不会出现「有分歧」这种更强结论。"
              onReload={() => void loadLinkOverview()}
              onNewLink={() => {
                if (clientKey) openCandidates();
                else setTab("links");
              }}
              onCopy={(g, uid) => void linkCopyTo(g, uid)}
              onUnify={(g, m) => void linkUnifyFrom(g, m)}
              onUnlink={(g) => void linkUnlinkGroup(g)}
              onUnlinkMember={(g, m) => void linkUnlinkMember(g, m)}
              onViewTurns={async (sessionId) => {
                // 「查看内容」：只读预览某份副本的对话。
                // Trae 多账号共用一个库，不需要先切到那个账号就能读。
                if (!clientKey) {
                  return { ok: false, title: "", updated: "", turns: [] };
                }
                const r = await api.traeSessionTurns(clientKey, sessionId);
                return {
                  ok: r.ok,
                  title: r.title,
                  updated: r.updated,
                  turns: r.turns ?? [],
                };
              }}
            />
            </>
          )}
        </TabsContent>
      </Tabs>

      {/* ⚠️ 这里原来有个**只读的「会话详情」弹窗**（元信息 + 逐回合正文 + 「编辑这条会话」）。
          它的唯一入口是列表里的「查看详情」按钮，而那个按钮已按要求改成**编辑会话** ⇒
          详情弹窗再无入口，留着就是死代码（而且它展示的内容编辑器里全都有）。
          删掉的是：本弹窗、`detail` state、`openDetail()`、`Eye` / `TraeSessionDetail` 两个 import。
          导出 MD 的能力没丢 —— 列表行上那个按钮还在。 */}

      {/* 彻底删除（单次确认；1 条走逐表预检，多条走整批说明） */}
      <Dialog
        open={deleteTargets.length > 0}
        onOpenChange={(v) => {
          if (!v && !busy) closeDelete();
        }}
      >
        <DialogContent>
          <DialogHeader>
            <DialogTitle className="flex items-center gap-2 text-destructive">
              <AlertTriangle className="size-4" />
              {deleteTargets.length > 1
                ? `彻底删除 ${deleteTargets.length} 个会话`
                : "彻底删除会话"}
            </DialogTitle>
            <DialogDescription className="break-words">
              {deleteTargets.length > 1
                ? `整批一次完成：只解密一趟、只回写一趟、最多留一份整库备份（视「写库前整库备份」开关；逐条删会让备份成倍膨胀）。`
                : `「${deleteTargets[0]?.title || "（无标题）"}」`}
            </DialogDescription>
          </DialogHeader>

          {deleteTargets.length > 1 ? (
            <div className="space-y-3 text-sm">
              <div className="grid grid-cols-2 gap-2">
                <div className="rounded-lg bg-muted/50 p-3">
                  <div className="text-xs text-muted-foreground">会话数</div>
                  <div className="font-medium tabular-nums">{deleteTargets.length} 个</div>
                </div>
                <div className="rounded-lg bg-muted/50 p-3">
                  <div className="text-xs text-muted-foreground">正文合计</div>
                  <div className="font-medium tabular-nums">
                    {batchMessages.toLocaleString("zh-CN")} 条
                  </div>
                </div>
              </div>
              <div className="rounded-lg border border-border p-3">
                <div className="mb-1.5 text-xs text-muted-foreground">归属账号</div>
                <div className="flex flex-wrap gap-1.5">
                  {batchOwners.map(([label, n]) => (
                    <Badge key={label} variant="outline">
                      {label}：{n} 个
                    </Badge>
                  ))}
                </div>
                <p className="mt-2 text-xs text-muted-foreground">
                  有云端凭证的账号会同步清掉任务列表里的对应记录；没有凭证的只删本地。
                </p>
              </div>
              <div className="max-h-40 space-y-1 overflow-auto rounded-lg border border-border p-3">
                {deleteTargets.map((s) => (
                  <p key={s.id} className="truncate text-xs" title={s.title}>
                    · {s.title || "（无标题）"}
                  </p>
                ))}
              </div>
            </div>
          ) : deleteInfo ? (
            <div className="space-y-3 text-sm">
              <div className="grid grid-cols-2 gap-2">
                <div className="rounded-lg bg-muted/50 p-3">
                  <div className="text-xs text-muted-foreground">归属账号</div>
                  <div className="font-medium">{deleteInfo.owner_label || "（无归属）"}</div>
                </div>
                <div className="rounded-lg bg-muted/50 p-3">
                  <div className="text-xs text-muted-foreground">关联文件</div>
                  <div className="font-medium">{deleteInfo.files.length ? `${deleteInfo.files.length} 个（移入回收站）` : "无"}</div>
                </div>
              </div>
              <Alert>
                <Database className="size-4" />
                <AlertDescription>{deleteInfo.note}</AlertDescription>
              </Alert>
              <div className="rounded-lg border border-border p-3">
                <div className="mb-1 text-xs text-muted-foreground">云端任务列表</div>
                <div className="flex items-center gap-2">
                  {deleteInfo.cloud_credential ? (
                    <>
                      <Badge className="bg-emerald-500/15 text-emerald-600">将同步删除</Badge>
                      <span className="text-xs text-muted-foreground">
                        删除本会话在归属账号任务列表中的记录（失败时仅提示，不影响本地删除）
                      </span>
                    </>
                  ) : (
                    <>
                      <Badge variant="secondary">仅本地</Badge>
                      <span className="text-xs text-muted-foreground">
                        该归属账号无云端凭证，不尝试同步删除任务列表
                      </span>
                    </>
                  )}
                </div>
              </div>
              <div className="flex flex-wrap gap-1.5">
                {deleteInfo.tables.map((t) => (
                  <Badge key={t.name} variant="outline">
                    {t.name}：{t.count}
                  </Badge>
                ))}
              </div>
            </div>
          ) : (
            <div className="flex items-center gap-2 text-sm text-muted-foreground">
              <Loader2 className="size-4 animate-spin" />正在预检…
            </div>
          )}

          {deleteProgress.length ? (
            <pre className="max-h-40 overflow-auto rounded-lg bg-muted/60 p-3 text-xs leading-5 text-muted-foreground">
              {deleteProgress.join("\n")}
            </pre>
          ) : null}

          {/* ⚠️ 长文案不要放进 `DialogFooter`：它在 ≥640px 会变成横排（`sm:flex-row`），
              没有伸缩余量的整段文字会被压成一行一个字。 */}
          <p className="text-xs text-muted-foreground">
            删除会先把会话文件移入本工具回收站（可恢复），期间会结束并自动重启客户端。是否在动库前留一份整库备份，取决于「设置 → 写库前整库备份」开关（默认关闭）。
          </p>

          <DialogFooter>
            <Button variant="outline" onClick={closeDelete} disabled={busy}>
              取消
            </Button>
            <Button
              variant="destructive"
              disabled={busy || (deleteTargets.length === 1 && !deleteInfo)}
              onClick={() => void confirmDelete()}
            >
              {busy ? <Loader2 className="size-4 animate-spin" /> : <Trash2 className="size-4" />}
              {deleteTargets.length > 1 ? `确认删除 ${deleteTargets.length} 个` : "确认删除"}
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      {/* 会话详情（只读）—— 与 WorkBuddy 会话页的详情弹窗同构：
          标题 / id / 「N 个回合 · 归属」/ 逐回合「提问 + 回答 + 工具调用次数」。
          刻意只读：要改内容走左边的「编辑」。 */}
      <Dialog open={!!detail} onOpenChange={(o) => !o && setDetail(null)}>
        <ResizableDialogContent storageKey="trae-session-detail">
          <DialogHeader>
            <DialogTitle className="truncate">{detail?.title || "（无标题）"}</DialogTitle>
            <DialogDescription className="break-all text-xs">{detail?.session_id}</DialogDescription>
          </DialogHeader>
          <div className="min-h-0 space-y-3 overflow-auto pr-1 text-sm">
            <p className="text-xs text-muted-foreground">
              {detail?.turns ?? 0} 个回合 · {detail?.messages ?? 0} 条消息 · 归属{" "}
              {detail?.owner_label || detail?.owner_uid || "—"}
            </p>
            {(detail?.rounds ?? []).slice(0, 50).map((r, i) => (
              <div key={i} className="rounded-md border p-3">
                <div className="mb-1 text-xs font-medium text-muted-foreground">回合 {i + 1}</div>
                <div className="mb-2 whitespace-pre-wrap">
                  <span className="text-xs text-muted-foreground">提问：</span>
                  {r.userText || "(无正文)"}
                </div>
                <div className="whitespace-pre-wrap">
                  <span className="text-xs text-muted-foreground">回答：</span>
                  {r.assistantText || "(无正文)"}
                </div>
                {r.toolCalls > 0 && (
                  <div className="mt-2 text-xs text-muted-foreground">过程工具调用 {r.toolCalls} 次</div>
                )}
              </div>
            ))}
            {(detail?.rounds?.length ?? 0) > 50 && (
              <p className="text-xs text-muted-foreground">
                仅显示前 50 个回合，完整内容请用导出 Markdown。
              </p>
            )}
          </div>
        </ResizableDialogContent>
      </Dialog>

      {/* 副本已分叉提醒：进「复制与关联」时若有分叉就弹一次。
          ⚠️ 只在打开本工具时能检测到 —— Trae 客户端里发起的对话我们无法实时感知，
          所以这里说明清楚「这是上次打开之后的差异」。 */}
      <Dialog
        open={divergencePrompt !== null}
        onOpenChange={(v) => !v && setDivergencePrompt(null)}
      >
        <DialogContent>
          <DialogHeader>
            <DialogTitle className="flex items-center gap-2">
              <AlertTriangle className="size-5 text-amber-500" />
              发现 {divergencePrompt?.groups.length ?? 0} 个副本已分叉
            </DialogTitle>
            <DialogDescription>
              下列会话在复制之后两端各自有了新内容（一边聊得更靠前了）。
              可以在「跨账号关联」表格里点箭头按钮<b>就地同步</b>：覆盖内容但保持会话 id 不变。
            </DialogDescription>
          </DialogHeader>
          <div className="max-h-64 space-y-2 overflow-y-auto py-1">
            {divergencePrompt?.groups.map((g) => {
              const dv = DIVERGENCE[g.divergence ?? ""] ?? DIVERGENCE.sourceAhead;
              return (
                <div
                  key={g.groupId}
                  className="flex items-center justify-between gap-3 rounded-md border px-3 py-2 text-sm"
                >
                  <span className="min-w-0 flex-1 truncate" title={String(g.title ?? "")}>
                    {(g.title as string) || "(无标题)"}
                  </span>
                  <span className={cn("shrink-0 rounded border px-2 py-0.5 text-xs", dv.tone)}>
                    {dv.label}
                  </span>
                </div>
              );
            })}
          </div>
          <DialogFooter className="flex-wrap items-center gap-2 sm:justify-between">
            <Button
              variant="ghost"
              size="sm"
              className="text-muted-foreground"
              onClick={muteDivergencePrompt}
            >
              不再提示
            </Button>
            <Button size="sm" onClick={() => setDivergencePrompt(null)}>
              知道了，稍后处理
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      {/* T46 会话编辑器：**只编 `editSeed` 指向的那一条**（列表行上点「编辑」带过来）。
          ⚠️ 原来还会把整份 `sessions` 传进去、让编辑器左栏下拉切换会话 —— 已按要求取消：
          入口是「点哪条编哪条」，再传一份列表只会多一个跟当前动作没关系的出口。 */}
      {clientKey ? (
        <TraeSessionEditor
          open={editOpen}
          onOpenChange={setEditOpen}
          clientKey={clientKey}
          clientLabel={clientOptions.find((c) => c.key === clientKey)?.label ?? clientKey}
          sessionId={editSeed}
          onChanged={() => {
            if (clientKey) void refresh(clientKey);
          }}
        />
      ) : null}

      {/* 会话包导入（跨电脑迁移）：选包 → 预检 → 选目标账号 → 写库。 */}
      <ConfirmDialog spec={confirmExportAll} onClose={() => setConfirmExportAll(null)} />
      <ConfirmDialog spec={confirmMove} onClose={() => setConfirmMove(null)} />
      <ConfirmDialog spec={confirmLink} onClose={() => setConfirmLink(null)} />

      {/* 新增关联会话：选一条还没关联的会话 + 一个目标账号 → 复制/登记并自动进关联组 */}
      <Dialog open={candOpen} onOpenChange={(v) => { if (!candBusy) setCandOpen(v); }}>
        <DialogContent className="max-w-2xl">
          <DialogHeader>
            <DialogTitle>新增关联会话</DialogTitle>
            <DialogDescription>
              选一条还没进任何关联组的会话，再选目标账号：目标已有同内容副本时只登记，
              否则复制一份过去并自动登记关联。写库会先退出 Trae，写完自动重启。
            </DialogDescription>
          </DialogHeader>
          <div className="space-y-3">
            <div className="flex flex-wrap items-center gap-2">
              <div className="relative">
                <Search className="pointer-events-none absolute top-1/2 left-2 size-3.5 -translate-y-1/2 text-muted-foreground" />
                <Input
                  value={candQuery}
                  onChange={(e) => setCandQuery(e.target.value)}
                  placeholder="搜索标题 / 工作空间 / 账号"
                  className="h-8 w-[240px] pl-7 text-xs"
                />
              </div>
              <Button
                size="sm"
                variant="ghost"
                onClick={() => void loadCandidates()}
                disabled={candLoading}
              >
                {candLoading ? (
                  <Loader2 className="size-4 animate-spin" />
                ) : (
                  <RefreshCw className="size-4" />
                )}
                刷新
              </Button>
              <span className="text-xs text-muted-foreground">
                共 {candFiltered.length} 条候选
              </span>
            </div>
            {candData?.ok === false && (
              <p className="text-xs text-destructive">{candData.error}</p>
            )}
            <div className="max-h-64 space-y-1 overflow-auto rounded-md border p-1.5">
              {candLoading && candFiltered.length === 0 ? (
                <p className="p-3 text-xs text-muted-foreground">正在读取候选会话…</p>
              ) : candFiltered.length === 0 ? (
                <p className="p-3 text-xs text-muted-foreground">没有可关联的会话</p>
              ) : (
                candFiltered.map((c) => (
                  <button
                    key={c.sessionId}
                    type="button"
                    onClick={() => setCandSel(c.sessionId)}
                    className={cn(
                      "block w-full rounded px-2 py-1.5 text-left text-xs",
                      candSel === c.sessionId
                        ? "bg-primary/10 ring-1 ring-primary/30"
                        : "hover:bg-muted/60",
                    )}
                  >
                    <div className="truncate font-medium" title={c.title}>
                      {c.title || "(无标题)"}
                    </div>
                    <div className="truncate text-muted-foreground">
                      {c.accountName || c.uid} · {c.project || "（未归属）"} · {c.updatedAt || ""}
                    </div>
                  </button>
                ))
              )}
            </div>
            <div className="flex flex-wrap items-center gap-2">
              <span className="text-xs text-muted-foreground">目标账号</span>
              <select
                value={candTarget}
                onChange={(e) => setCandTarget(e.target.value)}
                className="h-8 max-w-56 rounded-md border border-border bg-background px-2 text-xs"
              >
                <option value="">请选择目标账号</option>
                {(candData?.accounts ?? [])
                  .filter((a) => a.uid !== candSelItem?.uid)
                  .map((a) => (
                    <option key={a.uid} value={a.uid}>
                      {a.label}
                    </option>
                  ))}
              </select>
              {candSelItem && (
                <span className="text-xs text-muted-foreground">
                  已选：{candSelItem.title || "(无标题)"}（{candSelItem.accountName || candSelItem.uid}）
                </span>
              )}
            </div>
          </div>
          <DialogFooter>
            <Button variant="outline" onClick={() => setCandOpen(false)} disabled={candBusy}>
              取消
            </Button>
            <Button
              onClick={() => void runLinkCandidate()}
              disabled={candBusy || !candSel || !candTarget}
            >
              {candBusy ? <Loader2 className="size-4 animate-spin" /> : <Link2 className="size-4" />}
              关联
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      <SessionPackImportDialog
        open={packOpen}
        onOpenChange={setPackOpen}
        kind="trae"
        clientKey={clientKey ?? undefined}
        targets={packTargets}
        onImported={() => {
          if (clientKey) void refresh(clientKey);
        }}
      />
    </div>
  );
}
