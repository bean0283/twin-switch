/**
 * 「外观」卡片：主题（跟随系统 / 浅色 / 深色）。
 *
 * ⚠️ 主题本身早就有（`lib/theme.ts` + `index.css` 的 `.dark` 变量 + 启动时 applyTheme），
 * 但一直**没有 UI 入口** —— 用户只能用系统的明暗，不能单独给本软件选。
 * 这个组件只做一件事：把三态选择暴露出来，选完立刻生效并持久化。
 */
import { useEffect, useState } from "react";
import { Moon, Monitor, Sun } from "lucide-react";

import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { cn } from "@/lib/utils";
import {
  applyTheme,
  getThemePreference,
  setThemePreference,
  type ThemePreference,
} from "@/lib/theme";

const OPTIONS: { value: ThemePreference; label: string; hint: string; icon: typeof Sun }[] = [
  { value: "system", label: "跟随系统", hint: "系统切深色时一起变", icon: Monitor },
  { value: "light", label: "浅色", hint: "始终使用浅色", icon: Sun },
  { value: "dark", label: "深色", hint: "始终使用深色", icon: Moon },
];

export function AppearanceCard() {
  const [pref, setPref] = useState<ThemePreference>("system");

  useEffect(() => {
    setPref(getThemePreference());
  }, []);

  function pick(v: ThemePreference) {
    setPref(v);
    setThemePreference(v);
    // `setThemePreference` 已经 applyTheme；跟随系统时再补一次，避免系统状态刚变过。
    if (v === "system") applyTheme("system");
  }

  return (
    <Card>
      <CardHeader>
        <CardTitle className="flex items-center gap-2 text-base">
          <Sun className="size-4" />
          外观
        </CardTitle>
        <CardDescription>
          只影响本工具的界面配色，不动 Trae / WorkBuddy 客户端。
          <strong className="text-foreground">跟随系统</strong>是默认值。
        </CardDescription>
      </CardHeader>
      <CardContent>
        <div
          role="radiogroup"
          aria-label="主题"
          className="grid max-w-md grid-cols-3 gap-2"
        >
          {OPTIONS.map((o) => {
            const Icon = o.icon;
            const active = pref === o.value;
            return (
              <button
                key={o.value}
                type="button"
                role="radio"
                aria-checked={active}
                onClick={() => pick(o.value)}
                className={cn(
                  "flex flex-col items-start gap-1 rounded-lg border px-3 py-2.5 text-left transition-colors",
                  active
                    ? "border-primary/50 bg-primary/[0.07] text-foreground"
                    : "border-border text-muted-foreground hover:bg-accent/60 hover:text-foreground",
                )}
              >
                <span className="flex items-center gap-1.5 text-sm font-medium">
                  <Icon className="size-3.5" />
                  {o.label}
                </span>
                <span className="text-[11px] leading-4 opacity-80">{o.hint}</span>
              </button>
            );
          })}
        </div>
      </CardContent>
    </Card>
  );
}
