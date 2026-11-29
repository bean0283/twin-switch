import { Fragment, useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  Archive,
  FolderOpen,
  Layers,
  LayoutList,
  Loader2,
  PackageOpen,
  Pencil,
  Pin,
  RefreshCw,
  Save,
  Search,
  Trash2,
  X,
  XCircle,
} from "lucide-react";

import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardHeader, CardTitle } from "@/components/ui/card";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { SessionPackImportDialog } from "@/components/session-pack-import-dialog";
import { ConfirmDialog, type ConfirmSpec } from "@/components/confirm-dialog";
import type { SessionTextHitSession } from "@/lib/trae-types";
import {
  asError,
  qoderSessionPackExport,
  qoderSessionDeleteMany,
  qoderSessionDetail,
  qoderSessionRename,
  qoderSessionSearch,
  qoderSessionsList,
  qoderSessionUpdateMessage,
  qoderSessionDeleteMessage,
} from "@/lib/api";
import { Input } from "@/components/ui/input";
import { toast } from "sonner";
import { revealExported } from "@/lib/reveal";
import { cn } from "@/lib/utils";

type SessionRow = {
  id: string;
  title: string;
  cwd: string;
  /** 归属工作空间（后端 `modules::workspace` 判定，Qoder 只有 cwd ⇒ 展示名是目录名）。 */
  workspace: string;
  /** 空间稳定键（cwd 归一化后小写）。筛选/分组只认它。 */
  workspaceKey: string;
  /** 原样路径（正斜杠）。 */
  workspacePath: string;
  model: string;
  createdAt: number;
  updatedAt: number;
  archived: boolean;
  messageCount: number;
  bytes: number;
  source: string;
  importedFrom: string | null;
  /** 客户端侧栏置顶（`chat_session_sidebar_placements.pinned`）。 */
  pinned: boolean;
};

type Message = {
  messageId: string;
  role: string;
  text: string;
  thinking: string | null;
  toolCount: number;
  createdAt: number;
  status: string;
};

type Detail = {
  id: string;
  meta: { title: string; cwd: string; model: string; createdAt: number; updatedAt: number } | null;
  messages: Message[];
};

const pad = (n: number) => String(n).padStart(2, "0");

