import { useCallback, useEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";
import { listen } from "@tauri-apps/api/event";
import { toast } from "sonner";
import {
  AlertTriangle,
  CheckCircle2,
  ExternalLink,
  FileDown,
  FileUp,
  FolderCog,
  KeyRound,
  Loader2,
  LogIn,
  PencilLine,
  Power,
  RotateCcw,
  Trash2,
  UserPlus,
} from "lucide-react";

import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from "@/components/ui/card";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Skeleton } from "@/components/ui/skeleton";
import { AccountCard, Chip, IconAction } from "@/components/account-card";
import {
  AccountListRow,
  AccountViewControls,
  CreditListSummary,
  soonestCreditExpiry,
  sortByCreditExpiry,
  useAccountViewPrefs,
} from "@/components/account-view";
import { AccountTokenDialog } from "@/components/account-token-dialog";
import { CheckinButton } from "@/components/checkin-button";
import { WorkbuddyGrowthCard } from "@/components/workbuddy-growth-card";
import { isGrowthRevealed, subscribeGrowthReveal } from "@/lib/growth-reveal";
import { invalidate, isFresh, readCache, writeCache } from "@/lib/data-cache";
import {
  CreditBlock,
  CreditsDialog,
  CreditsHeader,
  useWorkbuddyCredits,
  wbItemToView,
} from "@/components/workbuddy-credits";
import { RenewAllTokensButton } from "@/components/renew-all-tokens";
import { SHOW_LOCAL_LOGIN_IMPORT } from "@/lib/feature-flags";
import { useClientLifecycle } from "@/lib/use-client-lifecycle";
import { cn } from "@/lib/utils";
import * as api from "@/lib/api";
import { pickDefaultStandard, sessionLinkNote } from "@/lib/wb-switch-note";
import type {
  WbCreditItem,
  WorkbuddyAccount,
  WorkbuddyAccountList,
  WorkbuddyOAuthPoll,
  WorkbuddyOAuthStart,
  WorkbuddySwitchPrecheck,
  WorkbuddySwitchResult,
  WorkbuddySwitchSessionPlan,
  WorkbuddySwitchSessionRow,
  WbSessionGroup,
} from "@/lib/trae-types";


/**
 * 切换成功后确认窗自动关闭的延时（ms）。
 *
 * 这个窗在切换成功后已经没有可做的事（结果同时以 toast 留在屏幕上、下面的账号卡也已经
 * 刷成「当前登录」），但它会盖住整片账号区 —— 用户切完往往还要接着看积分 / 再切下一个。
 * 留 2.5 s 让他看清「结束 N 个进程 / 是否重启」，然后把位置让出来。
 */
const AUTO_CLOSE_MS = 2500;

/**
 * 过期时间的人话描述。
 *
 * ⚠️ 提醒界按**小时**与 `24 × 7` 比较，不能用「按天取整再比」：剩余 7 天 22 小时
 *    取整成 7 天会被误判为「7 天后过期」，把超出 7 天的部分也提醒了一遍。
 *    语义固定为：剩余 ≤ 168 小时才提示；展示值仍向下取整成整天。
 */
function expiryLabel(expiresAt: number | null): string | null {
  if (!expiresAt) return null;
  const hours = (expiresAt - Date.now()) / 3_600_000;
  const days = Math.floor(hours / 24);
  if (days < 0) return "凭据已过期";
  if (days === 0) return "今天过期";
  if (hours <= 24 * 7) return `${days} 天后过期`;
  return null;
}

/** 会话与目标账号的关联状态的人话。 */
function linkStateLabel(state: WorkbuddySwitchSessionRow["state"]): string {
  switch (state) {
    case "linked":
      return "已关联 · 切换后同步内容";
    case "missing":
      return "关联断开 · 会补一份副本";
    case "twin":
      return "目标已有同内容副本 · 只登记关联";
    default:
      return "未关联 · 勾选后新建副本";
  }
}

/** uid 只显示首尾，中间省略（完整值挂在 title 上）。 */
function shortUid(uid: string): string {
  if (!uid) return "—";
  if (uid.length <= 18) return uid;
  return `${uid.slice(0, 8)}…${uid.slice(-6)}`;
}

/** 邮箱脱敏：本地段只留首字符（卡片上不做展示型泄漏）。 */
function maskEmail(email: string): string {
  const [local, domain] = email.split("@");
  if (!domain) return email;
  return `${local.slice(0, 1)}${"*".repeat(Math.max(3, local.length - 1))}@${domain}`;
}

/**
 * 单个账号卡：**账号身份 + 积分 + 操作按钮**三合一。
 *
 * 卡片外壳（头像 / 名称 / 身份 / 状态徽标 / 右上角操作栏）由
 * [`@/components/account-card`] 提供，与 Trae 侧的账号卡是同一套实现。
 */
function WorkbuddyAccountCard({
  acc,
  credit,
  creditError,
  creditsLoading,
  viewMode,
  busy,
  busyLabel,
  locked,
  clientState,
  /**
   * 电源按钮：当前账号 = 直接启动客户端（不切号）；非当前账号 = 打开切号向导，
   * 切换完成（写登录态 + 会话同步）后由后端拉起客户端 —— 顺序固定，无重复启动。
   */
  onSwitch,
  onRename,
  onDelete,
  onAvatarClick,
  onExpand,
  onRefreshCredits,
  creditsRefreshing,
}: {
  acc: WorkbuddyAccount;
  credit: WbCreditItem | null;
  creditError: string | null;
  creditsLoading: boolean;
  /** 卡片 / 紧凑列表（issue #34）。 */
  viewMode: "cards" | "list";
  busy: boolean;
  /** 进行中的文案（如「切换中 42% · 同步会话内容」），给电源按钮做 title。 */
  busyLabel?: string;
  /** 有别的切换/导入/回滚在跑：电源按钮禁用，避免重复触发。 */
  locked?: boolean;
  /** 客户端生命周期状态（页级，所有卡共用同一个客户端）。 */
  clientState: "stopped" | "starting" | "running";
  onSwitch: () => void;
  onRename: () => void;
  onDelete: () => void;
  /** 只刷新这个账号的积分（积分块里的小刷新按钮）。 */
  onRefreshCredits: () => void;
  creditsRefreshing: boolean;
  /** 点头像 = 看这个账号的 token（可复制 / 续期）。 */
  onAvatarClick: () => void;
  onExpand: () => void;
}) {
  const exp = expiryLabel(acc.expiresAt);
  const identity = acc.email ? maskEmail(acc.email) : `uid ${shortUid(acc.uid)}`;
  const chipsNode = (
    <>
      {acc.isCurrent ? <Chip tone="ok">当前登录</Chip> : null}
      {!acc.hasToken ? <Chip tone="warn">无凭据</Chip> : null}
      {exp ? <Chip tone="err">{exp}</Chip> : null}
    </>
  );
  const actionsNode = (
    <>
      <IconAction
        icon={<Power className="size-4" />}
        label={
          busy && busyLabel
            ? busyLabel
            : acc.isCurrent && clientState !== "stopped"
              ? clientState === "running"
                ? "客户端运行中 · 当前登录账号"
                : "客户端启动中 · 当前登录账号"
              : acc.isCurrent
                ? "启动客户端（当前登录账号）"
                : "切换到这个账号"
        }
        // 「已启动」只亮在**当前登录账号**的卡上：这张卡就是客户端此刻生效的账号。
        // 客户端退出（含异常）后这张卡也回「未启动」，此时点按钮 = 仅启动客户端。
        active={acc.isCurrent && clientState !== "stopped" && !busy}
        // 启动中/切换中禁用：半截状态再点一次等于要求重复启动或重复切换。
        disabled={!acc.hasToken || clientState === "starting" || busy || !!locked}
        spinning={busy}
        onClick={onSwitch}
      />
      <IconAction icon={<PencilLine className="size-4" />} label="改显示名" onClick={onRename} />
      <IconAction
        icon={<Trash2 className="size-4" />}
        label="从本工具账号库删除"
        destructive
        onClick={onDelete}
      />
    </>
  );

  if (viewMode === "list") {
    return (
      <AccountListRow
        name={acc.name}
        identity={identity}
        identityTitle={acc.email || acc.uid}
        identityMono={!acc.email}
        isCurrent={acc.isCurrent}
        onAvatarClick={onAvatarClick}
        avatarLabel="查看 token（可复制 / 续期）"
        chips={chipsNode}
        actions={actionsNode}
        credit={
          <CreditListSummary
            view={credit ? wbItemToView(credit) : null}
            loading={creditsLoading}
            onExpand={credit ? onExpand : undefined}
            onRefresh={acc.hasToken ? onRefreshCredits : undefined}
            refreshing={creditsRefreshing}
            refreshHint="重新查询这个账号的积分"
          />
        }
      />
    );
  }

  return (
    <AccountCard
      name={acc.name}
      identity={identity}
      identityTitle={acc.email || acc.uid}
      identityMono={!acc.email}
      isCurrent={acc.isCurrent}
      onAvatarClick={onAvatarClick}
      avatarLabel="查看 token（可复制 / 续期）"
      chips={chipsNode}
      actions={actionsNode}
    >
      <CreditBlock
        item={credit}
        error={creditError}
        loading={creditsLoading}
        onExpand={onExpand}
        onRefresh={acc.hasToken ? onRefreshCredits : undefined}
        refreshing={creditsRefreshing}
      />
    </AccountCard>
  );
}

