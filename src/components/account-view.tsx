/**
 * 账号管理页的展示偏好：卡片 / 紧凑列表、默认排序 / 最快到期优先。
 *
 * 三个产品（Trae / WorkBuddy / Qoder）共用同一套偏好与行组件，避免三页各写一套。
 * 偏好存 localStorage（`storage-keys` 统一前缀），失败静默降级为默认卡片视图。
 */
import { useEffect, useState } from "react";
import { ArrowDownWideNarrow, LayoutGrid, List, RefreshCw } from "lucide-react";

import { Avatar } from "@/components/account-card";
import { activeOf, credits, fmtExpiry, type CreditView } from "@/components/credits-ui";
import { readStored, writeStored } from "@/lib/storage-keys";
import { cn } from "@/lib/utils";

export type AccountViewMode = "cards" | "list";
export type AccountSortMode = "default" | "expiry";

export interface AccountViewPrefs {
  view: AccountViewMode;
  sort: AccountSortMode;
}

const PREF_KEY = "twin-switch.account-view-prefs";
const DEFAULT_PREFS: AccountViewPrefs = { view: "cards", sort: "default" };

/** 读取并持久化三页共用的展示偏好。 */
export function useAccountViewPrefs(): AccountViewPrefs & {
  setView: (view: AccountViewMode) => void;
  setSort: (sort: AccountSortMode) => void;
} {
  const [prefs, setPrefs] = useState<AccountViewPrefs>(() => {
    const raw = readStored(PREF_KEY);
    if (raw) {
      try {
        const parsed = JSON.parse(raw) as Partial<AccountViewPrefs>;
        const view = parsed.view === "list" ? "list" : "cards";
        const sort = parsed.sort === "expiry" ? "expiry" : "default";
        return { view, sort };
      } catch {
        /* 损坏的旧值：回退默认 */
      }
    }
    return DEFAULT_PREFS;
  });

  useEffect(() => {
    writeStored(PREF_KEY, JSON.stringify(prefs));
  }, [prefs]);

  return {
    ...prefs,
    setView: (view) => setPrefs((p) => (p.view === view ? p : { ...p, view })),
    setSort: (sort) => setPrefs((p) => (p.sort === sort ? p : { ...p, sort })),
  };
}

/** 一个账号最早的「还有剩余且未过期」积分包到期时间（毫秒）；没有则 null。 */
export function soonestCreditExpiry(view: CreditView | null): number | null {
  if (!view || !view.ok || view.unavailable) return null;
  const now = Date.now();
  let min: number | null = null;
  for (const p of activeOf(view)) {
    if (p.remaining != null && p.remaining <= 0) continue;
    if (p.expireAt == null || !Number.isFinite(p.expireAt) || p.expireAt <= now) continue;
    if (min == null || p.expireAt < min) min = p.expireAt;
  }
  return min;
}

/** 按「最快到期积分包」升序排序；不知道到期时间的账号排最后，其余保持原顺序。 */
export function sortByCreditExpiry<T>(
  items: readonly T[],
  getExpiresAt: (item: T) => number | null,
  mode: AccountSortMode,
): T[] {
  if (mode !== "expiry") return items.slice();
  return items
    .map((item, index) => ({ item, index, exp: getExpiresAt(item) }))
    .sort((a, b) => {
      if (a.exp == null && b.exp == null) return a.index - b.index;
      if (a.exp == null) return 1;
      if (b.exp == null) return -1;
      if (a.exp !== b.exp) return a.exp - b.exp;
      return a.index - b.index;
    })
    .map((x) => x.item);
}

/** 展示方式 + 排序方式工具条。 */
export function AccountViewControls({
  view,
  sort,
  onViewChange,
  onSortChange,
  count,
}: {
  view: AccountViewMode;
  sort: AccountSortMode;
  onViewChange: (view: AccountViewMode) => void;
  onSortChange: (sort: AccountSortMode) => void;
  /** 可选：当前账号数（仅展示，不参与交互）。 */
  count?: number;
}) {
  return (
    <div className="flex flex-wrap items-center gap-x-3 gap-y-2">
      {count != null ? (
        <span className="text-xs text-muted-foreground">共 {count} 个账号</span>
      ) : null}
      <div className="flex items-center gap-1.5">
        <span className="text-[11px] text-muted-foreground">显示</span>
        <div
          role="group"
          aria-label="显示方式"
          className="inline-flex items-center gap-0.5 rounded-lg border bg-muted/40 p-0.5"
        >
          <button
            type="button"
            aria-pressed={view === "cards"}
            onClick={() => onViewChange("cards")}
            className={cn(
              "inline-flex items-center gap-1 rounded-md px-2 py-1 text-[11px] transition-colors",
              view === "cards"
                ? "bg-background font-medium text-foreground shadow-sm"
                : "text-muted-foreground hover:text-foreground",
            )}
          >
            <LayoutGrid className="size-3.5" />
            卡片
          </button>
          <button
            type="button"
            aria-pressed={view === "list"}
            onClick={() => onViewChange("list")}
            className={cn(
              "inline-flex items-center gap-1 rounded-md px-2 py-1 text-[11px] transition-colors",
              view === "list"
                ? "bg-background font-medium text-foreground shadow-sm"
                : "text-muted-foreground hover:text-foreground",
            )}
          >
            <List className="size-3.5" />
            列表
          </button>
        </div>
      </div>
      <div className="flex items-center gap-1.5">
        <span className="text-[11px] text-muted-foreground">排序</span>
        <div
          role="group"
          aria-label="排序方式"
          className="inline-flex items-center gap-0.5 rounded-lg border bg-muted/40 p-0.5"
        >
          <button
            type="button"
            aria-pressed={sort === "default"}
            onClick={() => onSortChange("default")}
            className={cn(
              "rounded-md px-2 py-1 text-[11px] transition-colors",
              sort === "default"
                ? "bg-background font-medium text-foreground shadow-sm"
                : "text-muted-foreground hover:text-foreground",
            )}
          >
            默认
          </button>
          <button
            type="button"
            aria-pressed={sort === "expiry"}
            onClick={() => onSortChange("expiry")}
            title="按积分最快到期排序（不知道到期时间的排最后）"
            className={cn(
              "inline-flex items-center gap-1 rounded-md px-2 py-1 text-[11px] transition-colors",
              sort === "expiry"
                ? "bg-background font-medium text-foreground shadow-sm"
                : "text-muted-foreground hover:text-foreground",
            )}
          >
            <ArrowDownWideNarrow className="size-3.5" />
            最快到期
          </button>
        </div>
      </div>
    </div>
  );
}

