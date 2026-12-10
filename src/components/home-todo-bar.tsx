/**
 * 首页待办条：**只在有事时出现**的一行提示。
 *
 * ## 为什么不做一个「概览页」
 *
 * 首页已经是三产品状态卡（运行状态、账号库、积分、快捷入口），再开一页就是重复建设。
 * 这里只把「首页已经有、但需要用户自己一行行看卡片才能发现」的两类信号翻成一句话：
 *
 * - **需重新登录**：积分查询回 401/失效的账号（`authError` 已由后端落库）；
 * - **积分将过期**：7 天内到期的额度包（`expiring` 本来就算好了，只是没被强调）。
 *
 * 0 条待办时**完全不占位** —— 不改变现有版式。
 */
import { AlertTriangle, ArrowRight, Clock } from "lucide-react";
import { Link } from "react-router-dom";

export interface TodoRelogin {
  name: string;
  to: string;
}

export interface TodoExpiring {
  name: string;
  /** 还剩几天（已向上取整，0 = 今天到期）。 */
  days: number;
  /** 到期时间戳（毫秒）—— 用来把「1 天后」说成「明天 09:04」，比整天更准。 */
  at?: number | null;
  /** 金额（可选，WorkBuddy 的额度是数字）。 */
  amount?: number;
}

/** `明天 09:04` / `今天 21:30` / `3 天后` —— 24 小时内给到具体时刻。 */
function whenText(days: number, at?: number | null): string {
  if (days > 1 || !at) return `${Math.max(days, 0)} 天后`;
  const d = new Date(at);
  const hh = String(d.getHours()).padStart(2, "0");
  const mm = String(d.getMinutes()).padStart(2, "0");
  return days <= 0 ? `今天 ${hh}:${mm}` : `明天 ${hh}:${mm}`;
}

export function HomeTodoBar({
  relogin,
  expiring,
}: {
  relogin: TodoRelogin[];
  expiring: TodoExpiring[];
}) {
  if (relogin.length === 0 && expiring.length === 0) return null;

  const parts: { icon: typeof Clock; text: string; to: string }[] = [];
  if (relogin.length > 0) {
    const names = relogin.slice(0, 2).map((r) => r.name).join("、");
    parts.push({
      icon: AlertTriangle,
      text:
        relogin.length > 2
          ? `${relogin.length} 个账号需重新登录（${names} 等）`
          : `${names} 需重新登录`,
      to: relogin[0].to,
    });
  }
  if (expiring.length > 0) {
    const e = expiring[0];
    const amount = e.amount != null ? `${Math.round(e.amount)} 积分` : "额度";
    parts.push({
      icon: Clock,
      text: `${e.name} 有 ${amount} ${whenText(e.days, e.at)}到期`,
      to: "/workbuddy-switch",
    });
  }

  return (
    <div className="flex flex-wrap items-center gap-x-4 gap-y-1.5 rounded-lg border border-status-warn/30 bg-status-warn/[0.07] px-3.5 py-2.5">
      {parts.map((p) => {
        const Icon = p.icon;
        return (
          <Link
            key={p.text}
            to={p.to}
            className="group flex min-w-0 items-center gap-1.5 text-[13px] text-foreground/85 hover:text-foreground"
          >
            <Icon className="size-3.5 shrink-0 text-status-warn" />
            <span className="min-w-0 truncate">{p.text}</span>
            <ArrowRight className="size-3 shrink-0 opacity-0 transition-opacity group-hover:opacity-70" />
          </Link>
        );
      })}
    </div>
  );
}
