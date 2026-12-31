import { useCallback, useEffect, useState } from "react";
import { Link, useLocation, useSearchParams } from "react-router-dom";
import { toast } from "sonner";
import {
  AlertTriangle,
  AppWindow,
  ArrowRight,
  DatabaseBackup,
  FolderOpen,
  HardDrive,
  Loader2,
  RefreshCw,
  RotateCcw,
  Save,
  ScrollText,
  ShieldAlert,
  Trash2,
  Wand2,
} from "lucide-react";

import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { AppearanceCard } from "@/components/appearance-card";
import { Label } from "@/components/ui/label";
import { DataPathsCard } from "@/components/data-paths-card";
import { QoderMachineCard } from "@/components/qoder-machine-card";
import { QinglongCard } from "@/components/qinglong-card";
import { PillTabs } from "@/components/pill-tabs";
import { Skeleton } from "@/components/ui/skeleton";
import * as api from "@/lib/api";
import {
  KEEP_COUNT_CAP,
  KEEP_DAYS_CAP,
  clampInt,
  gbInputToMb,
  mbToGbInput,
} from "@/lib/backup-policy";
import { selectableClients } from "@/lib/trae-client-list";
import type {
  AutomationSyncMode,
  WbCompareMode,
  BackupRetention,
  DiagLogSettings,
  DiagLogStatus,
  SettingsSnapshot,
  TraeInstalledClient,
} from "@/lib/trae-types";

/**
 * 设置页（T62 起；T66 加了「写库前整库备份」开关）。
 *
 * 两项：**写库前是否留整库备份**（默认关）与**整库备份保留策略**（时间 / 容量 / 份数三重触发）。
 *
 * 保留策略管的是「删会话 / 编辑回写 / 导入 / 导出」这几条链路留下的整库备份。
 * T66 之后这些备份默认是**页级增量**（只存变动的页，通常几 MB），所以策略压力已经小得多；
 * 但**老版本留下的整份备份**还躺在盘上，策略仍然是它们的清理依据。
 *
 * ⚠️ 三条界面硬规则：
 *  1. **「空」和「失败」绝不许长得一样** —— 读失败时撤掉表单，明确写「读取失败，
 *     不是设置被重置」；绝不能拿默认值填进输入框假装正常。
 *  2. **界面上的策略原文一律用后端返回的 `summary` / `beforeWriteSummary`**，不自己拼 ——
 *     那句话与实际判据同源，自己拼就会变成「同一屏两个说法」。
 *  3. **保存后用返回值刷界面**（后端回读一次再返回），不会出现「存进去的是 A、
 *     界面显示的还是 B」。
 */

/**
 * 设置页的三个分区。
 *
 * 分组依据是「改动会影响什么」：
 *   客户端（找不找得到程序 / 切号时同步什么）→ 备份（动库前留不留底）→ 诊断（出问题留证据）
 *
 * 标签都控制在 2~3 个字：药丸切换时宽度基本不变，鼠标不会跟着跑。
 */
const SETTING_TABS = [
  { id: "client", label: "客户端" },
  { id: "backup", label: "备份" },
  { id: "qinglong", label: "青龙面板" },
  { id: "diagnostics", label: "诊断" },
] as const;

type SettingTab = (typeof SETTING_TABS)[number]["id"];

