import { useQuery } from "@tanstack/react-query";

import { DataTable } from "../../components/DataTable";
import { Failure, Loading } from "../../components/Status";
import { Card, Heading, Muted } from "../../components/Surface";
import { when } from "../../lib/format";
import { backendRows, DIRECT, isReport, overheadRows, type Report, summaryRows } from "./report";

/**
 * The results file sits beside the page, whichever backend serves it. It
 * is written by `benchmark.py`; a page built before the first run has none.
 */
async function fetchReport(): Promise<Report | null> {
  const response = await fetch(new URL("benchmarks.json", document.baseURI));
  if (response.status === 404) return null;
  if (!response.ok) throw new Error(`The benchmark results could not be read (${response.status}).`);
  const body: unknown = await response.json().catch(() => null);
  // A backend answers a missing file with its own JSON, which is not a report.
  return isReport(body) ? body : null;
}

function Method({ report }: { report: Report }) {
  const { machine, method, owl } = report;
  return (
    <Card aria-label="How this was measured">
      <Heading>How this was measured</Heading>
      <p className="max-w-[75ch]">
        Each request was made through every backend, and the same named queries were also sent straight to Owl. The
        difference is what the backend's framework and its Owl driver added. All times are the median of{" "}
        {method.rounds} requests, in milliseconds, after {method.warmup} to warm up.
      </p>
      <ul className="mt-2 list-disc space-y-0.5 pl-5 text-[13px] text-soft">
        <li>Measured {when(report.measured_at)} against {method.notes} notes.</li>
        <li>
          Owl {owl.version} ({owl.build} build), on {machine.system}, {machine.processor}, {machine.cores} cores. The
          load on the machine was {machine.load_before} before and {machine.load_after} after.
        </li>
        <li>
          The client was {method.client}. So these are times for one request, not how many a backend can serve at
          once.
        </li>
        <li>
          The direct times come from that same Python client sending each query itself, which costs it a little for
          every request. A backend that sends several queries can therefore come out slightly under the direct time.
        </li>
        <li>
          With this few notes Owl answers in about a millisecond, so the backends' own cost shows clearly. It would
          be the same cost, and a smaller share, on a larger database.
        </li>
      </ul>
    </Card>
  );
}

export function BenchmarksView() {
  const report = useQuery({ queryKey: ["benchmarks"], queryFn: fetchReport, staleTime: Infinity });
  if (report.isPending) return <Loading what="Reading the benchmark results" />;
  if (report.isError) return <Failure error={report.error} onRetry={() => void report.refetch()} />;
  if (report.data === null) {
    return (
      <Card aria-label="Benchmarks">
        <Heading>Benchmarks</Heading>
        <Muted>
          Nothing has been measured yet. Run <code className="font-mono">python3 apps/notes/benchmark.py</code> and
          build the page again.
        </Muted>
      </Card>
    );
  }
  const data = report.data;
  const backends = data.targets.filter((target) => target.name !== DIRECT);
  return (
    <div className="space-y-3.5">
      <Method report={data} />
      <div className="grid grid-cols-[repeat(auto-fit,minmax(min(420px,100%),1fr))] gap-3.5">
        <Card aria-label="Time for each request">
          <Heading>Time for each request</Heading>
          <p className="mb-2 text-[13px] text-soft">Median milliseconds, through each backend and straight to Owl.</p>
          <DataTable rows={summaryRows(data)} caption="Median time for each request, by target" />
        </Card>
        <Card aria-label="What each backend added">
          <Heading>What each backend added</Heading>
          <p className="mb-2 text-[13px] text-soft">
            Its time less the time straight to Owl, in milliseconds. This is the language's share.
          </p>
          <DataTable rows={overheadRows(data)} caption="Milliseconds each backend added to each request" />
        </Card>
      </div>
      <div className="grid grid-cols-[repeat(auto-fit,minmax(min(420px,100%),1fr))] gap-3.5">
        {backends.map((target) => (
          <Card key={target.name} aria-label={`The ${target.label} backend`}>
            <Heading>{target.label}</Heading>
            <p className="mb-2 text-[13px] text-soft">
              {target.stack}. {target.language ? `${target.language}; ` : ""}
              {target.build}.
            </p>
            <DataTable rows={backendRows(data, target.name)} caption={`Times through the ${target.label} backend`} />
          </Card>
        ))}
      </div>
      <Card aria-label="The requests">
        <Heading>The requests</Heading>
        <dl className="grid grid-cols-[max-content_minmax(0,1fr)] gap-x-4 gap-y-1 text-[13px]">
          {data.operations.map((operation) => (
            <div key={operation.id} className="contents">
              <dt className="font-semibold">{operation.name}</dt>
              <dd className="text-soft">{operation.what}</dd>
            </div>
          ))}
        </dl>
      </Card>
    </div>
  );
}
