import { useCallback, useEffect, useMemo, useState } from "react";
import { BarChart3, Loader2, RefreshCw, TriangleAlert } from "lucide-react";

import { Button } from "@/components/ui/button";
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from "@/components/ui/card";
import * as api from "@/lib/api";

/**
 * 「官方用量 × 本地快照」卡（账号管理页，WorkBuddy + Trae 双平台）。
 *
 * ## 两个口径为什么必须并排
 *
 * - **官方用量**：逐条请求的积分消耗（账单级）—— 「到底花了多少」的唯一事实；
 * - **本地快照**：每小时记一次余额再相减 —— 「余额变了多少」，混着充值 / 奖励 / 周期重置。
 *
 * 两者不等是**正常**的。这里不做「误差/百分比」：口径不同，算误差只会误导。
 *
 * ## 平台差异
 *
 * | | WorkBuddy | Trae |
 * |---|---|---|
 * | 端点 | `/billing/meter/get-user-request-usage` | `/trae/api/v1/pay/query_user_usage_group_by_session` |
 * | 行里有什么 | 积分 | 积分 + token 数 |
 * | 账号要求 | 有 token 即可 | 必须有 `oauth.json`（纯切换载体没有） |
 *
 * Qoder 暂无等价接口，所以平台只有两个 —— 界面上要写清，否则会被当成“坏了”。
 */

type Day = {
  date: string;
  requests: number;
  credit: number;
  inputTokens?: number;
  outputTokens?: number;
  models: { model: string; requests: number; credit: number }[];
};

type UsageData = {
  days: number;
  from: string;
  to: string;
  rows: number;
  skippedRows: number;
  truncated: boolean;
  totals: { requests: number; credit: number; inputTokens?: number; outputTokens?: number };
  byDay: Day[];
};

type UsageResp = {
  ok: boolean;
  error?: string;
  cached?: boolean;
  fetchedAt?: number;
  data?: UsageData;
};

type Platform = "workbuddy" | "trae";
type Opt = { id: string; label: string };

const PLATFORM_LABEL: Record<Platform, string> = { workbuddy: "WorkBuddy", trae: "Trae" };

