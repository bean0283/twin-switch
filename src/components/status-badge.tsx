/**
 * 语义状态徽标 —— 全站状态的**唯一出口**。
 *
 * ## 为什么要有它
 *
 * 之前每个页面自己写颜色：同一个「警告」在会话页是 `amber`、在清理页是 `yellow`，
 * 同一个「待核验」又是 `violet`，深色模式还得各自补 `dark:text-xxx`。
 * 结果是整站状态色不成体系，新增一种状态就要再发明一个颜色。
 *
 * 现在颜色只在 `index.css` 里定义一次（`--status-*`，深浅色各一套），
 * 组件只认**语义**：
 *
 * | tone | 含义 | 用在哪 |
 * | --- | --- | --- |
 * | `ok` | 正常 / 成功 / 已关联 | 运行中、已同步、可用 |
 * | `warn` | 需要注意但不致命 | 关联断开、积分将过期、额度不足 |
 * | `danger` | 失败 / 不可逆 / 已失效 | 需重新登录、删除、校验失败 |
 * | `pending` | 拿不准、等用户确认 | 「待核验」、待定 |
 * | `info` | 中性信息 / 已登记 | 已有同内容副本、只读提示 |
 * | `muted` | 无状态 | 未关联、未知 |
 */
import type { ReactNode } from "react";

import { cn } from "@/lib/utils";

export type StatusTone = "ok" | "warn" | "danger" | "pending" | "info" | "muted";

const TONE_CLASS: Record<StatusTone, string> = {
  ok: "border-status-ok/30 bg-status-ok/10 text-status-ok",
  warn: "border-status-warn/30 bg-status-warn/10 text-status-warn",
  danger: "border-status-danger/30 bg-status-danger/10 text-status-danger",
  pending: "border-status-pending/30 bg-status-pending/10 text-status-pending",
  info: "border-status-info/30 bg-status-info/10 text-status-info",
  muted: "border-border bg-muted/60 text-muted-foreground",
};

export function StatusBadge({
  tone = "muted",
  children,
  title,
  className,
}: {
  tone?: StatusTone;
  children: ReactNode;
  /** 悬停说明。状态词太短时用它补「为什么是这个状态」。 */
  title?: string;
  className?: string;
}) {
  return (
    <span
      className={cn(
        "inline-flex items-center gap-1 rounded-full border px-1.5 py-px text-[10px] font-medium whitespace-nowrap",
        TONE_CLASS[tone],
        className,
      )}
      title={title}
    >
      {children}
    </span>
  );
}
