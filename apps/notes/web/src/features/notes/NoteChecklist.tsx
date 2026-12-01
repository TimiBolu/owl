import { useChangeChecklist } from "../../api/mutations";
import type { ChecklistItem } from "../../api/types";
import { cx } from "../../components/classes";
import { InlineForm } from "../../components/InlineForm";
import { Muted } from "../../components/Surface";

export function NoteChecklist({ id, items }: { id: string; items: ChecklistItem[] }) {
  const change = useChangeChecklist(id);
  return (
    <>
      {items.length === 0 ? (
        <Muted>No items.</Muted>
      ) : (
        <ul className="space-y-0.5">
          {items.map((item, at) => (
            // Items are known by their place in the list, which is also how one is ticked.
            <li key={at}>
              <label className="flex items-baseline gap-2">
                <input
                  type="checkbox"
                  className="accent-accent"
                  checked={item.done}
                  disabled={change.isPending}
                  onChange={() => {
                    change.mutate({ toggle: at + 1 });
                  }}
                />
                <span className={cx("min-w-0 break-words", item.done && "text-soft line-through")}>{item.text}</span>
              </label>
            </li>
          ))}
        </ul>
      )}
      <InlineForm
        label="Add a checklist item"
        placeholder="Add an item"
        button="Add"
        pending={change.isPending}
        onSubmit={(text, done) => {
          change.mutate({ add: text }, { onSuccess: done });
        }}
      />
    </>
  );
}
