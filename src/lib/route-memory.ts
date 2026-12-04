/**
 * 前台页面记忆：退出前在哪个页面，下次启动回到哪个页面。
 *
 * 路由本身就是这个应用的「页面 / 标签」概念（侧栏分组展开随路径推导），
 * 所以只要记住 pathname 就够了。存 localStorage：随 WebView profile 持久化，
 * 无需后端参与。
 *
 * 边界处理：
 * - 首次启动 / 清过存储：没有记录 → 停在首页；
 * - 记录损坏或**不是合法路由**（手改 / 旧版本路径已下线）：作废，停在首页；
 * - localStorage 抛异常（隐私模式等）：静默跳过，绝不影响启动。
 */

/** 全部合法路由（与 App.tsx 的 <Routes> 一一对应；`*` 兜底重定向不算）。 */
export const ROUTE_PATHS: readonly string[] = [
  "/",
  "/home",
  "/accounts",
  "/migrate",
  "/sessions",
  "/trae-switch",
  "/trae-records",
  "/workbuddy-switch",
  "/workbuddy-records",
  "/workbuddy-import",
  "/workbuddy-export",
  "/workbuddy-cleanup",
  "/trae-cleanup",
  "/qoder-cleanup",
  "/qoder-accounts",
  "/qoder-sessions",
  "/gateway",
  "/gateway/live",
  "/gateway-guide",
  "/settings",
] as const;

const STORAGE_KEY = "twinswitch.last-route";

/** 每次路由变化时调用：合法路径才落库（`/` 除外——它是默认值，不用记）。 */
export function rememberRoute(pathname: string): void {
  if (pathname === "/" || !ROUTE_PATHS.includes(pathname)) return;
  try {
    localStorage.setItem(STORAGE_KEY, pathname);
  } catch {
    // 存储不可用（隐私模式 / 配额满）：放弃记忆，不影响当前会话
  }
}

/** 启动时读取上次路由：返回 null 表示「没有有效记录，停在首页」。 */
export function loadInitialRoute(): string | null {
  try {
    const saved = localStorage.getItem(STORAGE_KEY);
    return saved !== null && ROUTE_PATHS.includes(saved) ? saved : null;
  } catch {
    return null;
  }
}
