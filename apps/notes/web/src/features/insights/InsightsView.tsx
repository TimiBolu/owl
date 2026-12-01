import { useStats } from "../../api/queries";
import { DataTable } from "../../components/DataTable";
import { Failure, Loading } from "../../components/Status";
import { Card, Heading } from "../../components/Surface";
import { day } from "../../lib/format";
import { cellText } from "../../lib/table";
import { INSIGHTS } from "./insights";

/** Dates are written as dates; everything else as it came. */
function format(value: unknown, column: string): string {
  return column === "updated" && typeof value === "string" ? day(value) : cellText(value);
}

/** Eleven small tables, each from one query that shows a different part of Owl. */
export function InsightsView() {
  const stats = useStats();
  if (stats.isPending) return <Loading what="Working out the insights" />;
  if (stats.isError) return <Failure error={stats.error} onRetry={() => void stats.refetch()} />;
  return (
    <div className="grid grid-cols-[repeat(auto-fit,minmax(min(300px,100%),1fr))] gap-3.5">
      {INSIGHTS.map((insight) => (
        <Card key={insight.name} aria-label={insight.title}>
          <Heading>{insight.title}</Heading>
          <p className="mb-2 text-[13px] text-soft">{insight.why}</p>
          <DataTable rows={stats.data[insight.name]} columns={insight.columns} caption={insight.title} format={format} />
        </Card>
      ))}
    </div>
  );
}