/** 切换/收尾进度条：阶段文案 + 百分比（后端实时事件驱动）。 */
function ProgressLine({ percent, label }: { percent: number; label: string }) {
  const pct = Math.max(0, Math.min(100, Math.round(percent)));
  return (
    <div className="mt-3 space-y-1" role="status" aria-live="polite">
      <div className="flex items-center justify-between text-xs text-muted-foreground">
        <span className="truncate">{label || "进行中…"}</span>
        <span className="ml-2 shrink-0 tabular-nums">{pct}%</span>
      </div>
      <div className="h-1.5 w-full overflow-hidden rounded-full bg-muted">
        <div
          className="h-full rounded-full bg-primary transition-[width] duration-300 ease-out"
          style={{ width: `${pct}%` }}
        />
      </div>
    </div>
  );
}

export default function WorkbuddySwitchPage() {
  const [list, setList] = useState<WorkbuddyAccountList | null>(null);

  /**
   * 成长任务是否已用暗号叫出。
   *
   * ⚠️ 默认 `false`，而且**不落盘** —— 重启应用一定回到隐藏。
   * 未叫出时卡片**整个不渲染**：不是 hidden，是不挂载，任务列表的请求也不会发。
   */
  const growthRevealed = useSyncExternalStore(
    subscribeGrowthReveal,
    isGrowthRevealed,
    () => false,
  );
  const [loading, setLoading] = useState(true);
  const [busyId, setBusyId] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  /**
   * 切换（含分歧收尾）进行中。
   *
   * 用途：按钮显示「进行中 X%」并禁用、弹窗禁止关闭、卡片电源键锁定。
   * 后端另有一道互斥闸（`SWITCH_BUSY`）兜底并发入口，前端这层只负责观感与防误点。
   */
  const [switching, setSwitching] = useState(false);
  /** 切换实时进度（后端 `workbuddy-switch-progress`）；`null` = 没有进行中的切换。 */
  const [switchProgress, setSwitchProgress] = useState<{ percent: number; label: string } | null>(null);
  /** 后台逐份比对的进度（后端 `workbuddy-compare-progress`）。 */
  const [compareProgress, setCompareProgress] = useState<{
    done: number;
    total: number;
    percent: number;
  } | null>(null);
  /** 同帧连点的锁（state 还没渲染出来时 `disabled` 拦不住第二次点击）。 */
  const switchLock = useRef(false);
  const finishLock = useRef(false);
  const compareLock = useRef(false);

  // 后端进度事件：切换与收尾共用 `workbuddy-switch-progress`（同一时刻只可能有一个在跑）。
  useEffect(() => {
    let disposed = false;
    const offs: Array<() => void> = [];
    const reg = <T,>(name: string, handler: (p: T) => void) => {
      void listen<T>(name, (e) => {
        if (!disposed) handler((e.payload ?? {}) as T);
      })
        .then((off) => {
          if (disposed) off();
          else offs.push(off);
        })
        .catch(() => {
          /* 非 Tauri 环境（单测 / 浏览器预览）没有事件总线：静默忽略 */
        });
    };
    reg<{ percent?: number; label?: string }>("workbuddy-switch-progress", (p) => {
      const percent = Math.max(0, Math.min(100, Math.round(Number(p.percent) || 0)));
      setSwitchProgress({ percent, label: String(p.label || "") });
    });
    reg<{ done?: number; total?: number; percent?: number }>("workbuddy-compare-progress", (p) => {
      setCompareProgress({
        done: Number(p.done) || 0,
        total: Number(p.total) || 0,
        percent: Math.max(0, Math.min(100, Math.round(Number(p.percent) || 0))),
      });
    });
    // 窗口层拦下了关闭请求（切换中）：提示用户为什么关不掉。
    reg<unknown>("workbuddy-switch-close-blocked", () => {
      toast.info("切换进行中，暂时不能关闭窗口", {
        id: "wb-switch-close-blocked",
        description: "请等待当前切换完成（进度见切换窗口）",
      });
    });
    return () => {
      disposed = true;
      offs.forEach((off) => off());
    };
  }, []);

  // 客户端生命周期（电源按钮的「已启动/启动中/未启动」）：轮询真实进程，
  // 切号成功后乐观置「启动中」，失败/进程消失自动回「未启动」。
  const clientLife = useClientLifecycle(useCallback(() => api.workbuddyClientStatus(), []));

  // 切换确认
  const [switchTarget, setSwitchTarget] = useState<WorkbuddyAccount | null>(null);
  const [precheck, setPrecheck] = useState<WorkbuddySwitchPrecheck | null>(null);
  const [switchResult, setSwitchResult] = useState<WorkbuddySwitchResult | null>(null);
  /**
   * 有分歧的关联组（切换后、客户端启动**之前**）。
   *
   * 有值就弹窗让用户从**整组成员**里选「以哪份为准」——最新内容可能落在
   * 第三个账号上，所以不能只给源/目标两个选项。
   */
  const [divergence, setDivergence] = useState<WbSessionGroup[] | null>(null);
  /** 每组选了哪个成员作标准：`groupKey → sessionId`。 */
  const [divChoice, setDivChoice] = useState<Record<string, string>>({});
  /** 正在收尾（同步 + 启动客户端）。 */
  const [finishing, setFinishing] = useState(false);
  /** 后台逐份比对的进度状态（慢，但能让「谁最新」有确定答案）。 */
  const [comparing, setComparing] = useState(false);
  /** 用户亲手点过的组：后台比对回来时**不许**改他选的那一项。 */
  const touchedGroups = useRef<Set<string>>(new Set());
  // 会话同步勾选表：`plan` 是后端算的「当前账号全部会话 + 与目标账号的关联状态」。
  const [plan, setPlan] = useState<WorkbuddySwitchSessionPlan | null>(null);
  const [planLoading, setPlanLoading] = useState(false);
  const [planError, setPlanError] = useState<string | null>(null);
  const [checked, setChecked] = useState<Set<string>>(new Set());
  const [sessionQuery, setSessionQuery] = useState("");
  /**
   * 「只看最新副本」（默认开）。
   *
   * 定时任务（如「每日 AI 推送」）每次运行都新建一个同名会话，一个账号里会有好几条同标题会话。
   * 以前它们会全部平铺出来，切一次号就把 N 份副本全搬过去 —— 用户看到的就是「复制后重复多次」。
   * 现在默认折叠同标题的较旧副本（后端也默认不勾它们），想看/想同步时关掉这个开关即可。
   */
  const [onlyNewest, setOnlyNewest] = useState(true);

  /**
   * 切换成功后的自动关窗定时器。
   *
   * ⚠️ 必须能被「手动关闭 / 重新打开」打断：否则上一次残留的定时器会把**下一个**弹窗
   *    一起关掉（切完 A 又马上点 B，B 的窗会在 2.5 s 后自己消失）。
   */
  const autoCloseRef = useRef<number | null>(null);
  const clearAutoClose = useCallback(() => {
    if (autoCloseRef.current !== null) {
      window.clearTimeout(autoCloseRef.current);
      autoCloseRef.current = null;
    }
  }, []);
  const closeSwitch = useCallback(() => {
    clearAutoClose();
    setSwitchTarget(null);
  }, [clearAutoClose]);

  // 改名
  const [renameTarget, setRenameTarget] = useState<WorkbuddyAccount | null>(null);
  const [renameValue, setRenameValue] = useState("");

  // 删除
  const [deleteTarget, setDeleteTarget] = useState<WorkbuddyAccount | null>(null);

  // 账号 token（点头像打开）：看 / 复制 / 续期
  const [tokenTarget, setTokenTarget] = useState<WorkbuddyAccount | null>(null);

  // OAuth 扫码
  const [oauth, setOauth] = useState<WorkbuddyOAuthStart | null>(null);
  /** 数据目录弹窗（issue #26：把 `~/.workbuddy` 挪到别的盘 / 做成 junction 时手动指定）。 */
  const [dirOpen, setDirOpen] = useState(false);
  const [dirValue, setDirValue] = useState("");
  const [dirInfo, setDirInfo] = useState<{
    current: string;
    override?: string | null;
    available: boolean;
    hasProjects: boolean;
    hasDb: boolean;
  } | null>(null);
  const [dirBusy, setDirBusy] = useState(false);
  const [dirError, setDirError] = useState<string | null>(null);

  /** 手动添加 token 弹窗。走这条路径**不消耗 re 额度**（不再走一次授权）。 */
  const [tokenOpen, setTokenOpen] = useState(false);
  const [tokenAccess, setTokenAccess] = useState("");
  const [tokenRefresh, setTokenRefresh] = useState("");
  const [tokenDomain, setTokenDomain] = useState("");
  const [tokenName, setTokenName] = useState("");
  const [tokenBusy, setTokenBusy] = useState(false);
  const [tokenError, setTokenError] = useState<string | null>(null);
  const [oauthNote, setOauthNote] = useState<string>("等待浏览器完成授权…");
  const pollRef = useRef<number | null>(null);

  /** 提交手动 token：后端只做本地校验（三段式 / sub / 未过期 / 同源），不联网。 */
  async function submitToken() {
    setTokenBusy(true);
    setTokenError(null);
    try {
      const r = await api.workbuddyAccountAddToken({
        accessToken: tokenAccess,
        refreshToken: tokenRefresh.trim() || undefined,
        domain: tokenDomain.trim() || undefined,
        name: tokenName.trim() || undefined,
      });
      const exp = r.expiresAt
        ? new Date(Number(r.expiresAt)).toLocaleString("zh-CN", { hour12: false })
        : "未知";
      const autoRefresh = !tokenRefresh.trim() && !!r.refreshExpiresAt;
      toast.success("已添加账号", {
        description: `${r.nickname || r.uid || "（无昵称）"} · access 到期 ${exp}${
          r.refreshExpiresAt
            ? autoRefresh
              ? " · 已从本机登录态自动补上 refresh（可自动续期）"
              : " · 已带 refresh（可自动续期）"
            : " · 无 refresh：该账号一旦在别处登录就会失效，且只能重新粘贴"
        }`,
      });
      setTokenOpen(false);
      setTokenAccess("");
      setTokenRefresh("");
      setTokenName("");
      await load();
      void credits.refresh();
    } catch (e) {
      // 失败留在弹窗里，改完可以立刻重试。
      const msg = String(e);
      setTokenError(msg.startsWith("Error: ") ? msg.slice(7) : msg);
    } finally {
      setTokenBusy(false);
    }
  }

  // `load` 的依赖是空的（见下方 useCallback），闭包里的 `list` 永远是初始值 ——
  // 判断「要不要显示骨架屏」必须看 ref 里的**当前**列表。
  const listRef = useRef<WorkbuddyAccountList | null>(null);
  useEffect(() => {
    listRef.current = list;
  }, [list]);

  const load = useCallback(async () => {
    // 先出缓存（切页零等待），5 分钟内不重复联网。
    const cacheKey = "wb-accounts";
    const cached = readCache<WorkbuddyAccountList>(cacheKey);
    if (cached) {
      setList(cached);
      setLoading(false);
      if (isFresh(cacheKey)) return;
    } else if (!listRef.current) {
      // 同 Trae 页：续期 token 后缓存被清，后台重拉即可，不闪骨架屏。
      setLoading(true);
    }
    setError(null);
    try {
      const data = await api.workbuddyAccountList();
      setList(data);
      writeCache(cacheKey, data);
    } catch (e) {
      setError(api.asError(e));
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  // 组件卸载时停掉轮询与自动关窗定时器
  useEffect(
    () => () => {
      if (pollRef.current !== null) window.clearInterval(pollRef.current);
      if (autoCloseRef.current !== null) window.clearTimeout(autoCloseRef.current);
    },
    [],
  );

  const openSwitch = async (acc: WorkbuddyAccount) => {
    clearAutoClose();
    setSwitchTarget(acc);
    setSwitchResult(null);
    setPrecheck(null);
    setPlan(null);
    setPlanError(null);
    setChecked(new Set());
    setSessionQuery("");
    try {
      setPrecheck(await api.workbuddySwitchPrecheck(acc.id));
    } catch (e) {
      toast.error(api.asError(e));
    }
    // 会话清单单独加载：要扫一遍会话库，别拖住上面的预检。
    setPlanLoading(true);
    try {
      const p = await api.workbuddySwitchSessionPlan(acc.uid);
      if (!p.ok) throw new Error(p.error || "读取会话清单失败");
      setPlan(p);
      // 默认勾选**只来自后端**：已关联（linked / missing / twin）才勾上。
      setChecked(new Set(p.sessions.filter((r) => r.defaultChecked && !r.disabled).map((r) => r.sessionId)));
    } catch (e) {
      setPlanError(api.asError(e));
    } finally {
      setPlanLoading(false);
    }
  };

  /** 同标题的「较旧副本」（定时任务每次都建同名会话，一账号里会有好几份）。 */
  const dupOlders = useMemo(
    () => (plan?.sessions ?? []).filter((r) => (r.dupGroupSize ?? 1) > 1 && r.isNewest === false),
    [plan],
  );

  /** 筛选后的会话行（搜索标题 / 路径；「只看最新」时折叠同标题较旧副本）。 */
  const visibleSessions = useMemo<WorkbuddySwitchSessionRow[]>(() => {
    const list = (plan?.sessions ?? []).filter((r) => !onlyNewest || r.isNewest !== false);
    const q = sessionQuery.trim().toLowerCase();
    if (!q) return list;
    return list.filter(
      (r) => r.title.toLowerCase().includes(q) || r.cwd.toLowerCase().includes(q),
    );
  }, [plan, sessionQuery, onlyNewest]);

  /**
   * 后台对这几组逐份重新比对（真读盘，慢）。
   *
   * 为什么要它：切号路径上不敢做（4 份 × 288 MB 要 34 秒，会像卡死），
   * 但「谁最新」又必须有个确定答案 —— 于是放后台，回来只刷新徽标与关系，
   * **用户已经点过的组一律不动**。
   */
  const runCompare = async (groups: WbSessionGroup[]) => {
    if (groups.length === 0 || compareLock.current) return;
    compareLock.current = true;
    setComparing(true);
    setCompareProgress({ done: 0, total: groups.length, percent: 0 });
    try {
      const r = await api.workbuddySessionGroupCompare(groups.map((g) => g.key));
      const byKey = new Map(r.groups.map((g) => [g.key, g]));
      setDivergence((prev) => prev?.map((g) => byKey.get(g.key) ?? g) ?? null);
      setDivChoice((prev) => {
        const next = { ...prev };
        for (const g of r.groups) {
          if (touchedGroups.current.has(g.key)) continue;
          const pick = pickDefaultStandard(g);
          if (pick) next[g.key] = pick;
        }
        return next;
      });
    } catch {
      // 比对失败就维持「按修改时间」的结论，不打扰用户（它多数时候是对的）。
    } finally {
      compareLock.current = false;
      setComparing(false);
      setCompareProgress(null);
    }
  };

  /**
   * 裁决完分歧后收尾：按选择同步，再启动客户端。

   *
   * ⚠️ 这是客户端**唯一**的启动时机（切换时后端推迟了启动）。
   * 所以无论用户是「确认」还是「不做改动」，都必须走到这里 ——
   * 否则 WorkBuddy 会被一直晾在关闭状态。
   *
   * `resolutions` 为空 = 不改任何内容，只启动。
   */
  const finishDivergence = async (resolutions: { groupKey: string; sessionId: string }[]) => {
    // 进行中不许重复触发（按钮已禁用，这里防同帧连点 / 关窗路径重入）。
    if (finishLock.current) return;
    finishLock.current = true;
    setFinishing(true);
    setSwitchProgress({ percent: 0, label: "准备收尾" });
    try {
      const r = await api.workbuddySwitchFinish(resolutions, true);
      // 收尾是客户端唯一的启动时机（切换时后端推迟了）：拉起即乐观置「启动中」。
      if (r.relaunched) clientLife.markStarting();
      else void clientLife.recheck();
      const bad = (r.applied ?? []).filter((a) => !a.ok);
      const unchanged = (r.applied ?? []).reduce((n, a) => n + (a.unchanged ?? 0), 0);
      const wrote = (r.applied ?? []).reduce((n, a) => n + (a.synced ?? 0), 0);
      if (resolutions.length === 0) {
        toast.success(r.relaunched ? "未做改动，WorkBuddy 已启动" : "未做改动");
      } else if (bad.length === 0 && wrote === 0) {
        // 一份都没写：说明内容本来就一致，别让用户以为「同步过了」。
        toast.success(`内容本来就一致，未改动${unchanged > 0 ? `（${unchanged} 份）` : ""}`, {
          description: r.relaunched ? "WorkBuddy 已启动" : undefined,
        });
      } else if (bad.length === 0) {
        toast.success(`已按所选同步 ${wrote} 份，WorkBuddy 已启动`, {
          description: unchanged > 0 ? `另有 ${unchanged} 份本来就一致，未改动` : undefined,
        });
      } else {
        // 部分失败也必须说清：失败的组没同步，但客户端照样起来了。
        toast.error(`有 ${bad.length} 段同步失败（其余已同步）`, {
          description: `${bad[0]?.error ?? "未知原因"}${r.relaunched ? "；WorkBuddy 已启动" : ""}`,
        });
      }
      setDivergence(null);
      await load();
    } catch (e) {
      // 收尾失败 = 客户端可能还没起来，必须让用户知道怎么补救。
      toast.error("收尾失败，WorkBuddy 可能还没启动", {
        description: api.asError(e),
      });
      // 启动没成功：电源按钮立即按真实进程状态回退（多半是「未启动」，可再点）。
      void clientLife.recheck();
    } finally {
      finishLock.current = false;
      setFinishing(false);
      setSwitchProgress(null);
    }
  };

  /**
   * 一键启动当前登录账号的客户端（**不切号、不写登录态**）。
   *
   * 进程出现有延迟（Electron 冷启动几秒），所以发出命令就乐观置「启动中」，
   * 由 useClientLifecycle 的轮询确认后升「运行中」；失败 toast + 立即复核回退。
   */
  const launchClient = async () => {
    try {
      const r = await api.workbuddyClientLaunch();
      if (r.launched) {
        clientLife.markStarting();
        toast.success("已发出启动命令，客户端正在启动…");
      } else {
        // 后端说已在跑：界面状态多半滞后了一拍，立即复核对齐。
        void clientLife.recheck();
        toast.info("客户端已在运行");
      }
    } catch (e) {
      toast.error("启动 WorkBuddy 失败", { description: api.asError(e) });
      void clientLife.recheck();
    }
  };

  /**
   * 以指定账号身份启动：先走**完整切号逻辑**（结束当前客户端 → 写登录态 → 会话
   * 同步），切换完成后由后端拉起客户端 —— 顺序由 `workbuddy_switch_to` 保证，
   * 前端不额外发启动命令，避免重复启动。
   *
   * 关联会话有分歧时后端推迟启动（登录态已写好、客户端没起）：转原切号弹窗
   * 让用户裁决，裁决完 `finishDivergence` 会拉起客户端。
   *
   * 实现上就是打开原有切号向导（确认 → 预检 → 会话勾选 → 执行）：
   * 电源按钮 = 按账号身份分流，不新增任何按钮。
   */
  const powerAction = (acc: WorkbuddyAccount) => {
    if (acc.isCurrent) void launchClient();
    else void openSwitch(acc);
  };

  const runSwitch = async () => {
    const acc = switchTarget;
    // 进行中不许重复触发（按钮已禁用，这里防同帧连点 / 键盘回车重入）。
    if (!acc || switchLock.current) return;
    switchLock.current = true;
    setSwitching(true);
    setSwitchProgress({ percent: 0, label: "准备切换" });
    setBusyId(acc.id);
    try {
      // 勾选表 → 后端的同步范围。⚠️ 读不到清单（planError）时**不传**，
      // 让它按设置走 —— 传一个空勾选等于「用户要求不同步」，那是另一回事。
      const selection = plan
        ? { mode: "selected" as const, sessionIds: [...checked] }
        : undefined;
      const r = await api.workbuddySwitchTo(acc.id, true, selection);
      setSwitchResult(r);
      // 生命周期同步：真的拉起了 → 乐观置「启动中」（轮询确认进程出现后升「运行中」）；
      // 该启动却没启动（且不是推迟到裁决后）→ 立即复核，按钮回真实状态。
      if (r.relaunched) clientLife.markStarting();
      else if (!r.restartDeferred) void clientLife.recheck();
      // 有分歧：客户端此时**还没启动**（后端推迟了），先让用户裁决。
      if (r.restartDeferred && (r.divergence?.length ?? 0) > 0) {
        const groups = r.divergence ?? [];
        // 默认选「内容最新」的那份；没有标记就退回后端给的 sourceSessionId，
        // 再不行取第一个有正文的 —— 保证每组都有默认值，用户不选也能直接确认。
        const init: Record<string, string> = {};
        for (const g of groups) {
          const pick = pickDefaultStandard(g);
          if (pick) init[g.key] = pick;
        }
        touchedGroups.current = new Set();
        setDivChoice(init);
        setDivergence(groups);
        // 后台再逐份比对一次：默认值先按修改时间给出来（快），确定结论随后补上。
        void runCompare(groups);
      }
      // 定时任务同步的结果要一起报：删/增都对用户有影响，不能只说「切换成功」。
      //
      // ⚠️ 四种「没同步」必须**说得出区别**（2026-11-11 修）：
      //    开关关着 / 切换前没有登录态 / 本来就是同一个账号 / 源账号本来就没任务。
      //    以前这四种在界面上都长得像「一切正常」，用户只能猜「是不是没生效」。
      const sync = r.automationSync;
      const syncNote = (() => {
        if (!sync) return "";
        if (sync.ok === false) return `定时任务未同步：${sync.error ?? "未知原因"}`;
        if (sync.enabled === false) {
          return "定时任务未同步（设置里这项是关的：设置 → 客户端 →「切换账号时同步 WorkBuddy 定时任务」）";
        }
        if (sync.notNeeded) return sync.reason ?? "";
        const copied = sync.copied?.length ?? 0;
        const dup = sync.skippedNames?.length ?? 0;
        // 覆盖模式独有的结果：改动的是目标账号原有那条，不是新增一条。
        // 两种结果必须**分开说**，否则「覆盖 4 个」会被读成「又多出 4 个任务」。
        const overwritten = sync.overwritten?.length ?? 0;
        // 同名同周期的多余行被并掉的数量（覆盖模式才有）。
        const mergedCount = sync.mergedNames?.length ?? 0;
        const extra = sync.extraDuplicates ?? 0;
        const dupNote =
          mergedCount > 0
            ? `；并掉 ${mergedCount} 条同名同周期重复`
            : extra > 0
              ? `；另有 ${extra} 条同名同周期重复未合并（改用「覆盖」模式可自动合并）`
              : "";
        // 源账号本来就没有任务 ⇒ 不占一行（那不是异常，也没什么可做的）。
        if (copied === 0 && dup === 0 && overwritten === 0 && mergedCount === 0) {
          return (sync.sourceCount ?? 0) === 0 ? "" : "没有需要同步的定时任务";
        }
        if (overwritten > 0) {
          return `定时任务${copied > 0 ? `新增 ${copied} 个、` : ""}覆盖 ${overwritten} 个${dupNote}`;
        }
        return `定时任务同步 ${copied} 个${dup > 0 ? `（${dup} 个已存在，跳过）` : ""}${dupNote}`;
      })();
      // 会话互通的结果同样要报：它写的是会话库，失败必须让用户看见，不许只报「切换成功」。
      const link = r.sessionLink;
      const linkNote = link ? sessionLinkNote(link) : "";
      const notes = [syncNote, linkNote].filter((s) => s.length > 0).join("；");
      toast.success(`已切换到 ${acc.name}`, notes ? { description: notes } : undefined);
      await load();
      // 切换已经结束，这扇窗没有剩余职责：留着只会挡住下面已经变成「当前登录」的账号卡。
      // 成功结果同时以 toast 形式留在屏幕上，关掉窗不会丢信息。
      autoCloseRef.current = window.setTimeout(() => {
        autoCloseRef.current = null;
        setSwitchTarget(null);
      }, AUTO_CLOSE_MS);
    } catch (e) {
      toast.error(api.asError(e));
      // 切号失败：立即按真实进程状态回退电源按钮（客户端若还在跑就仍是「已启动」）。
      void clientLife.recheck();
    } finally {
      switchLock.current = false;
      setSwitching(false);
      setSwitchProgress(null);
      setBusyId(null);
    }
  };

  const runRollback = async () => {
    setBusyId("rollback");
    try {
      await api.workbuddyRollback();
      toast.success("已回滚到上一次切换前的登录态");
      await load();
    } catch (e) {
      toast.error(api.asError(e));
    } finally {
      setBusyId(null);
    }
  };

  const runImportLocal = async () => {
    setBusyId("import");
    try {
      await api.workbuddyImportLocal();
      toast.success("已导入本机 WorkBuddy 登录态");
      await load();
    } catch (e) {
      toast.error(api.asError(e));
    } finally {
      setBusyId(null);
    }
  };

  const runRemove = async () => {
    const acc = deleteTarget;
    if (!acc) return;
    try {
      await api.workbuddyRemoveAccount(acc.id);
      // ⚠️ 这句是给用户的定心丸：后端删完会**立墓碑**（`workbuddy-import-blocklist.json`），
      // 启动时的自动导入不会再把这个身份搬回来。2026-10-09 之前没有这条护栏，用户删掉一个
      // 账号、重启后它自己从参考库回来了 —— **删除等于没删**。
      //（之后用户主动扫码 / 导入账号包把它加回来时，墓碑会自动撤掉。）
      toast.success(`已删除 ${acc.name}`, {
        description: "以后启动时不会再自动导入这个账号",
      });
      setDeleteTarget(null);
      await load();
    } catch (e) {
      toast.error(api.asError(e));
    }
  };

  const runRename = async () => {
    const acc = renameTarget;
    if (!acc) return;
    try {
      await api.workbuddyRenameAccount(acc.id, renameValue);
      toast.success("已保存显示名");
      setRenameTarget(null);
      await load();
    } catch (e) {
      toast.error(api.asError(e));
    }
  };

  /**
   * 导出账号包：后端写盘 → 资源管理器定位到文件。
   *
   * ⚠️ 以前是 Blob + `a.download` 让浏览器下载：落点由 WebView 决定，
   *    用户拿完根本不知道文件在哪，也没有路径能「打开给我看」。
   */
  /** 打开「数据目录」弹窗：先读当前值（含是否已手动指定）。 */
  async function openDirDialog() {
    setDirOpen(true);
    setDirError(null);
    try {
      const r = await api.workbuddyDataRootGet();
      if (!r.ok) throw new Error(r.error || "读取失败");
      setDirInfo({
        current: r.current,
        override: r.override ?? null,
        available: r.available,
        hasProjects: r.hasProjects,
        hasDb: r.hasDb,
      });
      setDirValue(r.current);
    } catch (e) {
      setDirError(api.asError(e).split("\n")[0]);
    }
  }

  async function saveDir(path: string | null) {
    setDirBusy(true);
    setDirError(null);
    try {
      const r = await api.workbuddyDataRootSet(path);
      const info = await api.workbuddyDataRootGet();
      setDirInfo({
        current: info.current,
        override: info.override ?? null,
        available: info.available,
        hasProjects: info.hasProjects,
        hasDb: info.hasDb,
      });
      setDirValue(info.current);
      if (!r.available) {
        // 保存成功但目录不像 WB 数据根：说清缺什么，不假装成功。
        setDirError("已保存，但这个目录里没找到 projects/ 或 workbuddy.db —— 请确认选的是 WorkBuddy 数据目录");
      } else {
        toast.success("数据目录已更新", { description: r.current });
        setDirOpen(false);
        await load();
      }
    } catch (e) {
      setDirError(api.asError(e).split("\n")[0]);
    } finally {
      setDirBusy(false);
    }
  }

  const runExport = async () => {
    setBusyId("export");
    try {
      const r = await api.workbuddyExportPack();
      toast.success(`账号包已导出（${r.count} 个账号）`, { description: r.path });
      void api.traeRevealPath(r.path).catch(() => {});
    } catch (e) {
      toast.error("导出账号包失败", { description: api.asError(e) });
    } finally {
      setBusyId(null);
    }
  };

  const runImportFile = async (file: File) => {
    setBusyId("import-file");
    try {
      const payload = JSON.parse(await file.text());
      const preview = await api.workbuddyPreviewImport(payload);
      const r = await api.workbuddyImportAccounts(payload, "merge");
      toast.success(
        `已导入：新增 ${r.created ?? 0} 个，更新 ${r.updated ?? 0} 个（预览 ${preview.count} 项）`,
      );
      await load();
    } catch (e) {
      toast.error(api.asError(e));
    } finally {
      setBusyId(null);
    }
  };

  // 注：原来这里有个 `runImportReference()`（手动搬家）。2026-10-09 起搬家里程移到
  // `main.tsx` 的启动编排里自动跑，界面上不再有入口，所以这个函数整段删掉了。

  // ---- OAuth 扫码 ----
  //
  // ⚠️ 积分状态在这里就要拿到：扫码登录成功后要**主动重查一次积分**（见 `pollOauth`），
  //    而 `useWorkbuddyCredits` 只在组件挂载时查一次 —— 不重查的话，新账号卡片会是空的、
  //    旧账号还挂着上一次的失败提示，用户看到的就是「登录完成但页面没刷新」（2026-12-04 反馈）。
  const credits = useWorkbuddyCredits();
  const viewPrefs = useAccountViewPrefs();

  const startOauth = async () => {
    setBusyId("oauth");
    try {
      const r = await api.workbuddyOauthStart();
      setOauth(r);
      setOauthNote("等待浏览器完成授权…");
      await api.workbuddyOpenUrl(r.verificationUri);
      if (pollRef.current !== null) window.clearInterval(pollRef.current);
      pollRef.current = window.setInterval(() => void pollOauth(r.loginId), 2000);
    } catch (e) {
      toast.error(api.asError(e));
    } finally {
      setBusyId(null);
    }
  };

  const pollOauth = async (loginId: string) => {
    try {
      const r: WorkbuddyOAuthPoll = await api.workbuddyOauthPoll(loginId);
      if (!r.done) return;
      if (pollRef.current !== null) {
        window.clearInterval(pollRef.current);
        pollRef.current = null;
      }
      if (r.error) {
        setOauthNote(`登录失败：${r.error}`);
        toast.error(r.error);
      } else {
        setOauthNote(`登录完成：${r.result?.name ?? "新账号"}`);
        toast.success("账号已加入账号库");
        // ⚠️ 先清 `wb-accounts` 缓存再 `load()`：`load` 会读 5 分钟缓存直接返回，
        // 新高账号不出现、积分却已经多一个（Trae 侧 2026-12-13 就是这么复现的）。
        invalidate("wb-accounts");
        // 账号列表与积分是**两个数据源**：`load()` 只重读账号库，
        // 积分要靠 hook 自己重查。少这一步，新账号卡片没数字、旧失败状态也不清，
        // 用户会以为「登录没生效、得手动点刷新」。
        await load();
        await credits.refresh();
      }
    } catch (e) {
      setOauthNote(api.asError(e));
    }
  };

  const stopOauth = async () => {
    if (pollRef.current !== null) {
      window.clearInterval(pollRef.current);
      pollRef.current = null;
    }
    if (oauth) await api.workbuddyOauthStop(oauth.loginId);
    setOauth(null);
  };

  const accounts = list?.accounts ?? [];

  // ---- 积分：与账号卡片融合显示 ----
  // `credits` 在 OAuth 段之前就取好了（扫码成功后要主动重查），这里不再重复声明。

  /** uid → 积分查询失败原因。按 uid 匹配：积分账号本来就是本工具账号库里的账号。 */
  const creditByUid = useMemo(() => {
    const m = new Map<string, WbCreditItem>();
    for (const it of credits.result?.accounts ?? []) {
      m.set(it.account.uid.toLowerCase(), it);
    }
    return m;
  }, [credits.result]);

  /** uid → 查询失败原因。 */
  const creditErrorByUid = useMemo(() => {
    const m = new Map<string, string>();
    for (const e of credits.result?.errors ?? []) {
      if (e.uid) m.set(e.uid.toLowerCase(), e.error);
    }
    return m;
  }, [credits.result]);

  const creditsLoading = credits.result === null && credits.error === null;

  // issue #34：按「最快到期积分包」排序（默认顺序 / 最快到期，用户可切换）。
  const sortedAccounts = useMemo(
    () =>
      sortByCreditExpiry(
        accounts,
        (acc) => {
          const it = creditByUid.get(acc.uid.toLowerCase());
          return soonestCreditExpiry(it ? wbItemToView(it) : null);
        },
        viewPrefs.sort,
      ),
    [accounts, creditByUid, viewPrefs.sort],
  );

  return (
    <div className="mx-auto w-full max-w-6xl px-4 py-6">
      <div className="mb-5 flex flex-wrap items-end justify-between gap-3">
        <div>
          <h1 className="text-xl font-semibold">WorkBuddy 账号管理</h1>
          <p className="mt-1 text-sm text-muted-foreground">
            国内版 · 登录态文件{" "}
            <code className="rounded bg-muted px-1 text-xs">
              {list?.authFilePath ?? "workbuddy-desktop.info"}
            </code>
          </p>
        </div>
        <div className="flex flex-wrap items-center gap-2">
          {/* ⚠️ 2026-11-08 用户要求：前端隐藏入口，后端导入命令保留。
              恢复方式：`@/lib/feature-flags` 的 `SHOW_LOCAL_LOGIN_IMPORT` 改回 true。 */}
          {SHOW_LOCAL_LOGIN_IMPORT ? (
            <Button variant="outline" size="sm" onClick={() => void runImportLocal()} disabled={busyId !== null}>
              {busyId === "import" ? <Loader2 className="size-4 animate-spin" /> : <LogIn className="size-4" />}
              导入本机登录态
            </Button>
          ) : null}
          <Button variant="outline" size="sm" onClick={() => void startOauth()} disabled={busyId !== null}>
            {busyId === "oauth" ? <Loader2 className="size-4 animate-spin" /> : <UserPlus className="size-4" />}
            扫码添加账号
          </Button>
          {/* 手上已有 token 时用这条：不重新走授权，也就不消耗 re 额度 */}
          <Button
            variant="outline"
            size="sm"
            onClick={() => {
              setTokenError(null);
              setTokenOpen(true);
            }}
            disabled={busyId !== null}
          >
            <KeyRound className="size-4" />
            手动填 Token
          </Button>
          {/* ⚠️ 这里曾经有个「导入参考工具账号」按钮，2026-10-09 起**删掉了** ——
              改为 `main.tsx` 启动时自动导入（幂等，只搬明文，本地已可用的不覆盖）。
              删按钮时**必须**同步改掉指着它的文案（积分卡片红字 + 首页注意事项），
              否则就是 T42 那个坑的反面：入口没了、提示还在叫用户去点。 */}
          <Button
            variant="outline"
            size="sm"
            onClick={() => void openDirDialog()}
            title="指定 WorkBuddy 数据目录：把 ~/.workbuddy 挪到别的盘、或做成 junction 后，在这里指过去"
          >
            <FolderCog className="size-4" />
            数据目录
          </Button>
          <Button variant="outline" size="sm" onClick={() => void runExport()} disabled={busyId !== null}>
            <FileDown className="size-4" />
            导出账号包
          </Button>
          <Button variant="outline" size="sm" asChild>
            <label className="cursor-pointer">
              <FileUp className="size-4" />
              导入账号包
              <input
                type="file"
                accept="application/json"
                className="hidden"
                onChange={(e) => {
                  const f = e.target.files?.[0];
                  if (f) void runImportFile(f);
                  e.target.value = "";
                }}
              />
            </label>
          </Button>
          {/* 签到：只签本页客户端的账号（WorkBuddy 只有一个客户端，所以就是全部）。
              与首页那个「一键签到」是**同一套实现**（`CheckinButton`），只是 scope 不同。
              签成功后刷新一次积分，免得同屏出现「新余额」和「旧数字」。 */}
          <CheckinButton scope="workbuddy" onSuccess={() => void credits.refresh()} />
        </div>
      </div>

      {error && (
        <Alert variant="destructive" className="mb-4">
          <AlertTriangle className="size-4" />
          <AlertTitle>读取账号库失败</AlertTitle>
          <AlertDescription>
            <div className="break-all">{error}</div>
            {/* ⚠️ 这一句很关键：读取失败长得和「账号库是空的」一模一样，
                不说清楚会被当成账号丢了（2026-10-08 真的这么误会过一次）。 */}
            <div className="mt-1 text-xs opacity-80">
              这是<span className="font-medium">读取</span>失败，不是账号被删。账号库文件{" "}
              <code className="rounded bg-background/40 px-1">~/.twin-switch/workbuddy-accounts.json</code>{" "}
              不会被本操作改动，修好读取问题后账号就会回来。
            </div>
          </AlertDescription>
        </Alert>
      )}

      {/* 手动添加 token：不走授权流程，不消耗 re 额度 */}
      {/* 官方用量已移到「账号管理」页（与积分概要同屏对照）——
          这里不能什么都不说：功能"消失"和"坏了"在用户眼里是一样的。 */}
      <p className="mt-3 text-[11px] text-muted-foreground">
        官方用量（账单级）已移到「账号管理」页，与积分概要并排对照；本页只保留账号与积分卡。
      </p>

      {/* 数据目录（issue #26）：默认 ~/.workbuddy；C 盘紧张/做过 junction 时手动指过去 */}
      <Dialog open={dirOpen} onOpenChange={(v) => (v ? null : setDirOpen(false))}>
        <DialogContent className="max-w-lg">
          <DialogHeader>
            <DialogTitle>WorkBuddy 数据目录</DialogTitle>
            <DialogDescription className="break-words">
              工具默认读 <code className="font-mono">~/.workbuddy</code>。如果你把它挪到了别的盘、
              或做成了目录映射（junction / 软链），在这里指过去即可。
            </DialogDescription>
          </DialogHeader>

          <div className="space-y-3">
            <div className="rounded-lg bg-muted/40 px-3 py-2 text-[11px]">
              <div>
                当前使用：<code className="break-all font-mono">{dirInfo?.current ?? "读取中…"}</code>
              </div>
              <div className="mt-1 text-muted-foreground">
                {dirInfo
                  ? dirInfo.available
                    ? `已就绪（${dirInfo.override ? "手动指定" : "默认目录"}）`
                    : `不可用：${dirInfo.hasProjects ? "" : "缺 projects/ 目录 "}${dirInfo.hasDb ? "" : "缺 workbuddy.db"}`
                  : "—"}
              </div>
            </div>

            <label className="block space-y-1">
              <span className="text-xs font-medium">指定新的数据目录</span>
              <Input
                value={dirValue}
                onChange={(e) => setDirValue(e.target.value)}
                placeholder="例如 D://WorkBuddyData"
                className="h-8 font-mono text-xs"
              />
              <span className="block text-[10px] leading-4 text-muted-foreground">
                这个目录里应该直接能看到 <code className="font-mono">projects/</code> 和{" "}
                <code className="font-mono">workbuddy.db</code>（不是它们的上一级）。
              </span>
            </label>

            {dirError && (
              <div className="flex items-start gap-2 rounded-lg border border-destructive/30 bg-destructive/5 px-3 py-2 text-xs text-destructive">
                <AlertTriangle className="mt-0.5 size-3.5 shrink-0" />
                <span className="break-all">{dirError}</span>
              </div>
            )}
          </div>

          <DialogFooter>
            <Button
              variant="ghost"
              size="sm"
              disabled={dirBusy || !dirInfo?.override}
              onClick={() => void saveDir(null)}
              title="清除手动指定，回到 ~/.workbuddy"
            >
              恢复默认
            </Button>
            <Button
              variant="outline"
              size="sm"
              disabled={dirBusy}
              onClick={() => setDirOpen(false)}
            >
              取消
            </Button>
            <Button size="sm" disabled={dirBusy || !dirValue.trim()} onClick={() => void saveDir(dirValue.trim())}>
              {dirBusy ? <Loader2 className="size-4 animate-spin" /> : null}
              保存
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      <Dialog
        open={tokenOpen}
        onOpenChange={(v) => {
          if (!v && !tokenBusy) {
            setTokenOpen(false);
            setTokenError(null);
          }
        }}
      >
        <DialogContent className="max-w-xl">
          <DialogHeader>
            <DialogTitle>手动添加账号（Token）</DialogTitle>
            <DialogDescription className="break-words">
              从已登录的 WorkBuddy 里复制 token 填进来即可，<span className="text-foreground">不重新走授权</span>（也就不会消耗 re 额度）。
              添加后可以像其它账号一样切换。
            </DialogDescription>
          </DialogHeader>

          <div className="space-y-3">
            <label className="block space-y-1">
              <span className="text-xs font-medium">
                access_token <span className="text-destructive">*</span>
              </span>
              <textarea
                value={tokenAccess}
                onChange={(e) => setTokenAccess(e.target.value)}
                placeholder="eyJhbGciOiJSUzI1NiIs…（三段式 JWT，可带 Bearer 前缀）"
                rows={3}
                spellCheck={false}
                className="w-full resize-y rounded-lg border border-border bg-background px-2 py-1.5 font-mono text-[11px] leading-relaxed outline-none focus:border-primary"
              />
            </label>

            <label className="block space-y-1">
              <span className="text-xs font-medium">
                refresh_token（<span className="text-amber-600 dark:text-amber-400">强烈建议填</span>）
              </span>
              <textarea
                value={tokenRefresh}
                onChange={(e) => setTokenRefresh(e.target.value)}
                placeholder="不填也能查积分，但一旦这个账号在别处登录 / 客户端刷新，服务端就会把这枚 access_token 判失效，本工具没有东西可续期，只能重新抓一次"
                rows={3}
                spellCheck={false}
                className="w-full resize-y rounded-lg border border-border bg-background px-2 py-1.5 font-mono text-[11px] leading-relaxed outline-none focus:border-primary"
              />
              <span className="block text-[10px] leading-4 text-muted-foreground">
                留空时本工具会去本机 WorkBuddy 登录态里找同账号的 refresh_token 自动补上；找不到就按「一次性」处理。
              </span>
            </label>

            <div className="grid gap-3 sm:grid-cols-2">
              <label className="block space-y-1">
                <span className="text-xs font-medium">域名（可留空）</span>
                <Input
                  value={tokenDomain}
                  onChange={(e) => setTokenDomain(e.target.value)}
                  placeholder="留空＝按 token 自动判断（codebuddy.cn / workbuddy.cn）"
                  className="h-8 font-mono text-xs"
                />
              </label>
              <label className="block space-y-1">
                <span className="text-xs font-medium">显示名（可选）</span>
                <Input
                  value={tokenName}
                  onChange={(e) => setTokenName(e.target.value)}
                  placeholder="留空则用 token 里的昵称"
                  className="h-8 text-xs"
                />
              </label>
            </div>

            <div className="rounded-lg bg-muted/40 px-3 py-2 text-[11px] text-muted-foreground">
              <div className="font-medium text-foreground">怎么拿到 token</div>
              <div className="mt-1">
                在已登录的 WorkBuddy 里打开 DevTools（Ctrl+Shift+I）→ Application → Local Storage，
                或看 Network 里任意请求的{" "}
                <code className="font-mono">authorization: Bearer …</code>；整段复制即可（带不带
                Bearer 都认）。
              </div>
              <div className="mt-1">
                token 会存进本工具账号库；校验只做本地判断（是否三段、是否过期、两个 token
                是否同一账号），不发网络请求。
              </div>
            </div>

            {tokenError && (
              <div className="flex items-start gap-2 rounded-lg border border-destructive/30 bg-destructive/5 px-3 py-2 text-xs text-destructive">
                <AlertTriangle className="mt-0.5 size-3.5 shrink-0" />
                <span className="break-all">{tokenError}</span>
              </div>
            )}
          </div>

          <DialogFooter>
            <Button
              variant="outline"
              size="sm"
              disabled={tokenBusy}
              onClick={() => {
                setTokenOpen(false);
                setTokenError(null);
              }}
            >
              取消
            </Button>
            <Button
              size="sm"
              disabled={tokenBusy || tokenAccess.trim().length === 0}
              onClick={() => void submitToken()}
              className="gap-1.5"
            >
              {tokenBusy ? <Loader2 className="size-3.5 animate-spin" /> : <KeyRound className="size-3.5" />}
              添加
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      {oauth && (
        <Alert className="mb-4">
          <LogIn className="size-4" />
          <AlertTitle>扫码登录</AlertTitle>
          <AlertDescription className="space-y-2">
            <div>{oauthNote}</div>
            <div className="flex items-center gap-2">
              <Button variant="outline" size="sm" onClick={() => void api.workbuddyOpenUrl(oauth.verificationUri)}>
                <ExternalLink className="size-4" />
                重新打开授权页
              </Button>
              <Button variant="ghost" size="sm" onClick={() => void stopOauth()}>
                取消
              </Button>
            </div>
            <div className="break-all font-mono text-xs text-muted-foreground">{oauth.verificationUri}</div>
          </AlertDescription>
        </Alert>
      )}

      {/* 顶部工具条：账号数 + 合计积分 + 刷新积分 */}
      <div className="mb-4">
        <CreditsHeader
          credits={credits}
          accountCount={accounts.length}
          // 一键续期只作用于本页账号（首页没有这个入口），确认后才执行。
          actions={
            <RenewAllTokensButton
              product="WorkBuddy"
              ids={accounts.map((a) => a.id)}
              renew={(id) => api.workbuddyAccountTokenRefresh(id, true)}
              onFinished={() => {
                void load();
                void credits.refresh();
              }}
            />
          }
        />
      </div>


      {loading ? (
        <div className="grid gap-4 sm:grid-cols-2 xl:grid-cols-3">
          <Skeleton className="h-56 rounded-2xl" />
          <Skeleton className="h-56 rounded-2xl" />
        </div>
      ) : error ? null : accounts.length === 0 ? (
        <Card>
          <CardContent className="py-10 text-center text-sm text-muted-foreground">
            账号库还是空的。点「扫码添加账号」新增，或用「导入账号包」把已有账号搬进来。
          </CardContent>
        </Card>
      ) : (
        <>
          <div className="mb-3 flex justify-end">
            <AccountViewControls
              view={viewPrefs.view}
              sort={viewPrefs.sort}
              onViewChange={viewPrefs.setView}
              onSortChange={viewPrefs.setSort}
              count={sortedAccounts.length}
            />
          </div>
          <div
            className={
              viewPrefs.view === "list"
                ? "flex flex-col gap-2"
                : "grid gap-4 sm:grid-cols-2 xl:grid-cols-3"
            }
          >
            {sortedAccounts.map((acc) => {
              const key = acc.uid.toLowerCase();
              return (
                <WorkbuddyAccountCard
                  key={acc.id}
                  acc={acc}
                  credit={creditByUid.get(key) ?? null}
                  creditError={creditErrorByUid.get(key) ?? null}
                  creditsLoading={creditsLoading}
                  viewMode={viewPrefs.view}
                  busy={busyId === acc.id}
                  busyLabel={
                    busyId === acc.id && switching
                      ? `切换中${switchProgress ? ` ${switchProgress.percent}%` : ""}${switchProgress?.label ? ` · ${switchProgress.label}` : ""}`
                      : undefined
                  }
                  locked={busyId !== null || switching || finishing}
                  clientState={clientLife.state}
                  onSwitch={() => powerAction(acc)}
                  onRename={() => {
                    setRenameTarget(acc);
                    setRenameValue(acc.name);
                  }}
                  onDelete={() => setDeleteTarget(acc)}
                  onAvatarClick={() => setTokenTarget(acc)}
                  onExpand={() => {
                    const it = creditByUid.get(key);
                    if (it) credits.setExpand(it);
                  }}
                  onRefreshCredits={() => void credits.refreshOne(acc.id)}
                  creditsRefreshing={credits.refreshingId === acc.id}
                />
              );
            })}
          </div>
        </>
      )}

      {/* 成长任务：**默认隐藏**，靠暗号叫出（版本号连点 5 次 / Ctrl+Shift+Alt+G）。
          未叫出时不渲染、不请求，页面上不留痕迹。 */}
      {growthRevealed && accounts.length > 0 ? (
        <div className="mt-8">
          <WorkbuddyGrowthCard
            accounts={accounts.map((a) => ({ id: a.id, name: a.name || a.nickname || a.id }))}
            defaultAccountId={accounts.find((a) => a.isCurrent)?.id}
          />
        </div>
      ) : null}

      <div className="mt-8">
        <Card>
          <CardHeader className="pb-3">
            <CardTitle className="text-base">回滚</CardTitle>
            <CardDescription>
              把登录态恢复成上一次切换前的那份（用切换前自动备份的 <code>workbuddy-desktop.*.info</code>）。
            </CardDescription>
          </CardHeader>
          <CardContent>
            <Button variant="outline" onClick={() => void runRollback()} disabled={busyId !== null}>
              {busyId === "rollback" ? <Loader2 className="size-4 animate-spin" /> : <RotateCcw className="size-4" />}
              {busyId === "rollback" ? "回滚中…" : "回滚到上一次切换前"}
            </Button>
          </CardContent>
        </Card>
      </div>

      {/* 切换确认。成功后由 `runSwitch` 里那个定时器自动关掉（见 `AUTO_CLOSE_MS`）。 */}
      <Dialog
        open={switchTarget !== null}
        onOpenChange={(o) => {
          // 切换进行中禁止关闭（Esc / 点遮罩 / 右上角 X 都走这里）；关闭按钮也禁用。
          if (!o && switching) return;
          if (!o) closeSwitch();
        }}
      >
        <DialogContent>
          <DialogHeader>
            <DialogTitle>切换到「{switchTarget?.name}」</DialogTitle>
            <DialogDescription>
              切换会结束 WorkBuddy 的全部进程，未保存的会话会中断；写登录态失败会自动还原备份。
            </DialogDescription>
          </DialogHeader>
          {precheck && (
            <div className="space-y-1 rounded-md border p-3 text-sm">
              <div className="flex justify-between">
                <span className="text-muted-foreground">客户端运行状态</span>
                <span>{precheck.running ? "运行中（将被结束）" : "未运行"}</span>
              </div>
              <div className="flex justify-between">
                <span className="text-muted-foreground">凭据</span>
                <span>{precheck.hasToken ? "可用" : "缺失，无法切换"}</span>
              </div>
              {precheck.alreadyCurrent && (
                <div className="flex items-center gap-1.5 text-amber-600">
                  <CheckCircle2 className="size-4" />
                  该账号已经是当前登录账号
                </div>
              )}
            </div>
          )}
          {/* 会话同步勾选表：当前账号全部会话，已关联的默认勾上 */}
          {switchTarget && !precheck?.alreadyCurrent && (
            <div className="space-y-2">
              <div className="flex items-center justify-between gap-2">
                <span className="text-sm font-medium">会话同步</span>
                {plan && (
                  <span className="text-xs text-muted-foreground">
                    已勾 {checked.size} / {plan.counts.total}
                    {(plan.counts.dupGroups ?? 0) > 0
                      ? ` · 同标题重复 ${plan.counts.dupGroups} 组（默认只同步最新一份）`
                      : ""}
                  </span>
                )}
              </div>
              <p className="text-xs text-muted-foreground">
                已关联的默认勾选：切换后把当前账号的内容同步过去；取消勾选 = 这次不同步。
                未关联的默认空着，勾上才会新建副本并建立关联。
              </p>
              {planLoading && (
                <div className="flex items-center gap-2 text-xs text-muted-foreground">
                  <Loader2 className="size-3.5 animate-spin" />
                  正在读取当前账号的会话…
                </div>
              )}
              {planError && (
                <div className="text-xs text-destructive">
                  读取会话清单失败：{planError}
                  <span className="block text-muted-foreground">
                    本次切换将按设置里的「自动同步会话」执行，不会动你没看到的会话。
                  </span>
                </div>
              )}
              {plan && (
                <>
                  <div className="flex items-center gap-2">
                    <Input
                      value={sessionQuery}
                      onChange={(e) => setSessionQuery(e.target.value)}
                      placeholder="搜索标题或目录…"
                      className="h-8"
                    />
                    <Button
                      variant="outline"
                      size="sm"
                      onClick={() =>
                        // 只勾**当前看得见**的行：把折叠起来的较旧副本一起勾上，
                        // 等于绕过「不同步重复副本」这个默认，不能悄悄发生。
                        setChecked(
                          new Set(visibleSessions.filter((r) => !r.disabled).map((r) => r.sessionId)),
                        )
                      }
                    >
                      全选
                    </Button>
                    <Button variant="ghost" size="sm" onClick={() => setChecked(new Set())}>
                      清空
                    </Button>
                  </div>
                  {dupOlders.length > 0 && (
                    <label className="flex cursor-pointer items-center gap-1.5 text-[11px] text-muted-foreground">
                      <input
                        type="checkbox"
                        className="size-3.5"
                        checked={onlyNewest}
                        onChange={(e) => setOnlyNewest(e.target.checked)}
                      />
                      只看最新副本（已折叠 {dupOlders.length} 个同标题较旧副本；定时任务每次运行都会新建一条同名会话）
                    </label>
                  )}
                  <div className="max-h-56 space-y-0.5 overflow-auto rounded-md border p-1">
                    {visibleSessions.length === 0 && (
                      <div className="px-2 py-3 text-xs text-muted-foreground">没有匹配的会话</div>
                    )}
                    {visibleSessions.map((row) => {
                      const on = checked.has(row.sessionId);
                      const older = (row.dupGroupSize ?? 1) > 1 && row.isNewest === false;
                      return (
                        <label
                          key={row.sessionId}
                          title={row.sessionId}
                          className={
                            "flex items-start gap-2 rounded px-2 py-1.5 hover:bg-accent/50 " +
                            (row.disabled ? "cursor-not-allowed opacity-50" : "cursor-pointer")
                          }
                        >
                          <input
                            type="checkbox"
                            className="mt-0.5 size-3.5"
                            checked={on}
                            disabled={row.disabled}
                            onChange={(e) => {
                              const next = new Set(checked);
                              if (e.target.checked) next.add(row.sessionId);
                              else next.delete(row.sessionId);
                              setChecked(next);
                            }}
                          />
                          <span className="min-w-0 flex-1">
                            <span className="flex items-center gap-1.5">
                              <span className="min-w-0 flex-1 truncate text-[13px]">{row.title}</span>
                              {older && (
                                <span className="shrink-0 rounded-full border border-amber-500/30 bg-amber-500/10 px-1.5 py-0.5 text-[10px] text-amber-600">
                                  同组较旧
                                </span>
                              )}
                            </span>
                            <span className="block truncate text-[11px] text-muted-foreground">
                              {linkStateLabel(row.state)}
                              {row.disabled
                                ? " · 无正文，无法复制"
                                : ` · ${new Date(row.updatedAt).toLocaleString()}`}
                              {older && row.dupNote ? ` · ${row.dupNote}` : ""}
                            </span>
                          </span>
                        </label>
                      );
                    })}
                  </div>
                </>
              )}
            </div>
          )}
          {switchResult && (
            <div
              className={
                switchResult.relaunchError || switchResult.revertedTo
                  ? "rounded-md border border-amber-500/40 bg-amber-500/10 p-3 text-sm"
                  : "rounded-md border border-emerald-500/40 bg-emerald-500/10 p-3 text-sm"
              }
            >
              切换完成：结束 {switchResult.killed.length} 个进程
              {switchResult.relaunched ? "，已重启客户端" : "，未重启客户端"}
              {/* ⚠️ 「客户端没起来」与「起来了但又换回旧账号」必须各自点名：
                  以前只写「已重启」/「未重启」，两种失败都长得像成功
                  （2026-12-12 用户反馈「显示切换成功，实际还在旧账号」）。 */}
              {switchResult.relaunchError ? (
                <span className="mt-1 block text-xs text-amber-700 dark:text-amber-300">
                  登录态已写入，但客户端没启动起来：{switchResult.relaunchError}
                </span>
              ) : null}
              {switchResult.revertedTo ? (
                <span className="mt-1 block text-xs text-amber-700 dark:text-amber-300">
                  客户端启动后把账号换回了 {switchResult.revertedTo.slice(0, 10)}… ——
                  说明它没有接受新账号（常见原因：该账号 token 已被别处登录挤掉）。
                </span>
              ) : null}
              <span className="mt-1 block text-xs text-muted-foreground">
                此窗口即将自动关闭（结果也会留在右下角提示里）。
              </span>
              {switchResult.sessionLink?.ok === false && (
                <span className="mt-1 block text-xs text-destructive">
                  会话未同步：{switchResult.sessionLink.error ?? "未知原因"}
                </span>
              )}
            </div>
          )}
          {switching ? (
            <ProgressLine
              percent={switchProgress?.percent ?? 0}
              label={switchProgress?.label || "正在切换，请稍候…"}
            />
          ) : null}
          <DialogFooter>
            <Button variant="ghost" onClick={closeSwitch} disabled={switching}>
              关闭
            </Button>
            <Button
              onClick={() => void runSwitch()}
              disabled={
                busyId !== null || switching || !precheck?.hasToken || precheck?.alreadyCurrent
              }
            >
              {switching ? (
                <>
                  <Loader2 className="size-4 animate-spin" />
                  切换中 {switchProgress?.percent ?? 0}%
                </>
              ) : (
                "确认切换"
              )}
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      {/* 改名 */}
      <Dialog
        open={renameTarget !== null}
        onOpenChange={(o) => {
          if (!o) setRenameTarget(null);
        }}
      >
        <DialogContent>
          <DialogHeader>
            <DialogTitle>显示名</DialogTitle>
            <DialogDescription>只改本工具里的显示名，不会改动 WorkBuddy 账号本身的昵称。</DialogDescription>
          </DialogHeader>
          <Input value={renameValue} onChange={(e) => setRenameValue(e.target.value)} placeholder="留空则回落到昵称" />
          <DialogFooter>
            <Button variant="ghost" onClick={() => setRenameTarget(null)}>
              取消
            </Button>
            <Button onClick={() => void runRename()}>保存</Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      {/* 账号 token 弹窗（点头像打开）：看 / 复制 / 续期。与 Trae 侧共用同一组件。 */}
      <AccountTokenDialog
        open={tokenTarget !== null}
        onOpenChange={(v) => !v && setTokenTarget(null)}
        provider="workbuddy"
        targetKey={null}
        accountId={tokenTarget?.id ?? null}
        accountName={tokenTarget?.name ?? null}
        onRefreshed={() => void load()}
      />

      {/* 删除 */}
      <Dialog
        open={deleteTarget !== null}
        onOpenChange={(o) => {
          if (!o) setDeleteTarget(null);
        }}
      >
        <DialogContent>
          <DialogHeader>
            <DialogTitle>删除「{deleteTarget?.name}」？</DialogTitle>
            <DialogDescription>
              只从本工具的账号库里删除这条记录，<b>不会</b>动 WorkBuddy 的登录态与会话数据。
            </DialogDescription>
          </DialogHeader>
          <DialogFooter>
            <Button variant="ghost" onClick={() => setDeleteTarget(null)}>
              取消
            </Button>
            <Button variant="destructive" onClick={() => void runRemove()}>
              删除
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      {/* 分歧裁决：客户端**还没启动**，等这里选完再启 */}
      <Dialog
        open={divergence !== null}
        onOpenChange={(o) => {
          // 收尾（同步 + 启动客户端）进行中禁止关窗：Esc / 点遮罩都不行。
          if (!o) {
            if (finishing) return;
            // 关窗也要把客户端拉起来 —— 否则 WorkBuddy 一直被晾着。
            void finishDivergence([]);
          }
        }}
      >
        <DialogContent className="max-w-2xl">
          <DialogHeader>
            <DialogTitle className="flex items-center gap-2">
              <AlertTriangle className="size-4 text-amber-600" />
              有 {divergence?.length ?? 0} 段会话内容不一致
            </DialogTitle>
            {comparing ? (
              <div className="flex items-center gap-1.5 text-[11px] text-muted-foreground">
                <Loader2 className="size-3 animate-spin" />
                正在逐份重新比对内容
                {compareProgress
                  ? `（${compareProgress.done}/${compareProgress.total} 份 · ${compareProgress.percent}%）`
                  : ""}
                （大文件可能要几十秒）—— 结论出来后会自动更新
              </div>
            ) : null}
            <DialogDescription className="space-y-2">
              <span className="block">
                这些对话在各个账号里都往前走过，工具不替你决定谁对。
                选一份作为标准，会把它的内容同步给同组的其它账号（覆盖前各自备份）。
              </span>
              <span className="block">
                每段列出了整组的副本，并已逐份重新比对（不是拿上次的结论）；默认勾选内容最新的那份。
              </span>
              <span className="block text-amber-700 dark:text-amber-400">
                WorkBuddy 现在还没启动 —— 选完（或点「不做改动」）才会启动。
              </span>
            </DialogDescription>
          </DialogHeader>

          <div className="max-h-[52vh] space-y-3 overflow-y-auto pr-1">
            {(divergence ?? []).map((g) => (
              <div key={g.key} className="rounded-lg border border-border px-3 py-2.5">
                <div className="truncate text-sm font-medium">{g.title || g.key}</div>
                <div className="mt-0.5 text-[11px] text-muted-foreground">
                  {g.memberCount} 个账号参与 · 选一份作为标准
                </div>
                <div className="mt-2 space-y-1">
                  {g.members.map((m) => {
                    const disabled = !m.sessionId || m.contentState === "gone";
                    const checked = divChoice[g.key] === m.sessionId;
                    // 「最新」按内容判定优先；没比对结论时按修改时间标，并写清楚依据。
                    const newestId = g.newestSessionId || g.newestByTimeSessionId;
                    const isNewest = !!m.sessionId && (m.sessionId === newestId || m.isNewest);
                    const newestByTime = isNewest && g.newestBasis !== "content" && !m.isNewest;
                    return (
                      <label
                        key={`${g.key}:${m.sessionId || m.uid}`}
                        className={cn(
                          "flex cursor-pointer items-start gap-2 rounded-md border px-2 py-1.5",
                          checked ? "border-primary bg-primary/5" : "border-border",
                          (disabled || finishing) && "pointer-events-none opacity-50",
                        )}
                      >
                        <input
                          type="radio"
                          className="mt-1 size-3.5 shrink-0"
                          name={`divergence-${g.key}`}
                          checked={checked}
                          disabled={disabled || finishing}
                          onChange={() => {
                            // 记下「这组是用户亲手选的」，后台比对回来不许覆盖。
                            touchedGroups.current.add(g.key);
                            setDivChoice((prev) => ({ ...prev, [g.key]: m.sessionId }));
                          }}
                        />
                        <div className="min-w-0 flex-1">
                          <div className="flex flex-wrap items-center gap-1.5">
                            <span className="text-xs font-medium">{m.accountName}</span>
                            {isNewest ? (
                              <span className="rounded bg-emerald-500/10 px-1 text-[10px] text-emerald-600">
                                {newestByTime ? "最新（按修改时间）" : "最新"}
                              </span>
                            ) : null}
                            <span className="text-[10px] text-muted-foreground">
                              {m.recordCount != null ? `${m.recordCount} 条 · ` : ""}
                              {m.updatedAt ? new Date(m.updatedAt).toLocaleString("zh-CN") : "—"}
                            </span>
                          </div>
                          <div className="text-[10px] text-muted-foreground">
                            {m.contentState === "gone"
                              ? "这份副本已不存在"
                              : m.contentState === "missing"
                                ? "正文文件缺失"
                                : m.reason}
                          </div>
                        </div>
                      </label>
                    );
                  })}
                </div>
              </div>
            ))}
          </div>

          {finishing ? (
            <ProgressLine
              percent={switchProgress?.percent ?? 0}
              label={switchProgress?.label || "正在同步并启动客户端…"}
            />
          ) : null}
          <DialogFooter>
            <Button
              variant="outline"
              disabled={finishing}
              onClick={() => void finishDivergence([])}
            >
              {finishing ? "进行中" : "不做改动，直接启动"}
            </Button>
            <Button
              disabled={finishing}
              onClick={() =>
                void finishDivergence(
                  Object.entries(divChoice)
                    .filter(([, sid]) => sid)
                    .map(([groupKey, sessionId]) => ({ groupKey, sessionId })),
                )
              }
            >
              {finishing ? (
                <>
                  <Loader2 className="size-4 animate-spin" />
                  进行中 {switchProgress?.percent ?? 0}%
                </>
              ) : (
                "按所选同步并启动"
              )}
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      {/* 全部积分包 */}
      <CreditsDialog item={credits.expand} onClose={() => credits.setExpand(null)} />
    </div>
  );
}
