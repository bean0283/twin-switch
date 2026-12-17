import { useRef, useState } from "react";
import { toast } from "sonner";
import { Download, HardDriveDownload, Upload, UserRound } from "lucide-react";

import { CreditTrendCard } from "@/components/credit-trend-card";
import { CreditsSummaryCard } from "@/components/credits-summary-card";
import { OfficialUsageCard } from "@/components/workbuddy-usage-card";
import { HubCard } from "@/components/hub-card";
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
 * 「账号管理」分组首页。
 *
 * 侧栏一级项从原来的「账号及会话管理」拆成了两个分组：账号归账号、会话归会话
 * （用户反馈：一个分组里 6 个入口、账号和会话混在一起，点错率高）。
 * 这里只放**账号**相关入口；会话在 `/sessions`（`SessionsHubPage`）。
 *
 * 底部「全量备份」：三产品账号 + 设置 + 模型清单一次导出/导入（issue #33）。
 */
export default function AccountsHubPage() {
  const [busy, setBusy] = useState<"export" | "import" | null>(null);
  const fileRef = useRef<HTMLInputElement>(null);

  /** 导出全量备份：三产品账号 + 设置 + 模型清单 → 一个 JSON 文件。 */
  async function onExportBackup() {
    if (busy) return;
    setBusy("export");
    try {
      const r = await api.backupExportAll();
      toast.success(`全量备份已导出（${r.counts.total} 个账号）`, {
        description: `Trae ${r.counts.trae} · WorkBuddy ${r.counts.workbuddy} · Qoder ${r.counts.qoder}${
          r.hasSettings ? " · 含设置" : ""
        }。${r.note}`,
      });
      void api.traeRevealPath(r.path).catch(() => {});
    } catch (e) {
      toast.error("导出全量备份失败", { description: api.asError(e) });
    } finally {
      setBusy(null);
    }
  }

  /** 导入全量备份：账号合并、设置覆盖（先备份本机旧设置）、模型清单不覆盖。 */
  async function onImportBackup(file: File) {
    if (busy) return;
    setBusy("import");
    try {
      const text = await file.text();
      const r = await api.backupImportAll(text);
      const wb = r.workbuddy ?? {};
      toast.success("全量备份已导入", {
        description:
          `Trae 新增 ${r.trae.created} / 更新 ${r.trae.updated}` +
          ` · WorkBuddy 新增 ${wb.created ?? 0} / 更新 ${wb.updated ?? 0}` +
          ` · Qoder 新增 ${r.qoder.created}（跳过 ${r.qoder.skipped}）` +
          ` · 设置${r.settingsRestored ? "已恢复" : "未包含"}` +
          ` · 模型清单未覆盖`,
      });
    } catch (e) {
      toast.error("导入全量备份失败", { description: api.asError(e) });
    } finally {
      setBusy(null);
    }
  }

  return (
    <div className="mx-auto flex min-h-full w-full max-w-6xl flex-col gap-5 px-4 py-6">
      <div>
        <h1 className="text-xl font-semibold tracking-tight">账号管理</h1>
        <p className="mt-1 text-sm text-muted-foreground">
          Trae / WorkBuddy / Qoder 三个产品的账号：切换、添加账号、一键续期、看积分与到期时间。
          会话不在这一组，在「会话管理」里。
        </p>
      </div>

      <section className="space-y-2">
        <div className="grid gap-2 sm:grid-cols-2 lg:grid-cols-3">
          <HubCard
            to="/trae-switch"
            icon={<UserRound className="size-4" />}
            title="Trae 账号管理"
            desc="切换账号、一键续期、看积分与到期时间"
          />
          <HubCard
            to="/workbuddy-switch"
            icon={<UserRound className="size-4" />}
            title="WorkBuddy 账号管理"
            desc="扫码添加、切换与一键续期"
          />
          <HubCard
            to="/qoder-accounts"
            icon={<UserRound className="size-4" />}
            title="Qoder 账号管理"
            desc="国内版 / 国际版分开管理，积分与签到状态"
          />
        </div>
      </section>

      {/* 全量备份（issue #33）：换电脑不用挨个产品导一遍 */}
      <Card>
        <CardHeader>
          <CardTitle className="flex items-center gap-2 text-base">
            <HardDriveDownload className="size-4" />
            全量备份
          </CardTitle>
          <CardDescription>
            把三个产品的账号、设置和模型清单打成一个 JSON 文件，换电脑时一次导入即可。
            导入时：账号<strong className="text-foreground">合并</strong>（已有会更新凭据）、
            设置<strong className="text-foreground">覆盖</strong>本机（先自动备份旧设置）、
            模型清单<strong className="text-foreground">不覆盖</strong>（避免冲掉本机识别结果）。
            <br />
            <span className="text-amber-700 dark:text-amber-300">
              ⚠️ 备份文件含明文登录凭据（换机恢复必须自包含），请妥善保管，别放到公开目录。
            </span>
          </CardDescription>
        </CardHeader>
        <CardContent className="flex flex-wrap items-center gap-2">
          <Button
            variant="outline"
            size="sm"
            onClick={() => void onExportBackup()}
            disabled={busy !== null}
          >
            <Download className="size-4" />
            {busy === "export" ? "导出中…" : "导出全量备份"}
          </Button>
          <Button
            variant="outline"
            size="sm"
            onClick={() => fileRef.current?.click()}
            disabled={busy !== null}
          >
            <Upload className="size-4" />
            {busy === "import" ? "导入中…" : "从备份导入"}
          </Button>
          <input
            ref={fileRef}
            type="file"
            accept=".json,application/json"
            className="hidden"
            onChange={(e) => {
              const f = e.target.files?.[0];
              e.target.value = "";
              if (f) void onImportBackup(f);
            }}
          />
        </CardContent>
      </Card>

      {/* 积分概要：三平台缓存积分 + 今日快照差值，全部离线读取。 */}
      <CreditsSummaryCard />

      {/* 官方用量与积分概要同屏：一个是账单口径，一个是余额变化口径，并排才看得懂 */}
      <OfficialUsageCard />

      {/* 每日积分收支趋势：数据来自本机快照差值（Trae / WorkBuddy / Qoder）。 */}
      <CreditTrendCard />
    </div>
  );
}
