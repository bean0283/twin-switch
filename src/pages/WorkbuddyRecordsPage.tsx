import { Fragment, useCallback, useEffect, useMemo, useState, useRef } from "react";
import { useSearchParams } from "react-router-dom";
import { toast } from "sonner";
import {
  AlertTriangle,
  ChevronDown,
  Copy,
  Eye,
  FileDown,
  FolderOpen,
  LayoutList,
  Layers,
  Link2,
  Link2Off,
  Loader2,
  Pencil,
  Pin,
  RefreshCw,
  Archive,
  PackageOpen,
  ScrollText,
  Search,
  Trash2,
  X,
} from "lucide-react";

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
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { ResizableDialogContent } from "@/components/ui/resizable-dialog-content";
import { SessionPackImportDialog } from "@/components/session-pack-import-dialog";
import { ConfirmDialog, type ConfirmSpec } from "@/components/confirm-dialog";
import { WorkbuddySessionEditor } from "@/components/workbuddy-session-editor";
import { WorkbuddySessionGroups } from "@/components/workbuddy-session-groups";
import { Separator } from "@/components/ui/separator";
import { Skeleton } from "@/components/ui/skeleton";
import { Input } from "@/components/ui/input";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import * as api from "@/lib/api";
import { revealExported } from "@/lib/reveal";
import { cn } from "@/lib/utils";
import { groupSizes, isOlderDup, newestIdByGroup } from "@/lib/wb-dup";
import type {
  WbLinkGroup,
  WbLinksPreview,
  WbSessionCopyPreview,
  WbSessionCopyMultiReport,
  WbSessionCopyReport,
  WbSessionDeleteReport,
  WbSessionDetail,
  WbSessionItem,
  WbSessionLinkAllReport,
  SessionTextHitSession,
} from "@/lib/trae-types";

function humanSize(bytes: number): string {
  if (!bytes) return "—";
  const mb = bytes / 1024 / 1024;
  if (mb >= 1) return `${mb.toFixed(1)} MB`;
  return `${Math.max(1, Math.round(bytes / 1024))} KB`;
}

