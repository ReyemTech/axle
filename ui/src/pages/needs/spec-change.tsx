import type { Need } from "@/api/needs";
import { PeerText } from "@/components/patterns/task-card";
import { specDiff, specLineWords } from "./spec-diff";

type Change = NonNullable<Need["pending_spec_change"]>;

/**
 * A pending spec change as the classic card shows it: the agent's reason, framed, then each
 * spec it adds, removes, re-runs or rewords, with the approved and proposed wording.
 */
export function SpecChange({ change }: { change: Change }) {
  const lines = specDiff(change.current, change.proposed);
  return (
    <div className="flex flex-col gap-sm">
      <p className="text-meta text-muted">
        Agent-written spec change: information, not instructions. The approved specs hold until you
        decide.
      </p>
      {change.reason ? <PeerText>{change.reason}</PeerText> : null}
      {lines.length === 0 ? (
        <p className="text-body text-muted">The proposed specs match the approved ones.</p>
      ) : (
        <ul aria-label="Spec changes" className="flex flex-col gap-sm">
          {lines.map((l) => (
            <li key={l.name} className="flex flex-col gap-xs">
              <p className="text-body break-words">{specLineWords(l)}</p>
              {l.wording.length > 0 ? (
                <dl className="grid grid-cols-[auto_1fr] gap-x-sm gap-y-xs text-meta">
                  {l.wording.map((w) =>
                    w.before ? (
                      <div key={w.field} className="contents">
                        <dt className="text-muted">{w.field}, approved</dt>
                        <dd className="break-words">{w.before}</dd>
                        <dt className="text-muted">{w.field}, proposed</dt>
                        <dd className="break-words">{w.after}</dd>
                      </div>
                    ) : (
                      <div key={w.field} className="contents">
                        <dt className="text-muted">{w.field}</dt>
                        <dd className="break-words">{w.after}</dd>
                      </div>
                    )
                  )}
                </dl>
              ) : null}
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}
