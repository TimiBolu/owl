import { useActivity } from "../../api/queries";
import { NoteLink } from "../../components/NoteLink";
import { Failure, Loading } from "../../components/Status";
import { Card, Heading, Muted } from "../../components/Surface";
import { when } from "../../lib/format";

const SHOWN = 40;

/** The latest changes, newest first. A note since deleted has no link. */
export function ActivityView() {
  const feed = useActivity(SHOWN);
  return (
    <Card aria-label="Activity">
      <Heading>What happened</Heading>
      {feed.isPending ? (
        <Loading what="Fetching the activity" />
      ) : feed.isError ? (
        <Failure error={feed.error} onRetry={() => void feed.refetch()} />
      ) : feed.data.length === 0 ? (
        <Muted>Nothing yet.</Muted>
      ) : (
        <ul className="space-y-1">
          {feed.data.map((entry) => (
            <li key={entry.id}>
              {entry.who} {entry.what}
              {entry.note !== null && (
                <>
                  {" · "}
                  <NoteLink id={entry.note} title={entry.title} />
                </>
              )}
              <span className="text-[13px] text-soft"> · {when(entry.at)}</span>
            </li>
          ))}
        </ul>
      )}
    </Card>
  );
}