function timeLabel(ms: number): string {
  if (!ms) return "—";
  const d = new Date(ms);
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`;
}

/** 账号下拉标签：后端给出的显示名（昵称/手机号 + uid 尾号）。 */
type WbAccountGroup = { uid: string; label?: string; count: number; sessions: WbSessionItem[] };

/**
 * 页面级快照缓存（**模块作用域**，跨「离开页面再回来」保留）。
 *
 * 为什么需要：原来每次进入页面都会 `loading=true` → 整表变成骨架屏，等于"重载"。
 * 现在：有缓存 ⇒ 立刻用缓存渲染，同时在后台刷新（stale-while-revalidate）；
 * 没有缓存 ⇒ 才显示骨架屏。
 *
 * ⚠️ 两条纪律：
 * ① 列表本身永远来自后端（不在这里拼接、不本地推算数量），缓存只是"上一次的结果 + 时间"；
 * ② 后台刷新失败**不许静默**：保留旧数据的同时必须写明「这是几点读的、刷新失败了」。
 */
type WbAccountsCache = { at: number; accounts: WbAccountGroup[] };
let wbAccountsCache: WbAccountsCache | null = null;

/** 长 id 的缩写（仅用于展示会话 id，账号名一律走 `accountLabel`）。 */
function shortId(id: string): string {
  return id.length > 10 ? `${id.slice(0, 8)}…` : id;
}

/** 显示名兜底：后端没给 label 时才退化成 uid 前缀。 */
/** 列表行：会话本体 + 归属账号（「全部账号」模式下必须逐行知道它属于谁）。 */
type WbRow = WbSessionItem & { ownerUid?: string; ownerLabel?: string };

function accountLabel(a: WbAccountGroup | undefined, uid: string): string {
  const label = a?.label?.trim();
  if (label) return label;
  if (!uid) return "（未知账号）";
  return `uid ${uid.slice(0, 8)}…`;
}

const VERDICT: Record<string, { label: string; tone: string }> = {
  linked: { label: "两端都在", tone: "bg-emerald-500/10 text-emerald-600 border-emerald-500/30" },
  targetMissing: { label: "目标缺副本", tone: "bg-amber-500/10 text-amber-600 border-amber-500/30" },
  sourceMissing: { label: "源已失效", tone: "bg-muted text-muted-foreground" },
  gone: { label: "两端都不在", tone: "bg-muted text-muted-foreground" },
};

export default function WorkbuddyRecordsPage() {
  // ⚠️ **必须放在所有 `useState` 之前**：命令面板跳转过来的 `?q=` / `?content=` / `?uid=`
  // 要在 state 的惰性初值里读。放到后面会变成 TDZ（`Cannot access 'sp' before initialization`，
  // 压缩后显示成 `Cannot access 'l' before initialization`）——2026-12-09 页面崩溃的根因。
  const [sp] = useSearchParams();

  // 会话记录
  // 初始值直接吃模块级缓存 ⇒ 从别的页面切回来时**立刻有内容**，不再闪骨架屏。
  const [accounts, setAccounts] = useState<WbAccountGroup[]>(
    () => wbAccountsCache?.accounts ?? [],
  );
  const [loadedAt, setLoadedAt] = useState<number>(() => wbAccountsCache?.at ?? 0);
  // 命令面板的正文命中的链接会带 `uid=` —— 直接落到那条会话所属的账号，
  // 而不是「库里的第一个账号」。
  const [uid, setUid] = useState(() => sp.get("uid") ?? "");
  const [loading, setLoading] = useState<boolean>(() => wbAccountsCache === null);
  /** 后台刷新中（已有缓存时不显示骨架屏，只让刷新图标转）。 */
  const [refreshing, setRefreshing] = useState(false);
  /** 后台刷新失败：保留旧数据，但必须说清「这是几点读的、刷新失败了」。 */
  const [staleNote, setStaleNote] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState<string | null>(null);
  /** 会话包导入弹窗（跨电脑迁移）。 */
  const [packOpen, setPackOpen] = useState(false);
  const [selected, setSelected] = useState<Set<string>>(new Set());
  /** 「未选中就导出全部」的二次确认（误触一次就是几十 MB 明文包）。 */
  const [confirmExportAll, setConfirmExportAll] = useState<ConfirmSpec | null>(null);
  const [detail, setDetail] = useState<WbSessionDetail | null>(null);
  const [confirmDelete, setConfirmDelete] = useState<WbRow[] | null>(null);
  const [deleteReport, setDeleteReport] = useState<WbSessionDeleteReport | null>(null);
  // T46 · S4：会话编辑器。入口就是下面表格行里的 ✏️ —— `editSeed` 直接给该行的会话 id，
  // 编辑器打开即载入（不再有「先开空编辑器再挑会话」那一步）。
  const [editSeed, setEditSeed] = useState<string | null>(null);
  const [editOpen, setEditOpen] = useState(false);

  // 搜索 / 工作空间（用户需求：会话可搜索、可查看归属空间、可按空间分类查看）
  // `wsFilter === ""` = 全部空间；`byWorkspace` = 按空间分组视图（默认开，和客户端列表一致）。
  // `content=` 来自命令面板的正文命中：搜索框初值就用它，
  // 配合下面的一次性自动搜索，落地即是「已搜过 + 只显示命中」的状态。
  const [query, setQuery] = useState(() => sp.get("q") ?? sp.get("content") ?? "");
  const [wsFilter, setWsFilter] = useState("");
  const [byWorkspace, setByWorkspace] = useState(true);
  /** 只看置顶（客户端侧栏快照里的 `isPinned`）。 */
  const [pinnedOnly, setPinnedOnly] = useState(false);
  /**
   * 正文搜索（**回车触发**）。
   *
   * ⚠️ 不做「边打字边搜」：正文是 1.7 GB 的 JSONL，release 实测一次全扫约 3 秒，
   *    跟着按键跑等于把机器当扫描仪用。标题/空间/id 仍是即时本地过滤。
   */
  const [contentQuery, setContentQuery] = useState("");
  const [contentHits, setContentHits] = useState<Map<string, SessionTextHitSession>>(new Map());
  const [contentSearching, setContentSearching] = useState(false);
  const [contentInfo, setContentInfo] = useState<{ scanned: number; elapsedMs: number } | null>(null);
  /**
   * 同标题折叠（默认开）。
   *
   * 定时任务（「每日 AI 新闻推送」）**每次运行都新建一个同名会话**，一个号里很快堆到十几条，
   * 列表会被它们占满（用户 2026-10-30 反馈）。折叠后每组只显示最新的那条，
   * 下面一行写清「另有 N 条较旧副本」，点开才展开 —— 数据一条不少，只是先不吵你。
   */
  const [collapseDup, setCollapseDup] = useState(true);
  /** 已手动展开的重复组（键 = `dupGroup`）。 */
  const [expandedDup, setExpandedDup] = useState<Set<string>>(new Set());

  // 复制与关联
  const [srcUid, setSrcUid] = useState("");
  // ⚠️ 目标账号是**多选**（用户要求）：一次把选中的会话复制给多个账号。
  // 原来只有一个 `dstUid`，要复制给 3 个号就得点 3 遍、每遍各备份一次整库。
  const [dstUids, setDstUids] = useState<Set<string>>(new Set());
  const [dstPickerOpen, setDstPickerOpen] = useState(false);
  const [copySel, setCopySel] = useState<Set<string>>(new Set());
  // 复制页自己的搜索 / 空间筛选 / 分组（与会话记录页同一套交互，但状态独立：
  // 在记录页筛过的条件不该影响复制页的选择范围）。
  const [copyQuery, setCopyQuery] = useState("");
  const [copyWs, setCopyWs] = useState("");
  const [copyByWorkspace, setCopyByWorkspace] = useState(true);
  const [preview, setPreview] = useState<WbSessionCopyPreview | null>(null);
  const [links, setLinks] = useState<WbLinksPreview | null>(null);
  /**
   * 旧的单目标复制结果 —— 现在只在「上次复制结果」卡里展示历史（不再写入）。
   * 多目标走 `copyReportMulti`；保留这个是为了不删掉历史展示。
   */
  const [copyReport] = useState<WbSessionCopyReport | null>(null);
  /** 多目标复制的结果（每目标一条；旧的单目标 `copyReport` 只用于历史展示）。 */
  const [copyReportMulti, setCopyReportMulti] = useState<WbSessionCopyMultiReport | null>(null);
  /**
   * 复制前的确认弹窗。
   *
   * 用户在截图里提的要求：点复制先弹提示框，确定后**自动退出 WorkBuddy → 复制 →
   * 自动重新打开**。以前客户端开着就直接拒绝写入（「已阻止写入」），
   * 用户只能自己去关、复制完再自己开。
   */
  const [confirmCopy, setConfirmCopy] = useState(false);
  const [edgeDbs, setEdgeDbs] = useState<{ name: string; path: string; size: number }[]>([]);

  // 全账号互通（一键 + 切号自动跑）。`autoLink === null` = 设置还没读到/读失败，
  // 此时开关**禁用**并保持未知 —— 不能显示成「关着」（那是两种不同的状态）。
  const [linkAllBusy, setLinkAllBusy] = useState(false);
  const [linkAllReport, setLinkAllReport] = useState<WbSessionLinkAllReport | null>(null);
  const [linkPreview, setLinkPreview] = useState<WbSessionLinkAllReport | null>(null);
  const [confirmLink, setConfirmLink] = useState(false);
  const [autoLink, setAutoLink] = useState<boolean | null>(null);
  /**
   * 「跨账号关联」卡片是否展开。**默认收起**（2026-10-26 用户要求）。
   *
   * 这块是低频操作（一键互通 / 关联组表），却常驻半屏，把上面的会话复制挤得只剩
   * 三行、选会话要一直滚。收起后把腾出的高度直接给会话列表（见列表容器的 `max-h`）。
   */
  const [linkOpen, setLinkOpen] = useState(false);

  /**
   * 读会话列表。
   *
   * `force = false`（进入页面 / 后台刷新）：有缓存就**不显示骨架屏**，只让刷新图标转；
   * `force = true`（点「刷新」/ 做完删除、复制、互通之后）：数据一定变了，必须重新读。
   */
  const load = useCallback(async (force = false) => {
    const hasCache = wbAccountsCache !== null;
    if (force || !hasCache) setLoading(true);
    else setRefreshing(true);
    setError(null);
    try {
      const res = await api.workbuddySessionListByAccount();
      if (!res.ok) throw new Error(res.error || "读取会话列表失败");
      const list = res.accounts || [];
      setAccounts(list);
      wbAccountsCache = { at: Date.now(), accounts: list };
      setLoadedAt(wbAccountsCache.at);
      setStaleNote(null);
      setUid((prev) => prev || list[0]?.uid || "");
      setSrcUid((prev) => prev || list[0]?.uid || "");
      setDstUids((prev) => {
        if (prev.size > 0) return prev;
        const first = list[1]?.uid ?? list[0]?.uid;
        return first ? new Set([first]) : prev;
      });
      const ed = await api.workbuddySessionEdgeSyncDbs();
      setEdgeDbs(ed.items || []);
      // 预览与主流程并行、失败也不影响列表（但绝不显示旧/假数字：失败就清空）。
      void api
        .workbuddySessionLinkAllPreview()
        .then((p) => setLinkPreview(p.ok ? p : null))
        .catch(() => setLinkPreview(null));
    } catch (e) {
      const msg = e instanceof Error ? e.message : String(e);
      // ⚠️ 有缓存时不能把列表清空（那会变成「数据没了」的假象），
      //    而是保留旧数据 + 说明这是几点读的、这次为什么没刷新成功。
      if (hasCache || wbAccountsCache !== null) setStaleNote(msg);
      else setError(msg);
    } finally {
      setLoading(false);
      setRefreshing(false);
    }
  }, []);

  useEffect(() => {
    void load(false);
  }, [load]);

  // 读「切号自动同步会话」开关的当前值（真实值来自后端 settings.json）。
  useEffect(() => {
    void (async () => {
      try {
        const s = await api.settingsGet();
        setAutoLink(!!s.autoLinkWorkbuddySessions);
      } catch {
        // 读不出来就让开关保持未知（禁用），不要假装它是「关着的」。
        setAutoLink(null);
      }
    })();
  }, []);

  /**
   * 「全部账号」= 特殊 uid。
   *
   * ⚠️ 为什么需要它：用户手上有多账号，找一条会话时往往只记得内容、不记得是哪个号说的。
   * 以前只能先猜账号再搜，猜错就是「0 条」。现在合并全部账号，结果里带一列「账号」。
   */
  const ALL_ACCOUNTS = "__all__";
  const allMode = uid === ALL_ACCOUNTS;
  const sessions = useMemo<WbRow[]>(() => {
    if (allMode) {
      return accounts.flatMap((a) =>
        a.sessions.map((x) => ({ ...x, ownerUid: a.uid, ownerLabel: accountLabel(a, a.uid) })),
      );
    }
    const a = accounts.find((x) => x.uid === uid);
    return (a?.sessions ?? []).map((x) => ({
      ...x,
      ownerUid: a?.uid ?? uid,
      ownerLabel: accountLabel(a, uid),
    }));
  }, [accounts, uid, allMode]);

  // ---------------------------------------------------------------------------
  // 工作空间：归并 / 搜索 / 分组
  // ---------------------------------------------------------------------------
  //
  // ⚠️ 三个派生值全部只吃 `sessions` 这一份数据（不另查后端）：
  //    下拉里的「N 个」、分组表头里的「N 个」、右上角的总数，都是同一批行算出来的，
  //    所以不会出现「下拉说 5 个、列表只有 4 个」这种两处不同源的问题。
  //    工作空间的键 / 展示名由后端 `workspace_of()` 给（cwd 归一化后小写），
  //    前端不重复实现那套规则，否则 `D:/x` 与 `d:\x` 又会被拆成两个空间。

  /** 当前账号涉及的工作空间（最近活动的排前面）。 */
  const wsOptions = useMemo(() => {
    const map = new Map<
      string,
      { key: string; label: string; path: string; count: number; lastAt: number }
    >();
    for (const s of sessions) {
      const key = s.workspaceKey ?? "";
      const cur = map.get(key);
      if (cur) {
        cur.count += 1;
        cur.lastAt = Math.max(cur.lastAt, s.updatedAt || 0);
      } else {
        map.set(key, {
          key,
          label: s.workspace || "（未归属）",
          path: s.workspacePath || "",
          count: 1,
          lastAt: s.updatedAt || 0,
        });
      }
    }
    const list = [...map.values()].sort(
      (a, b) => b.lastAt - a.lastAt || a.label.localeCompare(b.label),
    );
    // 同名空间（两个不同目录都叫 `bin`）在下拉里必须能区分 —— 否则会出现两行一模一样的字，
    // 只能靠顺序猜哪个是哪个。重名时补上一级目录（`old/bin` / `new/bin`）。
    const dupLabel = new Map<string, number>();
    for (const w of list) dupLabel.set(w.label, (dupLabel.get(w.label) ?? 0) + 1);
    return list.map((w) => {
      if ((dupLabel.get(w.label) ?? 0) <= 1) return w;
      const segs = (w.path || "").split("/").filter(Boolean);
      const tail = segs.slice(-2).join("/");
      return tail ? { ...w, label: tail } : w;
    });
  }, [sessions]);

  /**
   * 搜索 + 空间筛选后的行。
   *
   * 搜的是**元数据**（标题 / 工作空间名 / 路径 / 会话 id / 模型）——正文在
   * `projects/*.jsonl` 里，要搜正文得逐个读文件，不放在这个输入框里（占位符已写明）。
   */
  const filtered = useMemo(() => {
    const q = query.trim().toLowerCase();
    // 正文结果只对「那次搜索的关键词」有效：改过搜索框就不该继续拿旧命中把行留在列表里。
    const useContent = contentQuery !== "" && contentQuery === query.trim();
    return sessions
      .filter((s) => {
        if (wsFilter && (s.workspaceKey ?? "") !== wsFilter) return false;
        if (pinnedOnly && !s.pinned) return false;
        if (!q) return true;
        const metaHit = [s.title, s.workspace, s.workspacePath, s.id, s.model].some((v) =>
          (v ?? "").toLowerCase().includes(q),
        );
        // 正文命中来自回车触发的那次搜索，与元数据命中取并集。
        return metaHit || (useContent && contentHits.has(s.id));
      })
      .slice()
      .sort((a, b) => Number(b.pinned) - Number(a.pinned) || (b.updatedAt || 0) - (a.updatedAt || 0));
  }, [sessions, query, wsFilter, pinnedOnly, contentHits, contentQuery]);

  /**
   * 回车触发：搜对话正文（提问 + 回答）。
   *
   * ⚠️ 一次全扫约 2~4 秒（1.7 GB），期间不能重复触发；失败时**保留上一次结果**，
   * 只弹错 —— 搜索失败不等于「内容不存在」。
   */
  /**
   * 命令面板点结果跳进来：**直接定位到那一条**，不再重搜。
   *
   * 为什么不能重搜：① 面板里已经搜过一次，再扫一遍 1.7 GB 是白花时间；
   * ② 重搜是按关键词的，落地列表可能有十几条命中，用户还得再找 —— 他要的是**那一条**。
   * 现在：切到它所属账号 → 滚到那一行 → 打开详情。
   */
  //
  // ⚠️ 用 `?t=<时间戳>` 当触发器，而不是「只在挂载时读一次 session 参数」：
  // 关掉详情后**再点同一条 / 换一条**时，页面已经挂载、ref 早已置空 ——
  // 旧写法不会再有反应（2026-12-10 反馈）。`t` 每次点击都不同 ⇒ effect 必定重跑。
  const focusNonce = sp.get("t");
  const handledFocusRef = useRef<string | null>(null);
  const [focusRowId, setFocusRowId] = useState<string | null>(null);
  useEffect(() => {
    const id = sp.get("session");
    if (!id || accounts.length === 0) return;
    if (handledFocusRef.current === focusNonce) return;
    const acc = accounts.find((a) => a.sessions.some((x) => x.id === id));
    if (!acc) return;
    const item = acc.sessions.find((x) => x.id === id);
    if (!item) return;
    handledFocusRef.current = focusNonce;
    setUid(acc.uid);
    setFocusRowId(id);
    // 行要等「切到该账号」这一帧渲染出来才能滚。
    window.setTimeout(() => {
      document
        .getElementById(`wb-row-${id}`)
        ?.scrollIntoView({ block: "center", behavior: "smooth" });
    }, 300);
    void openDetail({ ...item, ownerUid: acc.uid, ownerLabel: accountLabel(acc, acc.uid) });
  }, [focusNonce, accounts.length]);

  async function searchContent() {
    const raw = query.trim();
    if (raw.length < 2) {
      toast.info("至少输入两个字", { description: "正文搜索最小长度 2，避免单字把全库扫一遍。" });
      return;
    }
    if (contentSearching) return;
    setContentSearching(true);
    try {
      // 「全部账号」= null（后端支持按全部 uid 扫）；传 "__all__" 会一个都搜不到。
      const r = await api.workbuddySessionSearch(allMode ? null : uid || null, raw, 300);
      if (r.ok === false) throw new Error(r.error || "搜索失败");
      const next = new Map<string, SessionTextHitSession>();
      for (const hit of r.sessions ?? []) next.set(hit.sessionId, hit);
      setContentHits(next);
      setContentQuery(raw);
      setContentInfo({ scanned: r.scanned ?? 0, elapsedMs: r.elapsedMs ?? 0 });
      setSelected(new Set());
      if (next.size === 0) {
        toast.info("正文里没有匹配", {
          description: `扫了 ${r.scanned ?? 0} 个会话正文，用时 ${r.elapsedMs ?? 0} ms`,
        });
      }
    } catch (e) {
      toast.error("正文搜索失败", { description: api.asError(e).split("\n")[0] });
    } finally {
      setContentSearching(false);
    }
  }

  /** 按工作空间分组（分组顺序 = 组内最新一条的时间降序）。 */
  const wsGroups = useMemo(() => {
    const map = new Map<
      string,
      { key: string; label: string; path: string; items: WbRow[] }
    >();
    for (const s of filtered) {
      const key = s.workspaceKey ?? "";
      const g = map.get(key);
      if (g) g.items.push(s);
      else
        map.set(key, {
          key,
          label: s.workspace || "（未归属）",
          path: s.workspacePath || "",
          items: [s],
        });
    }
    return [...map.values()].sort((a, b) => {
      const at = a.items[0]?.updatedAt ?? 0;
      const bt = b.items[0]?.updatedAt ?? 0;
      return bt - at || a.label.localeCompare(b.label);
    });
  }, [filtered]);

  /** 目标账号列表（多选状态 → 数组，保持账号库顺序）。 */
  const dstList = useMemo(
    () => accounts.filter((a) => dstUids.has(a.uid) && a.uid !== srcUid).map((a) => a.uid),
    [accounts, dstUids, srcUid],
  );

  const loadLinks = useCallback(async () => {
    // 关联预览的口径是「源 vs 某个目标」，多选时取第一个目标即可 ——
    // 它只是给用户看「这个号和源差多少」，真正写库由复制按钮按全部目标执行。
    const first = dstList[0];
    if (!srcUid || !first) {
      setLinks(null);
      return;
    }
    try {
      setLinks(await api.workbuddySessionLinksPreview(srcUid, first));
    } catch (e) {
      toast.error(e instanceof Error ? e.message : String(e));
    }
  }, [srcUid, dstList]);

  useEffect(() => {
    void loadLinks();
  }, [loadLinks]);

  // 源账号会话变化时刷新复制预检
  const srcSessions = useMemo(
    () => accounts.find((a) => a.uid === srcUid)?.sessions ?? [],
    [accounts, srcUid],
  );

  const refreshPreview = useCallback(async () => {
    const first = dstList[0];
    if (!srcUid || !first || copySel.size === 0) {
      setPreview(null);
      return;
    }
    try {
      setPreview(await api.workbuddySessionCopyPreview(srcUid, first, [...copySel]));
    } catch (e) {
      toast.error(e instanceof Error ? e.message : String(e));
    }
  }, [srcUid, dstList, copySel]);

  useEffect(() => {
    void refreshPreview();
  }, [refreshPreview]);

  const toggle = (id: string, setter: typeof setSelected, value: Set<string>) => {
    const next = new Set(value);
    if (next.has(id)) next.delete(id);
    else next.add(id);
    setter(next);
  };

  /**
   * 同标题重复：组大小 / 组数 / 当前筛选范围内被折叠的「较旧副本」。
   *
   * ⚠️ 组大小按**全账号**统计（`sessions`），不是按筛选结果 —— 否则搜索一下就会
   *    把「共 5 条」说成「共 1 条」，两处数字对不上。
   */
  /**
   * 每个重复组里**本账号内**最新的一条会话 id。
   *
   * 判据在 `@/lib/wb-dup`（有单测）：**不能用后端的 `isNewest`** —— 它是跨账号的全局标记，
   * 真机实测账号 e925618e / fbd4139a 的「每日 AI 新闻推送」组内全是 false，
   * 拿它折叠会把整组折叠掉，列表一条不剩（看起来像数据没了）。
   */
  const newestByGroup = useMemo(() => newestIdByGroup(sessions), [sessions]);

  /** 组内最新（本账号口径）。无重复组时恒为 true。 */
  const isGroupNewest = (s: WbSessionItem) => !isOlderDup(s, newestByGroup);

  /** 同标题重复的统计（组大小 / 组数 / 当前筛选范围内可清理的旧副本）。 */
  const dupInfo = useMemo(() => {
    const size = groupSizes(sessions);
    const groupCount = [...size.values()].filter((n) => n > 1).length;
    const olders = filtered.filter((s) => isOlderDup(s, newestByGroup));
    return { size, groupCount, olders };
  }, [sessions, filtered, newestByGroup]);

  /** 这一条是不是「同标题较旧副本」且当前被折叠起来了。 */
  const isCollapsedDup = (s: WbSessionItem) =>
    collapseDup && Boolean(s.dupGroup) && !isGroupNewest(s) && !expandedDup.has(s.dupGroup);

  /**
   * 真正画在表里的行（折叠掉较旧副本）。
   *
   * ⚠️ 全选 / 半选必须只算这些行：否则「看不见的副本」也会被勾上，
   *    用户点删除就在自己看不见的情况下删了数据。
   */
  const visibleRows = useMemo(
    () => filtered.filter((s) => !isCollapsedDup(s)),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [filtered, collapseDup, expandedDup],
  );

  /**
   * 全选：只作用于**当前可见**的行（搜索 / 空间筛选之后）。
   *
   * ⚠️ 勾选与「可见行」是两件事（Trae 会话页踩过的坑）：筛选会把一部分勾中的行藏起来，
   *    所以①表头全选只覆盖可见行；②改搜索词 / 换空间 / 换账号时清空勾选 ——
   *    否则用户会在看不见那些行的情况下把它们删掉。
   */
  const allSelected = visibleRows.length > 0 && visibleRows.every((s) => selected.has(s.id));
  /** 可见行里被勾中的数量（表头复选框的「半选」只看这个，不看被筛掉的勾选）。 */
  const pickedVisible = visibleRows.filter((s) => selected.has(s.id)).length;
  const toggleAll = () => {
    setSelected(allSelected ? new Set() : new Set(visibleRows.map((s) => s.id)));
  };

  /** 表格要渲染的「块」：分组视图按空间分块；平铺视图合成一块（表头行不渲染）。 */
  const rawGroups = byWorkspace
    ? wsGroups
    : [{ key: "__flat__", label: "", path: "", items: filtered }];

  // ---------------------------------------------------------------------------
  // 窗口化渲染：一次只往 DOM 里放 `WINDOW_STEP` 条
  // ---------------------------------------------------------------------------
  //
  // 会话库可以上千条，全量渲染会让滚动与勾选发涩。表格不适合真虚拟滚动
  // （table 靠浏览器算列宽，绝对定位行会错列），所以用「按预算切片 + 再显示 N 条」。
  // ⚠️ 勾选 / 全选仍作用于全部 `visibleRows`，切片的只是渲染。
  const WINDOW_STEP = 100;
  const [shownCount, setShownCount] = useState(WINDOW_STEP);
  const renderGroups = useMemo(() => {
    let budget = shownCount;
    return rawGroups
      .map((g) => {
        const take = Math.max(0, Math.min(budget, g.items.length));
        budget -= take;
        return { ...g, items: g.items.slice(0, take) };
      })
      .filter((g) => g.items.length > 0);
  }, [rawGroups, shownCount]);
  const hiddenTotal = Math.max(0, filtered.length - shownCount);

  // 换账号 / 换筛选 / 换搜索词时回到首屏窗口。
  useEffect(() => {
    setShownCount(WINDOW_STEP);
  }, [uid, query, wsFilter, byWorkspace]);

  const openDetail = async (item: WbRow) => {
    setBusy(item.id);
    try {
      const d = await api.workbuddySessionDetail(item.ownerUid ?? uid, item.id);
      if (!d.ok) throw new Error(d.error || "读取详情失败");
      setDetail(d);
    } catch (e) {
      toast.error(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(null);
    }
  };

  /**
   * 导出会话包（可回灌）。
   *
   * 选中的会话优先；没选就导出全部未删除的。
   * ⚠️ 与单条「导出 Markdown」不同：那个只能读，这个能导入回客户端。
   */
  const onExportPack = async () => {
    setBusy("pack-export");
    try {
      const ids = selected.size > 0 ? Array.from(selected) : undefined;
      const r = await api.wbSessionPackExport(ids);
      const mb = (r.bytes / 1_048_576).toFixed(1);
      const missing = r.missingBody?.length ?? 0;
      toast.success(`已导出 ${r.sessions} 个会话`, {
        description:
          `${r.filename}（${mb} MB）` +
          (missing > 0 ? ` · ${missing} 个会话没有正文` : "") +
          " · 包内含明文对话内容，请妥善保管",
      });
      // 导出完直接把文件夹弹出来（用户不必再去导出目录里翻）。
      void revealExported(r.path);
    } catch (e) {
      toast.error(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(null);
    }
  };

  /**
   * 导出入口：**没勾选就导出全部**，因此必须先问一句。
   *
   * ⚠️ 这里的「全部」比界面看起来更大：后端在 `ids` 为空时走的是
   * `list_sessions()` 整个库 + 过滤 deleted，**不限当前下拉选的账号**，
   * 也不受搜索/工作空间筛选影响。误点一次就是几十 MB 的明文包
   * （2026-11-29 用户要求加二次确认）。
   */
  const askExportPack = () => {
    if (selected.size > 0) {
      void onExportPack();
      return;
    }
    setConfirmExportAll({
      title: "没有勾选会话，将导出全部",
      description: (
        <>
          会导出<b>全部未删除的会话</b>，包内含明文对话内容：
          <ul className="mt-1.5 list-disc space-y-1 pl-5">
            <li>不限当前选的账号 —— 所有 WorkBuddy 账号的会话都会进包</li>
            <li>不受搜索框与工作空间筛选影响</li>
          </ul>
          <span className="mt-1.5 block">只想带走几条，请先在列表里勾选。</span>
        </>
      ),
      confirmLabel: "导出全部",
      run: () => void onExportPack(),
    });
  };

  const openPackDialog = () => {
    setPackOpen(true);
  };

  const exportOne = async (item: WbRow) => {
    setBusy(item.id);
    try {
      // 行级 uid：全账号模式下同一批勾选可能跨账号。
      const r = await api.workbuddySessionExportMd(item.ownerUid ?? uid, item.id);
      toast.success(`已导出 ${r.turns} 个回合`, { description: r.path });
      void revealExported(r.path);
    } catch (e) {
      toast.error(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(null);
    }
  };

  const runDelete = async () => {
    if (!confirmDelete) return;
    // ⚠️ 按 ownerUid 分组逐组删：全账号模式下勾选可能跨账号，一次调用只能传一个 uid。
    const byUid = new Map<string, string[]>();
    for (const s of confirmDelete) {
      const key = s.ownerUid ?? uid;
      const list = byUid.get(key) ?? [];
      list.push(s.id);
      byUid.set(key, list);
    }
    setBusy("delete");
    try {
      const reports = [];
      for (const [u, ids] of byUid) {
        reports.push(await api.workbuddySessionDelete(u, ids));
      }
      const r = reports[0];
      setDeleteReport(r);
      const total = reports.reduce((n, x) => n + x.count, 0);
      toast.success(`已删除 ${total} 个会话`, {
        description:
          reports.length > 1
            ? `跨 ${reports.length} 个账号 · ${reports.map((x) => x.backup).join("、")}`
            : `正文已移入回收站，备份：${r.backup}`,
      });
      setConfirmDelete(null);
      setSelected(new Set());
      await load(true);
    } catch (e) {
      toast.error(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(null);
    }
  };

  /** 点「复制到目标账号」→ 先弹确认框（不直接写库）。 */
  const runCopy = () => {
    if (!srcUid || dstList.length === 0 || copySel.size === 0) return;
    setConfirmCopy(true);
  };

  /**
   * 确认后真正执行复制。
   *
   * `closeClient = true`：客户端在跑就由本工具退出它 —— 复制完**自动重新打开**。
   * 这是用户在确认框里点「确定」换来的授权，不再需要他自己去关再自己开。
   */
  const doCopy = async () => {
    setConfirmCopy(false);
    if (!srcUid || dstList.length === 0 || copySel.size === 0) return;
    setBusy("copy");
    try {
      const r = await api.workbuddySessionCopyMulti(srcUid, dstList, [...copySel], true);
      setCopyReportMulti(r);
      // ⚠️ 每个目标独立成败，不能一句话说成「全部成功」。
      const failed = r.targets.filter((t) => !t.ok);
      // 客户端是我们关的，就必须说清「开回来了没有」—— 失败也得照实说。
      const relaunchNote = r.clientStopped
        ? r.clientRelaunched
          ? "已重新打开 WorkBuddy"
          : `WorkBuddy 没能自动打开：${r.restartError ?? "原因未知"}`
        : "";
      if (failed.length === 0) {
        toast.success(
          `已复制 ${r.count} 个会话到 ${r.okCount} 个账号`,
          {
            description:
              ["源账号数据未做任何改动", relaunchNote].filter(Boolean).join(" · "),
          },
        );
      } else if (r.okCount > 0) {
        toast.warning(
          `${r.okCount}/${r.targetCount} 个账号复制成功`,
          { description: `${failed.length} 个失败：${failed.map((f) => f.targetUid.slice(0, 8)).join("、")}` },
        );
      } else {
        toast.error("复制全部失败", { description: failed[0]?.error ?? "未知原因" });
      }
      setCopySel(new Set());
      await load(true);
      await loadLinks();
    } catch (e) {
      toast.error(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(null);
    }
  };

  /** 把一次互通的结果统一报出去（两个入口共用，避免同样的结果两种说法）。 */
  const reportLink = async (r: WbSessionLinkAllReport) => {
    setLinkAllReport(r);
    const adopted = r.adopted ?? 0;
    if (r.notNeeded) {
      toast.info(r.reason || "所有会话都已在各账号之间关联");
    } else if ((r.copied ?? 0) === 0 && adopted > 0) {
      // 只登记、没复制：目标账号本来就有同一段对话的副本。
      toast.success(`已登记 ${adopted} 组关联`, {
        description: "这些账号本来就有同一段对话的副本，没有复制新的",
      });
    } else {
      const extra = adopted > 0 ? `，另登记 ${adopted} 组已有副本` : "";
      toast.success(`已互通 ${r.copied} 个会话副本${extra}`, {
        description: `写到 ${r.byTarget?.length ?? 0} 个账号，源会话未做任何改动`,
      });
    }
    await load(true);
    await loadLinks();
  };

  /**
   * 一键互通：把本机所有会话补齐到所有账号（后端幂等，可反复点）。
   *
   * ⚠️ 这是**重操作**（本机实测一次 74 个副本 / 约 2.98 GB），所以入口先弹确认框
   * 把数字摆出来 —— 不能点一下就默默往磁盘写几个 GB。
   * `skipConfirm` 只在「预览显示没有要复制的」时用（那时只是登记，0 字节）。
   */
  const runLinkAll = async (skipConfirm = false) => {
    if (!skipConfirm && (linkPreview?.planned ?? 0) > 0) {
      setConfirmLink(true);
      return;
    }
    setConfirmLink(false);
    setLinkAllBusy(true);
    try {
      await reportLink(await api.workbuddySessionLinkAll());
    } catch (e) {
      // 最常见的就是「WorkBuddy 正在运行」—— 后端文案已经说清下一步，原样展示。
      toast.error(e instanceof Error ? e.message : String(e));
    } finally {
      setLinkAllBusy(false);
    }
  };

  /** 只登记「同一段对话已有副本」：0 字节、不碰会话库，客户端开着也能用。 */
  const runLinkExisting = async () => {
    setConfirmLink(false);
    setLinkAllBusy(true);
    try {
      await reportLink(await api.workbuddySessionLinkExisting());
    } catch (e) {
      toast.error(e instanceof Error ? e.message : String(e));
    } finally {
      setLinkAllBusy(false);
    }
  };

  /** 开关直接落盘到 `settings.json`：切号流程每次都会问后端，不依赖页面是否打开。 */
  const toggleAutoLink = async (next: boolean) => {
    const prev = autoLink;
    setAutoLink(next); // 乐观更新，失败再滚回去
    try {
      const s = await api.settingsSet({ autoLinkWorkbuddySessions: next });
      setAutoLink(!!s.autoLinkWorkbuddySessions);
      toast.success(next ? "已开启：切号时自动同步会话" : "已关闭：切号时不再自动同步会话", {
        description: next
          ? "每次切换账号都会自动补一次（WorkBuddy 关闭期间写入）"
          : "仍可在本页手动点「一键互相关联」",
      });
    } catch (e) {
      setAutoLink(prev);
      toast.error(e instanceof Error ? e.message : String(e));
    }
  };

  const unlink = async (g: WbLinkGroup) => {
    try {
      const r = await api.workbuddySessionUnlink(g.groupId);
      toast.success("已解除关联", { description: `剩余 ${r.remaining} 组` });
      await loadLinks();
    } catch (e) {
      toast.error(e instanceof Error ? e.message : String(e));
    }
  };

  const previewByid = useMemo(() => {
    const m = new Map<string, WbSessionCopyPreview["items"][number]>();
    for (const it of preview?.items ?? []) m.set(it.id, it);
    return m;
  }, [preview]);
  /** 复制页用（名字带 ById 的旧变量保留给原逻辑，新代码统一用这个）。 */
  const previewById = previewByid;

  // ---------------------------------------------------------------------------
  // 复制页：搜索 / 空间分组（与会话记录页同一套口径）
  // ---------------------------------------------------------------------------

  /** 源账号涉及的工作空间（最近活动的在前；同名空间补一级目录区分）。 */
  const copyWsOptions = useMemo(() => {
    const map = new Map<
      string,
      { key: string; label: string; path: string; count: number; last: number }
    >();
    for (const s of srcSessions) {
      const key = s.workspaceKey ?? "";
      const cur = map.get(key);
      if (cur) {
        cur.count += 1;
        cur.last = Math.max(cur.last, s.updatedAt || 0);
      } else {
        map.set(key, {
          key,
          label: s.workspace || "（未归属）",
          path: s.workspacePath || "",
          count: 1,
          last: s.updatedAt || 0,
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
      .sort((a, b) => b.last - a.last || a.label.localeCompare(b.label));
  }, [srcSessions]);

  /** 搜索 + 空间筛选后的源会话（勾选只作用于这些行）。 */
  const copyVisible = useMemo(() => {
    const q = copyQuery.trim().toLowerCase();
    return srcSessions.filter((s) => {
      if (copyWs && (s.workspaceKey ?? "") !== copyWs) return false;
      if (!q) return true;
      return [s.title, s.workspace, s.workspacePath, s.id].some((v) =>
        (v ?? "").toLowerCase().includes(q),
      );
    });
  }, [srcSessions, copyWs, copyQuery]);

  /** 按空间分组（顺序跟着 `copyWsOptions`）。 */
  const copyRenderGroups = useMemo(() => {
    if (!copyByWorkspace) {
      return [{ key: "__flat__", label: "", path: "", items: copyVisible }];
    }
    const map = new Map<
      string,
      { key: string; label: string; path: string; items: typeof copyVisible }
    >();
    for (const s of copyVisible) {
      const key = s.workspaceKey ?? "";
      const g = map.get(key);
      if (g) g.items.push(s);
      else
        map.set(key, {
          key,
          label: s.workspace || "（未归属）",
          path: s.workspacePath || "",
          items: [s],
        });
    }
    const order = new Map(copyWsOptions.map((w, i) => [w.key, i]));
    return [...map.values()].sort(
      (a, b) => (order.get(a.key) ?? 999) - (order.get(b.key) ?? 999) || a.label.localeCompare(b.label),
    );
  }, [copyByWorkspace, copyVisible, copyWsOptions]);

  return (
    <div className="mx-auto w-full max-w-6xl space-y-4 px-4 py-6">
      <Card>
        <CardHeader className="flex flex-row items-start justify-between gap-4 space-y-0">
          <div className="space-y-1">
            <CardTitle className="flex items-center gap-2 text-base">
              <ScrollText className="size-4" />
              WorkBuddy 会话记录
            </CardTitle>
            <CardDescription>
              直接读 <code className="text-xs">~/.workbuddy/workbuddy.db</code> 的{" "}
              <code className="text-xs">sessions</code> 表与{" "}
              <code className="text-xs">projects/*.jsonl</code> 正文，按账号 uid 分组。
            </CardDescription>
          </div>
          <div className="flex shrink-0 flex-col items-end gap-1">
            <div className="flex items-center gap-2">
              <Button
                variant="outline"
                size="sm"
                onClick={askExportPack}
                disabled={loading || refreshing || busy !== null}
                title={
                  selected.size > 0
                    ? `只导出勾选的 ${selected.size} 个会话（可回灌，用于跨电脑迁移）`
                    : "导出成可回灌的会话包（zip 内含会话行 + 正文 + 清单），用于跨电脑迁移；先勾选就只导那几条"
                }
              >
                <Archive className="size-4" />
                {selected.size > 0 ? `导出选中 (${selected.size})` : "导出会话包"}
              </Button>
              <Button
                variant="outline"
                size="sm"
                onClick={() => void openPackDialog()}
                disabled={loading || busy !== null}
                title="从会话包导入会话（跨电脑迁移用）"
              >
                <PackageOpen className="size-4" />
                导入会话包
              </Button>
            </div>
            <Button
              variant="outline"
              size="sm"
              onClick={() => void load(true)}
              disabled={loading || refreshing}
              title="重新读取会话库（会绕过缓存）"
            >
              <RefreshCw className={cn("size-4", (loading || refreshing) && "animate-spin")} />
              刷新
            </Button>
            {/* 缓存状态必须可见：用户得知道眼前这份是「刚读的」还是「上次的」。 */}
            {loadedAt > 0 && (
              <span className="text-xs text-muted-foreground">
                {refreshing ? "后台更新中…" : `读取于 ${new Date(loadedAt).toLocaleTimeString("zh-CN", { hour12: false })}`}
              </span>
            )}
          </div>
        </CardHeader>
        {staleNote && (
          <CardContent className="pb-0">
            <Alert>
              <AlertTriangle className="size-4" />
              <AlertTitle>这次刷新失败，显示的是上一次读取的数据</AlertTitle>
              <AlertDescription className="break-all">
                {staleNote}
                {loadedAt > 0 &&
                  `（数据读取于 ${new Date(loadedAt).toLocaleString("zh-CN", { hour12: false })}）`}
              </AlertDescription>
            </Alert>
          </CardContent>
        )}
        {error && (
          <CardContent>
            <Alert variant="destructive">
              <AlertTriangle className="size-4" />
              <AlertTitle>读取失败</AlertTitle>
              <AlertDescription className="break-all">{error}</AlertDescription>
            </Alert>
          </CardContent>
        )}
      </Card>

      <Tabs defaultValue="records">
        <TabsList>
          <TabsTrigger value="records">会话记录</TabsTrigger>
          <TabsTrigger value="copy">复制与关联</TabsTrigger>
          <TabsTrigger value="groups">关联会话</TabsTrigger>
        </TabsList>

        {/* --------------------------------------------------------------- */}
        <TabsContent value="records" className="space-y-4">
          <Card>
            <CardHeader className="pb-3">
              <div className="flex flex-wrap items-center gap-2">
                <span className="text-sm text-muted-foreground">账号</span>
                <select
                  className="h-9 min-w-[220px] rounded-md border border-input bg-background px-3 text-sm"
                  value={uid}
                  onChange={(e) => {
                    setUid(e.target.value);
                    // 换账号 = 换一批工作空间，旧的筛选键在新账号里没有意义。
                    setWsFilter("");
                    setSelected(new Set());
                  }}
                >
                  <option value={ALL_ACCOUNTS}>
                    全部账号 · {accounts.length} 个 ·{" "}
                    {accounts.reduce((n, a) => n + a.count, 0)} 条会话
                  </option>
                  {accounts.map((a) => (
                    <option key={a.uid} value={a.uid}>
                      {accountLabel(a, a.uid)} · {a.count} 个会话
                    </option>
                  ))}
                </select>

                {/* 搜索：标题/空间/id 即时本地过滤；**回车**才搜正文
                    （正文是 1.7 GB 的 JSONL，跟着按键搜等于把机器当扫描仪）。 */}
                <div className="relative">
                  <Search className="pointer-events-none absolute top-1/2 left-2.5 size-3.5 -translate-y-1/2 text-muted-foreground" />
                  <Input
                    value={query}
                    onChange={(e) => {
                      setQuery(e.target.value);
                      setSelected(new Set());
                    }}
                    onKeyDown={(e) => {
                      if (e.key === "Enter") {
                        e.preventDefault();
                        void searchContent();
                      }
                    }}
                    placeholder="标题 / 空间 / id（回车搜正文）"
                    className="h-9 w-[260px] pl-8 pr-8"
                    title="输入两个字符以上、按回车可搜索对话正文（提问与回答）"
                  />
                  {contentSearching ? (
                    <Loader2 className="text-muted-foreground absolute top-1/2 right-2 size-3.5 -translate-y-1/2 animate-spin" />
                  ) : contentQuery ? (
                    <button
                      type="button"
                      title="清除正文搜索"
                      className="text-muted-foreground absolute top-1/2 right-2 -translate-y-1/2"
                      onClick={() => {
                        setContentQuery("");
                        setContentHits(new Map());
                        setContentInfo(null);
                      }}
                    >
                      <X className="size-3.5" />
                    </button>
                  ) : query ? (
                    <button
                      type="button"
                      title="清除搜索"
                      className="text-muted-foreground absolute top-1/2 right-2 -translate-y-1/2"
                      onClick={() => {
                        setQuery("");
                        setSelected(new Set());
                      }}
                    >
                      <X className="size-3.5" />
                    </button>
                  ) : null}
                </div>

                {/* 只看置顶：状态来自客户端侧栏快照（`sessions` 表没有置顶列）。 */}
                <Button
                  size="sm"
                  variant={pinnedOnly ? "default" : "outline"}
                  className="h-9"
                  aria-pressed={pinnedOnly}
                  title="只显示在 WorkBuddy 客户端里置顶过的会话（客户端退出时才会把最新置顶写下来）"
                  onClick={() => {
                    setPinnedOnly((v) => !v);
                    setSelected(new Set());
                  }}
                  data-action="pinned-only"
                >
                  <Pin className="size-4" />
                  只看置顶
                  <span className="ml-1 tabular-nums opacity-70">
                    {sessions.filter((s) => s.pinned).length}
                  </span>
                </Button>

                {/* 工作空间筛选：数量来自当前列表（与分组表头同源） */}
                <select
                  className="h-9 min-w-[190px] rounded-md border border-input bg-background px-3 text-sm"
                  value={wsFilter}
                  onChange={(e) => {
                    setWsFilter(e.target.value);
                    setSelected(new Set());
                  }}
                  title="按工作空间筛选"
                >
                  <option value="">全部工作空间（{wsOptions.length}）</option>
                  {wsOptions.map((w) => (
                    <option key={w.key} value={w.key}>
                      {w.label} · {w.count}
                    </option>
                  ))}
                </select>

                {/* 同标题折叠 + 批量选中旧副本：定时任务每次运行都建同名会话，
                    不折叠列表会被「每日 AI 推送」这类记录占满。 */}
                {dupInfo.groupCount > 0 && (
                  <>
                    <label
                      className="flex cursor-pointer items-center gap-1.5 text-xs text-muted-foreground"
                      title="定时任务（如「每日 AI 推送」）每次运行都会新建一个同名会话，可以把它们先折叠起来"
                    >
                      <input
                        type="checkbox"
                        className="size-3.5 cursor-pointer"
                        checked={collapseDup}
                        onChange={(e) => {
                          setCollapseDup(e.target.checked);
                          setExpandedDup(new Set());
                        }}
                      />
                      合并同标题（{dupInfo.groupCount} 组）
                    </label>
                    <Button
                      size="sm"
                      variant="outline"
                      className="h-8 text-xs"
                      disabled={dupInfo.olders.length === 0}
                      title={
                        dupInfo.olders.length === 0
                          ? "当前筛选范围内没有较旧副本"
                          : "把当前列表里的「同标题较旧副本」全部勾上，再点下方「删除所选」即可清理"
                      }
                      onClick={() => setSelected(new Set(dupInfo.olders.map((s) => s.id)))}
                    >
                      选中较旧副本（{dupInfo.olders.length}）
                    </Button>
                  </>
                )}

                {/* 窗口化渲染的状态 + 出口：列表一次只渲染 100 条，这里说清「已显示多少」 */}
                {hiddenTotal > 0 ? (
                  <span className="flex items-center gap-1.5 text-[11px] text-muted-foreground">
                    已显示 {Math.min(shownCount, filtered.length)} / {filtered.length}
                    <Button
                      variant="outline"
                      size="sm"
                      className="h-7 text-[11px]"
                      onClick={() => setShownCount((n) => n + WINDOW_STEP)}
                    >
                      再显示 {Math.min(WINDOW_STEP, hiddenTotal)}
                    </Button>
                  </span>
                ) : null}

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
                  {filtered.length === sessions.length
                    ? `${sessions.length} 条`
                    : `${filtered.length} / ${sessions.length} 条`}
                </Badge>
                {collapseDup && visibleRows.length !== filtered.length && (
                  <Badge variant="outline" title="同标题较旧副本已折叠">
                    显示 {visibleRows.length} 条
                  </Badge>
                )}
                {wsOptions.length > 0 && (
                  <Badge variant="outline">{wsOptions.length} 个空间</Badge>
                )}
              </div>
            </CardHeader>
            <CardContent className="space-y-3">
              {loading ? (
                <Skeleton className="h-40 w-full" />
              ) : sessions.length === 0 ? (
                <p className="py-6 text-center text-sm text-muted-foreground">
                  该账号下没有未删除的会话
                </p>
              ) : filtered.length === 0 ? (
                /* ⚠️「筛选后为空」与「本来就没有会话」必须长得不一样（硬规则：空 ≠ 失败）：
                   前者给一个清除筛选的出口，后者说明库里确实没有。 */
                <div className="space-y-2 py-6 text-center">
                  <p className="text-sm text-muted-foreground">
                    没有匹配的会话 —— 筛选后 0 条，该账号共 {sessions.length} 条
                    {contentInfo
                      ? `（正文已扫 ${contentInfo.scanned.toLocaleString("zh-CN")} 个会话，${
                          contentInfo.elapsedMs
                        } ms）`
                      : ""}
                  </p>
                  <Button
                    variant="outline"
                    size="sm"
                    onClick={() => {
                      setQuery("");
                      setWsFilter("");
                      setPinnedOnly(false);
                      setContentQuery("");
                      setContentHits(new Map());
                      setContentInfo(null);
                      setSelected(new Set());
                    }}
                  >
                    清除搜索与筛选
                  </Button>
                </div>
              ) : (
                <div className="rounded-md border">
                  <table className="w-full text-sm">
                    <thead className="border-b bg-muted/40 text-xs text-muted-foreground">
                      <tr>
                        <th className="w-10 px-3 py-2">
                          <input
                            type="checkbox"
                            className="size-4 cursor-pointer align-middle"
                            aria-label="全选当前列表"
                            title="全选当前列表"
                            checked={allSelected}
                            ref={(el) => {
                              if (el) el.indeterminate = pickedVisible > 0 && !allSelected;
                            }}
                            onChange={toggleAll}
                          />
                        </th>
                        {allMode ? (
                          <th className="w-36 px-3 py-2 text-left font-medium">账号</th>
                        ) : null}
                        <th className="px-3 py-2 text-left font-medium">标题</th>
                        <th className="px-3 py-2 text-left font-medium">更新时间</th>
                        <th className="px-3 py-2 text-left font-medium">正文</th>
                        <th className="w-40 px-3 py-2 text-right font-medium">操作</th>
                      </tr>
                    </thead>
                    <tbody>
                      {renderGroups.map((g) => (
                        <Fragment key={g.key}>
                          {/* 分组表头（只有「按空间」视图才画）。点一下 = 只看这个空间，
                              相当于把上面的下拉设成它 —— 不用再去下拉里找。 */}
                          {byWorkspace && (
                            <tr className="border-b bg-muted/50">
                              <td colSpan={allMode ? 6 : 5} className="px-3 py-1.5">
                                <button
                                  type="button"
                                  className="flex w-full items-center gap-2 text-left"
                                  title="只看这个工作空间"
                                  onClick={() => {
                                    setWsFilter(g.key);
                                    setSelected(new Set());
                                  }}
                                >
                                  <FolderOpen className="size-3.5 shrink-0 text-muted-foreground" />
                                  <span className="shrink-0 text-xs font-semibold">{g.label}</span>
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
                          )}
                          {g.items.map((s) => {
                            // 同标题较旧副本：折叠状态下不画（数量在下面那行提示里说清）
                            if (isCollapsedDup(s)) return null;
                            const groupSize = s.dupGroup
                              ? (dupInfo.size.get(s.dupGroup) ?? 1)
                              : 0;
                            const groupNewest = isGroupNewest(s);
                            const showDupHint =
                              groupSize > 1 && groupNewest && collapseDup;
                            return (
                              <Fragment key={s.id}>
                            <tr
                              id={`wb-row-${s.id}`}
                              data-focus={focusRowId === s.id ? "1" : undefined}
                              className={
                                focusRowId === s.id
                                  ? "border-b bg-primary/[0.07] ring-1 ring-inset ring-primary/30 last:border-0"
                                  : "border-b last:border-0 hover:bg-muted/30"
                              }
                            >
                              <td className="px-3 py-2">
                                <input
                                  type="checkbox"
                                  className="size-4"
                                  checked={selected.has(s.id)}
                                  onChange={() => toggle(s.id, setSelected, selected)}
                                />
                              </td>
                              {allMode ? (
                                <td
                                  className="max-w-[140px] truncate px-3 py-2 text-xs text-muted-foreground"
                                  title={s.ownerLabel}
                                >
                                  {s.ownerLabel}
                                </td>
                              ) : null}
                              <td className="max-w-[420px] px-3 py-2">
                                <div className="flex min-w-0 items-center gap-1.5">
                                  {s.pinned ? (
                                    <Pin className="size-3.5 shrink-0 text-primary" aria-label="已置顶" />
                                  ) : null}
                                  <span className="truncate font-medium">{s.title}</span>
                                  {groupSize > 1 && (
                                    <Badge
                                      variant={groupNewest ? "default" : "secondary"}
                                      className="shrink-0 text-[10px]"
                                      title={s.dupNote || undefined}
                                    >
                                      {groupNewest ? `同名 ${groupSize} 条 · 最新` : "较旧副本"}
                                    </Badge>
                                  )}
                                </div>
                                <div className="flex items-center gap-1.5 text-xs text-muted-foreground">
                                  {!byWorkspace && (
                                    <span className="inline-flex shrink-0 items-center gap-1 rounded border px-1 py-0.5">
                                      <FolderOpen className="size-3" />
                                      {s.workspace || "（未归属）"}
                                    </span>
                                  )}
                                  <span className="truncate" title={s.workspacePath}>
                                    {s.workspacePath || "（没有工作目录）"}
                                  </span>
                                </div>
                                {contentHits.get(s.id) ? (
                                  <div className="mt-0.5 flex items-start gap-1.5 text-[11px] text-muted-foreground">
                                    <Badge variant="secondary" className="shrink-0">
                                      正文 {(contentHits.get(s.id)?.hits ?? 0) + " 处"}
                                    </Badge>
                                    <span
                                      className="min-w-0 truncate"
                                      title={(contentHits.get(s.id)?.items ?? [])
                                        .map(
                                          (it) =>
                                            `${it.role === "user" ? "提问" : "回答"}：${it.snippet}`,
                                        )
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
                                {s.dupNote && groupSize > 1 && !groupNewest ? (
                                  <div className="truncate text-[11px] text-amber-600">
                                    {s.dupNote}
                                  </div>
                                ) : null}
                              </td>
                              <td className="whitespace-nowrap px-3 py-2 text-xs text-muted-foreground">
                                {timeLabel(s.updatedAt)}
                              </td>
                              <td className="whitespace-nowrap px-3 py-2 text-xs text-muted-foreground">
                                {s.hasBody ? humanSize(s.bodyBytes) : "无正文"}
                              </td>
                              <td className="px-3 py-2 text-right">
                                <div className="flex justify-end gap-1">
                                  <Button
                                    variant="ghost"
                                    size="sm"
                                    title="编辑这条会话"
                                    disabled={!s.hasBody || busy === s.id}
                                    onClick={() => {
                                      setEditSeed(s.id);
                                      setEditOpen(true);
                                    }}
                                  >
                                    <Pencil className="size-4" />
                                  </Button>
                                  <Button
                                    variant="ghost"
                                    size="sm"
                                    title="查看详情"
                                    disabled={busy === s.id}
                                    onClick={() => void openDetail(s)}
                                  >
                                    {busy === s.id ? (
                                      <Loader2 className="size-4 animate-spin" />
                                    ) : (
                                      <Eye className="size-4" />
                                    )}
                                  </Button>
                                  <Button
                                    variant="ghost"
                                    size="sm"
                                    disabled={!s.hasBody || busy === s.id}
                                    onClick={() => void exportOne(s)}
                                  >
                                    <FileDown className="size-4" />
                                  </Button>
                                  <Button
                                    variant="ghost"
                                    size="sm"
                                    className="text-destructive"
                                    onClick={() => setConfirmDelete([s])}
                                  >
                                    <Trash2 className="size-4" />
                                  </Button>
                                </div>
                              </td>
                            </tr>
                                {/* 折叠提示：说清「还有几条、怎么展开」，
                                    不能让用户以为数据被删了。 */}
                                {showDupHint && groupSize > 1 ? (
                                  <tr className="border-b bg-muted/20 last:border-0">
                                    <td />
                                    <td colSpan={4} className="px-3 py-1.5">
                                      <button
                                        type="button"
                                        className="flex items-center gap-1.5 text-left text-[11px] text-muted-foreground hover:text-foreground"
                                        onClick={() =>
                                          setExpandedDup((prev) => {
                                            const n = new Set(prev);
                                            n.add(s.dupGroup);
                                            return n;
                                          })
                                        }
                                      >
                                        <Layers className="size-3" />
                                        同标题另有 {groupSize - 1} 条较旧副本（共 {groupSize} 条），点此展开
                                      </button>
                                    </td>
                                  </tr>
                                ) : null}
                              </Fragment>
                            );
                          })}
                        </Fragment>
                      ))}
                    </tbody>
                  </table>
                </div>
              )}

              {selected.size > 0 && (
                <div className="flex items-center justify-between rounded-md border bg-muted/40 px-3 py-2 text-sm">
                  <span>已选 {selected.size} 个会话</span>
                  <Button
                    variant="destructive"
                    size="sm"
                    disabled={busy === "delete"}
                    onClick={() =>
                      setConfirmDelete(sessions.filter((s) => selected.has(s.id)))
                    }
                  >
                    {busy === "delete" ? <Loader2 className="size-4 animate-spin" /> : <Trash2 className="size-4" />}
                    删除所选
                  </Button>
                </div>
              )}
            </CardContent>
          </Card>

          {deleteReport && (
            <Card>
              <CardHeader className="pb-2">
                <CardTitle className="text-sm">上次删除结果</CardTitle>
              </CardHeader>
              <CardContent className="space-y-1 text-xs text-muted-foreground">
                <p>删除 {deleteReport.count} 个，备份：{deleteReport.backup}</p>
                <p>回收站：{deleteReport.trashDir}（正文可还原）</p>
                {deleteReport.killed.length > 0 && <p>结束进程：{deleteReport.killed.join("、")}</p>}
                {deleteReport.moveErrors.length > 0 && (
                  <p className="text-destructive">正文移动失败：{deleteReport.moveErrors.join("；")}</p>
                )}
              </CardContent>
            </Card>
          )}
        </TabsContent>

        {/* --------------------------------------------------------------- */}
        <TabsContent value="copy" className="space-y-4">
          <Card>
            <CardHeader className="pb-3">
              <CardTitle className="text-base">会话复制</CardTitle>
              <CardDescription>
                把源账号勾选的会话以<b>新 id</b> 复制给目标账号：源账号数据一行不改，
                副本正文里的会话 id 同步替换为新 id。
              </CardDescription>
            </CardHeader>
            <CardContent className="space-y-3">
              {/* 源账号 + 目标账号（**多选**）+ 搜索 + 空间筛选 + 视图切换
                  —— 与会话记录页同一套交互与同一套空间口径。 */}
              <div className="flex flex-wrap items-center gap-2">
                <div className="flex items-center gap-2">
                  <span className="text-sm text-muted-foreground">源账号</span>
                  <select
                    className="h-9 min-w-[200px] rounded-md border border-input bg-background px-3 text-sm"
                    value={srcUid}
                    onChange={(e) => {
                      setSrcUid(e.target.value);
                      setCopySel(new Set());
                      // 源账号变了，目标里若含它自己要去掉（后端会拒绝，别让用户白点）
                      setDstUids((prev) => {
                        const n = new Set(prev);
                        n.delete(e.target.value);
                        return n;
                      });
                    }}
                  >
                    {accounts.map((a) => (
                      <option key={a.uid} value={a.uid}>
                        {accountLabel(a, a.uid)} · {a.count}
                      </option>
                    ))}
                  </select>
                </div>

                <span className="text-muted-foreground">→</span>

                <div className="flex items-center gap-2">
                  <span className="text-sm text-muted-foreground">目标账号</span>
                  <Button
                    variant="outline"
                    size="sm"
                    className="h-9 min-w-[200px] justify-between font-normal"
                    onClick={() => setDstPickerOpen(true)}
                    disabled={!srcUid}
                  >
                    <span className="truncate">
                      {dstList.length === 0
                        ? "选择目标账号（可多选）"
                        : `已选 ${dstList.length} 个账号`}
                    </span>
                    <ChevronDown className="size-3.5 shrink-0 opacity-60" />
                  </Button>
                </div>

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
                      copyByWorkspace ? "bg-muted font-medium" : "text-muted-foreground hover:bg-muted/60",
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
                      !copyByWorkspace ? "bg-muted font-medium" : "text-muted-foreground hover:bg-muted/60",
                    )}
                    onClick={() => setCopyByWorkspace(false)}
                  >
                    <LayoutList className="size-3" />
                    平铺
                  </button>
                </div>
              </div>

              {srcUid && dstList.includes(srcUid) && (
                <Alert>
                  <AlertTriangle className="size-4" />
                  <AlertTitle>源账号出现在目标里</AlertTitle>
                  <AlertDescription>已自动跳过源账号本身。</AlertDescription>
                </Alert>
              )}

              {preview?.blocked && (
                <Alert variant={preview.appRunning ? "default" : "destructive"}>
                  <AlertTriangle className="size-4" />
                  <AlertTitle>
                    {preview.appRunning ? "需要先退出 WorkBuddy" : "已阻止写入"}
                  </AlertTitle>
                  <AlertDescription>
                    {preview.reason}
                    {preview.appRunning ? (
                      <span className="mt-1 block">
                        点下面的「复制到目标账号」会先弹确认框，确定后
                        <b className="font-medium">自动退出 WorkBuddy → 复制 → 自动重新打开</b>
                        ，你不需要自己关。
                      </span>
                    ) : null}
                  </AlertDescription>
                </Alert>
              )}

              <div
                className={cn(
                  "overflow-auto rounded-md border",
                  // 原来固定 320px（max-h-80）：一屏只能看到三行，勾会话要一直滚。
                  // 下面「跨账号关联」收起时（默认）把腾出的高度给它，展开时回到原状。
                  // 用 vh 而不是写死像素：窗口大小不同也不会有半屏空白或溢出。
                  linkOpen ? "max-h-80" : "max-h-[max(20rem,calc(100vh-24rem))]",
                )}
              >
                <table className="w-full text-sm">
                  <thead className="sticky top-0 border-b bg-muted/40 text-xs text-muted-foreground">
                    <tr>
                      <th className="w-10 px-3 py-2">
                        <input
                          type="checkbox"
                          className="size-4 align-middle"
                          title="全选当前可见的会话"
                          checked={
                            copyVisible.length > 0 &&
                            copyVisible.every((x) => copySel.has(x.id) || !x.hasBody)
                          }
                          onChange={(e) => {
                            setCopySel((prev) => {
                              const n = new Set(prev);
                              for (const x of copyVisible) {
                                if (!x.hasBody) continue;
                                if (e.target.checked) n.add(x.id);
                                else n.delete(x.id);
                              }
                              return n;
                            });
                          }}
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
                                <span className="shrink-0 text-xs font-semibold">{g.label}</span>
                                <Badge variant="secondary" className="shrink-0">
                                  {g.items.length}
                                </Badge>
                                <span className="truncate text-xs text-muted-foreground" title={g.path}>
                                  {g.path}
                                </span>
                              </button>
                            </td>
                          </tr>
                        ) : null}
                        {g.items.map((s) => {
                          const p = previewById.get(s.id);
                          const disabled = !s.hasBody || (p ? !p.available : false);
                          return (
                            <tr key={s.id} className="border-b last:border-0 hover:bg-muted/30">
                              <td className="px-3 py-2">
                                <input
                                  type="checkbox"
                                  className="size-4"
                                  disabled={disabled}
                                  checked={copySel.has(s.id)}
                                  onChange={() => toggle(s.id, setCopySel, copySel)}
                                />
                              </td>
                              <td className="max-w-[380px] px-3 py-2">
                                <div className="truncate font-medium">{s.title}</div>
                                <div className="truncate text-xs text-muted-foreground">
                                  {timeLabel(s.updatedAt)} · {humanSize(s.bodyBytes)}
                                </div>
                              </td>
                              <td className="max-w-[240px] px-3 py-2">
                                <div className="truncate text-xs text-muted-foreground" title={s.workspacePath}>
                                  {s.workspace || "（未归属）"}
                                </div>
                              </td>
                              <td className="px-3 py-2 text-xs">
                                {disabled && !s.hasBody ? (
                                  <span className="text-muted-foreground">无正文</span>
                                ) : p && !p.available ? (
                                  <span className="text-destructive">{p.reason}</span>
                                ) : (
                                  <span className="text-muted-foreground">可复制</span>
                                )}
                              </td>
                            </tr>
                          );
                        })}
                      </Fragment>
                    ))}
                    {copyRenderGroups.length === 0 ? (
                      <tr>
                        <td colSpan={4} className="px-3 py-8 text-center text-xs text-muted-foreground">
                          {srcSessions.length === 0
                            ? "这个账号没有会话。"
                            : `没有匹配的会话 —— 筛选后 0 条，该账号共 ${srcSessions.length} 条。`}
                        </td>
                      </tr>
                    ) : null}
                  </tbody>
                </table>
              </div>

              <div className="flex flex-wrap items-center justify-between gap-2 rounded-md border bg-muted/40 px-3 py-2 text-sm">
                <span>
                  已选 {copySel.size} 个会话
                  {dstList.length > 0 ? ` → ${dstList.length} 个目标账号` : ""}
                </span>
                <div className="flex items-center gap-2">
                  {copySel.size > 0 && (
                    <Button size="sm" variant="ghost" onClick={() => setCopySel(new Set())}>
                      清空选择
                    </Button>
                  )}
                  <Button
                    size="sm"
                    disabled={
                      busy === "copy" ||
                      copySel.size === 0 ||
                      dstList.length === 0 ||
                      // 「目标账号正被客户端使用」不再禁用：确认后会由本工具退出它。
                      // 其余阻止原因（源=目标、会话不可用…）仍禁用。
                      (!!preview?.blocked && !preview?.appRunning)
                    }
                    onClick={() => void runCopy()}
                  >
                    {busy === "copy" ? <Loader2 className="size-4 animate-spin" /> : <Copy className="size-4" />}
                    复制到目标账号
                  </Button>
                </div>
              </div>
            </CardContent>
          </Card>

          {copyReportMulti && (
            <Card>
              <CardHeader className="pb-2">
                <CardTitle className="text-sm">上次复制结果（按目标账号）</CardTitle>
                <CardDescription>
                  {copyReportMulti.okCount}/{copyReportMulti.targetCount} 个账号成功，
                  合计复制 {copyReportMulti.count} 个会话
                </CardDescription>
              </CardHeader>
              <CardContent className="space-y-1.5 text-xs">
                {copyReportMulti.targets.map((t) => (
                  <div
                    key={t.targetUid}
                    className={cn(
                      "flex flex-wrap items-center gap-2 rounded-md border px-2 py-1.5",
                      t.ok ? "border-primary/25 bg-primary/5" : "border-destructive/30 bg-destructive/5",
                    )}
                  >
                    <span className="font-mono">{t.targetUid.slice(0, 10)}…</span>
                    {t.ok ? (
                      <>
                        <Badge variant="secondary">复制 {t.count ?? 0} 个</Badge>
                        {t.skipped && t.skipped.length > 0 && (
                          <span className="text-muted-foreground">跳过 {t.skipped.length} 个</span>
                        )}
                      </>
                    ) : (
                      <span className="text-destructive">{t.error ?? "未知原因"}</span>
                    )}
                  </div>
                ))}
              </CardContent>
            </Card>
          )}

          {copyReport && (
            <Card>
              <CardHeader className="pb-2">
                <CardTitle className="text-sm">上次复制结果</CardTitle>
              </CardHeader>
              <CardContent className="space-y-1 text-xs text-muted-foreground">
                <p>复制 {copyReport.count} 个，备份：{copyReport.backup}</p>
                {copyReport.skipped.length > 0 && (
                  <p>跳过 {copyReport.skipped.length} 个（目标账号已有副本）</p>
                )}
                <p>{copyReport.note}</p>
                {copyReport.edgeSyncSkipped.length > 0 && (
                  <p>
                    未写入的云端映射库：
                    {copyReport.edgeSyncSkipped.map((d) => d.name).join("、")}
                  </p>
                )}
              </CardContent>
            </Card>
          )}

          <Card>
            <CardHeader className="pb-3">
              <div className="flex items-start justify-between gap-3">
                <div className="min-w-0 space-y-1.5">
                  <CardTitle className="text-base">跨账号关联</CardTitle>
                  <CardDescription>
                    复制过的会话会自动登记成一个关联组，这里可以看到各账号副本的当前状态。
                    {linkOpen
                      ? null
                      : "（默认收起：一键互通与关联组列表点右侧「展开」查看）"}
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
              {/* ── 全账号互通 ───────────────────────────────────────────
                  关联组 = 「同一段对话在各账号上的副本」。要把本机所有会话都做成关联，
                  只能靠复制补齐；这一块就是「不用再一个个手动选、手动复制」的入口。
                  开关落在 settings.json（后端 `auto_link_workbuddy_sessions`），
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
                  <Button onClick={() => void runLinkAll()} disabled={linkAllBusy}>
                    {linkAllBusy ? (
                      <Loader2 className="size-4 animate-spin" />
                    ) : (
                      <Link2 className="size-4" />
                    )}
                    一键互相关联
                  </Button>
                </div>
                {/* 预览与真跑同源（后端同一个计划函数）：说 N 个就是 N 个。 */}
                {linkPreview && !linkPreview.notNeeded && (
                  <p className="mt-2 text-xs text-muted-foreground">
                    {(linkPreview.planned ?? 0) > 0 ? (
                      <>
                        将复制 {linkPreview.planned} 个副本
                        {(linkPreview.byTarget?.length ?? 0) > 0 &&
                          `（${linkPreview.byTarget?.map((t) => `${t.label} ${t.count} 个`).join(" · ")}）`}
                        {(linkPreview.totalBytes ?? 0) > 0 &&
                          `，约 ${humanSize(linkPreview.totalBytes ?? 0)}`}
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
                  </p>
                )}
                {linkPreview?.clientRunning && (
                  <p className="mt-1 text-xs text-amber-600">
                    WorkBuddy 正在运行 —— 这一步要写会话库，请先退出（用本工具切号时会自动关它）
                  </p>
                )}
                <label className="mt-3 flex cursor-pointer items-start gap-2.5 border-t pt-3">
                  <input
                    type="checkbox"
                    className="mt-0.5"
                    checked={autoLink ?? false}
                    disabled={autoLink === null}
                    onChange={(e) => void toggleAutoLink(e.target.checked)}
                  />
                  <span className="min-w-0">
                    <span className="text-sm font-medium">切换账号时自动同步所有账号</span>
                    <span className="mt-0.5 block text-xs text-muted-foreground">
                      开启后每次切号（WorkBuddy 已关闭、还没重启的那一刻）自动同步
                      <b className="font-medium text-foreground">之后新产生的会话</b>
                      —— 历史存量请先用上面的「一键互相关联」补齐一次（要复制几个 GB，
                      所以不放进切号这种高频动作里）。这一步会写会话库，默认关闭。
                      {autoLink === null && (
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
                          <p>
                            本次复制 {linkAllReport.copied} 个副本（跳过{" "}
                            {linkAllReport.skipped ?? 0} 个已同步的）
                          </p>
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
                          <p>
                            {linkAllReport.noBody} 个会话没有正文文件，未复制（没有正文就搬不过去）
                          </p>
                        )}
                        {linkAllReport.backup && <p>备份：{linkAllReport.backup}</p>}
                      </>
                    )}
                  </div>
                )}
              </div>

              {links?.error ? (
                <Alert variant="destructive">
                  <AlertTriangle className="size-4" />
                  <AlertDescription>{links.error}</AlertDescription>
                </Alert>
              ) : !links || links.groups.length === 0 ? (
                <p className="py-4 text-center text-sm text-muted-foreground">
                  这两个账号之间还没有关联记录
                </p>
              ) : (
                <div className="rounded-md border">
                  <table className="w-full text-sm">
                    <thead className="border-b bg-muted/40 text-xs text-muted-foreground">
                      <tr>
                        <th className="px-3 py-2 text-left font-medium">会话</th>
                        <th className="w-32 px-3 py-2 text-left font-medium">状态</th>
                        <th className="w-40 px-3 py-2 text-left font-medium">源副本</th>
                        <th className="w-40 px-3 py-2 text-left font-medium">目标副本</th>
                        <th className="w-20 px-3 py-2 text-right font-medium">操作</th>
                      </tr>
                    </thead>
                    <tbody>
                      {links.groups.map((g) => {
                        const v = VERDICT[g.verdict] ?? VERDICT.gone;
                        return (
                          <tr key={g.groupId} className="border-b last:border-0">
                            <td className="max-w-[320px] px-3 py-2">
                              <div className="truncate font-medium">
                                {(g.source.title ?? g.target.title ?? "(无标题)") as string}
                              </div>
                              <div className="truncate text-xs text-muted-foreground">
                                {shortId(g.source.sessionId)}
                              </div>
                            </td>
                            <td className="px-3 py-2">
                              <span className={cn("inline-block whitespace-nowrap rounded border px-2 py-0.5 text-xs", v.tone)}>
                                {v.label}
                              </span>
                            </td>
                            <td className="px-3 py-2 text-xs text-muted-foreground">
                              {g.source.alive ? timeLabel(g.source.updatedAt) : "已失效"}
                            </td>
                            <td className="px-3 py-2 text-xs text-muted-foreground">
                              {g.target.alive ? timeLabel(g.target.updatedAt) : "无副本"}
                            </td>
                            <td className="px-3 py-2 text-right">
                              <Button
                                variant="ghost"
                                size="sm"
                                onClick={() => void unlink(g)}
                              >
                                <Link2Off className="size-4" />
                              </Button>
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

          {edgeDbs.length > 0 && (
            <Card>
              <CardHeader className="pb-2">
                <CardTitle className="text-sm">云端映射库（只读列出，从不写入）</CardTitle>
              </CardHeader>
              <CardContent className="space-y-1 text-xs text-muted-foreground">
                {edgeDbs.map((d) => (
                  <p key={d.path}>
                    {d.name} · {humanSize(d.size)}
                  </p>
                ))}
                <Separator className="my-2" />
                <p>
                  写入这些库会让 edge-sync 判定「已迁移」并跳过上传，云端将永久缺会话，
                  因此本工具对它们只读取、不写入。
                </p>
              </CardContent>
            </Card>
          )}
        </TabsContent>

        <TabsContent value="groups" className="space-y-4">
          {/* 按「同一段对话」聚合各账号副本：看谁落后、谁分叉，并直接补齐/统一。 */}
          <WorkbuddySessionGroups />
        </TabsContent>
      </Tabs>

      {/* 详情（会话正文很长，默认放大并可拖拽调节） */}
      {/* 目标账号**多选**弹窗：勾多个号，确定后开始执行复制任务。 */}
      <Dialog open={dstPickerOpen} onOpenChange={setDstPickerOpen}>
        <DialogContent className="max-w-lg">
          <DialogHeader>
            <DialogTitle>选择目标账号（可多选）</DialogTitle>
            <DialogDescription>
              勾选要复制到的账号，确定后开始执行。源账号不能作为目标，会自动排除。
            </DialogDescription>
          </DialogHeader>
          <div className="max-h-[50vh] space-y-1 overflow-auto">
            {accounts
              .filter((a) => a.uid !== srcUid)
              .map((a) => {
                const checked = dstUids.has(a.uid);
                return (
                  <label
                    key={a.uid}
                    className={cn(
                      "flex cursor-pointer items-center gap-2 rounded-md border px-3 py-2 text-sm hover:bg-muted/50",
                      checked && "border-primary/30 bg-primary/5",
                    )}
                  >
                    <input
                      type="checkbox"
                      className="size-4"
                      checked={checked}
                      onChange={() =>
                        setDstUids((prev) => {
                          const n = new Set(prev);
                          if (n.has(a.uid)) n.delete(a.uid);
                          else n.add(a.uid);
                          return n;
                        })
                      }
                    />
                    <span className="min-w-0 flex-1 truncate">{accountLabel(a, a.uid)}</span>
                    <span className="shrink-0 text-xs text-muted-foreground">{a.count} 个会话</span>
                  </label>
                );
              })}
            {accounts.filter((a) => a.uid !== srcUid).length === 0 ? (
              <p className="py-6 text-center text-sm text-muted-foreground">
                没有其它账号可选（先在「账号管理」里添加账号）。
              </p>
            ) : null}
          </div>
          <DialogFooter>
            <Button variant="ghost" size="sm" onClick={() => setDstUids(new Set())}>
              清空
            </Button>
            <Button size="sm" onClick={() => setDstPickerOpen(false)}>
              确定（已选 {dstList.length} 个）
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      {/* 复制确认：确认后才动会话库；客户端在跑就自动退出 + 复制完自动开回来 */}
      <Dialog open={confirmCopy} onOpenChange={setConfirmCopy}>
        <DialogContent className="max-w-md">
          <DialogHeader>
            <DialogTitle>开始复制？</DialogTitle>
            <DialogDescription asChild>
              <div className="space-y-2 text-[13px] leading-relaxed text-muted-foreground">
                <p>
                  将把 <b className="text-foreground">{copySel.size}</b> 个会话从源账号复制到{" "}
                  <b className="text-foreground">{dstList.length}</b> 个目标账号。
                  源账号的数据不做任何改动；目标账号已存在的同 id 副本会跳过。
                </p>
                {preview?.appRunning ? (
                  <p className="rounded-lg border border-amber-500/25 bg-amber-500/[0.06] px-2.5 py-2 text-xs text-amber-700 dark:text-amber-300">
                    WorkBuddy 正在运行，且目标账号就是当前登录的号。写会话库前必须先退出它：
                    点「确定」后本工具会
                    <b>自动关闭 WorkBuddy → 复制 → 自动重新打开</b>，你不用自己关。
                  </p>
                ) : null}
              </div>
            </DialogDescription>
          </DialogHeader>
          <DialogFooter>
            <Button variant="outline" onClick={() => setConfirmCopy(false)}>
              取消
            </Button>
            <Button onClick={() => void doCopy()}>
              <Copy className="size-4" />
              确定并开始
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      <Dialog open={!!detail} onOpenChange={(o) => !o && setDetail(null)}>
        <ResizableDialogContent storageKey="wb-session-detail">
          <DialogHeader>
            <DialogTitle className="truncate">
              {detail?.session?.title ?? "会话详情"}
            </DialogTitle>
            <DialogDescription className="break-all text-xs">
              {detail?.session?.id}
            </DialogDescription>
          </DialogHeader>
          <div className="min-h-0 space-y-3 overflow-auto pr-1 text-sm">
            {detail?.bodyError && (
              <Alert variant="destructive">
                <AlertTriangle className="size-4" />
                <AlertDescription>{detail.bodyError}</AlertDescription>
              </Alert>
            )}
            <p className="text-xs text-muted-foreground">
              {detail?.turnCount ?? 0} 个回合 · {detail?.session?.cwd}
            </p>
            {(detail?.turns ?? []).slice(0, 50).map((t, i) => (
              <div key={i} className="rounded-md border p-3">
                <div className="mb-1 text-xs font-medium text-muted-foreground">回合 {i + 1}</div>
                <div className="mb-2 whitespace-pre-wrap">
                  <span className="text-xs text-muted-foreground">提问：</span>
                  {t.userText || "(无正文)"}
                </div>
                <div className="whitespace-pre-wrap">
                  <span className="text-xs text-muted-foreground">回答：</span>
                  {t.assistantText || "(无正文)"}
                </div>
                {t.toolCalls > 0 && (
                  <div className="mt-2 text-xs text-muted-foreground">
                    过程工具调用 {t.toolCalls} 次
                  </div>
                )}
              </div>
            ))}
            {(detail?.turns?.length ?? 0) > 50 && (
              <p className="text-xs text-muted-foreground">
                仅显示前 50 个回合，完整内容请用导出 Markdown。
              </p>
            )}
          </div>
        </ResizableDialogContent>
      </Dialog>

      {/* T46 · S4：WorkBuddy 会话编辑器（与 Trae 侧同构，但模型完全不同：
          元数据是 sessions 一张表，正文是一行一个事件的 JSONL）。 */}
      <WorkbuddySessionEditor
        open={editOpen}
        onOpenChange={(o) => {
          setEditOpen(o);
          // 关闭时重读列表：可能有覆写/新增，标题与行数都变了。
          if (!o) void load(true);
        }}
        uid={uid || null}
        sessionId={editSeed}
        onDeleted={() => {
          // 走到这里说明会话已经被整条删掉了（删「最后一条用户提问」所在回合时的改道）。
          // 种子里那条 id 已经不存在，必须清掉；列表由 onOpenChange(false) 那条路重读。
          setEditSeed(null);
        }}
      />

      {/* 删除确认 */}
      <Dialog open={!!confirmDelete} onOpenChange={(o) => !o && setConfirmDelete(null)}>
        <DialogContent>
          <DialogHeader>
            <DialogTitle>确认删除 {confirmDelete?.length} 个会话？</DialogTitle>
            <DialogDescription>
              会话行会被软删（客户端立即看不到），正文文件移入本工具回收站，可随时还原。
              操作会先结束 WorkBuddy 进程并整份备份会话库。
            </DialogDescription>
          </DialogHeader>
          <div className="max-h-48 space-y-1 overflow-auto text-sm">
            {(confirmDelete ?? []).map((s) => (
              <p key={s.id} className="truncate">
                · {s.title}
              </p>
            ))}
          </div>
          <DialogFooter>
            <Button variant="outline" onClick={() => setConfirmDelete(null)}>
              取消
            </Button>
            <Button variant="destructive" disabled={busy === "delete"} onClick={() => void runDelete()}>
              {busy === "delete" ? <Loader2 className="size-4 animate-spin" /> : <Trash2 className="size-4" />}
              确认删除
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      {/* ── 一键互通的确认框 ────────────────────────────────────────────
          本机实测一次可能是「74 个副本 / 约 2.98 GB」。这种量级必须先把数字摆出来，
          再让用户选「复制」还是「只登记（0 字节）」。点一下就默默写几 GB 是不可接受的。 */}
      <Dialog open={confirmLink} onOpenChange={setConfirmLink}>
        <DialogContent>
          <DialogHeader>
            <DialogTitle>要把会话复制到其它账号吗？</DialogTitle>
            <DialogDescription>
              把本机会话补一份给其它账号，并登记成关联组 —— 之后任意账号登录都能看到同一批会话。
              源会话不会被改动；已同步过的不会重复复制。
            </DialogDescription>
          </DialogHeader>
          <div className="space-y-1 rounded-md border bg-muted/40 px-3 py-2 text-sm">
            <p>
              将复制 <b>{linkPreview?.planned ?? 0}</b> 个会话副本
              {(linkPreview?.totalBytes ?? 0) > 0 && (
                <>（正文共约 <b>{humanSize(linkPreview?.totalBytes ?? 0)}</b>）</>
              )}
            </p>
            {(linkPreview?.byTarget?.length ?? 0) > 0 && (
              <p className="text-xs text-muted-foreground">
                写入：{linkPreview?.byTarget?.map((t) => `${t.label} ${t.count} 个`).join(" · ")}
              </p>
            )}
            {(linkPreview?.adopted ?? 0) > 0 && (
              <p className="text-xs text-muted-foreground">
                另有 {linkPreview?.adopted} 组「同一段对话已各有一份」，只需登记、不占空间。
              </p>
            )}
            <p className="text-xs text-muted-foreground">
              会先整份备份会话库；写入期间 WorkBuddy 必须处于关闭状态。
            </p>
          </div>
          <DialogFooter className="gap-2 sm:justify-between">
            <Button
              variant="outline"
              disabled={linkAllBusy}
              onClick={() => void runLinkExisting()}
              title="只把「同一段对话已有副本」登记成关联组，不复制任何文件"
            >
              只登记已有副本（0 字节）
            </Button>
            <div className="flex gap-2">
              <Button variant="ghost" onClick={() => setConfirmLink(false)}>
                取消
              </Button>
              <Button disabled={linkAllBusy} onClick={() => void runLinkAll(true)}>
                {linkAllBusy ? (
                  <Loader2 className="size-4 animate-spin" />
                ) : (
                  <Link2 className="size-4" />
                )}
                确认复制并关联
              </Button>
            </div>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      {/* 会话包导入（跨电脑迁移）：选包 → 预检 → 选目标账号 → 写库。 */}
      <ConfirmDialog spec={confirmExportAll} onClose={() => setConfirmExportAll(null)} />

      <SessionPackImportDialog
        open={packOpen}
        onOpenChange={setPackOpen}
        kind="workbuddy"
        targets={accounts.map((a) => ({
          uid: a.uid,
          name: accountLabel(a, a.uid),
          // WorkBuddy 这边不区分「当前登录」：切号页才管登录态，
          // 记录页只按 uid 列账号；默认选第一个即可。
          isCurrent: false,
        }))}
        onImported={() => void load(true)}
      />
    </div>
  );
}