function fmtTime(ms: number): string {
  if (!ms) return "—";
  const d = new Date(ms);
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`;
}

/** 体积：与 WorkBuddy 会话页同一套单位（B / KB / MB / GB）。 */
function fmtSize(bytes: number): string {
  if (!bytes) return "—";
  const units = ["B", "KB", "MB", "GB"];
  let v = bytes;
  let i = 0;
  while (v >= 1024 && i < units.length - 1) {
    v /= 1024;
    i += 1;
  }
  return `${v >= 100 ? v.toFixed(0) : v.toFixed(1)} ${units[i]}`;
}

const ROLE_META: Record<string, { label: string; className: string }> = {
  user: { label: "我", className: "border-sky-500/30 bg-sky-500/10 text-sky-700" },
  assistant: {
    label: "Qoder",
    className: "border-emerald-500/30 bg-emerald-500/10 text-emerald-700",
  },
  system: { label: "系统", className: "border-border bg-muted text-muted-foreground" },
  tool: { label: "工具", className: "border-border bg-muted text-muted-foreground" },
};

export default function QoderSessionsPage() {
  const [region, setRegion] = useState<"cn" | "global">("global");
  const [rows, setRows] = useState<SessionRow[]>([]);
  const [includeArchived, setIncludeArchived] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const [open, setOpen] = useState(false);
  const [detail, setDetail] = useState<Detail | null>(null);
  /** 编辑器里的标题草稿（与详情分开，取消就丢掉）。 */
  const [titleDraft, setTitleDraft] = useState("");
  /** 每条消息的正文草稿：messageId → text。 */
  const [msgDraft, setMsgDraft] = useState<Record<string, string>>({});
  const [savingId, setSavingId] = useState<string | null>(null);
  /** 右栏正在编辑哪条消息（与 WorkBuddy 编辑器同一套「左列表 / 右编辑」布局）。 */
  const [selMsg, setSelMsg] = useState<string | null>(null);
  /** 待删除的会话（**弹窗二次确认**）。单条删除也走这个数组（长度 1）——
   *  不能出现「单条能删、批量删不了」两条路径。
   *  ⚠️ 不用 `window.confirm` —— Tauri 的 WebView 里它可能被拦掉直接返回 false，
   *     表现就是「点了删除没有任何反应、也没报错、会话还在」（踩过）。 */
  const [pending, setPending] = useState<SessionRow[]>([]);
  /** 勾选的会话 id（批量删除 / 导出选中用）。 */
  const [selected, setSelected] = useState<Set<string>>(new Set());
  /** 「未选中就导出全部」的二次确认（该版本整库，误触一次就是几十 MB 明文包）。 */
  const [confirmExportAll, setConfirmExportAll] = useState<ConfirmSpec | null>(null);
  /** 会话包导入弹窗。 */
  const [packOpen, setPackOpen] = useState(false);
  const [packBusy, setPackBusy] = useState(false);
  /** 表头复选框要能显示「部分选中」的横杠，React 只能通过 ref 设置。 */
  const allRef = useRef<HTMLInputElement>(null);
  /** 正在删（关客户端可能要十几秒，弹窗里必须有可见进度）。 */
  const [deleting, setDeleting] = useState(false);
  /** 删除失败原因，显示在弹窗内（不关弹窗，用户能看到到底为什么）。 */
  const [deleteError, setDeleteError] = useState<string | null>(null);
  const [loadingDetail, setLoadingDetail] = useState(false);
  // 工作空间筛选 / 搜索 / 视图（与 Trae、WorkBuddy 会话页同一套交互）
  // 原来这里是按 `cwd` **精确字符串**筛选，同一个目录换个写法（`D:/x` vs `d://x`）
  // 就会被拆成两项；改用后端给的 `workspaceKey` 后不会再有这个问题。
  const [ws, setWs] = useState<string>("");
  const [query, setQuery] = useState<string>("");
  const [byWorkspace, setByWorkspace] = useState<boolean>(true);
  /** 只看置顶（`chat_session_sidebar_placements.pinned`）。 */
  const [pinnedOnly, setPinnedOnly] = useState(false);
  /** 正文搜索命中（Qoder 库很小，实测毫秒级，可以跟着防抖跑）。 */
  const [contentHits, setContentHits] = useState<Map<string, SessionTextHitSession>>(new Map());
  const [contentSearching, setContentSearching] = useState(false);
  const [contentInfo, setContentInfo] = useState<{ scanned: number; elapsedMs: number } | null>(null);
  const [notice, setNotice] = useState<string | null>(null);

  const load = useCallback(async () => {
    setBusy(true);
    setError(null);
    try {
      const list = await qoderSessionsList(region, includeArchived);
      setRows(Array.isArray(list) ? (list as SessionRow[]) : []);
    } catch (e) {
      setError(String(e));
      setRows([]);
    } finally {
      setBusy(false);
    }
  }, [region, includeArchived]);

  useEffect(() => {
    void load();
  }, [load]);

  const view = useCallback(
    async (row: SessionRow) => {
      setOpen(true);
      setLoadingDetail(true);
      setDetail(null);
      try {
        const d = (await qoderSessionDetail(region, row.id)) as Detail;
        setDetail(d);
        setTitleDraft(d.meta?.title ?? "");
        setMsgDraft({});
        setSelMsg(d.messages?.[0]?.messageId ?? null);
      } catch (e) {
        setError(String(e));
      } finally {
        setLoadingDetail(false);
      }
    },
    [region],
  );

  const messages = useMemo(() => detail?.messages ?? [], [detail]);

  /** 空间清单（最近活动的排前面；同名空间补一级目录区分）。 */
  const wsOptions = useMemo(() => {
    const map = new Map<
      string,
      { key: string; label: string; path: string; count: number; lastAt: number }
    >();
    for (const r of rows) {
      const key = r.workspaceKey ?? "";
      const cur = map.get(key);
      if (cur) {
        cur.count += 1;
        cur.lastAt = Math.max(cur.lastAt, r.updatedAt || 0);
      } else {
        map.set(key, {
          key,
          label: r.workspace || "（未归属）",
          path: r.workspacePath || "",
          count: 1,
          lastAt: r.updatedAt || 0,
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
      .sort((a, b) => b.lastAt - a.lastAt || a.label.localeCompare(b.label));
  }, [rows]);

  /**
   * 正文搜索（防抖 400 ms，≥2 字）。
   *
   * Qoder 的正文在本地 SQLite 里且量很小（本机 32 条消息），可以跟着输入跑；
   * Trae / WorkBuddy 也是同一套 UX，三个页面用同一份结果结构。
   */
  useEffect(() => {
    const q = query.trim();
    if (q.length < 2) {
      setContentHits(new Map());
      setContentInfo(null);
      setContentSearching(false);
      return;
    }
    let alive = true;
    setContentSearching(true);
    const timer = window.setTimeout(() => {
      void qoderSessionSearch(region, q, 300)
        .then((r) => {
          if (!alive) return;
          if (r.ok === false) throw new Error(r.error || "搜索失败");
          const next = new Map<string, SessionTextHitSession>();
          for (const hit of r.sessions ?? []) next.set(hit.sessionId, hit);
          setContentHits(next);
          setContentInfo({ scanned: r.scanned ?? 0, elapsedMs: r.elapsedMs ?? 0 });
        })
        .catch(() => {
          // 失败不清空已有结果：清空会让用户以为「内容没了」。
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
  }, [region, query]);

  /** 搜索 + 空间筛选后的行（时间倒序，与客户端列表一致）。 */
  /**
   * 导出会话包（可回灌）。
   *
   * **勾了就只导勾的**：一次只想带走几条时不该被逼着导全量
   * （与 Trae / WorkBuddy 两页同一口径，2026-11-10）。
   */
  async function onExportPack() {
    if (packBusy) return;
    setPackBusy(true);
    try {
      const ids = selected.size > 0 ? Array.from(selected) : undefined;
      const r = await qoderSessionPackExport(region, ids);
      const mb = (r.bytes / 1_048_576).toFixed(1);
      toast.success(ids ? `已导出选中的 ${r.sessions} 个会话` : `已导出 ${r.sessions} 个会话`, {
        description: `${r.filename}（${mb} MB）· 包内含明文对话内容，请妥善保管`,
      });
      void revealExported(r.path);
    } catch (e) {
      toast.error("导出会话包失败", { description: asError(e) });
    } finally {
      setPackBusy(false);
    }
  }

  /**
   * 导出入口：没勾选就导出**该版本全部会话**，先问一句再动手。
   *
   * 后端 `ids = None` 是整库（只排已删除），与搜索/工作空间筛选无关。
   */
  function askExportPack() {
    if (selected.size > 0) {
      void onExportPack();
      return;
    }
    const total = rows.length;
    const visible = shown.length;
    setConfirmExportAll({
      title: `没有勾选会话，将导出全部 ${total} 个`,
      description: (
        <>
          会导出该版本<b>全部 {total} 个会话</b>，包内含明文对话内容。
          {visible !== total && (
            <span className="mt-1.5 block">
              当前筛选只显示 {visible} 个 —— 导出<b>不受筛选影响</b>，仍是全部 {total} 个。
            </span>
          )}
          <span className="mt-1.5 block">只想带走几条，请先在列表里勾选。</span>
        </>
      ),
      confirmLabel: "导出全部",
      run: () => void onExportPack(),
    });
  }

  const shown = useMemo(() => {
    const q = query.trim().toLowerCase();
    return rows
      .filter((r) => {
        if (ws && (r.workspaceKey ?? "") !== ws) return false;
        if (pinnedOnly && !r.pinned) return false;
        if (!q) return true;
        const metaHit = [r.title, r.workspace, r.workspacePath, r.id, r.model].some((v) =>
          (v ?? "").toLowerCase().includes(q),
        );
        return metaHit || contentHits.has(r.id);
      })
      .slice()
      .sort((a, b) => Number(b.pinned) - Number(a.pinned) || (b.updatedAt || 0) - (a.updatedAt || 0));
  }, [rows, ws, query, pinnedOnly, contentHits]);

  /** 按空间分组（顺序跟着 `wsOptions`：最近活动的在前）。 */
  const wsGroups = useMemo(() => {
    const map = new Map<
      string,
      { key: string; label: string; path: string; items: SessionRow[] }
    >();
    for (const r of shown) {
      const key = r.workspaceKey ?? "";
      const g = map.get(key);
      if (g) g.items.push(r);
      else
        map.set(key, {
          key,
          label: r.workspace || "（未归属）",
          path: r.workspacePath || "",
          items: [r],
        });
    }
    const order = new Map(wsOptions.map((w, i) => [w.key, i]));
    return [...map.values()].sort(
      (a, b) => (order.get(a.key) ?? 999) - (order.get(b.key) ?? 999) || a.label.localeCompare(b.label),
    );
  }, [shown, wsOptions]);

  /** 表格要渲染的「块」：分组视图按空间分块；平铺视图合成一块。 */
  const renderGroups = byWorkspace
    ? wsGroups
    : [{ key: "__flat__", label: "", path: "", items: shown }];

  const allChecked = shown.length > 0 && shown.every((r) => selected.has(r.id));
  const someChecked = shown.some((r) => selected.has(r.id));
  useEffect(() => {
    if (allRef.current) allRef.current.indeterminate = someChecked && !allChecked;
  }, [someChecked, allChecked]);
  // 换版本 / 换「含归档」/ 换空间 / 改搜索 ⇒ 勾选清空：留着会删到屏幕上看不见的行。
  useEffect(() => {
    setSelected(new Set());
  }, [region, includeArchived, ws, query]);

  const toggleAll = () => {
    setSelected((prev) => {
      const next = new Set(prev);
      if (allChecked) {
        shown.forEach((r) => next.delete(r.id));
      } else {
        shown.forEach((r) => next.add(r.id));
      }
      return next;
    });
  };

  const toggleOne = (id: string) => {
    setSelected((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  };

  /** 保存标题（编辑器里）。 */
  async function saveTitle() {
    if (!detail) return;
    const t = titleDraft.trim();
    if (!t) return;
    setError(null);
    try {
      await qoderSessionRename(region, detail.id, t);
      setNotice("标题已保存");
      await view({ id: detail.id } as SessionRow);
      await load();
    } catch (e) {
      setError(String(e));
    }
  }

  /** 保存某条消息的正文。 */
  async function saveMessage(m: Message) {
    if (!detail) return;
    const text = msgDraft[m.messageId] ?? m.text;
    setSavingId(m.messageId);
    setError(null);
    try {
      await qoderSessionUpdateMessage(region, detail.id, m.messageId, text);
      setNotice("消息已保存（写前已备份 main.sqlite）");
      await view({ id: detail.id } as SessionRow);
    } catch (e) {
      setError(String(e));
    } finally {
      setSavingId(null);
    }
  }

  /** 删除某条消息。 */
  async function removeMessage(m: Message) {
    if (!detail) return;
    // 不用 window.confirm（WebView 里可能被拦掉直接返回 false，点了像没反应）；
    // 编辑器右栏的按钮本身就是「明确动作」，写前有备份，删错可从备份恢复。
    setSavingId(m.messageId);
    setError(null);
    try {
      await qoderSessionDeleteMessage(region, detail.id, m.messageId);
      setNotice("消息已删除");
      await view({ id: detail.id } as SessionRow);
      await load();
    } catch (e) {
      setError(String(e));
    } finally {
      setSavingId(null);
    }
  }



  /**
   * 删除（单条 / 批量**同一条路径**）。
   *
   * ⚠️ 一次调用处理完所有选中项：后端一次关客户端、一次备份、一个事务、一次重启。
   * 循环调单条接口会把客户端开关 N 次（每次十几秒），并产生 N 份全库备份。
   */
  async function doDeleteRows(targets: SessionRow[]) {
    if (targets.length === 0) return;
    setDeleting(true);
    setDeleteError(null);
    try {
      const res = await qoderSessionDeleteMany(
        region,
        targets.map((r) => r.id),
      );
      const rl = res.clientRelaunch;
      const one = targets.length === 1;
      const skipped = res.missing?.length ?? 0;
      setPending([]);
      setSelected(new Set());
      setNotice(
        (one && targets[0].title
          ? `已删除「${targets[0].title}」：`
          : `已删除 ${res.deletedSessions ?? targets.length} 个会话：`) +
          `会话 ${res.deletedSessions ?? 0} 条、消息 ${res.deletedMessages ?? 0} 条` +
          (skipped > 0
            ? `；另有 ${skipped} 个在库里已不存在，已跳过`
            : "") +
          (res.backup ? `；备份在 ${res.backup}` : "") +
          (rl
            ? !rl.ok
              ? `；⚠️ 客户端没能启动：${rl.error ?? "原因未知"}`
              : rl.action === "already-running"
                ? "；客户端保持运行"
                : rl.action === "launched"
                  ? `；客户端已启动（${rl.exe ?? ""}）`
                  : ""
            : ""),
      );
      await load();
    } catch (e) {
      // 失败**留在弹窗里**，不关闭 —— 不能让「删失败」看起来像「删成功」。
      setDeleteError(String(e));
      setNotice(null);
    } finally {
      setDeleting(false);
    }
  }

  return (
    <div className="mx-auto flex max-w-6xl flex-col gap-4 px-6 py-6">
      <Card>
        <CardHeader className="pb-3">
          <div className="flex flex-wrap items-start justify-between gap-3">
            <div>
              <CardTitle className="text-lg">Qoder 会话记录</CardTitle>
              <p className="mt-1 text-xs text-muted-foreground">
                只读客户端本地的 <span className="font-mono">main.sqlite</span>
                （国内版 / 国际版各读各的库）。会话属于「当前登录账号」，没有按账号拆分的字段，
                因此这里只按版本筛选。
              </p>
            </div>
            <div className="flex flex-wrap items-center gap-2">
              <Button
                variant="outline"
                size="sm"
                onClick={askExportPack}
                disabled={packBusy || rows.length === 0}
                title={
                  selected.size > 0
                    ? `只导出勾选的 ${selected.size} 个会话（可回灌，用于跨电脑迁移）`
                    : "导出成可回灌的会话包，用于跨电脑迁移；先勾选就只导那几条"
                }
                className="gap-1.5"
              >
                {packBusy ? <Loader2 className="size-4 animate-spin" /> : <Archive className="size-4" />}
                {selected.size > 0 ? `导出选中 (${selected.size})` : "导出会话包"}
              </Button>
              <Button
                variant="outline"
                size="sm"
                onClick={() => setPackOpen(true)}
                title="从会话包导入会话（跨电脑迁移用）"
                className="gap-1.5"
              >
                <PackageOpen className="size-4" />
                导入会话包
              </Button>
              <Button variant="outline" size="sm" onClick={() => void load()} className="gap-1.5">
                {busy ? <Loader2 className="size-4 animate-spin" /> : <RefreshCw className="size-4" />}
                刷新
              </Button>
            </div>
          </div>
        </CardHeader>
      </Card>

      {notice && (
        <div className="flex items-start gap-2 rounded-xl border border-emerald-500/30 bg-emerald-500/5 px-4 py-3 text-xs text-emerald-700">
          <span className="break-all">{notice}</span>
        </div>
      )}

      {error && (
        <div className="flex items-start gap-2 rounded-xl border border-destructive/30 bg-destructive/5 px-4 py-3 text-xs text-destructive">
          <XCircle className="mt-0.5 size-3.5 shrink-0" />
          <span className="break-all">{error}</span>
        </div>
      )}

      <Card>
        <CardHeader className="pb-2">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <CardTitle className="text-base">会话列表</CardTitle>
            <div className="flex flex-wrap items-center gap-2">
              <label className="flex items-center gap-1.5 text-xs text-muted-foreground">
                <input
                  type="checkbox"
                  checked={includeArchived}
                  onChange={(e) => setIncludeArchived(e.target.checked)}
                />
                含归档
              </label>
              <select
                value={region}
                onChange={(e) => setRegion(e.target.value as "cn" | "global")}
                className="h-8 rounded-lg border bg-background px-2 text-xs outline-none focus:border-primary"
              >
                <option value="cn">国内版</option>
                <option value="global">国际版</option>
              </select>
              {/* 搜索：标题/空间/id 本地即时筛；≥2 字还会搜对话正文（防抖 400ms）。 */}
              <div className="relative">
                <Search className="pointer-events-none absolute top-1/2 left-2 size-3.5 -translate-y-1/2 text-muted-foreground" />
                <Input
                  value={query}
                  onChange={(e) => setQuery(e.target.value)}
                  placeholder="标题 / 空间 / id / 对话内容"
                  className="h-8 w-[230px] pl-7 pr-7 text-xs"
                  title="两个字符以上会同时搜索对话正文（提问与回答）"
                />
                {contentSearching ? (
                  <Loader2 className="absolute top-1/2 right-1.5 size-3.5 -translate-y-1/2 animate-spin text-muted-foreground" />
                ) : query ? (
                  <button
                    type="button"
                    title="清除搜索"
                    className="absolute top-1/2 right-1.5 -translate-y-1/2 text-muted-foreground"
                    onClick={() => setQuery("")}
                  >
                    <X className="size-3.5" />
                  </button>
                ) : null}
              </div>

              {/* 只看置顶：Qoder 客户端侧栏的置顶（`chat_session_sidebar_placements.pinned`）。 */}
              <button
                type="button"
                className={cn(
                  "flex h-8 items-center gap-1 rounded-lg border px-2 text-xs",
                  pinnedOnly ? "bg-muted font-medium" : "text-muted-foreground hover:bg-muted/60",
                )}
                aria-pressed={pinnedOnly}
                title="只显示在 Qoder 客户端里置顶过的会话"
                onClick={() => {
                  setPinnedOnly((v) => !v);
                  setSelected(new Set());
                }}
                data-action="pinned-only"
              >
                <Pin className="size-3.5" />
                只看置顶
                <span className="tabular-nums opacity-70">
                  {rows.filter((r) => r.pinned).length}
                </span>
              </button>
              <select
                value={ws}
                onChange={(e) => setWs(e.target.value)}
                className="h-8 max-w-[220px] rounded-lg border bg-background px-2 text-xs outline-none focus:border-primary"
                title="按工作空间筛选"
              >
                <option value="">全部工作空间（{wsOptions.length}）</option>
                {wsOptions.map((w) => (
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
                    byWorkspace ? "bg-muted font-medium" : "text-muted-foreground hover:bg-muted/60",
                  )}
                  onClick={() => setByWorkspace(true)}
                >
                  <Layers className="size-3" />
                  按空间
                </button>
                <button
                  type="button"
                  className={cn(
                    "flex items-center gap-1 rounded px-1.5 py-0.5 text-xs",
                    !byWorkspace ? "bg-muted font-medium" : "text-muted-foreground hover:bg-muted/60",
                  )}
                  onClick={() => setByWorkspace(false)}
                >
                  <LayoutList className="size-3" />
                  平铺
                </button>
              </div>
              <Badge variant="outline">
                {shown.length === rows.length ? `${rows.length} 个会话` : `${shown.length} / ${rows.length} 个会话`}
              </Badge>
            </div>
          </div>
        </CardHeader>
        <CardContent>
          <div className="overflow-hidden rounded-lg border">
            <table className="w-full text-sm">
              <thead className="bg-muted/40 text-xs text-muted-foreground">
                <tr>
                  <th className="w-9 px-2 py-2 text-left font-medium">
                    <input
                      ref={allRef}
                      type="checkbox"
                      aria-label="全选当前列表"
                      checked={allChecked}
                      onChange={toggleAll}
                      disabled={shown.length === 0 || deleting}
                      className="size-3.5 cursor-pointer align-middle accent-destructive disabled:cursor-not-allowed"
                    />
                  </th>
                  <th className="px-3 py-2 text-left font-medium">标题</th>
                  <th className="px-3 py-2 text-left font-medium whitespace-nowrap">更新时间</th>
                  <th className="px-3 py-2 text-right font-medium whitespace-nowrap">正文</th>
                  <th className="px-3 py-2 text-right font-medium whitespace-nowrap">操作</th>
                </tr>
              </thead>
              <tbody>
                {rows.length === 0 ? (
                  <tr>
                    <td colSpan={5} className="px-3 py-10 text-center text-xs text-muted-foreground">
                      {busy ? "读取中…" : "这个版本没有会话记录。"}
                    </td>
                  </tr>
                ) : shown.length === 0 ? (
                  /* ⚠️「筛选后为空」与「本来就没有会话」必须长得不一样：前者给清除入口。 */
                  <tr>
                    <td colSpan={5} className="px-3 py-8 text-center text-xs text-muted-foreground">
                      <div className="space-y-2">
                        <div>
                          没有匹配的会话 —— 筛选后 0 条，该版本共 {rows.length} 条。
                          {contentInfo
                            ? `（正文已扫 ${contentInfo.scanned} 条消息，${contentInfo.elapsedMs} ms）`
                            : ""}
                        </div>
                        <button
                          type="button"
                          className="rounded-md border px-2 py-1 hover:bg-accent"
                          onClick={() => {
                            setQuery("");
                            setWs("");
                            setPinnedOnly(false);
                            setContentHits(new Map());
                            setContentInfo(null);
                          }}
                        >
                          清除搜索与筛选
                        </button>
                      </div>
                    </td>
                  </tr>
                ) : (
                  renderGroups.map((g) => (
                    <Fragment key={g.key}>
                      {/* 分组表头（只有「按空间」视图才画）。点一下 = 只看这个空间。 */}
                      {byWorkspace ? (
                        <tr className="bg-muted/50">
                          <td colSpan={5} className="px-2 py-1.5">
                            <button
                              type="button"
                              className="flex w-full items-center gap-2 text-left"
                              title="只看这个工作空间"
                              onClick={() => setWs(g.key)}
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
                      {g.items.map((r) => (
                    <tr
                      key={r.id}
                      className={cn(
                        "border-t border-border/60 align-top",
                        selected.has(r.id) && "bg-destructive/[0.03]",
                      )}
                    >
                      <td className="px-2 py-2 align-middle">
                        <input
                          type="checkbox"
                          checked={selected.has(r.id)}
                          onChange={() => toggleOne(r.id)}
                          aria-label={`选择 ${r.title || "会话"}`}
                          className="size-3.5 cursor-pointer align-middle accent-destructive"
                        />
                      </td>
                      <td className="px-3 py-2">
                        <div className="flex flex-wrap items-center gap-1.5">
                          {r.pinned ? (
                            <Pin className="size-3.5 shrink-0 text-primary" aria-label="已置顶" />
                          ) : null}
                          <span className="font-medium">{r.title || "（无标题）"}</span>
                          {r.archived && <Badge variant="outline">归档</Badge>}
                          {r.importedFrom && (
                            <Badge variant="outline" className="border-primary/30 bg-primary/5">
                              来自 {r.importedFrom}
                            </Badge>
                          )}
                          {!r.importedFrom && r.source && (
                            <span className="text-[11px] text-muted-foreground">{r.source}</span>
                          )}
                        </div>
                        <div className="mt-0.5 flex items-center gap-1.5">
                          {/* 平铺视图看不出行属于哪个空间，补一个徽标；分组视图表头已经写明了 */}
                          {!byWorkspace ? (
                            <span className="inline-flex shrink-0 items-center gap-1 rounded border px-1 py-0.5 text-[11px] text-muted-foreground">
                              <FolderOpen className="size-3" />
                              {r.workspace || "（未归属）"}
                            </span>
                          ) : null}
                          <span className="truncate font-mono text-[11px] text-muted-foreground">
                            {r.cwd || "—"}
                          </span>
                        </div>
                        {/* 正文命中预览（关键词 ≥2 字时后端才会返回） */}
                        {contentHits.get(r.id) ? (
                          <div className="mt-0.5 flex items-start gap-1.5 text-[11px] text-muted-foreground">
                            <Badge variant="secondary" className="shrink-0">
                              正文 {(contentHits.get(r.id)?.hits ?? 0) + " 处"}
                            </Badge>
                            <span
                              className="min-w-0 truncate"
                              title={(contentHits.get(r.id)?.items ?? [])
                                .map(
                                  (it) =>
                                    `${it.role === "user" ? "提问" : "回答"}：${it.snippet}`,
                                )
                                .join("\n")}
                            >
                              {contentHits.get(r.id)?.items?.[0]
                                ? `${
                                    contentHits.get(r.id)?.items[0].role === "user"
                                      ? "提问"
                                      : "回答"
                                  }：${contentHits.get(r.id)?.items[0].snippet}`
                                : ""}
                            </span>
                          </div>
                        ) : null}
                      </td>
                      <td className="px-3 py-2 whitespace-nowrap text-xs text-muted-foreground">
                        {fmtTime(r.updatedAt)}
                        <div className="text-[11px]">{r.messageCount} 条消息</div>
                      </td>
                      <td className="px-3 py-2 text-right font-mono text-xs whitespace-nowrap">
                        {fmtSize(r.bytes)}
                      </td>
                      <td className="px-3 py-2 text-right whitespace-nowrap">
                        <div className="inline-flex gap-1">
                          <button
                            type="button"
                            onClick={() => void view(r)}
                            title="编辑会话（标题 / 消息正文）"
                            aria-label={`编辑 ${r.title || "会话"}`}
                            className="inline-flex size-8 items-center justify-center rounded-md border hover:bg-accent"
                          >
                            <Pencil className="size-4" />
                          </button>
                          <button
                            type="button"
                            disabled={deleting}
                            onClick={() => {
                              setDeleteError(null);
                              setPending([r]);
                            }}
                            title="删除（会弹窗确认）"
                            aria-label={`删除 ${r.title || "会话"}`}
                            className="inline-flex size-8 items-center justify-center rounded-md border text-destructive hover:bg-destructive/5 disabled:opacity-50"
                          >
                            <Trash2 className="size-4" />
                          </button>
                        </div>
                      </td>
                    </tr>
                      ))}
                    </Fragment>
                  ))
                )}
              </tbody>
            </table>
          </div>
          {selected.size > 0 && (
            <div className="mt-2 flex flex-wrap items-center justify-between gap-2 rounded-xl border bg-muted/30 px-3 py-2">
              <span className="text-xs text-muted-foreground">
                已选 {selected.size} 个会话
                {" · "}
                共{" "}
                {shown
                  .filter((r) => selected.has(r.id))
                  .reduce((n, r) => n + (r.messageCount || 0), 0)}{" "}
                条消息
              </span>
              <div className="flex items-center gap-2">
                <Button
                  variant="ghost"
                  size="sm"
                  className="h-7 px-2 text-xs"
                  onClick={() => setSelected(new Set())}
                >
                  取消选择
                </Button>
                <Button
                  variant="destructive"
                  size="sm"
                  className="h-7 gap-1.5 px-2.5 text-xs"
                  onClick={() => {
                    setDeleteError(null);
                    setPending(shown.filter((r) => selected.has(r.id)));
                  }}
                >
                  <Trash2 className="size-3.5" />
                  删除所选
                </Button>
              </div>
            </div>
          )}

          <p className="mt-2 text-[11px] text-muted-foreground">
            编辑 / 删除会**写客户端库**：程序会先**主动关闭该版本 Qoder**（不要求你手动退），
            写前自动备份 <span className="font-mono">main.sqlite</span>，写完自动重启客户端；
            删除是**真删**（会话与消息一起移除，事务 + 删后复查，复查不过会报错而不是假装成功）。
          </p>
        </CardContent>
      </Card>

      {/* 删除确认：**弹窗**二次确认，说明与结果都写在弹窗内 */}
      <Dialog
        open={pending.length > 0}
        onOpenChange={(o) => {
          if (!o && !deleting) {
            setPending([]);
            setDeleteError(null);
          }
        }}
      >
        <DialogContent className="max-w-lg">
          <DialogHeader>
            <DialogTitle className="flex items-center gap-2">
              <Trash2 className="size-4 text-destructive" />
              {pending.length > 1
                ? `确认删除 ${pending.length} 个会话`
                : "确认删除会话"}
            </DialogTitle>
            <DialogDescription>这会改动 Qoder 客户端本地库，请确认。</DialogDescription>
          </DialogHeader>

          {pending.length > 0 && (
            <div className="space-y-3 text-xs">
              {pending.length === 1 ? (
                <div className="rounded-lg border border-border px-3 py-2">
                  <div className="font-medium break-all">
                    {pending[0].title || "（无标题会话）"}
                  </div>
                  <div className="mt-1 text-muted-foreground">
                    {pending[0].messageCount} 条消息 · {fmtSize(pending[0].bytes)} · 更新于{" "}
                    {fmtTime(pending[0].updatedAt)}
                  </div>
                </div>
              ) : (
                <>
                  <div className="rounded-lg border border-border px-3 py-2">
                    <div className="font-medium">
                      将删除 {pending.length} 个会话
                    </div>
                    <div className="mt-1 text-muted-foreground">
                      共{" "}
                      {pending.reduce((n, r) => n + (r.messageCount || 0), 0)}{" "}
                      条消息 ·{" "}
                      {fmtSize(pending.reduce((n, r) => n + (r.bytes || 0), 0))}
                    </div>
                  </div>
                  <ul className="max-h-40 space-y-0.5 overflow-y-auto rounded-lg border border-border px-3 py-2">
                    {pending.map((r) => (
                      <li key={r.id} className="truncate text-muted-foreground">
                        · {r.title || "（无标题会话）"}
                      </li>
                    ))}
                  </ul>
                </>
              )}
              <ul className="space-y-1 text-muted-foreground">
                <li>· 会从 Qoder 客户端库里**真删**（会话 + 全部消息），不是只隐藏</li>
                <li>· 写库前自动备份 main.sqlite，删错可从备份恢复</li>
                <li>· 会先**主动关闭**该版本 Qoder 客户端，写完**自动重启**</li>
              </ul>
              {deleteError && (
                <div className="flex items-start gap-2 rounded-lg border border-destructive/30 bg-destructive/5 px-3 py-2 text-destructive">
                  <XCircle className="mt-0.5 size-3.5 shrink-0" />
                  <span className="break-all">{deleteError}</span>
                </div>
              )}
            </div>
          )}

          <DialogFooter>
            <Button
              variant="outline"
              size="sm"
              disabled={deleting}
              onClick={() => {
                setPending([]);
                setDeleteError(null);
              }}
            >
              取消
            </Button>
            <Button
              variant="destructive"
              size="sm"
              disabled={deleting}
              onClick={() => void doDeleteRows(pending)}
              className="gap-1.5"
            >
              {deleting ? (
                <>
                  <Loader2 className="size-3.5 animate-spin" /> 删除中（先关客户端）…
                </>
              ) : (
                <>
                  <Trash2 className="size-3.5" />
                  {pending.length > 1 ? `确认删除 ${pending.length} 个` : "确认删除"}
                </>
              )}
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      <Dialog open={open} onOpenChange={setOpen}>
        {/* 编辑会话要同时看「消息列表 + 正文」，窄了就是两栏互相挤 —— 用 6xl（1152px）。 */}
        <DialogContent className="max-w-6xl">
          <DialogHeader>
            <DialogTitle>编辑会话</DialogTitle>
            <DialogDescription className="break-all">
              {detail?.meta
                ? `${fmtTime(detail.meta.updatedAt)} · ${detail.meta.model || "—"} · ${detail.meta.cwd || "—"}`
                : ""}
            </DialogDescription>
          </DialogHeader>

          {/* 标题：随时可改，回车或点保存都行 */}
          <div className="flex items-center gap-2">
            <input
              value={titleDraft}
              onChange={(e) => setTitleDraft(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === "Enter") void saveTitle();
              }}
              placeholder="会话标题"
              className="h-8 min-w-0 flex-1 rounded-lg border border-border bg-background px-2 text-sm outline-none focus:border-primary"
            />
            <button
              type="button"
              onClick={() => void saveTitle()}
              className="inline-flex h-8 items-center gap-1 rounded-lg border border-border px-2 text-xs hover:bg-accent"
            >
              <Save className="size-3.5" /> 保存标题
            </button>
          </div>

          <div className="grid min-h-0 grid-cols-[minmax(240px,340px)_minmax(0,1fr)] gap-3">
            {/* 左栏：消息列表（点选后在右栏编辑） */}
            <div className="max-h-[64vh] overflow-y-auto rounded-lg border">
              {loadingDetail ? (
                <div className="flex items-center justify-center py-10 text-xs text-muted-foreground">
                  <Loader2 className="mr-2 size-4 animate-spin" />
                  读取消息…
                </div>
              ) : messages.length === 0 ? (
                <p className="px-3 py-6 text-center text-xs text-muted-foreground">
                  这个会话没有可显示的正文消息
                </p>
              ) : (
                messages.map((m, i) => {
                  const rm = ROLE_META[m.role] ?? {
                    label: m.role || "未知",
                    className: "border-border bg-muted text-muted-foreground",
                  };
                  const active = selMsg === m.messageId;
                  return (
                    <button
                      key={m.messageId || i}
                      type="button"
                      onClick={() => setSelMsg(m.messageId)}
                      className={cn(
                        "flex w-full flex-col gap-1 border-b px-2.5 py-2 text-left last:border-b-0 hover:bg-accent",
                        active && "bg-primary/5",
                      )}
                    >
                      <span className="flex items-center gap-1.5">
                        <Badge variant="outline" className={cn("text-[10px]", rm.className)}>
                          {rm.label}
                        </Badge>
                        <span className="text-[10px] text-muted-foreground">
                          {fmtTime(m.createdAt)}
                        </span>
                      </span>
                      <span className="line-clamp-2 text-[11px] text-muted-foreground">
                        {m.text || "（空）"}
                      </span>
                    </button>
                  );
                })
              )}
            </div>

            {/* 右栏：选中消息的编辑器 */}
            <div className="max-h-[58vh] overflow-y-auto rounded-lg border p-3">
              {(() => {
                const m = messages.find((x) => x.messageId === selMsg) ?? null;
                if (!m) {
                  return (
                    <p className="py-10 text-center text-xs text-muted-foreground">
                      从左侧选一条消息开始编辑
                    </p>
                  );
                }
                const rm = ROLE_META[m.role] ?? {
                  label: m.role || "未知",
                  className: "border-border bg-muted text-muted-foreground",
                };
                return (
                  <div className="space-y-2">
                    <div className="flex flex-wrap items-center gap-2">
                      <Badge variant="outline" className={cn("text-[10px]", rm.className)}>
                        {rm.label}
                      </Badge>
                      <span className="text-[11px] text-muted-foreground">
                        {fmtTime(m.createdAt)}
                      </span>
                      {m.toolCount > 0 && (
                        <span className="text-[11px] text-muted-foreground">
                          {m.toolCount} 次工具调用
                        </span>
                      )}
                    </div>
                    <textarea
                      value={msgDraft[m.messageId] ?? m.text}
                      onChange={(e) =>
                        setMsgDraft((prev) => ({ ...prev, [m.messageId]: e.target.value }))
                      }
                      className="h-[46vh] w-full resize-none rounded-md border border-border bg-background px-2 py-1.5 font-mono text-[12px] leading-relaxed outline-none focus:border-primary"
                    />
                    <div className="flex flex-wrap items-center gap-1.5">
                      <button
                        type="button"
                        disabled={savingId === m.messageId}
                        onClick={() => void saveMessage(m)}
                        className="inline-flex items-center gap-1 rounded-md border border-border px-2 py-1 text-[11px] hover:bg-accent disabled:opacity-50"
                      >
                        <Save className="size-3" /> 保存这条
                      </button>
                      <button
                        type="button"
                        disabled={savingId === m.messageId}
                        onClick={() => void removeMessage(m)}
                        className="inline-flex items-center gap-1 rounded-md border border-destructive/30 px-2 py-1 text-[11px] text-destructive hover:bg-destructive/5 disabled:opacity-50"
                      >
                        <Trash2 className="size-3" /> 删除这条
                      </button>
                      {msgDraft[m.messageId] !== undefined && msgDraft[m.messageId] !== m.text && (
                        <span className="text-[11px] text-amber-600">已改动，未保存</span>
                      )}
                    </div>
                    {m.thinking && (
                      <details>
                        <summary className="cursor-pointer text-[11px] text-muted-foreground">
                          思维链（{m.thinking.length} 字，只读）
                        </summary>
                        <div className="mt-1 max-h-40 overflow-y-auto rounded-md bg-muted/40 px-2 py-1.5 text-[11px] leading-relaxed whitespace-pre-wrap text-muted-foreground">
                          {m.thinking}
                        </div>
                      </details>
                    )}
                  </div>
                );
              })()}
            </div>
          </div>
        </DialogContent>
      </Dialog>

      {/* 会话包导入：目标不是「账号」而是**版本** —— Qoder 的会话没有账号归属字段，
          每个版本各读各的库，所以这里把两个库当成两个落点。 */}
      <ConfirmDialog spec={confirmExportAll} onClose={() => setConfirmExportAll(null)} />

      <SessionPackImportDialog
        open={packOpen}
        onOpenChange={setPackOpen}
        kind="qoder"
        targets={[
          { uid: "global", name: "Qoder 国际版", isCurrent: region === "global" },
          { uid: "cn", name: "Qoder 国内版", isCurrent: region === "cn" },
        ]}
        onImported={() => void load()}
      />
    </div>
  );
}
