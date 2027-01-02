import { useMutation, useQueryClient, type QueryKey } from "@tanstack/react-query";
import { toast } from "@/components/ui/toast";
import { ApiError } from "./client";

export interface MutationToast<In, Out> {
  run: (input: In) => Promise<Out>;
  /** The success toast's words ("Task started"). */
  success: string;
  /** The error toast's title ("Could not start the task"). */
  failure: string;
  /** Queries to re-read once it settled, either way. */
  invalidates?: QueryKey[];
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
}: MutationToast<In, Out>) {
  const client = useQueryClient();
  return useMutation({
    mutationFn: run,
    onSuccess: () => toast("success", success),
    onError: (e) => {
      if (e instanceof ApiError && e.status === 409) {
        toast(
          "error",
          `${failure}: it changed meanwhile`,
          "The page now shows the latest state; try again."
        );
      } else {
        toast("error", failure, e.message);
      }
    },
    onSettled: () =>
      Promise.all(invalidates.map((queryKey) => client.invalidateQueries({ queryKey }))),
  });
}