/** 紧凑列表中的积分摘要格（三页共用）。 */
export function CreditListSummary({
  view,
  loading,
  onExpand,
  onRefresh,
  refreshing,
  refreshDisabled,
  refreshHint,
}: {
  view: CreditView | null;
  loading?: boolean;
  onExpand?: () => void;
  onRefresh?: () => void;
  refreshing?: boolean;
  refreshDisabled?: boolean;
  refreshHint?: string;
}) {
  let body: React.ReactNode;
  if (loading && !view) {
    body = <span className="text-xs text-muted-foreground">积分加载中…</span>;
  } else if (!view) {
    body = <span className="text-xs text-muted-foreground">未纳入积分统计</span>;
  } else if (view.unavailable) {
    body = (
      <span className="line-clamp-2 text-xs text-muted-foreground" title={view.unavailable}>
        {view.unavailable}
      </span>
    );
  } else if (!view.ok) {
    body = (
      <span className="line-clamp-2 text-xs text-destructive" title={view.error ?? "积分查询失败"}>
        {view.error ?? "积分查询失败"}
      </span>
    );
  } else {
    const exp = soonestCreditExpiry(view);
    body = (
      <div className="min-w-0">
        <div className="flex flex-wrap items-baseline gap-x-1.5">
          <span className="text-sm font-semibold tabular-nums">{credits(view.remaining)}</span>
          <span className="text-[11px] text-muted-foreground">积分</span>
          <span className="text-[11px] text-muted-foreground">· {view.packCount} 个包</span>
        </div>
        <div className="mt-0.5 text-[11px] text-muted-foreground">
          {exp != null
            ? `最近到期 ${fmtExpiry(exp)}`
            : view.neverExpires
              ? "不限期"
              : view.expiryUnavailable
                ? "到期未提供"
                : "暂无可用积分包"}
        </div>
      </div>
    );
  }

  const clickable = onExpand && view && view.ok && !view.unavailable;
  return (
    <div className="flex min-w-0 items-center gap-1.5">
      {clickable ? (
        <button
          type="button"
          onClick={onExpand}
          title="查看全部积分包"
          className="min-w-0 cursor-pointer rounded-md text-left transition-colors hover:text-primary focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-hidden"
        >
          {body}
        </button>
      ) : (
        <div className="min-w-0">{body}</div>
      )}
      {onRefresh ? (
        <button
          type="button"
          onClick={onRefresh}
          disabled={refreshDisabled || refreshing}
          aria-label={refreshHint ?? "重新查询这个账号的积分"}
          title={
            refreshDisabled
              ? (refreshHint ?? "这个账号无法查询积分")
              : (refreshHint ?? "重新查询这个账号的积分")
          }
          className="inline-flex size-6 shrink-0 items-center justify-center rounded-md text-muted-foreground transition-colors hover:bg-muted hover:text-foreground disabled:pointer-events-none disabled:opacity-40"
        >
          <RefreshCw className={cn("size-3.5", refreshing && "animate-spin")} />
        </button>
      ) : null}
    </div>
  );
}

/** 紧凑列表行：左侧账号身份 + 中间积分摘要 + 右侧操作按钮。 */
export function AccountListRow({
  name,
  avatarUrl,
  identity,
  identityTitle,
  identityMono,
  chips,
  actions,
  isCurrent,
  onAvatarClick,
  avatarLabel,
  credit,
}: {
  name: string;
  avatarUrl?: string | null;
  identity: React.ReactNode;
  identityTitle?: string;
  identityMono?: boolean;
  chips?: React.ReactNode;
  actions?: React.ReactNode;
  isCurrent?: boolean;
  onAvatarClick?: () => void;
  avatarLabel?: string;
  credit?: React.ReactNode;
}) {
  return (
    <article
      className={cn(
        "flex min-w-0 flex-wrap items-center gap-x-3 gap-y-2 rounded-xl border bg-card px-3 py-2.5 transition-colors hover:bg-muted/30",
        isCurrent && "border-primary/40",
      )}
    >
      <div className="flex min-w-0 flex-1 basis-56 items-center gap-2.5">
        <Avatar name={name} url={avatarUrl} size="sm" onClick={onAvatarClick} label={avatarLabel} />
        <div className="min-w-0 flex-1">
          <div className="flex min-w-0 flex-wrap items-center gap-x-1.5 gap-y-0.5">
            <h3 className="truncate text-sm font-semibold" title={name}>
              {name}
            </h3>
            {chips}
          </div>
          <p
            className={cn(
              "mt-0.5 truncate text-xs text-muted-foreground",
              identityMono && "font-mono",
            )}
            title={identityTitle}
          >
            {identity}
          </p>
        </div>
      </div>
      {credit ? <div className="min-w-[150px] flex-1 basis-40">{credit}</div> : null}
      {actions ? (
        <div className="ml-auto flex shrink-0 items-center gap-1">{actions}</div>
      ) : null}
    </article>
  );
}
