import { useAppState } from "../state/AppStateContext";
import { Button } from "./Button";

/** A note's title that opens the note. */
export function NoteLink({ id, title }: { id: string; title: string | null }) {
  const { actions } = useAppState();
  return (
    <Button
      variant="link"
      onClick={() => {
        actions.openNote(id);
      }}
    >
      {title ?? id}
    </Button>
  );
}