export default function SettingsPage() {
  const [snap, setSnap] = useState<SettingsSnapshot | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);
  /** 表单草稿。`null` = 还没载入 / 载入失败（此时不渲染表单）。 */
  const [draft, setDraft] = useState<BackupRetention | null>(null);
  /** 写库前备份开关的草稿。`null` = 还没载入 / 载入失败。 */
  const [beforeWrite, setBeforeWrite] = useState<boolean | null>(null);
  /** 诊断日志设置的草稿。`null` = 还没载入 / 载入失败。 */
  const [logDraft, setLogDraft] = useState<DiagLogSettings | null>(null);
  /** 日志目录现状（占用 / 每天的文件数），打开本页与操作后刷新。 */
  const [logStatus, setLogStatus] = useState<DiagLogStatus | null>(null);
  /** 最近若干行日志（点「查看最近的日志」才拉）。 */
  const [logLines, setLogLines] = useState<string[] | null>(null);
  const [logBusy, setLogBusy] = useState(false);
  /**
   * 客户端主程序路径的草稿：`clientKey → 绝对路径`。
   * `null` = 还没载入 / 载入失败；空串 = 「这个客户端走自动探测」。
   */
  const [exeDraft, setExeDraft] = useState<Record<string, string> | null>(null);
  /** 本机各客户端的探测结果（数据目录 / 自动探测到的 exe）。 */
  const [clients, setClients] = useState<TraeInstalledClient[] | null>(null);
  const [clientsError, setClientsError] = useState<string | null>(null);
  /** 正在「取运行中的路径」的客户端 key。 */
  const [probing, setProbing] = useState<string | null>(null);
  /** WorkBuddy 主程序路径的草稿（空串 = 走自动探测）。 */
  /** 切号是否同步定时任务（null = 还没读到设置，界面显示骨架）。 */
  const [syncAuto, setSyncAuto] = useState<boolean | null>(null);
  /** 目标账号已有同名同周期任务时怎么办（null = 还没读到设置）。 */
  const [syncMode, setSyncMode] = useState<AutomationSyncMode | null>(null);
  /** WorkBuddy 会话比对方式（null = 还没读到设置）。 */
  const [compareMode, setCompareMode] = useState<WbCompareMode | null>(null);
  /** 正在"就地合并"当前账号的重复定时任务。 */
  const [mergingAuto, setMergingAuto] = useState(false);
  /** 切号是否自动把会话同步给所有账号（null = 还没读到设置）。 */
  const [autoLinkSessions, setAutoLinkSessions] = useState<boolean | null>(null);
  /** 切号是否自动把 Trae 会话同步给所有账号（null = 还没读到设置）。 */
  const [autoLinkTraeSessions, setAutoLinkTraeSessions] = useState<boolean | null>(null);
  const [wbDraft, setWbDraft] = useState<string>("");
  const [probingWb, setProbingWb] = useState(false);
  /** Qoder 两个区域的主程序路径草稿（`cn | global → 路径`，空 = 自动探测）。 */
  const [qoderDraft, setQoderDraft] = useState<Record<string, string>>({});
  const [probingQoder, setProbingQoder] = useState<"cn" | "global" | null>(null);
  const [redetecting, setRedetecting] = useState(false);

  /** 重新拉客户端探测结果（`refresh = 真重新看一遍系统`）。 */
  const loadClients = useCallback(async (refresh = false) => {
    try {
      const r = await api.traeListClients(refresh);
      setClients(r.clients);
      setClientsError(null);
    } catch (cause) {
      // ⚠️ 这里失败**不能**影响上面那份设置：两件事各自独立失败、各自如实报。
      setClients([]);
      setClientsError(api.asError(cause));
    }
  }, []);

  /** 刷新日志现状（占用 / 每天的文件数）。失败不清空旧值 —— 免得看起来像"日志没了"。 */
  const refreshLogStatus = useCallback(async () => {
    try {
      const st = await api.diagLogStatus();
      if (st.ok) setLogStatus(st);
      else setLogStatus({ ok: false, error: st.error ?? "读取日志状态失败" });
    } catch (e) {
      setLogStatus({ ok: false, error: api.asError(e) });
    }
  }, []);

  const load = useCallback(async () => {
    setLoading(true);
    setError(null);
    try {
      const s = await api.settingsGet();
      setSnap(s);
      setDraft(s.backupRetention);
      setBeforeWrite(s.backupBeforeWrite);
      setExeDraft({ ...(s.traeExe ?? {}) });
      setWbDraft(s.workbuddyExe ?? "");
      setQoderDraft({ ...(s.qoderExe ?? {}) });
      setSyncAuto(s.syncWorkbuddyAutomations ?? true);
      setSyncMode(s.workbuddyAutomationSyncMode ?? "skip");
      setCompareMode(s.workbuddySessionCompareMode ?? "full");
      setAutoLinkSessions(s.autoLinkWorkbuddySessions ?? false);
      setAutoLinkTraeSessions(s.autoLinkTraeSessions ?? false);
      setLogDraft(s.log ?? null);
      void loadClients(false);
      void refreshLogStatus();
    } catch (cause) {
      // ⚠️ 撤掉表单与默认值：失败时给用户看「30 天 / 3 份 / 4 GB」，
      //    他会以为设置被重置了 —— 实际只是文件坏了。
      setSnap(null);
      setDraft(null);
      setBeforeWrite(null);
      setExeDraft(null);
      setQoderDraft({});
      setSyncAuto(null);
      setSyncMode(null);
      setCompareMode(null);
      setAutoLinkSessions(null);
      setAutoLinkTraeSessions(null);
      setLogDraft(null);
      setLogStatus(null);
      setError(api.asError(cause));
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load, loadClients]);

  async function save() {
    // `!snap`：没有一份「上次读到的设置」就没法判断哪些项真改了（保存描述要用它对比）。
    if (!snap || !draft || beforeWrite === null || exeDraft === null) return;
    setSaving(true);
    try {
      // ⚠️ 传**补丁**而不是整份设置：这里三项都改了，但以后加字段时不会互相覆盖。
      const next = await api.settingsSet({
        backupRetention: draft,
        backupBeforeWrite: beforeWrite,
        // 空串视为「恢复自动探测」：后端会把它从映射里剔掉。
        traeExe: cleanExeDraft(exeDraft),
        workbuddyExe: wbDraft.trim(),
        qoderExe: qoderDraft,
        syncWorkbuddyAutomations: syncAuto ?? true,
        workbuddyAutomationSyncMode: syncMode ?? "skip",
        workbuddySessionCompareMode: compareMode ?? "full",
        autoLinkWorkbuddySessions: autoLinkSessions ?? false,
        autoLinkTraeSessions: autoLinkTraeSessions ?? false,
        // 日志整块覆盖（后端会 sanitized 夹区间，回读值再刷表单）。
        ...(logDraft ? { log: logDraft } : {}),
      });
      setSnap(next);
      // 用**后端回读的实际值**刷表单：手输了离谱的数会被后端夹到合理区间，
      // 界面必须显示夹过之后的值，否则用户以为自己的 99999 天生效了。
      setDraft(next.backupRetention);
      setBeforeWrite(next.backupBeforeWrite);
      setExeDraft({ ...(next.traeExe ?? {}) });
      setWbDraft(next.workbuddyExe ?? "");
      setQoderDraft({ ...(next.qoderExe ?? {}) });
      setSyncAuto(next.syncWorkbuddyAutomations ?? true);
      setSyncMode(next.workbuddyAutomationSyncMode ?? "skip");
      setCompareMode(next.workbuddySessionCompareMode ?? "full");
      setAutoLinkSessions(next.autoLinkWorkbuddySessions ?? false);
      setAutoLinkTraeSessions(next.autoLinkTraeSessions ?? false);
      setLogDraft(next.log ?? null);
      void refreshLogStatus();
      // 路径改了 ⇒ 让探测结果跟着刷新（否则下面那几行还挂着「未找到」）。
      void loadClients(true);
      toast.success("设置已保存", {
        // 描述里**只说这次真改了的东西**。以前不管改了什么，只要路径没变就回
        // 「写库前备份」那句摘要 —— 在「客户端」页勾了个切号开关，看到的却是
        // 「已关闭（默认）—— 写库不留历史版本」，两句完全对不上，用户会以为没存上。
        description: (() => {
          const changed: string[] = [];
          const exeChanged =
            !sameExeMap(cleanExeDraft(exeDraft), next.traeExe ?? {}) ||
            (snap.workbuddyExe ?? "") !== (next.workbuddyExe ?? "") ||
            JSON.stringify(snap.qoderExe ?? {}) !== JSON.stringify(next.qoderExe ?? {});
          if (exeChanged) changed.push("客户端主程序路径");
          if ((snap.syncWorkbuddyAutomations ?? true) !== next.syncWorkbuddyAutomations) {
            changed.push(`切号同步定时任务：${next.syncWorkbuddyAutomations ? "开" : "关"}`);
          }
          if ((snap.workbuddyAutomationSyncMode ?? "skip") !== next.workbuddyAutomationSyncMode) {
            changed.push(
              `同款任务处理：${next.workbuddyAutomationSyncMode === "overwrite" ? "覆盖" : "跳过"}`,
            );
          }
          if ((snap.workbuddySessionCompareMode ?? "full") !== next.workbuddySessionCompareMode) {
            changed.push(
              `会话比对方式：${next.workbuddySessionCompareMode === "fast" ? "快速" : "逐行全量"}`,
            );
          }
          if ((snap.autoLinkWorkbuddySessions ?? false) !== next.autoLinkWorkbuddySessions) {
            changed.push(`切号同步会话：${next.autoLinkWorkbuddySessions ? "开" : "关"}`);
          }
          if ((snap.autoLinkTraeSessions ?? false) !== next.autoLinkTraeSessions) {
            changed.push(`切号同步 Trae 会话：${next.autoLinkTraeSessions ? "开" : "关"}`);
          }
          if (JSON.stringify(snap.backupRetention) !== JSON.stringify(next.backupRetention)) {
            changed.push("备份保留策略");
          }
          if (snap.backupBeforeWrite !== next.backupBeforeWrite) changed.push("写库前备份");
          const policyChanged =
            (!!logDraft && JSON.stringify(logDraft) !== JSON.stringify(snap.log)) ||
            JSON.stringify(snap.log) !== JSON.stringify(next.log);
          if (policyChanged) changed.push("诊断日志");
          return changed.length > 0 ? changed.join("；") : next.beforeWriteSummary;
        })(),
      });
    } catch (cause) {
      toast.error("保存失败", { description: api.asError(cause).split("\n")[0] });
    } finally {
      setSaving(false);
    }
  }

  const dirty =
    !!draft &&
    !!snap &&
    beforeWrite !== null &&
    exeDraft !== null &&
    ((wbDraft.trim() !== (snap.workbuddyExe ?? "").trim()) ||
      JSON.stringify(qoderDraft) !== JSON.stringify(snap.qoderExe ?? {}) ||
      !sameExeMap(cleanExeDraft(exeDraft), snap.traeExe ?? {}) ||
      draft.enabled !== snap.backupRetention.enabled ||
      draft.keepDays !== snap.backupRetention.keepDays ||
      draft.keepCount !== snap.backupRetention.keepCount ||
      draft.maxTotalMb !== snap.backupRetention.maxTotalMb ||
      beforeWrite !== snap.backupBeforeWrite ||
      (syncAuto ?? true) !== (snap.syncWorkbuddyAutomations ?? true) ||
      (syncMode ?? "skip") !== (snap.workbuddyAutomationSyncMode ?? "skip") ||
      (compareMode ?? "full") !== (snap.workbuddySessionCompareMode ?? "full") ||
      (autoLinkSessions ?? false) !== (snap.autoLinkWorkbuddySessions ?? false) ||
      (autoLinkTraeSessions ?? false) !== (snap.autoLinkTraeSessions ?? false) ||
      (!!logDraft && JSON.stringify(logDraft) !== JSON.stringify(snap.log)));

  /** 放弃**所有**草稿改动。
   *
   * ⚠️ 必须逐项重置到 `snap`（后端回读值）：漏掉一项就等于「点了放弃、改动还留着」，
   * 用户下次点保存时会把这份「本该丢掉」的值一起写进去。 */
  function discard() {
    if (!snap) return;
    setDraft(snap.backupRetention);
    setBeforeWrite(snap.backupBeforeWrite);
    setExeDraft({ ...(snap.traeExe ?? {}) });
    setWbDraft(snap.workbuddyExe ?? "");
    setQoderDraft({ ...(snap.qoderExe ?? {}) });
    setSyncAuto(snap.syncWorkbuddyAutomations ?? true);
    setSyncMode(snap.workbuddyAutomationSyncMode ?? "skip");
    setCompareMode(snap.workbuddySessionCompareMode ?? "full");
    setAutoLinkSessions(snap.autoLinkWorkbuddySessions ?? false);
    setAutoLinkTraeSessions(snap.autoLinkTraeSessions ?? false);
    setLogDraft(snap.log ?? null);
  }

  /** 取某个客户端「正在运行的」主程序路径并填进草稿。 */
  async function pickRunning(key: string) {
    setProbing(key);
    try {
      const r = await api.traeExeFromRunning(key);
      setExeDraft((prev) => ({ ...(prev ?? {}), [key]: r.path }));
      toast.success("已填入运行中的客户端路径", { description: r.path });
    } catch (cause) {
      toast.error("没取到路径", { description: api.asError(cause).split("\n")[0] });
    } finally {
      setProbing(null);
    }
  }

  /** 取「正在运行的 WorkBuddy」的主程序路径。 */
  async function pickRunningWb() {
    setProbingWb(true);
    try {
      const r = await api.workbuddyExeFromRunning();
      setWbDraft(r.path);
      toast.success("已填入运行中的 WorkBuddy 路径", { description: r.path });
    } catch (cause) {
      toast.error("没取到路径", { description: api.asError(cause).split("\n")[0] });
    } finally {
      setProbingWb(false);
    }
  }

  /** 取「正在运行的 Qoder」主程序路径（按区域）。 */
  async function pickRunningQoder(region: "cn" | "global") {
    setProbingQoder(region);
    try {
      const r = await api.qoderExeFromRunning(region);
      setQoderDraft((prev) => ({ ...prev, [region]: r.path }));
      toast.success("已填入运行中的 Qoder 路径", { description: r.path });
    } catch (cause) {
      toast.error("没取到路径", { description: api.asError(cause).split("\n")[0] });
    } finally {
      setProbingQoder(null);
    }
  }

  /**
   * 把**当前账号**里「同名同周期」的重复定时任务合并成一条。
   *
   * 为什么需要这个按钮：切号同步只在"切号"时发生，而重复行可能就长在正在登录的
   * 这个账号里（本机 `test` 就是：一条客户端自己建、一条上次同步插的）。这个账号
   * 永远不会成为切号的目标，所以只靠同步永远治不好 —— 得让用户能就地整理。
   */
  async function mergeDuplicateAutomations() {
    if (mergingAuto) return;
    setMergingAuto(true);
    try {
      const r = await api.workbuddyAutomationsMergeDuplicates();
      if (r.merged === 0) {
        toast.success("没有重复的定时任务", {
          description:
            r.groups === 0
              ? "当前账号里没有同名同周期的重复任务。"
              : `发现 ${r.groups} 组同名同周期，但都是同一条，无需合并。`,
        });
      } else {
        toast.success(`已合并 ${r.merged} 条重复定时任务`, {
          description: `涉及 ${r.names.join("、")}：保留创建最早那一条（连同它的运行记录），内容取最后一次编辑的版本，多余的行已软删除（可恢复）。`,
        });
      }
    } catch (e) {
      toast.error("合并失败", { description: String(e) });
    } finally {
      setMergingAuto(false);
    }
  }

  async function redetect() {
    setRedetecting(true);
    try {
      await loadClients(true);
      toast.success("已重新检测本机客户端");
    } finally {
      setRedetecting(false);
    }
  }

  /**
   * 这个卡片里列哪些 Trae 客户端 —— **必须过 `selectableClients`**（唯一出口）。
   *
   * ⚠️ 2026-10 官方把 SOLO 并进了 Trae：`solo-cn` 只剩数据目录、没有自己的程序。
   * 若按「数据目录在」就列出来，用户会看到一个永远「未找到」的 TRAE SOLO CN
   * （2026-10-18 用户截图指出正是这个）。判据只认 `@/lib/trae-client-list`，
   * 不在这里另写一份。
   */
  const visibleTraeClients = selectableClients(clients ?? []).filter(
    (c) => c.installed || !!c.exe || !!exeDraft?.[c.key],
  );
  /** WorkBuddy 是否被手动指定。 */
  const wbManual = wbDraft.trim().length > 0;

  /**
   * 二级分区：客户端 / 备份 / 诊断。
   *
   * 这一页原来也是把 4 张卡竖着堆下来，而且「程序路径」「写库备份」「诊断日志」
   * 是三件互不相干的事，挤在同一条滚动带里只能靠翻找。分区之后每屏 1~3 张卡。
   *
   * 状态放 URL 的 `?t=`：刷新、从清理页退回来都不会跳回第一段。
   */
  const [search, setSearch] = useSearchParams();
  // 从别的页面（如 Trae 会话记录页的「改目录」）带 `#data-paths` 跳过来时滚到那张卡，
  // 否则用户还得自己往下翻才能找到「数据目录」。
  const { hash } = useLocation();
  useEffect(() => {
    if (!hash) return;
    const el = document.getElementById(hash.slice(1));
    if (el) el.scrollIntoView({ block: "start", behavior: "smooth" });
  }, [hash]);
  const rawTab = search.get("t");
  const tab: SettingTab = SETTING_TABS.some((t) => t.id === rawTab)
    ? (rawTab as SettingTab)
    : "client";
  const setTab = (id: SettingTab) => {
    const next = new URLSearchParams(search);
    next.set("t", id);
    setSearch(next, { replace: true });
  };

  return (
    <div className="mx-auto flex min-h-full w-full max-w-4xl flex-col gap-4 px-4 py-6">
      <div>
        <h1 className="text-xl font-semibold tracking-tight">设置</h1>
        {/* `min-h` + `line-clamp-2`：把描述锁在两行高，下面的药丸不会因为文案换行而上下跳 */}
        <p className="mt-1 line-clamp-2 min-h-[2.5rem] text-sm text-muted-foreground">
          工具自己的偏好（落在 <code className="rounded bg-muted px-1 py-0.5 text-xs">~/.twin-switch/settings.json</code>）。
          这里改的都是「本工具怎么干活」，不会动 Trae / WorkBuddy 客户端里的任何数据。
        </p>
      </div>

      <PillTabs items={SETTING_TABS} value={tab} onChange={setTab} ariaLabel="设置分区" />

      {loading ? (
        <Card>
          <CardHeader>
            <Skeleton className="h-5 w-40" />
            <Skeleton className="mt-2 h-4 w-72" />
          </CardHeader>
          <CardContent className="grid gap-3">
            <Skeleton className="h-9 w-full" />
            <Skeleton className="h-9 w-full" />
          </CardContent>
        </Card>
      ) : error ? (
        <Alert variant="destructive" data-settings-error="1">
          <ShieldAlert className="size-4" />
          <AlertTitle>读取设置失败（不是设置被重置）</AlertTitle>
          <AlertDescription className="break-all whitespace-pre-wrap">
            {error}
            <br />
            为避免误导，这一页<strong>没有</strong>用默认值顶上来。可以点下面重试；如果一直失败，
            说明 <code className="rounded bg-muted px-1 py-0.5 text-xs">settings.json</code>{" "}
            内容坏了（删掉它即可回到默认值，不影响任何 Trae / WorkBuddy 数据）。
          </AlertDescription>
        </Alert>
      ) : draft && snap && beforeWrite !== null ? (
        <>
          {tab === "client" && <>
          {/* ── 外观（主题） ─────────────────────────────────────────── */}
          <AppearanceCard />
          {/* ── 客户端主程序路径（T69） ─────────────────────────────────── */}
          <Card data-settings-exe="1">
            <CardHeader>
              <CardTitle className="flex items-center gap-2 text-base">
                <AppWindow className="size-4" />
                客户端主程序路径
              </CardTitle>
              <CardDescription>
                Trae 与 WorkBuddy 都允许装在任何目录。装在自定义位置（例如{" "}
                <code className="rounded bg-muted px-1 py-0.5 text-xs">D://Trae CN</code>
                ）时自动探测可能找不到主程序，切换 / 导出就会报「未找到主程序」——
                在这里指定一次即可。<strong className="text-foreground">留空 = 自动探测。</strong>
                <br />
                已并入 Trae 的 SOLO 不再列出（官方已无该客户端，它只剩历史数据）。
              </CardDescription>
            </CardHeader>
            <CardContent className="grid min-w-0 gap-4">
              {clientsError ? (
                <p className="text-xs break-all text-destructive">
                  读取本机客户端失败（<strong>不影响下面的设置</strong>）：{clientsError}
                </p>
              ) : null}

              {visibleTraeClients.length === 0 ? (
                <p className="text-xs text-muted-foreground">
                  {clients === null ? "正在检测本机客户端…" : "没有检测到已安装的 Trae 客户端。"}
                </p>
              ) : (
                visibleTraeClients.map((c) => {
                    const draftPath = exeDraft?.[c.key] ?? "";
                    const manual = draftPath.trim().length > 0;
                    return (
                      <div
                        key={c.key}
                        className="grid min-w-0 gap-2 rounded-lg border bg-muted/30 px-3 py-3"
                        data-exe-client={c.key}
                      >
                        <div className="flex flex-wrap items-center gap-2">
                          <span className="text-sm font-medium">{c.label}</span>
                          <span
                            className={
                              manual
                                ? "rounded-full bg-[color-mix(in_oklab,var(--primary)_16%,transparent)] px-2 py-0.5 text-[11px] text-foreground"
                                : c.exe
                                  ? "rounded-full bg-muted px-2 py-0.5 text-[11px] text-muted-foreground"
                                  : "rounded-full bg-destructive/10 px-2 py-0.5 text-[11px] text-destructive"
                            }
                            data-exe-state={manual ? "manual" : c.exe ? "auto" : "missing"}
                          >
                            {manual ? "手动指定" : c.exe ? "自动探测" : "未找到"}
                          </span>
                          <span className="ml-auto flex items-center gap-1.5">
                            <Button
                              type="button"
                              size="sm"
                              variant="outline"
                              onClick={() => void pickRunning(c.key)}
                              disabled={probing === c.key}
                              title="取正在运行的客户端的主程序路径（它没在跑就取不到，会如实报错）"
                            >
                              {probing === c.key ? (
                                <Loader2 className="size-3.5 animate-spin" />
                              ) : (
                                <Wand2 className="size-3.5" />
                              )}
                              用运行中的
                            </Button>
                            {manual ? (
                              <Button
                                type="button"
                                size="sm"
                                variant="ghost"
                                onClick={() =>
                                  setExeDraft((prev) => {
                                    const next = { ...(prev ?? {}) };
                                    delete next[c.key];
                                    return next;
                                  })
                                }
                                title="清掉手动指定，回到自动探测"
                              >
                                恢复自动
                              </Button>
                            ) : null}
                          </span>
                        </div>

                        <Input
                          value={draftPath}
                          onChange={(e) =>
                            setExeDraft((prev) => ({ ...(prev ?? {}), [c.key]: e.target.value }))
                          }
                          placeholder={c.exe ?? "粘贴客户端主程序的完整路径（.exe）"}
                          spellCheck={false}
                          autoComplete="off"
                          data-exe-input={c.key}
                        />

                        <p className="text-xs break-all text-muted-foreground">
                          {manual ? (
                            <>
                              保存后以这个路径为准。文件不存在时会被忽略并退回自动探测 ——
                              这样拔了移动硬盘也不会让切换去 spawn 一个不存在的程序。
                            </>
                          ) : c.exe ? (
                            <>自动探测到：{c.exe}</>
                          ) : (
                            <>
                              自动探测没找到它。可以点上面的「用运行中的」，或右键桌面快捷方式 →
                              「打开文件所在位置」把 .exe 路径贴进来。
                            </>
                          )}
                        </p>
                      </div>
                    );
                  })
              )}

              {/* ── 切号时同步定时任务 ─────────────────────────────────────
                  WorkBuddy 的定时任务存在 workbuddy.db 的 automations 表里，**按账号归属**
                  （owner_user_id）。切到另一个账号后原任务在客户端里会「消失」。
                  默认开启同步：切过去还能看到原来的任务（按名称+周期+提示词去重，不会越积越多）。 */}
              <label className="flex cursor-pointer items-start gap-2.5 rounded-lg border bg-muted/30 px-3 py-3">
                <input
                  type="checkbox"
                  className="mt-0.5"
                  checked={syncAuto ?? true}
                  disabled={syncAuto === null}
                  onChange={(e) => setSyncAuto(e.target.checked)}
                />
                <span className="min-w-0">
                  <span className="text-sm font-medium">切换账号时同步 WorkBuddy 定时任务</span>
                  <span className="mt-0.5 block text-xs text-muted-foreground">
                    定时任务按账号归属，切号后在客户端里会「消失」。开启后本工具会把它们复制一份给新账号
                    （同名同周期的算「同一个任务」，按下面的方式处理）。关掉则
                    <strong className="text-foreground">只切登录态</strong>，不碰定时任务。
                  </span>
                  {/* 「勾上了」≠「保存了」—— 这两个状态以前在界面上完全看不出来，
                      用户以为开过、其实草稿随页面一起没了。这里把**磁盘上的值**写出来。 */}
                  <span className="mt-1 block text-xs text-muted-foreground" data-saved-sync-auto>
                    已保存：
                    <strong className="text-foreground">
                      {(snap.syncWorkbuddyAutomations ?? true) ? "开" : "关"}
                    </strong>
                    {(syncAuto ?? true) !== (snap.syncWorkbuddyAutomations ?? true) ? (
                      <strong className="text-amber-700 dark:text-amber-400">
                        {" "}
                        —— 勾选尚未保存，点下面的「保存」后才生效
                      </strong>
                    ) : null}
                  </span>
                </span>
                </label>

              {/* ── 同款任务怎么处理（2026-11-11 新增）────────────────────
                  两种方式的判定口径**完全一致**：`name` + 等价 rrule（不比 prompt），
                  且目标账号里那条没被删除 —— 才算「同一个任务」。
                    · 跳过（默认）= 保持历史行为，目标账号原有那条一行都不改；
                    · 覆盖        = 用当前账号的内容刷新它（prompt / 周期 / 模型 / skills /
                                    推送开关…），保留目标行的 id 与创建时间，
                                    运行记录是「补进去」而不是「替换掉」。
                  ⚠️ 必须放在上面那个 <label> **外面**：塞进 label 里，点一下这两个按钮
                  会把上面的勾选框一起切换（label 的默认行为），看起来像界面在乱跳。 */}
              <div className="ml-7 flex flex-wrap items-center gap-2" data-sync-mode>
                <span className="text-xs text-muted-foreground">目标账号已有同名同周期任务时：</span>
                {(
                  [
                    { v: "skip", label: "跳过", hint: "不动目标账号原来那条（默认，保持历史行为）" },
                    { v: "overwrite", label: "覆盖", hint: "用当前账号的内容刷新它，保留它的创建时间" },
                  ] as const
                ).map((o) => (
                  <Button
                    key={o.v}
                    type="button"
                    size="sm"
                    variant={(syncMode ?? "skip") === o.v ? "default" : "outline"}
                    className="h-7 px-2.5 text-xs"
                    disabled={syncMode === null || !(syncAuto ?? true)}
                    onClick={() => setSyncMode(o.v)}
                    title={o.hint}
                    data-sync-mode-option={o.v}
                    aria-pressed={(syncMode ?? "skip") === o.v}
                  >
                    {o.label}
                  </Button>
                ))}
                <span className="text-xs text-muted-foreground" data-saved-sync-mode>
                  已保存：
                  <strong className="text-foreground">
                    {(snap.workbuddyAutomationSyncMode ?? "skip") === "overwrite" ? "覆盖" : "跳过"}
                  </strong>
                  {(syncMode ?? "skip") !== (snap.workbuddyAutomationSyncMode ?? "skip") ? (
                    <strong className="text-amber-700 dark:text-amber-400">
                      {" "}
                      —— 尚未保存
                    </strong>
                  ) : null}
                  {!(syncAuto ?? true) ? "（同步开关关着，这项不生效）" : null}
                </span>
                {/* 就地整理：重复行可能就长在当前账号里，等不到切号同步来治。 */}
                <Button
                  type="button"
                  size="sm"
                  variant="outline"
                  className="ml-auto h-7 px-2.5 text-xs"
                  disabled={mergingAuto}
                  onClick={() => void mergeDuplicateAutomations()}
                  title="把当前账号里同名同周期的重复任务合并成一条（保留最早那条的身份与运行记录，其余软删除）"
                  data-action="merge-automations"
                >
                  {mergingAuto ? (
                    <Loader2 className="size-3.5 animate-spin" />
                  ) : (
                    <Wand2 className="size-3.5" />
                  )}
                  合并当前账号的重复任务
                </Button>
              </div>

              {/* ── 切号时自动同步会话 ───────────────────────────────────
                  会话是在各账号的库里各存一份的（按 user_id 归属），切号后默认只看到
                  那个账号自己的会话。打开后每次切号（WorkBuddy 已关闭、尚未重启那刻）
                  自动补齐缺失的会话副本；一键入口在「WorkBuddy 会话记录 → 复制与关联」。
                  ⚠️ 默认关：这是**往别的账号库里写数据**，必须由本人亲手打开。 */}
              <label className="flex cursor-pointer items-start gap-2.5 rounded-lg border bg-muted/30 px-3 py-3">
                <input
                  type="checkbox"
                  className="mt-0.5"
                  checked={autoLinkSessions ?? false}
                  disabled={autoLinkSessions === null}
                  onChange={(e) => setAutoLinkSessions(e.target.checked)}
                />
                <span className="min-w-0">
                  <span className="text-sm font-medium">
                    切换账号时自动同步 WorkBuddy 会话到所有账号
                  </span>
                  <span className="mt-0.5 block text-xs text-muted-foreground">
                    会话按账号归属，切号后在客户端里只看到新账号自己的那部分。开启后本工具会在切号
                    （客户端已关闭、尚未重启）时自动同步
                    <span className="font-medium text-foreground">之后新产生的会话</span>
                    —— 历史存量要复制好几个 GB，所以不放进切号里，请在「WorkBuddy 会话记录 →
                    复制与关联」点一次「一键互相关联」（会先给你数字再确认）。
                    <span className="font-medium text-foreground">默认关闭</span>
                    ：它会往其它账号的会话库里写数据。
                  </span>
                  <span className="mt-1 block text-xs text-muted-foreground">
                    已保存：
                    <strong className="text-foreground">
                      {(snap.autoLinkWorkbuddySessions ?? false) ? "开" : "关"}
                    </strong>
                    {(autoLinkSessions ?? false) !== (snap.autoLinkWorkbuddySessions ?? false) ? (
                      <strong className="text-amber-700 dark:text-amber-400">
                        {" "}
                        —— 勾选尚未保存，点下面的「保存」后才生效
                      </strong>
                    ) : null}
                  </span>
                </span>
              </label>

              {/* ── 切号时自动同步 Trae 会话 ─────────────────────────────── */}
              <label className="flex cursor-pointer items-start gap-2.5 rounded-lg border bg-muted/30 px-3 py-3">
                <input
                  type="checkbox"
                  className="mt-0.5"
                  checked={autoLinkTraeSessions ?? false}
                  disabled={autoLinkTraeSessions === null}
                  onChange={(e) => setAutoLinkTraeSessions(e.target.checked)}
                />
                <span className="min-w-0">
                  <span className="text-sm font-medium">
                    切换账号时自动同步 Trae 会话到所有账号
                  </span>
                  <span className="mt-0.5 block text-xs text-muted-foreground">
                    开启后每次切号（Trae 已关闭、尚未重启）时会自动把新产生的会话增量同步给
                    其它账号并登记关联；历史存量请在「Trae 会话记录 → 复制与关联」点一次
                    「一键互相关联」。
                    <span className="font-medium text-foreground">默认关闭</span>
                    ：它会往其它账号的会话库里写数据。
                  </span>
                  <span className="mt-1 block text-xs text-muted-foreground">
                    已保存：
                    <strong className="text-foreground">
                      {(snap.autoLinkTraeSessions ?? false) ? "开" : "关"}
                    </strong>
                    {(autoLinkTraeSessions ?? false) !== (snap.autoLinkTraeSessions ?? false) ? (
                      <strong className="text-amber-700 dark:text-amber-400">
                        {" "}
                        —— 勾选尚未保存，点下面的「保存」后才生效
                      </strong>
                    ) : null}
                  </span>
                </span>
              </label>

              {/* ── 会话比对方式 ─────────────────────────────────────────
                  关联会话/重复标题的比对口径。逐行全量是历史行为（权威结论），
                  快速只比「用户提问条数 + 提问内容」—— 32 MB 以上的大库自动
                  比对不再退化成「未比对」，但权威性低一档，界面会标明口径。
                  「强制比对」按钮也跟随这个口径。 */}
              <div
                className="ml-0 flex flex-wrap items-center gap-2 rounded-lg border bg-muted/30 px-3 py-3"
                data-compare-mode
              >
                <span className="text-sm font-medium">会话比对方式：</span>
                {(
                  [
                    {
                      v: "full",
                      label: "逐行全量",
                      hint: "对全部记录逐行比对（默认，权威结论；大库可能显示「未比对」）",
                    },
                    {
                      v: "fast",
                      label: "快速",
                      hint: "只比提问条数+提问内容（大库也能自动比对；权威性低于逐行）",
                    },
                  ] as const
                ).map((o) => (
                  <Button
                    key={o.v}
                    type="button"
                    size="sm"
                    variant={(compareMode ?? "full") === o.v ? "default" : "outline"}
                    className="h-7 px-2.5 text-xs"
                    disabled={compareMode === null}
                    onClick={() => setCompareMode(o.v)}
                    title={o.hint}
                    data-compare-mode-option={o.v}
                    aria-pressed={(compareMode ?? "full") === o.v}
                  >
                    {o.label}
                  </Button>
                ))}
                <span className="text-xs text-muted-foreground" data-saved-compare-mode>
                  已保存：
                  <strong className="text-foreground">
                    {(snap.workbuddySessionCompareMode ?? "full") === "fast" ? "快速" : "逐行全量"}
                  </strong>
                  {(compareMode ?? "full") !== (snap.workbuddySessionCompareMode ?? "full") ? (
                    <strong className="text-amber-700 dark:text-amber-400">
                      {" "}
                      —— 尚未保存，点「保存」后才生效
                    </strong>
                  ) : null}
                </span>
                <span className="block w-full text-xs text-muted-foreground">
                  快速模式：自动比对与「强制比对」都只比提问条数和提问内容，
                  单文件上限放宽到 3 GB（逐行全量是 32 MB）；结论会标注「提问口径」，
                  提问一致不代表完整记录一致。
                </span>
              </div>

              {/* ── WorkBuddy ─────────────────────────────────────────────
                  与上面几行同一套交互：手动指定 → 运行中进程 → 自动探测。
                  WorkBuddy 也能装到自定义目录，同一个问题给它同一个入口。 */}
              <div
                className="grid min-w-0 gap-2 rounded-lg border bg-muted/30 px-3 py-3"
                data-exe-client="workbuddy"
              >
                <div className="flex flex-wrap items-center gap-2">
                  <span className="text-sm font-medium">WorkBuddy</span>
                  <span
                    className={
                      wbManual
                        ? "rounded-full bg-[color-mix(in_oklab,var(--primary)_16%,transparent)] px-2 py-0.5 text-[11px] text-foreground"
                        : snap.workbuddyDetected
                          ? "rounded-full bg-muted px-2 py-0.5 text-[11px] text-muted-foreground"
                          : "rounded-full bg-destructive/10 px-2 py-0.5 text-[11px] text-destructive"
                    }
                    data-exe-state={
                      wbManual ? "manual" : snap.workbuddyDetected ? "auto" : "missing"
                    }
                  >
                    {wbManual ? "手动指定" : snap.workbuddyDetected ? "自动探测" : "未找到"}
                  </span>
                  <span className="ml-auto flex items-center gap-1.5">
                    <Button
                      type="button"
                      size="sm"
                      variant="outline"
                      onClick={() => void pickRunningWb()}
                      disabled={probingWb}
                      title="取正在运行的 WorkBuddy 的主程序路径（它没在跑就取不到，会如实报错）"
                    >
                      {probingWb ? (
                        <Loader2 className="size-3.5 animate-spin" />
                      ) : (
                        <Wand2 className="size-3.5" />
                      )}
                      用运行中的
                    </Button>
                    {wbManual ? (
                      <Button
                        type="button"
                        size="sm"
                        variant="ghost"
                        onClick={() => setWbDraft("")}
                        title="清掉手动指定，回到自动探测"
                      >
                        恢复自动
                      </Button>
                    ) : null}
                  </span>
                </div>

                <Input
                  value={wbDraft}
                  onChange={(e) => setWbDraft(e.target.value)}
                  placeholder={snap.workbuddyDetected ?? "粘贴 WorkBuddy.exe 的完整路径"}
                  spellCheck={false}
                  autoComplete="off"
                  data-exe-input="workbuddy"
                />

                <p className="text-xs break-all text-muted-foreground">
                  {wbManual ? (
                    <>
                      保存后以这个路径为准。文件不存在时会被忽略并退回自动探测。
                    </>
                  ) : snap.workbuddyDetected ? (
                    <>自动探测到：{snap.workbuddyDetected}</>
                  ) : (
                    <>
                      自动探测没找到它。可以先打开一次 WorkBuddy，再点上面的「用运行中的」。
                    </>
                  )}
                </p>
              </div>

              {/* Qoder：两个区域分开填。程序名不同（Qoder CN.exe / Qoder.exe），
                  后端保存时按区域校验 —— 填另一个版本的路径会被拒绝，
                  否则「切换国内版」会去启动国际版。 */}
              {(["cn", "global"] as const).map((rg) => {
                const label = rg === "cn" ? "Qoder CN（国内版）" : "Qoder（国际版）";
                const val = qoderDraft[rg] ?? "";
                const manual = val.trim().length > 0;
                return (
                  <div
                    key={rg}
                    className="space-y-1.5 rounded-xl border border-border px-3 py-2.5"
                    data-qoder-exe={rg}
                  >
                    <div className="flex flex-wrap items-center gap-2">
                      <span className="text-sm font-medium">{label}</span>
                      <span
                        className={
                          manual
                            ? "rounded bg-primary/10 px-1.5 py-0.5 text-[11px] text-foreground"
                            : "rounded bg-muted px-1.5 py-0.5 text-[11px] text-muted-foreground"
                        }
                      >
                        {manual ? "手动指定" : "自动探测"}
                      </span>
                      <span className="ml-auto flex items-center gap-2">
                        <Button
                          type="button"
                          size="sm"
                          variant="outline"
                          onClick={() => void pickRunningQoder(rg)}
                          disabled={probingQoder === rg}
                          title="取正在运行的客户端主程序路径（它没在跑就取不到，会如实报错）"
                        >
                          {probingQoder === rg ? (
                            <Loader2 className="size-3.5 animate-spin" />
                          ) : (
                            <RefreshCw className="size-3.5" />
                          )}
                          用运行中的
                        </Button>
                        {manual ? (
                          <Button
                            type="button"
                            size="sm"
                            variant="ghost"
                            onClick={() => setQoderDraft((p) => ({ ...p, [rg]: "" }))}
                            title="清掉手动指定，回到自动探测"
                          >
                            恢复自动
                          </Button>
                        ) : null}
                      </span>
                    </div>

                    <Input
                      value={val}
                      onChange={(e) =>
                        setQoderDraft((p) => ({ ...p, [rg]: e.target.value }))
                      }
                      placeholder={
                        rg === "cn"
                          ? "留空即可（读 install.ini）；非默认目录时填 …\\Qoder CN\\Qoder CN.exe"
                          : "留空即可（读 install.ini）；非默认目录时填 …\\Qoder\\Qoder.exe"
                      }
                      spellCheck={false}
                      autoComplete="off"
                    />

                    <p className="text-xs text-muted-foreground">
                      留空 = 读客户端自己的 <code className="font-mono">install.ini</code>
                      自动定位；只有装在非常规目录、或 install.ini 被卸载残留删掉时才需要手填。
                    </p>
                  </div>
                );
              })}

              <div className="flex flex-wrap items-center gap-2">
                <Button
                  type="button"
                  size="sm"
                  variant="outline"
                  onClick={() => void redetect()}
                  disabled={redetecting}
                  title="重新看一遍本机（注册表 / 运行中的进程 / 常见目录）"
                >
                  {redetecting ? (
                    <Loader2 className="size-3.5 animate-spin" />
                  ) : (
                    <RefreshCw className="size-3.5" />
                  )}
                  重新检测
                </Button>
                <span className="text-xs text-muted-foreground">
                  改完点下面的「保存」才生效。
                </span>
              </div>
            </CardContent>
          </Card>

          {/* ── 保存条（2026-11-11 补） ──────────────────────────────────
              ⚠️ 这一页原来**根本没有保存按钮**：本页所有项（主程序路径 + 两个切号开关）
              都走「草稿 + 保存」模型，但保存按钮只写在「备份」和「青龙面板」两个分区里。
              结果是 —— 在「客户端」页勾上「切号时同步定时任务」后，界面上没有任何地方
              能提交它；切走页面改动就没了，而文字还写着「改完点下面的保存才生效」。
              现在把保存条补在这里，与另两个分区的按钮同形、同一套 `save()`。 */}
          <div className="flex flex-wrap items-center gap-3">
            <Button onClick={() => void save()} disabled={saving || !dirty} data-action="save">
              {saving ? <Loader2 className="size-4 animate-spin" /> : <Save className="size-4" />}
              保存
            </Button>
            <Button variant="outline" disabled={saving || !dirty} onClick={discard} data-action="reset">
              <RotateCcw className="size-4" />
              放弃修改
            </Button>
            <span className="min-w-0 text-xs text-muted-foreground">
              {dirty ? "有未保存的改动 —— 点「保存」才会写进 settings.json。" : "已与磁盘上的设置一致。"}
            </span>
          </div>

          </>}

          {tab === "backup" && <>
          {/* ── 写库前整库备份（T66，默认关） ─────────────────────────────── */}
          <Card data-settings-loaded="1">
            <CardHeader>
              <CardTitle className="flex items-center gap-2 text-base">
                <DatabaseBackup className="size-4" />
                写库前整库备份
              </CardTitle>
              <CardDescription>
                删除会话 / 改回合 / 导入这几条链路在动库之前，要不要先留一份库的副本。
                <strong className="text-foreground">默认关闭。</strong>
              </CardDescription>
            </CardHeader>
            <CardContent className="grid min-w-0 gap-4">
              <div
                className={
                  beforeWrite
                    ? "grid gap-2 rounded-lg border bg-muted/30 px-3 py-3"
                    : "grid gap-2 rounded-lg border border-dashed px-3 py-3"
                }
              >
                <label className="grid grid-cols-[auto_minmax(0,1fr)] items-start gap-3">
                  <input
                    type="checkbox"
                    className="mt-0.5 size-4 shrink-0 accent-[var(--primary)]"
                    checked={beforeWrite}
                    onChange={(e) => setBeforeWrite(e.target.checked)}
                    data-field="backupBeforeWrite"
                    title="开 / 关「写库前先留一份备份」"
                  />
                  <span className="min-w-0">
                    <span className="block text-sm font-medium">
                      写库前先备份（现在：{beforeWrite ? "已开启" : "已关闭"})
                    </span>
                    <span
                      className="mt-0.5 block text-xs text-muted-foreground"
                      data-before-write-summary={snap.beforeWriteSummary}
                    >
                      {snap.beforeWriteSummary}
                    </span>
                  </span>
                </label>
              </div>

              {/* 关掉之后会怎样 / 为什么关了也安全 —— 用户要求「引导用户知道这个开关」，
                  所以这里必须把两种选择的后果都写清，而不是只写「默认关闭」。 */}
              <div className="grid min-w-0 gap-2 rounded-lg border bg-muted/30 px-3 py-2.5 text-xs text-muted-foreground">
                <div>
                  <strong className="text-foreground">关掉之后：</strong>
                  删除 / 改回合 / 导入之后<strong className="text-foreground">无法把库退回到操作前</strong>
                  （操作本身的可见结果不受影响，只是没有历史版本可回退）。
                </div>
                <div>
                  <strong className="text-foreground">为什么关了也不容易出事：</strong>
                  换库位走的是<strong className="text-foreground">原子替换</strong> ——
                  旧库先改名让位、新库再改名就位，任何一步失败都会自动回滚。
                  「备份」只负责留历史版本，不再负责「防止写坏」。
                </div>
                <div>
                  <strong className="text-foreground">打开之后会有多大：</strong>
                  T66 起备份是<strong className="text-foreground">页级增量</strong> ——
                  只存跟原库不同的那几个页（Trae 库逐页加密，写库也只会改动几页），
                  通常几 MB；只有变动超过一半页时才退回整份。
                </div>
              </div>
            </CardContent>
          </Card>

          <Card>
            <CardHeader>
              <CardTitle className="flex items-center gap-2 text-base">
                <HardDrive className="size-4" />
                整库备份保留策略
              </CardTitle>
              <CardDescription>
                上面那个开关打开时，每次写库都会落下一份备份。这里设定它保留多久、留几份、
                最多占多少。<strong className="text-foreground">三重触发，任一超限即清理。</strong>
                早先版本的「整份」备份（每份 300 MB 上下）也由这套策略清理。
              </CardDescription>
            </CardHeader>
            <CardContent className="grid min-w-0 gap-5">
            {/* 总开关 */}
            <div className="grid gap-2 rounded-lg border bg-muted/30 px-3 py-3">
              <label className="grid grid-cols-[auto_minmax(0,1fr)] items-start gap-3">
                <input
                  type="checkbox"
                  className="mt-0.5 size-4 shrink-0 accent-[var(--primary)]"
                  checked={draft.enabled}
                  onChange={(e) => setDraft({ ...draft, enabled: e.target.checked })}
                  data-field="enabled"
                  title="开 / 关整库备份的自动清理"
                />
                <span className="min-w-0">
                  <span className="block text-sm font-medium">启用保留策略</span>
                  <span className="mt-0.5 block text-xs text-muted-foreground">
                    关掉之后<strong>不会自动清理任何备份</strong>（备份只增不减，可到清理页逐批手动删）。
                  </span>
                </span>
              </label>
            </div>

            {/* 三重触发 —— 三个输入框必须**等宽对齐**。
                ⚠️ 单位别写成「输入框后面的一个行内 span」：`天`/`份`/`GB` 三个词宽度不同，
                   flex 会让输入框各自缩到不同宽度（实测 144 / 135 / 213 px，看着像没对齐）。
                   给单位一个**固定宽度的槽**（`grid-cols-[minmax(0,1fr)_2.25rem]`），
                   三个框就一样宽、单位也落在同一条竖线上。 */}
            <div className="grid gap-4 sm:grid-cols-3">
              <div className="grid min-w-0 content-start gap-2">
                <Label htmlFor="keep-days" className="text-sm">
                  保留上限 · 时间
                </Label>
                <div className="grid min-w-0 grid-cols-[minmax(0,1fr)_2.25rem] items-center gap-2">
                  <Input
                    id="keep-days"
                    type="number"
                    min={0}
                    max={KEEP_DAYS_CAP}
                    step={1}
                    value={String(draft.keepDays)}
                    disabled={!draft.enabled}
                    onChange={(e) =>
                      setDraft({ ...draft, keepDays: clampInt(e.target.value, 0, KEEP_DAYS_CAP) })
                    }
                    data-field="keepDays"
                    className="min-w-0"
                  />
                  <span className="text-sm text-muted-foreground">天</span>
                </div>
                <p className="text-xs text-muted-foreground">早于这个天数就清掉；0 = 不按时间判。</p>
              </div>

              <div className="grid min-w-0 content-start gap-2">
                <Label htmlFor="keep-count" className="text-sm">
                  保留上限 · 份数
                </Label>
                <div className="grid min-w-0 grid-cols-[minmax(0,1fr)_2.25rem] items-center gap-2">
                  <Input
                    id="keep-count"
                    type="number"
                    min={0}
                    max={KEEP_COUNT_CAP}
                    step={1}
                    value={String(draft.keepCount)}
                    disabled={!draft.enabled}
                    onChange={(e) =>
                      setDraft({ ...draft, keepCount: clampInt(e.target.value, 0, KEEP_COUNT_CAP) })
                    }
                    data-field="keepCount"
                    className="min-w-0"
                  />
                  <span className="text-sm text-muted-foreground">份</span>
                </div>
                <p className="text-xs text-muted-foreground">每个客户端留这么多份；0 = 不按份数判。</p>
              </div>

              <div className="grid min-w-0 content-start gap-2">
                <Label htmlFor="max-total-gb" className="text-sm">
                  保留上限 · 容量
                </Label>
                <div className="grid min-w-0 grid-cols-[minmax(0,1fr)_2.25rem] items-center gap-2">
                  <Input
                    id="max-total-gb"
                    type="number"
                    min={0}
                    max={1024}
                    step={0.5}
                    value={String(mbToGbInput(draft.maxTotalMb))}
                    disabled={!draft.enabled}
                    onChange={(e) =>
                      setDraft({ ...draft, maxTotalMb: gbInputToMb(e.target.value) })
                    }
                    data-field="maxTotalGb"
                    className="min-w-0"
                  />
                  <span className="text-sm text-muted-foreground">GB</span>
                </div>
                <p className="text-xs text-muted-foreground">每个备份目录留这么多；0 = 不按容量判。</p>
              </div>
            </div>

            {/* 清理顺序 —— 用户的要求：**从最旧的一批开始清**，不是「清到只剩一份」 */}
            <div className="rounded-lg border bg-muted/30 px-3 py-2.5 text-xs text-muted-foreground">
              超限时<strong className="text-foreground">从最旧的一批开始清</strong>，清到满足上面三条为止；
              <strong className="text-foreground">每个客户端最新的一批永远保留</strong>
              （那是「出事了能回滚」的唯一依赖）。清理页里也是
              <strong className="text-foreground">最旧的排在前面</strong>，一眼就能看到该先清哪些。
            </div>

            {/* 当前生效策略 —— 原文来自后端，与真正删文件的判据同源 */}
            <div data-policy-summary={snap.summary} className={cnPolicyBox(draft.enabled)}>
              <div className="text-xs font-medium">
                {draft.enabled ? "当前生效：" : "当前不生效："}
                {snap.summary}
              </div>
            </div>

            <div className="flex flex-wrap items-center gap-3">
              <Button onClick={() => void save()} disabled={saving || !dirty} data-action="save">
                {saving ? <Loader2 className="size-4 animate-spin" /> : <Save className="size-4" />}
                保存
              </Button>
              <Button
                variant="outline"
                disabled={saving || !dirty}
                onClick={discard}
                data-action="reset"
              >
                <RotateCcw className="size-4" />
                放弃修改
              </Button>
              <span className="min-w-0 text-xs text-muted-foreground break-all">
                默认：不备份 / 30 天 / 每客户端 3 份 / 每目录 4 GB（任一超限即清理）。
              </span>
            </div>

            <div className="min-w-0 text-xs text-muted-foreground break-all">
              设置文件：{snap.path}
            </div>
            </CardContent>
          </Card>

      <Card>
        <CardHeader>
          <CardTitle className="flex items-center gap-2 text-base">
            <AlertTriangle className="size-4" />
            备份为什么会占盘
          </CardTitle>
          <CardDescription>
            <strong className="text-foreground">新备份（T66 起）</strong>是页级增量：只存跟原库不同的页，
            通常几 MB —— 打开「写库前整库备份」也不至于再堆出 GB。
            <br />
            <strong className="text-foreground">老备份（T66 之前）</strong>是整份库副本，一次删会话就落下
            300 MB 上下，改几次回合就能堆到 GB 级 —— 盘上现存的那批就是这些。
            清理页里「工具残留」那一类会把每一批列出来（
            <strong className="text-foreground">最旧的排在前面</strong>），并标出哪几批超出了上面的策略；
            每一批都能单独「还原」回实时库。
          </CardDescription>
        </CardHeader>
        <CardContent>
          <Link
            to="/trae-cleanup"
            className="inline-flex items-center gap-1 text-xs font-medium text-primary hover:underline"
          >
            去清理页看每一批备份
            <ArrowRight className="size-3.5" />
          </Link>
        </CardContent>
      </Card>

          </>}

          {tab === "qinglong" && <QinglongCard />}

          {tab === "diagnostics" && <>
          {/* ── 诊断日志（默认关） ─────────────────────────────────────────
              加这个的直接原因：有用户报「账号刷新失败 / 401」而开发侧复现不了 ——
              只能让出问题那台机器自己留证据。默认必须关。 */}
          <Card data-settings-loaded="1">
            <CardHeader>
              <CardTitle className="flex items-center gap-2 text-base">
                <ScrollText className="size-4" />
                诊断日志
              </CardTitle>
              <CardDescription>
                开启后会记录<strong className="text-foreground">出错</strong>时的现场
                （请求失败、400 / 401 / 500 等），用于排查「账号刷新失败」这类只在别人机器上
                出现的问题。<strong className="text-foreground">默认关闭。</strong>
              </CardDescription>
            </CardHeader>
            <CardContent className="grid min-w-0 gap-4">
              {logDraft ? (
                <>
                  <div
                    className={
                      logDraft.enabled
                        ? "grid gap-2 rounded-lg border bg-muted/30 px-3 py-3"
                        : "grid gap-2 rounded-lg border border-dashed px-3 py-3"
                    }
                  >
                    <label className="grid grid-cols-[auto_minmax(0,1fr)] items-start gap-3">
                      <input
                        type="checkbox"
                        className="mt-0.5 size-4 shrink-0 accent-[var(--primary)]"
                        checked={logDraft.enabled}
                        onChange={(e) => setLogDraft({ ...logDraft, enabled: e.target.checked })}
                        data-field="logEnabled"
                        title="开 / 关诊断日志"
                      />
                      <span className="min-w-0">
                        <span className="block text-sm font-medium">
                          记录诊断日志（现在：{logDraft.enabled ? "已开启" : "已关闭"})
                        </span>
                        <span className="mt-0.5 block text-xs text-muted-foreground">
                          改完记得点下面的<strong className="text-foreground">保存设置</strong>。
                          关着的时候不会往磁盘写任何一个字。
                        </span>
                      </span>
                    </label>
                  </div>

                  <div className="grid gap-3 sm:grid-cols-2">
                    <label className="grid gap-1 text-xs">
                      <span className="text-muted-foreground">记录级别</span>
                      <select
                        className="h-9 rounded-md border border-input bg-background px-2 text-sm"
                        value={logDraft.level}
                        disabled={!logDraft.enabled}
                        onChange={(e) =>
                          setLogDraft({
                            ...logDraft,
                            level: e.target.value === "info" ? "info" : "error",
                          })
                        }
                        data-field="logLevel"
                      >
                        <option value="error">仅错误（推荐，默认）</option>
                        <option value="info">全部（量大，仅短期排查用）</option>
                      </select>
                    </label>

                    <label className="grid gap-1 text-xs">
                      <span className="text-muted-foreground">单个文件上限（MB，写满分段）</span>
                      <Input
                        type="number"
                        min={0}
                        max={512}
                        value={logDraft.maxMb}
                        disabled={!logDraft.enabled}
                        onChange={(e) =>
                          setLogDraft({ ...logDraft, maxMb: clampInt(e.target.value, 0, 512) })
                        }
                        data-field="logMaxMb"
                      />
                    </label>

                    <label className="grid gap-1 text-xs">
                      <span className="text-muted-foreground">最多保留天数（超过自动删除）</span>
                      <Input
                        type="number"
                        min={0}
                        max={365}
                        value={logDraft.maxDays}
                        disabled={!logDraft.enabled}
                        onChange={(e) =>
                          setLogDraft({ ...logDraft, maxDays: clampInt(e.target.value, 0, 365) })
                        }
                        data-field="logMaxDays"
                      />
                    </label>

                    <label className="grid gap-1 text-xs">
                      <span className="text-muted-foreground">每天最多留几份（超过删最旧）</span>
                      <Input
                        type="number"
                        min={0}
                        max={200}
                        value={logDraft.maxFiles}
                        disabled={!logDraft.enabled}
                        onChange={(e) =>
                          setLogDraft({ ...logDraft, maxFiles: clampInt(e.target.value, 0, 200) })
                        }
                        data-field="logMaxFiles"
                      />
                    </label>
                  </div>

                  {/* 保存 / 放弃：日志草稿随整份设置一起落盘（save() 里的 log 补丁）。
                      ⚠️ 这里必须有自己的按钮 —— 保存按钮原本只在「备份」tab，
                      用户在诊断页改了记录级别根本找不到地方保存（2026-11-07 反馈）。 */}
                  <div className="flex flex-wrap items-center gap-2">
                    <Button size="sm" onClick={() => void save()} disabled={saving || !dirty} data-action="save">
                      {saving ? <Loader2 className="size-4 animate-spin" /> : <Save className="size-4" />}
                      保存设置
                    </Button>
                    <Button
                      size="sm"
                      variant="outline"
                      disabled={saving || !dirty}
                      onClick={discard}
                      data-action="resetLog"
                    >
                      <RotateCcw className="size-4" />
                      放弃修改
                    </Button>
                    {!dirty && (
                      <span className="text-xs text-muted-foreground">改动后可保存；与其它 tab 的设置共用一次保存。</span>
                    )}
                  </div>

                  <div className="rounded-lg border bg-muted/30 px-3 py-2.5 text-xs text-muted-foreground">
                    <div>
                      <strong className="text-foreground">存放位置：</strong>
                      <span className="break-all">{snap.logDir}</span>
                      <span className="ml-1">（按日期分文件夹，同日写满就分段）</span>
                    </div>
                    <div className="mt-1">
                      <strong className="text-foreground">超限怎么删：</strong>
                      早于 {logDraft.maxDays} 天的<strong className="text-foreground">整个文件夹</strong>删除；
                      每天超过 {logDraft.maxFiles} 份的<strong className="text-foreground">旧文件</strong>删除；
                      单文件超过 {logDraft.maxMb} MB 自动分段。
                      <strong className="text-foreground">全部直接删除，不进回收站。</strong>
                    </div>
                    <div className="mt-1">
                      <strong className="text-foreground">不含凭据：</strong>
                      token / jwt 这类长串在落盘前会被打码，日志可以直接发给别人看。
                    </div>
                  </div>

                  <div className="flex flex-wrap items-center gap-2">
                    <Button
                      size="sm"
                      variant="outline"
                      disabled={logBusy}
                      onClick={async () => {
                        setLogBusy(true);
                        try {
                          await api.diagLogOpen();
                          await refreshLogStatus();
                          toast.success("已在文件管理器中打开日志目录");
                        } catch (e) {
                          toast.error("打开失败", { description: api.asError(e) });
                        } finally {
                          setLogBusy(false);
                        }
                      }}
                    >
                      <FolderOpen className="size-4" />
                      打开文件夹
                    </Button>
                    <Button
                      size="sm"
                      variant="outline"
                      disabled={logBusy}
                      onClick={async () => {
                        setLogBusy(true);
                        try {
                          const r = await api.diagLogTail(200);
                          setLogLines(r.lines ?? []);
                          await refreshLogStatus();
                          if ((r.lines ?? []).length === 0) {
                            toast.info("还没有日志", {
                              description: "日志功能关着，或者开启后还没出过错。",
                            });
                          }
                        } catch (e) {
                          toast.error("读取失败", { description: api.asError(e) });
                        } finally {
                          setLogBusy(false);
                        }
                      }}
                    >
                      {logBusy ? <Loader2 className="size-4 animate-spin" /> : <ScrollText className="size-4" />}
                      查看最近的日志
                    </Button>
                    <Button
                      size="sm"
                      variant="ghost"
                      disabled={logBusy}
                      onClick={async () => {
                        if (!window.confirm("立即清空所有日志？\n\n直接删除，不进回收站。")) return;
                        setLogBusy(true);
                        try {
                          const r = await api.diagLogClear();
                          if (!r.ok) throw new Error(r.error || "清理失败");
                          setLogLines(null);
                          await refreshLogStatus();
                          toast.success("日志已清空", {
                            description: `释放 ${fmtBytes(r.freedBytes ?? 0)}`,
                          });
                        } catch (e) {
                          toast.error("清理失败", { description: api.asError(e) });
                        } finally {
                          setLogBusy(false);
                        }
                      }}
                    >
                      <Trash2 className="size-4" />
                      立即清空
                    </Button>
                  </div>

                  {/* 现状：占用 / 每天文件数。数据来自后端，与清理判据同源。 */}
                  <div className="rounded-lg border px-3 py-2 text-xs">
                    {logStatus === null ? (
                      <span className="text-muted-foreground">正在统计日志占用…</span>
                    ) : logStatus.ok === false ? (
                      <span className="text-destructive">
                        读取日志状态失败：{logStatus.error ?? "未知原因"}
                      </span>
                    ) : (
                      <>
                        <div className="flex flex-wrap items-center gap-x-4 gap-y-1">
                          <span>
                            合计 <strong className="tabular-nums">{fmtBytes(logStatus.totalBytes ?? 0)}</strong>
                          </span>
                          <span className="text-muted-foreground">
                            {logStatus.totalFiles ?? 0} 个文件 · {logStatus.days?.length ?? 0} 天
                          </span>
                        </div>
                        {(logStatus.days?.length ?? 0) > 0 ? (
                          <div className="mt-1.5 flex flex-wrap gap-1.5">
                            {logStatus.days!.slice(0, 8).map((d) => (
                              <span
                                key={d.day}
                                className="rounded-md border px-1.5 py-0.5 font-mono text-[11px] text-muted-foreground"
                              >
                                {d.day} · {fmtBytes(d.bytes)} · {d.files} 份
                              </span>
                            ))}
                          </div>
                        ) : (
                          <div className="mt-1 text-muted-foreground">
                            还没有任何日志文件。
                          </div>
                        )}
                      </>
                    )}
                  </div>

                  {logLines !== null ? (
                    <div className="grid gap-1">
                      <div className="flex items-center justify-between">
                        <span className="text-xs font-medium">
                          最近 {logLines.length} 行
                        </span>
                        <button
                          type="button"
                          className="text-xs text-muted-foreground underline"
                          onClick={() => setLogLines(null)}
                        >
                          收起
                        </button>
                      </div>
                      <pre className="max-h-64 overflow-auto rounded-lg border bg-muted/40 p-2 text-[11px] leading-relaxed break-all whitespace-pre-wrap">
                        {logLines.length === 0 ? "（空）" : logLines.join("\n")}
                      </pre>
                    </div>
                  ) : null}
                </>
              ) : (
                <p className="text-xs text-muted-foreground">
                  设置还没载入成功，暂时无法编辑日志选项。
                </p>
              )}
            </CardContent>
          </Card>
          </>}
        </>
      ) : null}


      {/* Qoder 机器身份：与 settings.json 无关，所以**放在加载态外面** ——
          设置读取失败时它照样能用（换电脑签不了正需要它）。
          但它属于「这台机器上的客户端」，所以跟着「客户端」分区走，不在别的分区里晃。 */}
      {tab === "client" && <QoderMachineCard />}

      {/* 数据目录：缓存/备份/导出/回收站可换盘；核心数据不可改。
          放在加载态外面 —— 设置读失败时也要能改路径（正是磁盘紧张时最需要）。 */}
      <div className="mt-3">{<DataPathsCard />}</div>

      {/* 有未保存改动时的浮动保存条。
          ⚠️ 分区之后，「保存」按钮原来只存在于「备份」和「诊断」两栏里 ——
          在「客户端」栏勾了「切号时同步定时任务」的人根本找不到地方保存，
          下次进来又是原样（2026-11-11 用户反馈「这个勾选我勾了好几次」）。
          所以改成任何一栏有改动都浮出来，不用再靠运气找到那个按钮。 */}
      {dirty ? (
        <div className="fixed bottom-5 left-1/2 z-50 flex -translate-x-1/2 items-center gap-1.5 rounded-full border bg-background/95 py-1.5 pr-1.5 pl-3.5 shadow-lg backdrop-blur">
          <span className="text-xs text-muted-foreground">有未保存的改动</span>
          <Button size="sm" variant="ghost" onClick={discard} disabled={saving}>
            放弃
          </Button>
          <Button size="sm" onClick={() => void save()} disabled={saving} data-action="saveBar">
            {saving ? <Loader2 className="size-3.5 animate-spin" /> : <Save className="size-3.5" />}
            保存
          </Button>
        </div>
      ) : null}
    </div>
  );
}

