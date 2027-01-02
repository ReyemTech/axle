import { queryKeys } from "@/api/queryKeys";
import { useMutationToast } from "@/api/useMutationToast";

/** What every task write re-reads: the task, the lists, Needs you and the counts. */
export const rereads = (id: string) => [
  queryKeys.task(id),
  queryKeys.tasks(),
  queryKeys.needs(),
  queryKeys.stats(),
];

/** A task write with its toasts (409: "it changed meanwhile") and, where it can, **Undo**. */
export function useTaskWrite<In>(
  id: string,
  opts: {
    run: (input: In) => Promise<unknown>;
    success: string;
    failure: string;
    undo?: (input: In) => Promise<unknown>;
  }
) {
  return useMutationToast<In, unknown>({ ...opts, invalidates: rereads(id) });
}

/** A fresh request id, kept by the modal across retries (dispatch, wake, merge). */
export const requestId = () => crypto.randomUUID();

export interface ModalProps {
  id: string;
  open: boolean;
  onClose: () => void;
}
