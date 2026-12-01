import type { Problem } from "../../api/types";

/** What Owl says is wrong: its code, its words, where, and what was probably meant. */
export function ProblemNote({ problem }: { problem: Problem }) {
  const names = Object.entries(problem.names ?? {});
  return (
    <div role="alert" className="rounded-md border border-bad/40 bg-bad/5 px-3 py-2 text-bad">
      <p>
        <strong>{(problem.code ?? "refused").replaceAll("_", " ")}</strong>
        {problem.line !== undefined && (
          <span className="text-[13px]">
            {" "}
            at line {problem.line}
            {problem.column !== undefined && `, column ${problem.column}`}
          </span>
        )}
      </p>
      {/* A parse error's message draws a caret under the place, so its spacing is kept. */}
      <pre className="mt-1 overflow-x-auto font-mono text-[12.5px] whitespace-pre-wrap">{problem.message}</pre>
      {problem.suggestion !== undefined && (
        <p className="mt-1">
          Try <code className="rounded bg-bad/10 px-1 font-mono text-[12.5px]">{problem.suggestion}</code>.
        </p>
      )}
      {names.length > 0 && (
        <details className="mt-1 text-[13px]">
          <summary className="w-fit rounded-sm">The names that do exist</summary>
          <dl className="mt-1">
            {names.map(([where, known]) => (
              <div key={where} className="mb-1">
                <dt className="font-semibold">{where}</dt>
                <dd className="font-mono text-[12.5px] break-words">{known.join(", ")}</dd>
              </div>
            ))}
          </dl>
        </details>
      )}
    </div>
  );
}
