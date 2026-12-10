/**
 * 会话标题索引：给命令面板做「跨产品搜会话」用。
 *
 * ## 只索引标题，不碰正文
 *
 * WorkBuddy 的正文是 `~/.workbuddy/projects/**.jsonl`（本机 1.7 GB / 63 个会话），
 * 全扫一次 release 实测约 3 秒 —— 放进命令面板的按键联动就是灾难。
 * 所以这里只拉**列表**（标题 + 账号 + 时间），正文搜索仍走会话页自己的搜索框。
 *
 * ## 缓存 5 分钟
 *
 * 面板可能被频繁打开（Ctrl+K 是肌肉记忆），每次都开三个库没有意义。
 * 5 分钟足够新会话出现在结果里，用户真要最新数据可以去会话页刷新。
 */
import * as api from "@/lib/api";

export interface SessionHit {
  product: "Trae" | "WorkBuddy";
  id: string;
  title: string;
  /** 归属账号显示名（Trae 用 owner_label，WB 用账号 label）。 */
  owner: string;
  /** 归属账号 uid（WorkBuddy 才有；跳转时用来落到正确账号）。 */
  ownerUid?: string;
  /** 毫秒时间戳；取不到就是 0（排序时沉底）。 */
  updatedAt: number;
  /** 跳转路径（带 `?q=`，目标页会把它填进搜索框）。 */
  to: string;
}

let cache: { at: number; items: SessionHit[] } | null = null;
const TTL_MS = 5 * 60_000;

function parseMs(raw: unknown): number {
  if (typeof raw === "number" && Number.isFinite(raw)) return raw;
  if (typeof raw === "string" && raw.trim()) {
    const t = Date.parse(raw.replace(" ", "T"));
    return Number.isFinite(t) ? t : 0;
  }
  return 0;
}

async function loadTrae(): Promise<SessionHit[]> {
  const { clients } = await api.traeListClients(false);
  // 只取一个能跑的客户端：多客户端时标题会重复，全拉没有意义且更慢。
  const key = clients.find((c) => c.runnable)?.key ?? clients[0]?.key;
  if (!key) return [];
  const { sessions } = await api.traeListSessions(key);
  return (sessions ?? []).map((s) => ({
    product: "Trae" as const,
    id: s.id,
    title: s.title || "(无标题)",
    owner: s.owner_label || "",
    updatedAt: parseMs(s.updated),
    to: `/trae-records?q=${encodeURIComponent(s.title || "")}`,
  }));
}

async function loadWorkbuddy(): Promise<SessionHit[]> {
  const by = await api.workbuddySessionListByAccount();
  const out: SessionHit[] = [];
  for (const acc of by.accounts ?? []) {
    for (const s of acc.sessions ?? []) {
      out.push({
        product: "WorkBuddy",
        id: s.id,
        title: s.title || "(无标题)",
        owner: acc.label ?? acc.uid.slice(-6),
        ownerUid: acc.uid,
        updatedAt: parseMs(s.updatedAt),
        to: `/workbuddy-records?q=${encodeURIComponent(s.title || "")}`,
      });
    }
  }
  return out;
}

/** 拉取（或复用缓存）标题索引。单个产品失败不影响另一个。 */
export async function loadSessionIndex(force = false): Promise<SessionHit[]> {
  if (!force && cache && Date.now() - cache.at < TTL_MS) return cache.items;

  const [trae, wb] = await Promise.allSettled([loadTrae(), loadWorkbuddy()]);
  const items: SessionHit[] = [
    ...(trae.status === "fulfilled" ? trae.value : []),
    ...(wb.status === "fulfilled" ? wb.value : []),
  ].sort((a, b) => b.updatedAt - a.updatedAt);

  cache = { at: Date.now(), items };
  return items;
}

/** 按标题/账号过滤（大小写不敏感）。 */
export function filterSessions(items: SessionHit[], query: string, limit = 8): SessionHit[] {
  const q = query.trim().toLowerCase();
  if (!q) return [];
  const hits = items.filter(
    (it) => it.title.toLowerCase().includes(q) || it.owner.toLowerCase().includes(q),
  );
  return hits.slice(0, limit);
}
