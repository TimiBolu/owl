import { ApiError, messageOf } from "../../api/client";
import { type ConsoleAnswer, type ConsoleAsk, useBackup, useConsole } from "../../api/mutations";
import { Button } from "../../components/Button";
import { DataTable } from "../../components/DataTable";
import { Select, TextArea } from "../../components/Field";
import { Loading } from "../../components/Status";
import { Card, Heading, Muted } from "../../components/Surface";
import { toast } from "../../lib/toastStore";
import { useAppState } from "../../state/AppStateContext";
import { CataloguePanel } from "./CataloguePanel";
import { EXAMPLES } from "./examples";
import { ProblemNote } from "./ProblemNote";

/** A place to type queries, which are only ever read, beside what the database holds. */
export function ConsoleView() {
  const { draft, setDraft } = useAppState();
  const asked = useConsole();
  const backup = useBackup();

  const ask = (what: ConsoleAsk) => () => {
    asked.mutate({ ask: what, query: draft });
  };

  return (
    <div className="grid grid-cols-1 items-start gap-4 xl:grid-cols-[minmax(0,1.6fr)_minmax(240px,1fr)]">
      <Card aria-label="Ask Owl" className="min-w-0">
        <Heading>Ask Owl</Heading>
        <p className="mb-2 text-[13px] text-soft">
          Whatever is typed here is only read: it is checked first, cannot write, and is stopped after two seconds or
          5,000 rows.
        </p>
        <Select
          className="mb-2"
          aria-label="Examples"
          value=""
          onChange={(event) => {
            if (event.target.value) setDraft(event.target.value);
          }}
        >
          <option value="">Examples</option>
          {EXAMPLES.map((text) => (
            <option key={text} value={text}>
              {text}
            </option>
          ))}
        </Select>
        <TextArea
          rows={5}
          className="font-mono text-[12.5px]"
          aria-label="A query"
          spellCheck={false}
          value={draft}
          onChange={(event) => {
            setDraft(event.target.value);
          }}
        />
        <div className="mt-2 flex flex-wrap items-center gap-2">
          <Button disabled={asked.isPending} onClick={ask("check")}>
            Check
          </Button>
          <Button variant="primary" disabled={asked.isPending} onClick={ask("run")}>
            Run
          </Button>
          <Button disabled={asked.isPending} onClick={ask("explain")}>
            Explain
          </Button>
          <span className="flex-1" />
          <Button
            disabled={backup.isPending}
            onClick={() => {
              backup.mutate(undefined, {
                onSuccess: (made) => {
                  toast(
                    `Backup ${made.name} written: ${made.bytes.toLocaleString()} bytes, up to change ${made.committed_lsn}.`,
                    "info",
                  );
                },
              });
            }}
          >
            {backup.isPending ? "Backing up…" : "Back up now"}
          </Button>
        </div>
        <div className="mt-3" aria-live="polite">
          {asked.isPending ? (
            <Loading what="Asking Owl" />
          ) : asked.isError ? (
            <Refusal error={asked.error} />
          ) : asked.data ? (
            <Answer answer={asked.data} />
          ) : null}
        </div>
      </Card>
      <CataloguePanel />
    </div>
  );
}

/** A refused request: Owl's problem if it sent one, otherwise the code and message of the refusal. */
function Refusal({ error }: { error: unknown }) {
  if (error instanceof ApiError) {
    return <ProblemNote problem={error.problem ?? { code: error.code, message: error.message }} />;
  }
  return <ProblemNote problem={{ message: messageOf(error) }} />;
}

function Answer({ answer }: { answer: ConsoleAnswer }) {
  if (answer.ask === "check") {
    const check = answer.answer;
    if (!check.ok) return <ProblemNote problem={check.problem} />;
    return (
      <p className="text-good">
        It would run: it {check.writes ? "writes to" : "reads"} {check.collection}
        {check.parameters.length > 0 ? `, and takes ${check.parameters.join(", ")}.` : "."}
      </p>
    );
  }
  if (answer.ask === "explain") {
    if (answer.rows.length === 0) return <Muted>Owl gave no plan.</Muted>;
    return (
      <>
        {answer.rows.map((row, at) =>
          typeof row.plan === "string" ? (
            <div key={at}>
              <Muted>
                {row.path ?? "plan"}
                {row.uses_index ? ", from an index" : ", no index"}
              </Muted>
              <pre className="mt-1.5 mb-3 overflow-x-auto rounded-md border border-line bg-paper p-2.5 font-mono text-[12.5px] whitespace-pre-wrap">
                {row.plan}
              </pre>
            </div>
          ) : (
            // Not the shape a plan usually has: shown as it came rather than dropped.
            <DataTable key={at} rows={[row]} caption="The plan" />
          ),
        )}
      </>
    );
  }
  return (
    <>
      <Muted className="mb-1">
        {answer.rows.length.toLocaleString()} {answer.rows.length === 1 ? "row" : "rows"}
      </Muted>
      <DataTable rows={answer.rows} caption="The rows the query gave" />
    </>
  );
}
