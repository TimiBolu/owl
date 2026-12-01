import { useChangeTags } from "../../api/mutations";
import { Button } from "../../components/Button";
import { InlineForm } from "../../components/InlineForm";
import { Muted, Tag } from "../../components/Surface";

export function NoteTags({ id, tags }: { id: string; tags: string[] }) {
  const change = useChangeTags(id);
  return (
    <>
      {tags.length === 0 ? (
        <Muted>None.</Muted>
      ) : (
        <ul className="flex flex-wrap gap-1">
          {tags.map((tag) => (
            <li key={tag}>
              <Tag>
                {tag}
                <Button
                  variant="quiet"
                  className="px-1"
                  aria-label={`Remove the tag ${tag}`}
                  disabled={change.isPending}
                  onClick={() => {
                    change.mutate({ remove: tag });
                  }}
                >
                  ×
                </Button>
              </Tag>
            </li>
          ))}
        </ul>
      )}
      <InlineForm
        label="Add a tag"
        placeholder="Add a tag"
        button="Add"
        pending={change.isPending}
        onSubmit={(tag, done) => {
          change.mutate({ add: tag }, { onSuccess: done });
        }}
      />
    </>
  );
}