export function OfficialUsageCard() {
  const [platform, setPlatform] = useState<Platform>("workbuddy");
  const [options, setOptions] = useState<Record<Platform, Opt[]>>({ workbuddy: [], trae: [] });
  const [accountId, setAccountId] = useState<Record<Platform, string>>({ workbuddy: "", trae: "" });
  const [span, setSpan] = useState<7 | 31>(7);
  const [usage, setUsage] = useState<UsageResp | null>(null);
  const [snapshot, setSnapshot] = useState<{ used: number; income: number } | null>(null);
  const [loading, setLoading] = useState(false);

  // 两个平台的账号各取一次（都走缓存/本地，不联网）
  useEffect(() => {
    void (async () => {
      const next: Record<Platform, Opt[]> = { workbuddy: [], trae: [] };
      try {
        const r = await api.workbuddyCreditsCached();
        next.workbuddy = (r?.accounts ?? [])
          .map((it) => it.account)
          .filter(Boolean)
          .map((a) => ({ id: a.id, label: a.name || a.uid || a.id }));
      } catch {
        /* 读不到就空着 */
      }
      try {
        const o = await api.traeAccountOverview("trae-cn");
        next.trae = (o?.vault ?? []).map((v) => ({ id: v.id, label: v.displayName || v.id }));
      } catch {
        /* 同上 */
      }
      setOptions(next);
      setAccountId({
        workbuddy: next.workbuddy[0]?.id ?? "",
        trae: next.trae[0]?.id ?? "",
      });
    })();
  }, []);

  const load = useCallback(
    async (p: Platform, id: string, days: 7 | 31, force: boolean) => {
      if (!id) return;
      setLoading(true);
      try {
        const [u, h] = await Promise.all([
          p === "workbuddy"
            ? api.workbuddyOfficialUsage(id, days, force)
            : api.traeOfficialUsage("trae-cn", id, days, force),
          api.qoderCreditHistory(days, null, null, p).catch(() => null),
        ]);
        setUsage(u as UsageResp);
        setSnapshot(h?.ok ? { used: h.totalUsed ?? 0, income: h.totalIncome ?? 0 } : null);
      } catch (e) {
        setUsage({ ok: false, error: api.asError(e).split("\n")[0] });
        setSnapshot(null);
      } finally {
        setLoading(false);
      }
    },
    [],
  );

  useEffect(() => {
    void load(platform, accountId[platform], span, false);
  }, [platform, accountId, span, load]);

  const d = usage?.data;
  const official = d?.totals.credit ?? null;
  const snapUsed = snapshot?.used ?? null;
  const covered = useMemo(
    () => (official === null || snapUsed === null ? null : official - snapUsed),
    [official, snapUsed],
  );
  const list = options[platform];

  return (
    <Card>
      <CardHeader className="pb-3">
        <div className="flex items-start justify-between gap-2">
          <div className="min-w-0">
            <CardTitle className="flex items-center gap-2 text-base">
              <BarChart3 className="size-4" />
              官方用量 × 本地快照
            </CardTitle>
            <CardDescription className="mt-1">
              官方账单是「花了多少」，本地快照是「余额变了多少」—— 不一致通常因为有充值或周期重置。
              Qoder 暂无官方逐条接口。
            </CardDescription>
          </div>
          <div className="flex shrink-0 items-center gap-1.5">
            {list.length > 1 ? (
              <select
                value={accountId[platform]}
                onChange={(e) => setAccountId((s) => ({ ...s, [platform]: e.target.value }))}
                className="h-8 max-w-36 rounded-md border border-border bg-background px-2 text-xs"
              >
                {list.map((a) => (
                  <option key={a.id} value={a.id}>
                    {a.label}
                  </option>
                ))}
              </select>
            ) : null}
            <Button
              variant="outline"
              size="sm"
              disabled={loading || !accountId[platform]}
              onClick={() => void load(platform, accountId[platform], span, true)}
              title="重新向官方拉取（跳过 10 分钟缓存）"
            >
              {loading ? (
                <Loader2 className="size-3.5 animate-spin" />
              ) : (
                <RefreshCw className="size-3.5" />
              )}
              刷新
            </Button>
          </div>
        </div>
      </CardHeader>
      <CardContent className="space-y-2 text-xs">
        <div className="flex flex-wrap items-center gap-1.5">
          {(["workbuddy", "trae"] as const).map((p) => (
            <Button
              key={p}
              size="sm"
              variant={platform === p ? "default" : "outline"}
              onClick={() => setPlatform(p)}
            >
              {PLATFORM_LABEL[p]}
            </Button>
          ))}
          <span className="mx-1 h-4 w-px bg-border" />
          {([7, 31] as const).map((n) => (
            <Button
              key={n}
              size="sm"
              variant={span === n ? "default" : "outline"}
              onClick={() => setSpan(n)}
            >
              近 {n} 天
            </Button>
          ))}
          {usage?.cached ? (
            <span className="text-[10px] text-muted-foreground">
              缓存 · {usage.fetchedAt ? new Date(usage.fetchedAt).toLocaleTimeString("zh-CN") : "—"}
            </span>
          ) : usage?.fetchedAt ? (
            <span className="text-[10px] text-muted-foreground">
              实时 · {new Date(usage.fetchedAt).toLocaleTimeString("zh-CN")}
            </span>
          ) : null}
        </div>

        {list.length === 0 ? (
          <p className="text-muted-foreground">
            {platform === "workbuddy"
              ? "还没有 WorkBuddy 账号 —— 先到「WorkBuddy 账号管理」添加。"
              : "还没有 Trae 账号 —— 先到「Trae 账号」添加。"}
          </p>
        ) : usage && !usage.ok ? (
          <p className="text-destructive">拉取官方用量失败：{usage.error}</p>
        ) : d ? (
          <>
            <div className="grid gap-2 sm:grid-cols-3">
              <div className="rounded-lg border px-3 py-2">
                <div className="text-[11px] text-muted-foreground">官方 · 请求数</div>
                <div className="text-lg font-medium tabular-nums">{d.totals.requests}</div>
                <div className="text-[10px] text-muted-foreground/80">逐条账单记录</div>
              </div>
              <div className="rounded-lg border px-3 py-2">
                <div className="text-[11px] text-muted-foreground">官方 · 消耗积分</div>
                <div className="text-lg font-medium tabular-nums">{d.totals.credit}</div>
                <div className="text-[10px] text-muted-foreground/80">
                  {d.totals.inputTokens != null
                    ? `token 入 ${d.totals.inputTokens} / 出 ${d.totals.outputTokens ?? 0}`
                    : "只含消耗，不含充值"}
                </div>
              </div>
              <div className="rounded-lg border px-3 py-2">
                <div className="text-[11px] text-muted-foreground">本地快照 · 支出</div>
                <div className="text-lg font-medium tabular-nums">
                  {snapUsed === null ? "—" : snapUsed}
                </div>
                <div className="text-[10px] text-muted-foreground/80">
                  {snapshot
                    ? `同期收入 ${snapshot.income}（充值/奖励/重置）`
                    : "暂无快照（需要两次及以上采样）"}
                </div>
              </div>
            </div>

            {covered !== null && Math.abs(covered) >= 1 ? (
              <div className="flex items-start gap-1.5 rounded-lg bg-muted/40 px-3 py-2 text-[11px] text-muted-foreground">
                <TriangleAlert className="mt-0.5 size-3.5 shrink-0 text-amber-600" />
                <span>
                  官方消耗比快照支出多{" "}
                  <span className="tabular-nums text-foreground">{covered.toFixed(1)}</span>。
                  常见原因是期间有充值 / 活动奖励 / 周期重置把余额补了回来 —— 不是账目不对，两个口径本来就不一样。
                </span>
              </div>
            ) : null}

            {d.byDay.length === 0 ? (
              <p className="text-muted-foreground">这段时间官方没有记录到请求。</p>
            ) : (
              <div className="overflow-x-auto">
                <table className="w-full text-xs">
                  <thead className="text-muted-foreground">
                    <tr className="border-b border-border/60">
                      <th className="py-1.5 pr-2 text-left font-medium">日期</th>
                      <th className="px-2 py-1.5 text-right font-medium">请求</th>
                      <th className="px-2 py-1.5 text-right font-medium">积分</th>
                      <th className="px-2 py-1.5 text-left font-medium">主要模型</th>
                    </tr>
                  </thead>
                  <tbody>
                    {d.byDay.slice(0, 6).map((row) => (
                      <tr key={row.date} className="border-b border-border/40 last:border-b-0">
                        <td className="py-1.5 pr-2 font-mono">{row.date.slice(5)}</td>
                        <td className="px-2 py-1.5 text-right tabular-nums">{row.requests}</td>
                        <td className="px-2 py-1.5 text-right tabular-nums">{row.credit}</td>
                        <td className="px-2 py-1.5 text-muted-foreground">
                          {(row.models ?? [])
                            .slice(0, 2)
                            .map((m) => `${m.model} ${m.credit}`)
                            .join(" · ") || "—"}
                        </td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            )}

            {d.truncated ? (
              <p className="text-[11px] text-amber-600">
                数据超过上限（{d.rows} 条），只统计了前一部分 —— 实际消耗可能更高。
              </p>
            ) : null}
            {d.skippedRows > 0 ? (
              <p className="text-[10px] text-muted-foreground/80">
                有 {d.skippedRows} 条记录缺积分或时间，未计入（不按 0 处理）。
              </p>
            ) : null}
          </>
        ) : (
          <p className="text-muted-foreground">拉取中…</p>
        )}
      </CardContent>
    </Card>
  );
}

/** 兼容旧名字：页面里原来导入的是 `WorkbuddyUsageCard`。 */
export const WorkbuddyUsageCard = OfficialUsageCard;
