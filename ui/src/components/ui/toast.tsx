import { Toast as BaseToast } from "@base-ui/react/toast";
import type { ReactNode } from "react";
import { cn } from "@/lib/utils";
import { buttonVariants } from "./button";
import { popupClass } from "./surface";

/** The one toast manager: code outside React (the query client) adds toasts through it. */
export const toastManager = BaseToast.createToastManager();

export type ToastKind = "success" | "error" | "info";

/** A button in a toast, such as **Undo**. */
export interface ToastAction {
  label: string;
  onClick: () => void;
}

/** Adds a toast. The kind is said in words by the title, never by colour alone. */
export function toast(kind: ToastKind, title: string, description?: string, action?: ToastAction) {
  return toastManager.add({
    title,
    type: kind,
    ...(description ? { description } : {}),
    ...(action ? { actionProps: { children: action.label, onClick: action.onClick } } : {}),
  });
}

const border: Record<string, string> = { error: "border-l-sig-red", success: "border-l-sig-green" };

function ToastList() {
  const { toasts } = BaseToast.useToastManager();
  return toasts.map((t) => (
    <BaseToast.Root
      key={t.id}
      toast={t}
      className={cn(
        popupClass,
        "flex w-80 items-start gap-sm border-l-4 p-md",
        border[t.type ?? ""] ?? "border-l-rule-strong"
      )}
    >
      <BaseToast.Content className="flex flex-1 flex-col gap-xs">
        <BaseToast.Title className="text-title" />
        <BaseToast.Description className="text-meta text-muted" />
      </BaseToast.Content>
      {t.actionProps ? (
        <BaseToast.Action className={buttonVariants({ variant: "secondary", size: "sm" })} />
      ) : null}
      <BaseToast.Close className={buttonVariants({ variant: "ghost", size: "sm" })}>
        Dismiss
      </BaseToast.Close>
    </BaseToast.Root>
  ));
}

/** Wraps the app once; toasts stack bottom right. */
export function ToastProvider({ children }: { children: ReactNode }) {
  return (
    <BaseToast.Provider toastManager={toastManager}>
      {children}
      <BaseToast.Portal>
        <BaseToast.Viewport className="fixed right-lg bottom-lg z-50 flex flex-col gap-sm">
          <ToastList />
        </BaseToast.Viewport>
      </BaseToast.Portal>
    </BaseToast.Provider>
  );
}
