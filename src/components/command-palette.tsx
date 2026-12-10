/**
 * 命令面板（Ctrl/⌘ + K）。
 *
 * ## 为什么加它
 *
 * 侧栏有 19 个页面、分 6 组，深页面要点两次；而「某个页面在哪」这种问题
 * 用户脑子里只有一个词（"清理""签到""积分""迁移"），不该靠记忆导航结构。
 * 这里把所有页面 + 几个常用动作摊成一张可搜索的清单。
 *
 * ## 边界（首版刻意不做）
 *
 * - **不搜会话内容**：那要跨三个产品拉数据、还要处理解密失败，属于另一件事；
 * - **不做模糊拼音**：中文直接 `includes`，够用且可预期（不出现「输什么都匹配」）。
 */
import { useEffect, useMemo, useRef, useState } from "react";
import { useNavigate } from "react-router-dom";
import { Command, CornerDownLeft, Search } from "lucide-react";

import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { cn } from "@/lib/utils";
import { setThemePreference } from "@/lib/theme";
import * as api from "@/lib/api";
import { filterSessions, loadSessionIndex, type SessionHit } from "@/lib/session-index";

interface Item {
  group: string;
  label: string;
  /** 跳转路径；没有 `to` 的是「动作」。 */
  to?: string;
  /** 额外的搜索词（用户可能说的别的名字）。 */
  kw?: string;
  /** 动作：执行后关面板。 */
  run?: () => void;
  hint?: string;
}

const PAGES: Item[] = [
  { group: "总览", label: "首页", to: "/", kw: "home 概览 工作台" },
  { group: "总览", label: "设置", to: "/settings", kw: "偏好 配置" },
  { group: "账号", label: "账号总览", to: "/accounts", kw: "全部账号" },
  { group: "账号", label: "Trae 账号", to: "/trae-switch", kw: "trae 切换 切号" },
  { group: "账号", label: "WorkBuddy 账号", to: "/workbuddy-switch", kw: "wb 切换 切号" },
  { group: "账号", label: "Qoder 账号", to: "/qoder-accounts", kw: "qoder 切换" },
  { group: "会话", label: "会话总览", to: "/sessions", kw: "全部会话" },
  { group: "会话", label: "Trae 会话", to: "/trae-records", kw: "记录 复制 导入 关联" },
  { group: "会话", label: "WorkBuddy 会话", to: "/workbuddy-records", kw: "记录 复制 导入" },
  { group: "会话", label: "Qoder 会话", to: "/qoder-sessions", kw: "记录" },
  { group: "维护", label: "迁移与维护", to: "/migrate", kw: "工具箱" },
  { group: "维护", label: "WorkBuddy → Trae", to: "/workbuddy-import", kw: "迁移 导入" },
  { group: "维护", label: "Trae → WorkBuddy", to: "/workbuddy-export", kw: "迁移 导出" },
  { group: "维护", label: "WorkBuddy 清理", to: "/workbuddy-cleanup", kw: "缓存 回收站 痕迹" },
  { group: "维护", label: "Trae 清理", to: "/trae-cleanup", kw: "缓存 回收站 痕迹" },
  { group: "维护", label: "Qoder 清理", to: "/qoder-cleanup", kw: "缓存 回收站" },
  { group: "积分共享", label: "网关", to: "/gateway", kw: "api 中转 模型 key" },
  { group: "积分共享", label: "实时监控", to: "/gateway/live", kw: "请求 日志 活跃" },
  { group: "积分共享", label: "接入指南", to: "/gateway-guide", kw: "怎么用 配置" },
];

const ACTIONS: Item[] = [
  {
    group: "动作",
    label: "切换到深色主题",
    kw: "dark 夜间 黑",
    hint: "立即生效",
    run: () => setThemePreference("dark"),
  },
  {
    group: "动作",
    label: "切换到浅色主题",
    kw: "light 日间 白",
    hint: "立即生效",
    run: () => setThemePreference("light"),
  },
  {
    group: "动作",
    label: "主题跟随系统",
    kw: "system 自动",
    hint: "立即生效",
    run: () => setThemePreference("system"),
  },
];

