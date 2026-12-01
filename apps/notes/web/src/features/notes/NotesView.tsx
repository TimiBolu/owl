import { Button } from "../../components/Button";
import { cx } from "../../components/classes";
import { Card, Muted } from "../../components/Surface";
import { useAppState } from "../../state/AppStateContext";
import { NewNote } from "./NoteForm";
import { NoteList } from "./NoteList";
import { NotePane } from "./NotePane";

/** The note list beside the open note. On a narrow screen, one or the other. */
export function NotesView() {
  const { state, actions } = useAppState();
  const open = state.mode === "new" || state.note !== null;
  return (
    <div className="grid grid-cols-1 items-start gap-4 lg:grid-cols-[minmax(260px,380px)_minmax(0,1fr)]">
      <div className={cx(open && "hidden lg:block")}>
        <NoteList />
      </div>
      <div className={cx("min-w-0", !open && "hidden lg:block")}>
        {open && (
          <Button className="mb-2.5 lg:hidden" onClick={actions.closeNote}>
            ‹ Back to the list
          </Button>
        )}
        {state.mode === "new" ? (
          <NewNote />
        ) : state.note !== null ? (
          // A different note is a different pane: nothing typed into one carries to the next.
          <NotePane key={state.note} id={state.note} />
        ) : (
          <Card>
            <Muted>Choose a note, or write a new one.</Muted>
          </Card>
        )}
      </div>
    </div>
  );
}
