import * as React from "react";
import { createPortal } from "react-dom";
import * as DialogPrimitive from "@radix-ui/react-dialog";
import { XIcon } from "lucide-react";

import { cn } from "@/lib/utils";

function Dialog({ ...props }: React.ComponentProps<typeof DialogPrimitive.Root>) {
  return <DialogPrimitive.Root data-slot="dialog" {...props} />;
}

function DialogTrigger({ ...props }: React.ComponentProps<typeof DialogPrimitive.Trigger>) {
  return <DialogPrimitive.Trigger data-slot="dialog-trigger" {...props} />;
}

function DialogPortal({
  ...props
}: React.ComponentProps<typeof DialogPrimitive.Portal>) {
  return <DialogPrimitive.Portal data-slot="dialog-portal" {...props} />;
}

function DialogClose({ ...props }: React.ComponentProps<typeof DialogPrimitive.Close>) {
  return <DialogPrimitive.Close data-slot="dialog-close" {...props} />;
}

function DialogOverlay({
  className,
  ...props
}: React.ComponentProps<typeof DialogPrimitive.Overlay>) {
  return (
    <DialogPrimitive.Overlay
      data-slot="dialog-overlay"
      className={cn(
        "data-[state=open]:animate-in data-[state=closed]:animate-out data-[state=closed]:fade-out-0 data-[state=open]:fade-in-0 fixed inset-0 z-50 bg-black/50",
        className,
      )}
      {...props}
    />
  );
}

function DialogContent({
  className,
  children,
  layoutClassName,
  layoutStyle,
  showCloseButton = true,
  ...props
}: React.ComponentProps<typeof DialogPrimitive.Content> & {
  showCloseButton?: boolean;
  /** 追加到定位外壳（居中容器）上的类名，用于改变弹窗的锚定方式。 */
  layoutClassName?: string;
  /** 定位外壳的内联样式。内联样式优先于类名，用于精确控制锚点与内边距。 */
  layoutStyle?: React.CSSProperties;
}) {
  if (typeof document === "undefined") return null;

  // ⚠️ `[&>*]:min-w-0`（别删）：这里是 `display:grid`，**grid item 默认 `min-width:auto`**
  //    = 内容的 min-content 宽度。只要某个子块里有不可断的长串（长路径、`truncate` 的
  //    单行日志），列宽就会被撑到超过容器，弹窗右侧整体溢出、只能横向拖动才看得全
  //    （2026-11-29 用户报「会话包导入弹窗横向范围显示不完整」）。让直接子项可收缩到 0，
  //    实际宽度交回容器与内部换行规则决定。
  // ⚠️ 宽度写法（别改回去）：外层 `w-[calc(100%-2rem)]` 管「窄屏两边各留 1rem」，
  //    `max-w-lg` 只是**默认上限**，调用方传的 `max-w-2xl` / `max-w-6xl` 由 cn()
  //    （tailwind-merge）覆盖它。以前默认上限写成 `sm:max-w-lg`（带 sm: 变体），
  //    而调用方传的是无变体类名 —— merge 认为两者不冲突，于是 ≥640px 时 sm 那条
  //    照样生效，**所有弹窗都被钉死在 512px**（2026-10-24 用户报「Qoder 会话编辑太窄」）。
  // Keep positioning separate from the animated surface. Percentage translation
  // plus a changing height can jump at the end of scale animations in WebView.
  // Overlay and Content own their Radix Presence: a non-animated wrapper inside
  // DialogPortal would otherwise unmount before Content's exit animation ends.
  return createPortal(
    <>
      <DialogOverlay />
      <div
        data-slot="dialog-layout"
        className={cn(
          "pointer-events-none fixed inset-0 z-50 grid place-items-center empty:hidden",
          layoutClassName,
        )}
        style={layoutStyle}
      >
        <DialogPrimitive.Content
          data-slot="dialog-content"
          className={cn(
            "bg-background data-[state=open]:animate-in data-[state=closed]:animate-out data-[state=closed]:fade-out-0 data-[state=open]:fade-in-0 data-[state=closed]:zoom-out-95 data-[state=open]:zoom-in-95 pointer-events-auto relative z-50 grid max-h-[85vh] w-[calc(100%-2rem)] max-w-lg gap-4 overflow-y-auto rounded-lg border p-6 shadow-lg duration-200 [&>*]:min-w-0",
            className,
          )}
          {...props}
        >
          {children}
          {showCloseButton && (
            <DialogPrimitive.Close
              data-slot="dialog-close"
              className="ring-offset-background focus:ring-ring data-[state=open]:bg-accent data-[state=open]:text-muted-foreground absolute top-4 right-4 cursor-pointer rounded-xs opacity-70 transition-opacity hover:opacity-100 focus:ring-2 focus:ring-offset-2 focus:outline-hidden disabled:pointer-events-none [&_svg]:pointer-events-none [&_svg]:shrink-0 [&_svg:not([class*='size-'])]:size-4"
            >
              <XIcon />
              <span className="sr-only">关闭</span>
            </DialogPrimitive.Close>
          )}
        </DialogPrimitive.Content>
      </div>
    </>,
    document.body,
  );
}

function DialogHeader({ className, ...props }: React.ComponentProps<"div">) {
  return (
    <div
      data-slot="dialog-header"
      className={cn("flex flex-col gap-2 text-center sm:text-left", className)}
      {...props}
    />
  );
}

function DialogFooter({ className, ...props }: React.ComponentProps<"div">) {
  return (
    <div
      data-slot="dialog-footer"
      className={cn("flex flex-col-reverse gap-2 sm:flex-row sm:justify-end", className)}
      {...props}
    />
  );
}

function DialogTitle({ className, ...props }: React.ComponentProps<typeof DialogPrimitive.Title>) {
  return (
    <DialogPrimitive.Title
      data-slot="dialog-title"
      className={cn("text-lg leading-none font-semibold", className)}
      {...props}
    />
  );
}

function DialogDescription({
  className,
  ...props
}: React.ComponentProps<typeof DialogPrimitive.Description>) {
  return (
    <DialogPrimitive.Description
      data-slot="dialog-description"
      className={cn("text-muted-foreground text-sm", className)}
      {...props}
    />
  );
}

export {
  Dialog,
  DialogClose,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogOverlay,
  DialogPortal,
  DialogTitle,
  DialogTrigger,
};