/** 策略框的配色：关掉时用中性的灰，开启时保持安静（只有真出问题才用琥珀/红）。 */
function cnPolicyBox(enabled: boolean): string {
  return enabled
    ? "grid gap-0 rounded-lg border bg-muted/30 px-3 py-2.5"
    : "grid gap-0 rounded-lg border border-dashed px-3 py-2.5";
}

/** 去掉空项：空串 = 「恢复自动探测」，不写进设置文件。 */
/** 字节数 → 人话（日志占用展示用）。 */
function fmtBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return "0 B";
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  if (bytes < 1024 * 1024 * 1024) return `${(bytes / 1024 / 1024).toFixed(1)} MB`;
  return `${(bytes / 1024 / 1024 / 1024).toFixed(2)} GB`;
}

function cleanExeDraft(m: Record<string, string>): Record<string, string> {
  const out: Record<string, string> = {};
  for (const [k, v] of Object.entries(m)) {
    const t = v.trim();
    if (t) out[k] = t;
  }
  return out;
}

/** 两个「路径映射」是否等价（与键的顺序无关）—— 「有没有改动」的判据用它。 */
function sameExeMap(a: Record<string, string>, b: Record<string, string>): boolean {
  const ka = Object.keys(a).sort();
  const kb = Object.keys(b).sort();
  if (ka.length !== kb.length) return false;
  return ka.every((k, i) => k === kb[i] && a[k] === b[k]);
}
