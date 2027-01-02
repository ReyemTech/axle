import { Tabs as BaseTabs } from "@base-ui/react/tabs";
import type { ComponentProps } from "react";
import { cn, type Styled } from "@/lib/utils";

export const Tabs = BaseTabs.Root;

export function TabsList({ className, ...props }: Styled<ComponentProps<typeof BaseTabs.List>>) {
  return <BaseTabs.List className={cn("flex gap-xs border-b border-rule", className)} {...props} />;
}

export function Tab({ className, ...props }: Styled<ComponentProps<typeof BaseTabs.Tab>>) {
  return (
    <BaseTabs.Tab
      className={cn(
        "-mb-px cursor-pointer border-b-2 border-transparent px-md py-xs text-body font-semibold text-muted data-active:border-ink data-active:text-ink data-disabled:opacity-55",
        className
      )}
      {...props}
    />
  );
}

export function TabsPanel({ className, ...props }: Styled<ComponentProps<typeof BaseTabs.Panel>>) {
  return <BaseTabs.Panel className={cn("pt-md", className)} {...props} />;
}