export function CommandPalette() {
  const navigate = useNavigate();
  const [open, setOpen] = useState(false);
  const [q, setQ] = useState("");
  const [cursor, setCursor] = useState(0);
  const [hits, setHits] = useState<SessionHit[]>([]);
  const [indexing, setIndexing] = useState(false);

  // ── 正文搜索（WorkBuddy）─────────────────────────────────────────────
  //
  // 规则（2026-12-07 用户定）：默认只搜标题；正文搜索是**显式动作**。
  // 数据量小（预估 ≤5 秒）直接开始；数据量大先内联确认一句；跑起来可随时停。
  const [est, setEst] = useState<{ bytes: number; sessions: number } | null>(null);
  const [confirmOpen, setConfirmOpen] = useState(false);
  const [bodyRun, setBodyRun] = useState<{
    id: string;
    scanned: number;
    total: number;
    running: boolean;
    cancelled: boolean;
  } | null>(null);
  const [bodyHits, setBodyHits] = useState<
    {
      sessionId: string;
      title: string;
      ownerUid?: string;
      ownerLabel?: string;
      snippet?: string;
    }[]
  >([]);
  const pollRef = useRef<number | null>(null);
  const inputRef = useRef<HTMLInputElement>(null);

  // Ctrl/⌘ + K：全局注册一次。`e.key.toLowerCase()` 兼顾大小写与输入法。
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "k") {
        e.preventDefault();
        setOpen((v) => !v);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, []);

  // 打开时清空并聚焦：上一次的输入留着会让「按 Ctrl+K 想找别的」多按一次清空。
  useEffect(() => {
    if (!open) return;
    setQ("");
    setCursor(0);
    setBodyHits([]);
    setBodyRun(null);
    setConfirmOpen(false);
    if (!est) {
      void api.wbSearchEstimate(null).then((r) => {
        if (r.ok) setEst({ bytes: r.bytes, sessions: r.sessions });
      });
    }
    const t = window.setTimeout(() => inputRef.current?.focus(), 30);
    return () => window.clearTimeout(t);
  }, [open]);

  // 会话索引：输入到 2 个字符才开始拉（1 个字符几乎必然要重来，白开三个库）。
  useEffect(() => {
    if (!open) return;
    const needle = q.trim();
    if (needle.length < 2) {
      setHits([]);
      return;
    }
    let cancelled = false;
    setIndexing(true);
    void loadSessionIndex()
      .then((all) => {
        if (!cancelled) setHits(filterSessions(all, needle));
      })
      .finally(() => {
        if (!cancelled) setIndexing(false);
      });
    return () => {
      cancelled = true;
    };
  }, [open, q]);

  const items = useMemo(() => {
    const all = [...PAGES, ...ACTIONS];
    const needle = q.trim().toLowerCase();
    if (!needle) return all;
    return all.filter((it) =>
      `${it.label} ${it.group} ${it.kw ?? ""}`.toLowerCase().includes(needle),
    );
  }, [q]);

  function pick(it: Item | undefined) {
    if (!it) return;
    setOpen(false);
    if (it.run) {
      it.run();
      return;
    }
    if (it.to) navigate(it.to);
  }

  /** 预估秒数：按本机实测吞吐约 250 MB/s 估（保守取值，宁可多问一句）。 */
  const estSeconds = est ? Math.max(1, Math.ceil(est.bytes / (250 * 1024 * 1024))) : 0;

  function stopPoll() {
    if (pollRef.current != null) {
      window.clearInterval(pollRef.current);
      pollRef.current = null;
    }
  }

  function startBodySearch() {
    const q2 = q.trim();
    if (q2.length < 2) return;
    setConfirmOpen(false);
    setBodyHits([]);
    const id = (globalThis.crypto?.randomUUID?.() ?? String(Date.now())) as string;
    setBodyRun({ id, scanned: 0, total: 0, running: true, cancelled: false });
    void api.wbSearchStart(id, null, q2).then((r) => {
      setBodyRun((b) => (b && b.id === id ? { ...b, total: r.totalBytes } : b));
    });
    stopPoll();
    pollRef.current = window.setInterval(() => {
      void api.wbSearchProgress(id).then((p) => {
        if (!p.ok) {
          stopPoll();
          setBodyRun(null);
          return;
        }
        if (p.done) {
          stopPoll();
          setBodyRun((b) =>
            b && b.id === id
              ? { ...b, running: false, scanned: p.scannedBytes, total: p.totalBytes }
              : b,
          );
          const sessions = p.result?.sessions ?? [];
          setBodyHits(
            sessions.map((x) => ({
              sessionId: x.sessionId,
              title: x.title || "(无标题)",
              ownerUid: (x as { ownerUid?: string }).ownerUid,
              ownerLabel: x.ownerLabel,
              snippet: x.items?.[0]?.snippet,
            })),
          );
        } else {
          setBodyRun((b) =>
            b && b.id === id
              ? { ...b, scanned: p.scannedBytes, total: p.totalBytes }
              : b,
          );
        }
      });
    }, 300);
  }

  function cancelBodySearch() {
    if (!bodyRun) return;
    void api.wbSearchCancel(bodyRun.id);
    setBodyRun((b) => (b ? { ...b, cancelled: true, running: false } : b));
    stopPoll();
  }

  // 关面板时停掉轮询（任务本身会被 cancel，不留后台空转）。
  useEffect(() => {
    if (!open) {
      if (bodyRun?.running) void api.wbSearchCancel(bodyRun.id);
      stopPoll();
    }
  }, [open]);

  return (
    <>
      {/* 侧栏底部的入口提示：不知道快捷键的人靠它发现这个功能 */}
      <button
        type="button"
        onClick={() => setOpen(true)}
        className="mb-1 flex w-full items-center gap-2 rounded-md px-2 py-1.5 text-[12px] text-sidebar-foreground/50 transition-colors hover:bg-foreground/[0.04] hover:text-sidebar-foreground/80"
        title="搜索页面与动作（Ctrl+K）"
      >
        <Search className="size-3.5" />
        搜索…
        <kbd className="ml-auto rounded border border-sidebar-border px-1 py-px font-mono text-[10px]">
          Ctrl K
        </kbd>
      </button>

      <Dialog open={open} onOpenChange={setOpen}>
        {/* ⚠️ 这个项目的 `DialogContent` 不是 fixed 定位：真正定位在外层
            `dialog-layout`（`grid place-items-center`）上，Content 本身是 relative。
            所以「靠上」必须用 `layoutStyle` 改外层锚点 —— 内联样式优先于类名，
            写 `top-*` 到 Content 上是完全无效的（2026-12-04 用户报「搜索页太偏下」）。 */}
        <DialogContent
          layoutStyle={{ alignItems: "start", paddingTop: "12vh" }}
          className="max-w-[min(38rem,calc(100vw-2rem))] gap-0 overflow-hidden p-0"
        >
          <DialogHeader className="sr-only">
            <DialogTitle>命令面板</DialogTitle>
            <DialogDescription>搜索页面或动作</DialogDescription>
          </DialogHeader>
          <div className="flex items-center gap-2 border-b px-3 py-2.5">
            <Command className="size-4 shrink-0 text-muted-foreground" />
            <input
              ref={inputRef}
              value={q}
              onChange={(e) => {
                setQ(e.target.value);
                setCursor(0);
              }}
              onKeyDown={(e) => {
                if (e.key === "ArrowDown") {
                  e.preventDefault();
                  setCursor((c) => Math.min(c + 1, items.length - 1));
                } else if (e.key === "ArrowUp") {
                  e.preventDefault();
                  setCursor((c) => Math.max(c - 1, 0));
                } else if (e.key === "Enter") {
                  e.preventDefault();
                  pick(items[cursor]);
                }
              }}
              placeholder="搜索页面或动作…（例如 清理 / 签到 / 迁移 / 深色）"
              className="w-full bg-transparent text-sm outline-none placeholder:text-muted-foreground"
            />
          </div>
          <div className="max-h-[min(22rem,50vh)] overflow-y-auto p-1.5">
            {/* 会话结果：独立分组，排在页面/动作之前（用户搜标题时想要的就是它） */}
            {hits.length > 0 ? (
              <div className="mb-1">
                <div className="px-2.5 py-1 text-[11px] text-muted-foreground">
                  会话{indexing ? "（更新中…）" : ""}
                </div>
                {hits.map((h, i) => (
                  <button
                    key={`${h.product}-${h.id}`}
                    type="button"
                    onMouseEnter={() => setCursor(-1 - i)}
                    onClick={() => {
                      setOpen(false);
                      // ⚠️ WorkBuddy 的会话有稳定 id：直接带 `session=` 落地**定位那一条**，
                      // 不再让会话页按标题重搜一遍（搜过的结果没必要重算，重算还可能不同）。
                      // Trae 侧暂时没有「按 id 定位」的入口，仍按标题跳转。
                      const url =
                        h.product === "WorkBuddy" && h.ownerUid
                          ? `/workbuddy-records?session=${encodeURIComponent(h.id)}&uid=${encodeURIComponent(h.ownerUid)}&t=${Date.now()}`
                          : h.to;
                      window.requestAnimationFrame(() => navigate(url));
                    }}
                    className={cn(
                      "flex w-full items-center gap-2 rounded-md px-2.5 py-2 text-left text-sm",
                      cursor === -1 - i ? "bg-accent text-foreground" : "text-muted-foreground",
                    )}
                  >
                    <span className="w-16 shrink-0 truncate text-[11px] opacity-60">
                      {h.product}
                    </span>
                    <span className="min-w-0 flex-1 truncate">{h.title}</span>
                    {h.owner ? (
                      <span className="shrink-0 text-[11px] opacity-60">{h.owner}</span>
                    ) : null}
                  </button>
                ))}
              </div>
            ) : null}
            {/* ── 正文搜索：显式动作，不是每次输入都扫 ────────────────── */}
            {q.trim().length >= 2 ? (
              <div className="mb-1 border-t pt-1">
                {bodyRun?.running ? (
                  <div className="flex items-center gap-2 px-2.5 py-2 text-[12px] text-muted-foreground">
                    <span className="min-w-0 flex-1">
                      正在搜正文…
                      {bodyRun.total > 0
                        ? ` ${Math.min(100, Math.round((bodyRun.scanned / bodyRun.total) * 100))}%（${Math.round(
                            bodyRun.scanned / 1048576,
                          )} / ${Math.round(bodyRun.total / 1048576)} MB）`
                        : ""}
                    </span>
                    <button
                      type="button"
                      onClick={cancelBodySearch}
                      className="shrink-0 rounded border px-2 py-0.5 hover:bg-accent"
                    >
                      停止
                    </button>
                  </div>
                ) : confirmOpen ? (
                  <div className="px-2.5 py-2 text-[12px]">
                    <div className="text-foreground">
                      正文有 {Math.round((est?.bytes ?? 0) / 1048576)} MB
                      {est?.sessions ? ` · ${est.sessions} 个会话` : ""}，
                      预计约 <b>{estSeconds} 秒</b>。要继续吗？
                    </div>
                    <div className="mt-1.5 flex gap-2">
                      <button
                        type="button"
                        onClick={startBodySearch}
                        className="rounded border border-primary/40 bg-primary/10 px-2 py-0.5 text-foreground hover:bg-primary/15"
                      >
                        开始搜索
                      </button>
                      <button
                        type="button"
                        onClick={() => setConfirmOpen(false)}
                        className="rounded border px-2 py-0.5 text-muted-foreground hover:bg-accent"
                      >
                        取消
                      </button>
                    </div>
                  </div>
                ) : (
                  <button
                    type="button"
                    onClick={() => {
                      // 规则：预估 ≤5 秒直接跑；>5 秒先问一句（大会话库不要「一点就卡十秒」）。
                      if (estSeconds > 5) setConfirmOpen(true);
                      else startBodySearch();
                    }}
                    className="flex w-full items-center gap-2 rounded-md px-2.5 py-2 text-left text-sm text-muted-foreground hover:bg-accent hover:text-foreground"
                  >
                    <span className="w-16 shrink-0 text-[11px] opacity-60">正文</span>
                    <span className="min-w-0 flex-1 truncate">
                      在正文里搜「{q.trim()}」
                    </span>
                    <span className="shrink-0 text-[11px] opacity-60">
                      {est
                        ? estSeconds > 5
                          ? `约 ${estSeconds} 秒 · 需确认`
                          : `约 ${estSeconds} 秒`
                        : ""}
                    </span>
                  </button>
                )}

                {bodyHits.length > 0 ? (
                  <>
                    <div className="px-2.5 py-1 text-[11px] text-muted-foreground">
                      正文命中 {bodyHits.length} 个会话
                    </div>
                    {bodyHits.map((h, i) => (
                      <button
                        key={h.sessionId}
                        type="button"
                        onMouseEnter={() => setCursor(-100 - i)}
                        onClick={() => {
                          setOpen(false);
                          // ⚠️ 只传标题 = 落地后搜索框里是标题、列表里看不到那次正文命中，
                          // 用户还得再搜一遍（2026-12-08 反馈）。带上 `content`（关键词）与
                          // `uid`（归属账号），会话页据此**自动重跑一次同样的搜索**。
                          {
                            // 直接按 id 定位到这一条（会话页会滚到它、打开详情）。
                            const p = new URLSearchParams();
                            p.set("session", h.sessionId);
                            if (h.ownerUid) p.set("uid", h.ownerUid);
                            // 每次点击都换一个 `t`：同一条会话点第二次也要能重新定位。
                            p.set("t", String(Date.now()));
                            const url = `/workbuddy-records?${p.toString()}`;
                            // 先让 Dialog 关掉、下一帧再导航：关闭动画与路由切换同时进行时，
                            // Radix 的焦点恢复会和路由的挂载/卸载撞在一起。
                            window.requestAnimationFrame(() => navigate(url));
                          }
                        }}
                        className={cn(
                          "flex w-full flex-col gap-0.5 rounded-md px-2.5 py-1.5 text-left",
                          cursor === -100 - i ? "bg-accent" : "",
                        )}
                      >
                        <span className="flex items-center gap-2 text-sm">
                          <span className="w-16 shrink-0 text-[11px] text-muted-foreground">
                            WorkBuddy
                          </span>
                          <span className="min-w-0 flex-1 truncate text-foreground">
                            {h.title}
                          </span>
                        </span>
                        {h.snippet ? (
                          <span className="pl-16 text-[11px] text-muted-foreground line-clamp-1">
                            {h.snippet}
                          </span>
                        ) : null}
                      </button>
                    ))}
                  </>
                ) : null}
              </div>
            ) : null}
            {items.length === 0 && hits.length === 0 ? (
              <p className="px-3 py-6 text-center text-xs text-muted-foreground">
                没有匹配的页面或动作
              </p>
            ) : (
              items.map((it, i) => (
                <button
                  key={`${it.group}-${it.label}`}
                  type="button"
                  onMouseEnter={() => setCursor(i)}
                  onClick={() => pick(it)}
                  className={cn(
                    "flex w-full items-center gap-2 rounded-md px-2.5 py-2 text-left text-sm",
                    i === cursor ? "bg-accent text-foreground" : "text-muted-foreground",
                  )}
                >
                  <span className="w-16 shrink-0 truncate text-[11px] opacity-60">{it.group}</span>
                  <span className="min-w-0 flex-1 truncate">{it.label}</span>
                  {it.hint ? (
                    <span className="shrink-0 text-[11px] opacity-60">{it.hint}</span>
                  ) : null}
                  {i === cursor ? (
                    <CornerDownLeft className="size-3.5 shrink-0 opacity-60" />
                  ) : null}
                </button>
              ))
            )}
          </div>
          <div className="flex items-center gap-3 border-t px-3 py-1.5 text-[11px] text-muted-foreground">
            <span>↑↓ 选择</span>
            <span>Enter 打开</span>
            <span>Esc 关闭</span>
          </div>
        </DialogContent>
      </Dialog>
    </>
  );
}
