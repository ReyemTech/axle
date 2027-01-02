import { useMutation, useQueryClient, type QueryKey } from "@tanstack/react-query";
import { toast } from "@/components/ui/toast";
import { ApiError } from "./client";

export interface MutationToast<In, Out> {
  run: (input: In) => Promise<Out>;
  /** The success toast's words ("Task started"), or words from the answer ("3 started") and the input. */
  success: string | ((out: Out, input: In) => string);
  /** The error toast's title ("Could not start the task"), or words from the input. */
  failure: string | ((input: In) => string);
  /** Queries to re-read once it settled, either way. */
  invalidates?: QueryKey[];
  /** What **Undo** in the success toast runs, where the API can undo the write. */
  undo?: (input: In) => Promise<unknown>;
}

/**
 * A write with its feedback written once: a success toast, an error toast with the server's
 * words, and a 409 (someone changed it meanwhile) told apart from a failure.
 */
export function useMutationToast<In, Out>({
  run,
  success,
  failure,
  invalidates = [],
  undo,
}: MutationToast<In, Out>) {
  const client = useQueryClient();
  const reread = () =>
    Promise.all(invalidates.map((queryKey) => client.invalidateQueries({ queryKey })));
  return useMutation({
    mutationFn: run,
    onSuccess: (out, input) =>
      toast(
        "success",
        typeof success === "string" ? success : success(out, input),
        undefined,
        undo
          ? {
              label: "Undo",
              onClick: () => {
                undo(input).then(
                  () => toast("success", "Undone"),
                  (e: unknown) =>
                    toast("error", "Could not undo", e instanceof Error ? e.message : undefined)
                );
                void reread();
              },
            }
          : undefined
      ),
    onError: (e, input) => {
      const failed = typeof failure === "string" ? failure : failure(input);
      if (e instanceof ApiError && e.status === 409) {
        toast(
          "error",
          `${failed}: it changed meanwhile`,
          "The page now shows the latest state; try again."
        );
      } else {
        toast("error", failed, e.message);
      }
    },
    onSettled: reread,
  });
}
