/**
 * 产品切换条：账号 / 会话两个大页里的「Trae | WorkBuddy | Qoder」。
 *
 * ## 为什么要有它
 *
 * 侧栏原来把 3 个产品 × 2 类（账号、会话）= 6 个子入口全摊开，加上两个总览页，
 * 一共 8 行。用户每换一个产品就要回侧栏点一次，而侧栏是「分类」结构，不是「产品」结构。
 *
 * 现在：侧栏只留「账号」「会话」两个入口，产品维度收进页面内的这条切换条 ——
 * 换产品是**平级切换**，一次点击；侧栏也回到一屏能看完。
 */
import { Link, useLocation } from "react-router-dom";
import { cn } from "@/lib/utils";

type Group = "accounts" | "sessions";

const TABS: Record<Group, { to: string; label: string }[]> = {
  accounts: [
    { to: "/accounts", label: "总览" },
    { to: "/trae-switch", label: "Trae" },
    { to: "/workbuddy-switch", label: "WorkBuddy" },
    { to: "/qoder-accounts", label: "Qoder" },
  ],
  sessions: [
    { to: "/sessions", label: "总览" },
    { to: "/trae-records", label: "Trae" },
    { to: "/workbuddy-records", label: "WorkBuddy" },
    { to: "/qoder-sessions", label: "Qoder" },
  ],
};

/** 当前路径属于哪个分组；不属于任何分组就返回 null（不渲染）。 */
export function groupOf(pathname: string): Group | null {
  const all = [TABS.accounts, TABS.sessions];
  if (all[0].some((t) => t.to === pathname)) return "accounts";
  if (all[1].some((t) => t.to === pathname)) return "sessions";
  return null;
}

export function ProductTabs({ group }: { group: Group }) {
  const { pathname } = useLocation();
  return (
    <div className="mx-auto w-full max-w-6xl px-4 pt-4">
      <div
        role="tablist"
        aria-label={group === "accounts" ? "账号" : "会话"}
        className="inline-flex items-center gap-0.5 rounded-lg border bg-muted/40 p-0.5"
      >
        {TABS[group].map((t) => {
          const active = pathname === t.to;
          return (
            <Link
              key={t.to}
              to={t.to}
              role="tab"
              aria-selected={active}
              className={cn(
                "rounded-md px-3 py-1 text-[13px] transition-colors",
                active
                  ? "bg-background font-medium text-foreground shadow-sm"
                  : "text-muted-foreground hover:text-foreground",
              )}
            >
              {t.label}
            </Link>
          );
        })}
      </div>
    </div>
  );
}
