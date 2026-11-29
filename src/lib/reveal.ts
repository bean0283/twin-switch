/**
 * 导出产物定位（唯一出口）。
 *
 * 为什么做成一个函数：导出会话包 / 导出 Markdown 分布在 Trae、WorkBuddy、Qoder 三个页面，
 * 每个页面各写一遍 `revealPath` + try/catch 必然有一处漏（WorkBuddy 页就漏了，
 * 用户 2026-11-28 反馈「导出后不自动打开文件夹，找起来很麻烦」）。
 *
 * 约定：
 * - **导出成功后自动打开**，不再让用户去 toast 里点「打开所在目录」；
 * - 打开失败**不能**推翻「导出成功」的结论 —— 只提示文件夹没打开，并给出路径；
 * - 路径为空时不动作（不假装打开了什么）。
 */

import * as api from "@/lib/api";
import { toast } from "sonner";

export async function revealExported(path?: string | null): Promise<void> {
  const p = (path ?? "").trim();
  if (!p) return;
  try {
    await api.traeRevealPath(p);
  } catch (cause) {
    toast.error("已导出，但没能打开所在文件夹", {
      description: `${api.asError(cause)}\n文件在：${p}`,
    });
  }
}
