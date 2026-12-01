import { useSyncExternalStore } from "react";
import { useNamedQueries } from "../../api/queries";
import { lastAnswer, subscribeToAnswers } from "../../lib/answerStore";
import { queriesBehind } from "../../state/asked";
import { useAppState } from "../../state/AppStateContext";

export function Footer() {
  const { state } = useAppState();
  const answer = useSyncExternalStore(subscribeToAnswers, lastAnswer);
  const names = queriesBehind(state);
  return (
    <footer className="border-t border-line px-4 py-2 text-[13px] text-soft">
      <p role="status">
        {answer
          ? `${answer.method} ${answer.path} answered by the ${answer.backend} backend in ${answer.ms} ms` +
            (answer.status >= 400 ? ` (${answer.status})` : "")
          : "Starting"}
      </p>
      <details className="mt-1">
        <summary className="w-fit rounded-sm">What this page asked of Owl ({names.length})</summary>
        <AskedList names={names} />
      </details>
    </footer>
  );
}

function AskedList({ names }: { names: string[] }) {
  const queries = useNamedQueries();
  if (names.length === 0) {
    return <p className="mt-2">Nothing by name: what is typed in the console is sent as written.</p>;
  }
  return (
    <dl>
      {names.map((name) => (
        <div key={name}>
          <dt className="mt-2.5 font-mono text-[12.5px] font-semibold text-ink">{name}</dt>
          <dd>
            <pre className="mt-1.5 mb-3 overflow-x-auto rounded-md border border-line bg-paper p-2.5 font-mono text-[12.5px] whitespace-pre-wrap text-ink">
              {queries.data?.get(name) ??
                (queries.isError
                  ? `The text could not be fetched: ${queries.error.message}`
                  : queries.isPending
                    ? "Fetching…"
                    : "(not among the named queries)")}
            </pre>
          </dd>
        </div>
      ))}
    </dl>
  );
}
