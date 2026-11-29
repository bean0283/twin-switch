/**
 * 通用二次确认框。
 *
 * ## 为什么单独做一个
 *
 * 危险/不可逆动作（导出全量、批量删除、覆盖写库）在三个产品页里都要问一句，
 * 各写一遍 `AlertDialog` 必然参差不齐：有的能 Esc 关、有的按钮顺序反了、
 * 有的把长路径塞进标题把弹窗撑破。这里只暴露「一句话 + 一个动作」，
 * 样式与关闭行为统一。
 *
 * ## 用法
 *
 * ```tsx
 * const [confirm, setConfirm] = useState<ConfirmSpec | null>(null);
 * ...
 * <ConfirmDialog spec={confirm} onClose={() => setConfirm(null)} />
 * ```
 *
 * `run` 在**关闭之后**执行（先收弹窗再干活，避免执行期间弹窗还挂着、
 * 用户以为没点动而连点第二下）。
 */

import type { ReactNode } from "react";
import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from "@/components/ui/alert-dialog";
import { cn } from "@/lib/utils";

export interface ConfirmSpec {
  title: string;
  /** 正文。允许带 `<b>` 之类，长路径请自带 `break-all`。 */
  description?: ReactNode;
  /** 确认按钮文案，默认「继续」。 */
  confirmLabel?: string;
  /** 取消按钮文案，默认「取消」。 */
  cancelLabel?: string;
  /** 危险操作用红色确认键。 */
  tone?: "default" | "destructive";
  /** 确认后执行。 */
  run: () => void;
}

export function ConfirmDialog({
  spec,
  onClose,
}: {
  spec: ConfirmSpec | null;
  onClose: () => void;
}) {
  return (
    <AlertDialog open={spec !== null} onOpenChange={(v) => !v && onClose()}>
      <AlertDialogContent className="max-w-[min(32rem,calc(100vw-2rem))]">
        <AlertDialogHeader>
          <AlertDialogTitle>{spec?.title}</AlertDialogTitle>
          {spec?.description ? (
            <AlertDialogDescription asChild>
              <div className="text-sm leading-relaxed break-words text-muted-foreground">
                {spec.description}
              </div>
            </AlertDialogDescription>
          ) : null}
        </AlertDialogHeader>
        <AlertDialogFooter>
          <AlertDialogCancel>{spec?.cancelLabel ?? "取消"}</AlertDialogCancel>
          <AlertDialogAction
            className={cn(
              spec?.tone === "destructive" &&
                "bg-destructive text-destructive-foreground hover:bg-destructive/90",
            )}
            onClick={(e) => {
              // 不让 Radix 直接关：先取走动作再关，保证 `run` 只跑一次。
              e.preventDefault();
              const run = spec?.run;
              onClose();
              run?.();
            }}
          >
            {spec?.confirmLabel ?? "继续"}
          </AlertDialogAction>
        </AlertDialogFooter>
      </AlertDialogContent>
    </AlertDialog>
  );
}
